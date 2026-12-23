//! `virtum chaos run <chaos.yml>` : plusieurs pannes d'un lab appliquées d'un coup.
//!
//! Tout est validé avant d'appliquer quoi que ce soit (schéma, valeurs, machines du lab,
//! état des VM) ; les erreurs citent la ligne du fichier. Les pannes sont posées dans
//! l'ordre du fichier, à une exception près : sur une machine, une panne de l'hôte (débit,
//! disque, coupure, gel) écrite avant une panne réseau dans l'invité (latence, perte,
//! partition) passe juste après elle, parce que celle-ci se pose par SSH, qu'une coupure ou
//! un gel bloqueraient et qu'un débit ou un disque très bridés ralentiraient. Chaque
//! report est annoncé.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_saphyr::Spanned;

use super::fault::{self, Fault};
use super::Target;
use crate::config;
use crate::metadata;
use crate::tr;
use crate::virtumfile;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    duration: Option<String>,
    faults: Vec<Spanned<Item>>,
}

/// Une panne du fichier : une seule clé, son type.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum Item {
    Latency(LatencyArgs),
    Loss(LossArgs),
    Partition(Vec<String>),
    Bandwidth(BandwidthArgs),
    Disconnect(MachineArgs),
    Freeze(MachineArgs),
    SlowDisk(SlowDiskArgs),
    Crash(serde::de::IgnoredAny),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LatencyArgs {
    machine: String,
    delay: Scalar,
    #[serde(default)]
    jitter: Option<Scalar>,
    #[serde(default)]
    to: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LossArgs {
    machine: String,
    percent: Scalar,
    #[serde(default)]
    to: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BandwidthArgs {
    machine: String,
    rate: Scalar,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MachineArgs {
    machine: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SlowDiskArgs {
    machine: String,
    #[serde(default)]
    iops: Option<u64>,
    #[serde(default)]
    bps: Option<Scalar>,
}

/// Valeur écrite comme nombre ou comme texte (`percent: 5`, `delay: 200ms`).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Scalar {
    Int(u64),
    Float(f64),
    Text(String),
}

impl Scalar {
    fn text(&self) -> String {
        match self {
            Self::Int(n) => n.to_string(),
            Self::Float(f) => f.to_string(),
            Self::Text(t) => t.clone(),
        }
    }
}

/// Panne demandée, machines désignées par leur nom dans le lab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Wanted {
    /// `to` des latences et pertes : noms de machines.
    One {
        machine: String,
        fault: Fault,
    },
    Partition(Vec<String>),
}

impl Wanted {
    /// Machines où la panne se pose par SSH : réseau dans l'invité.
    fn over_ssh(&self) -> Vec<&str> {
        match self {
            Self::Partition(names) => names.iter().map(String::as_str).collect(),
            Self::One { machine, fault } => match fault {
                Fault::Latency { .. } | Fault::Loss { .. } | Fault::Partition { .. } => {
                    vec![machine.as_str()]
                }
                _ => Vec::new(),
            },
        }
    }

    /// Machine dont la panne, posée sur l'hôte, gênerait le SSH.
    fn on_host(&self) -> Option<&str> {
        match self {
            Self::One { machine, fault } => match fault {
                Fault::Bandwidth { .. }
                | Fault::SlowDisk { .. }
                | Fault::Disconnect
                | Fault::Freeze
                | Fault::Crash => Some(machine.as_str()),
                _ => None,
            },
            Self::Partition(_) => None,
        }
    }
}

/// Panne validée, à sa place dans l'ordre d'application.
#[derive(Debug)]
pub(crate) struct Planned {
    pub line: usize,
    pub wanted: Wanted,
    /// Ligne de la panne invité après laquelle celle-ci a été reportée.
    pub after: Option<usize>,
}

/// Ordre du fichier, sauf les pannes de l'hôte d'une machine, reportées juste après la
/// dernière panne invité qui suit sur cette machine.
fn plan(wanted: Vec<(usize, Wanted)>) -> Vec<Planned> {
    // Pour chaque panne : (place, reportée, rang dans le fichier) et ligne de la panne invité.
    let keys: Vec<((usize, bool, usize), Option<usize>)> = wanted
        .iter()
        .enumerate()
        .map(|(i, (_, w))| {
            let later = w.on_host().and_then(|machine| {
                wanted
                    .iter()
                    .enumerate()
                    .skip(i + 1)
                    .rfind(|(_, (_, other))| other.over_ssh().contains(&machine))
                    .map(|(j, (line, _))| (j, *line))
            });
            match later {
                Some((j, line)) => ((j, true, i), Some(line)),
                None => ((i, false, i), None),
            }
        })
        .collect();
    let mut planned: Vec<_> = keys
        .into_iter()
        .zip(wanted)
        .map(|((key, after), (line, wanted))| {
            (
                key,
                Planned {
                    line,
                    wanted,
                    after,
                },
            )
        })
        .collect();
    planned.sort_by_key(|(key, _)| *key);
    planned.into_iter().map(|(_, p)| p).collect()
}

#[derive(Debug)]
pub(crate) struct Parsed {
    pub duration: Option<Duration>,
    /// Dans l'ordre d'application.
    pub planned: Vec<Planned>,
}

/// Lit et valide le fichier ; `label` sert aux messages, `machines` sont celles du lab.
pub(crate) fn parse(text: &str, label: &str, machines: &[String]) -> Result<Parsed> {
    let file: File = serde_saphyr::from_str(text).map_err(|e| {
        // Première ligne seulement : la suite recopie le fichier.
        let text = e.to_string();
        let first = text.lines().next().unwrap_or_default();
        let e = first.strip_prefix("error: ").unwrap_or(first);
        anyhow!(tr!(
            fr: "{label} invalide : {e}",
            en: "Invalid {label}: {e}",
        ))
    })?;
    if file.faults.is_empty() {
        bail!(tr!(
            fr: "{label} : `faults` est vide.",
            en: "{label}: `faults` is empty.",
        ));
    }
    let duration = file
        .duration
        .as_deref()
        .map(fault::parse_hold)
        .transpose()
        .with_context(|| label.to_string())?;

    let known = |line: usize, name: &str| -> Result<()> {
        if machines.iter().any(|m| m == name) {
            return Ok(());
        }
        bail!(tr!(
            fr: "{label}:{line} : machine '{name}' inconnue. Machines : {}.",
            en: "{label}:{line}: unknown machine '{name}'. Machines: {}.",
            machines.join(", ")
        ))
    };
    let targets = |line: usize, machine: &str, to: &[String]| -> Result<Vec<String>> {
        let mut out: Vec<String> = Vec::new();
        for name in to {
            known(line, name)?;
            if name == machine {
                bail!(tr!(
                    fr: "{label}:{line} : '{machine}' ne peut pas se viser elle-même (to).",
                    en: "{label}:{line}: '{machine}' cannot target itself (to).",
                ));
            }
            if !out.contains(name) {
                out.push(name.clone());
            }
        }
        Ok(out)
    };

    let mut wanted = Vec::new();
    // (machine, type) → ligne, pour refuser un doublon.
    let mut seen: BTreeMap<(String, &'static str), usize> = BTreeMap::new();
    // machine → (cibles, ligne) de sa latence ou de sa perte.
    let mut netem_to: BTreeMap<String, (Vec<String>, usize)> = BTreeMap::new();
    for item in &file.faults {
        let line = item.referenced.line() as usize;
        let at = || format!("{label}:{line}");
        let one = match &item.value {
            Item::Crash(_) => bail!(tr!(
                fr: "{label}:{line} : crash n'est pas accepté dans un scénario (utilisez virtum chaos crash).",
                en: "{label}:{line}: crash is not accepted in a scenario (use virtum chaos crash).",
            )),
            Item::Partition(names) => {
                let mut list: Vec<String> = Vec::new();
                for name in names {
                    known(line, name)?;
                    if !list.contains(name) {
                        list.push(name.clone());
                    }
                }
                if list.len() < 2 {
                    bail!(tr!(
                        fr: "{label}:{line} : une partition demande au moins deux machines différentes.",
                        en: "{label}:{line}: a partition needs at least two different machines.",
                    ));
                }
                wanted.push((line, Wanted::Partition(list)));
                continue;
            }
            Item::Latency(a) => {
                known(line, &a.machine)?;
                let to = targets(line, &a.machine, &a.to)?;
                let jitter = a.jitter.as_ref().map(Scalar::text);
                let fault =
                    fault::latency(&a.delay.text(), jitter.as_deref(), to).with_context(at)?;
                (a.machine.clone(), fault)
            }
            Item::Loss(a) => {
                known(line, &a.machine)?;
                let fault = Fault::Loss {
                    per_mille: fault::parse_percent(&a.percent.text()).with_context(at)?,
                    to: targets(line, &a.machine, &a.to)?,
                };
                (a.machine.clone(), fault)
            }
            Item::Bandwidth(a) => {
                known(line, &a.machine)?;
                let fault = Fault::Bandwidth {
                    rate_bits: fault::parse_rate(&a.rate.text()).with_context(at)?,
                };
                (a.machine.clone(), fault)
            }
            Item::Disconnect(a) => {
                known(line, &a.machine)?;
                (a.machine.clone(), Fault::Disconnect)
            }
            Item::Freeze(a) => {
                known(line, &a.machine)?;
                (a.machine.clone(), Fault::Freeze)
            }
            Item::SlowDisk(a) => {
                known(line, &a.machine)?;
                let bps = a.bps.as_ref().map(Scalar::text);
                let fault = fault::slow_disk(a.iops, bps.as_deref()).with_context(at)?;
                (a.machine.clone(), fault)
            }
        };
        let (machine, fault) = one;
        let kind = fault.kind();
        if let Some(first) = seen.insert((machine.clone(), kind), line) {
            bail!(tr!(
                fr: "{label}:{line} : {kind} déjà demandée pour {machine} (ligne {first}).",
                en: "{label}:{line}: {kind} already requested for {machine} (line {first}).",
            ));
        }
        if let Fault::Latency { to, .. } | Fault::Loss { to, .. } = &fault {
            match netem_to.get(&machine) {
                Some((other, first)) if other != to => bail!(tr!(
                    fr: "{label}:{line} : la latence et la perte de {machine} doivent viser les mêmes machines (to), comme ligne {first}.",
                    en: "{label}:{line}: latency and loss on {machine} must target the same machines (to), as on line {first}.",
                )),
                _ => {
                    netem_to.insert(machine.clone(), (to.clone(), line));
                }
            }
        }
        wanted.push((line, Wanted::One { machine, fault }));
    }
    Ok(Parsed {
        duration,
        planned: plan(wanted),
    })
}

/// Panne prête à appliquer.
pub(crate) enum Action {
    One(Target, Fault),
    Partition(Vec<Target>),
}

pub(crate) struct Step {
    /// Ligne du fichier, pour les messages.
    pub line: usize,
    pub action: Action,
    /// Report après une panne invité : `(sa ligne, machine)`, à annoncer.
    pub deferred: Option<(usize, String)>,
}

pub(crate) struct Scenario {
    pub duration: Option<Duration>,
    pub steps: Vec<Step>,
}

/// Lit le scénario, vérifie que chaque machine visée existe et tourne, et résout tout.
pub(crate) async fn load(path: &Path, virtumfile_path: Option<PathBuf>) -> Result<Scenario> {
    let vf = virtumfile_path.unwrap_or_else(|| PathBuf::from(virtumfile::DEFAULT_VIRTUMFILE));
    if !vf.is_file() {
        bail!(tr!(
            fr: "Un scénario vise un lab : Virtumfile introuvable ({}). Précisez-le avec -f.",
            en: "A scenario targets a lab: Virtumfile not found ({}). Give it with -f.",
            vf.display()
        ));
    }
    crate::mounts::ensure_virtumfile_outside_writable_shares(&vf)?;
    let lab = virtumfile::load(&vf)?;
    let text = std::fs::read_to_string(path).with_context(|| {
        let path = path.display();
        tr!(fr: "Impossible de lire {path}", en: "Cannot read {path}")
    })?;
    let machines: Vec<String> = lab.machines.keys().cloned().collect();
    let parsed = parse(&text, &path.display().to_string(), &machines)?;

    let paths = config::ensure_layout().await?;
    let metadata = metadata::load_metadata(&paths.metadata).await?;
    let mut targets: BTreeMap<String, Target> = BTreeMap::new();
    let mut target = |name: &str| -> Result<Target> {
        if let Some(t) = targets.get(name) {
            return Ok(t.clone());
        }
        let instance = metadata
            .instances
            .iter()
            .find(|i| i.lab_name.as_deref() == Some(&lab.name) && i.name.as_deref() == Some(name))
            .with_context(|| {
                tr!(
                    fr: "La machine '{name}' du lab '{}' n'existe pas. Créez le lab : virtum up -f {}",
                    en: "Machine '{name}' of lab '{}' does not exist. Create the lab: virtum up -f {}",
                    lab.name,
                    vf.display()
                )
            })?;
        let t = Target::from_instance(&paths, instance)?;
        super::ensure_running(&t)?;
        targets.insert(name.to_string(), t.clone());
        Ok(t)
    };
    let mut steps = Vec::new();
    for Planned {
        line,
        wanted,
        after,
    } in parsed.planned
    {
        let deferred = after.zip(wanted.on_host().map(String::from));
        let action = match wanted {
            Wanted::Partition(names) => {
                Action::Partition(names.iter().map(|n| target(n)).collect::<Result<_>>()?)
            }
            Wanted::One { machine, mut fault } => {
                if let Fault::Latency { to, .. } | Fault::Loss { to, .. } = &mut fault {
                    *to = to
                        .iter()
                        .map(|n| target(n).map(|t| t.vm_id))
                        .collect::<Result<_>>()?;
                }
                Action::One(target(&machine)?, fault)
            }
        };
        steps.push(Step {
            line,
            action,
            deferred,
        });
    }
    Ok(Scenario {
        duration: parsed.duration,
        steps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machines() -> Vec<String> {
        ["web", "db", "cache"].map(String::from).to_vec()
    }

    fn err(text: &str) -> String {
        format!("{:#}", parse(text, "chaos.yml", &machines()).unwrap_err())
    }

    #[test]
    fn full_file_is_read_and_ordered() {
        let text = "\
duration: 10min
faults:
  - freeze: { machine: cache }
  - latency: { machine: web, delay: 200ms, jitter: 50ms, to: [db] }
  - loss: { machine: web, percent: 5, to: [db] }
  - partition: [db, cache]
  - bandwidth: { machine: cache, rate: 2mbit }
  - disconnect:
      machine: db
  - slow-disk: { machine: db, iops: 50, bps: 1m }
";
        let parsed = parse(text, "chaos.yml", &machines()).unwrap();
        assert_eq!(parsed.duration, Some(Duration::from_secs(600)));
        let order: Vec<(usize, Option<usize>)> =
            parsed.planned.iter().map(|p| (p.line, p.after)).collect();
        assert_eq!(
            order,
            [
                (4, None),
                (5, None),
                (6, None),
                (3, Some(6)),
                (7, None),
                (8, None),
                (10, None)
            ],
            "ordre du fichier, gel de cache reporté après la partition qui le vise"
        );
        assert_eq!(
            parsed.planned[0].wanted,
            Wanted::One {
                machine: "web".into(),
                fault: Fault::Latency {
                    delay_ms: 200,
                    jitter_ms: Some(50),
                    to: vec!["db".into()]
                }
            }
        );
        assert_eq!(
            parsed.planned[1].wanted,
            Wanted::One {
                machine: "web".into(),
                fault: Fault::Loss {
                    per_mille: 50,
                    to: vec!["db".into()]
                }
            }
        );
        assert_eq!(
            parsed.planned[2].wanted,
            Wanted::Partition(vec!["db".into(), "cache".into()])
        );
    }

    #[test]
    fn only_what_blocks_ssh_is_moved() {
        let order = |text: &str| -> Vec<(usize, Option<usize>)> {
            parse(text, "chaos.yml", &machines())
                .unwrap()
                .planned
                .iter()
                .map(|p| (p.line, p.after))
                .collect()
        };
        // Machines différentes, ou panne invité déjà posée : rien ne bouge.
        assert_eq!(
            order(
                "faults:\n  - freeze: { machine: db }\n  - latency: { machine: web, delay: 10ms, to: [db] }\n  - disconnect: { machine: web }\n"
            ),
            [(2, None), (3, None), (4, None)]
        );
        // Deux pannes de l'hôte avant deux pannes invité de web : après la dernière, dans
        // l'ordre du fichier ; le disque de db ne bouge pas.
        assert_eq!(
            order(
                "faults:\n  - disconnect: { machine: web }\n  - slow-disk: { machine: db, iops: 50 }\n  - bandwidth: { machine: web, rate: 1mbit }\n  - loss: { machine: web, percent: 5 }\n  - partition: [web, cache]\n  - freeze: { machine: cache }\n"
            ),
            [
                (3, None),
                (5, None),
                (6, None),
                (2, Some(6)),
                (4, Some(6)),
                (7, None)
            ]
        );
    }

    #[test]
    fn errors_name_the_line() {
        let e = err("faults:\n  - latency: { machine: cahce, delay: 10ms }\n");
        assert!(
            e.contains("chaos.yml:2") && e.contains("cahce") && e.contains("web, db, cache"),
            "{e}"
        );
        let e = err("faults:\n  - freeze: { machine: web }\n  - crash: { machine: db }\n");
        assert!(e.contains("chaos.yml:3") && e.contains("crash"), "{e}");
        let e = err("faults:\n  - loss: { machine: web, percent: 120 }\n");
        assert!(e.contains("chaos.yml:2"), "{e}");
        let e = err("faults:\n  - freeze: { machine: web }\n  - freeze: { machine: web }\n");
        assert!(
            e.contains("chaos.yml:3") && e.contains("ligne 2") || e.contains("line 2"),
            "{e}"
        );
        let e = err("faults:\n  - latency: { machine: web, delay: 10ms, to: [db] }\n  - loss: { machine: web, percent: 5 }\n");
        assert!(e.contains("chaos.yml:3") && e.contains("to"), "{e}");
        let e = err("faults:\n  - partition: [db, db]\n");
        assert!(e.contains("chaos.yml:2"), "{e}");
        let e = err("faults:\n  - latency: { machine: web, delay: 10ms, to: [web] }\n");
        assert!(e.contains("chaos.yml:2"), "{e}");
    }

    #[test]
    fn schema_is_strict() {
        assert!(err("repeat: 3\nfaults:\n  - freeze: { machine: web }\n").contains("repeat"));
        assert!(err("faults: []\n").contains("faults"));
        assert!(err("faults:\n  - freeze: { machine: web, extra: 1 }\n").contains("extra"));
        assert!(
            !err("faults:\n  - freeze: { machine: web }\n    disconnect: { machine: db }\n")
                .is_empty()
        );
        assert!(err("duration: 2d\nfaults:\n  - freeze: { machine: web }\n").contains("2d"));
    }
}
