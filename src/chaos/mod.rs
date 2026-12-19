//! Pannes provoquées (`virtum chaos`) : appliquer une panne à une VM en marche, lister les
//! pannes actives en vérifiant qu'elles sont en place, les lever.
//!
//! Pannes côté hôte (cette version) : débit limité, coupure réseau, gel, arrêt brutal,
//! disque lent, toutes par la couche hyperviseur et sur la VM en marche seulement. Un
//! arrêt de la VM les efface : `stop`, `snapshot`, `down` et `destroy` les retirent de
//! l'état et le disent.
//!
//! L'API ne fait aucun affichage : la commande (`command.rs`) s'en charge.

pub mod fault;
pub(crate) mod state;

mod command;

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

pub use command::command;
pub use fault::Fault;
pub use state::StoredFault;

use crate::config::{self, VirtumPaths};
use crate::hypervisor::{self, ChaosReadings, DiskLimit, Rate, VmState};
use crate::metadata::{self, Instance, InstanceStatus};
use crate::tr;
use crate::vm;

/// VM visée par une panne.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub vm_id: String,
    /// Nom affiché : nom de la VM (machine du lab), sinon son id.
    pub label: String,
    pub lab: Option<String>,
    instance_dir: PathBuf,
}

impl Target {
    fn from_instance(paths: &VirtumPaths, instance: &Instance) -> Result<Self> {
        Ok(Self {
            vm_id: instance.id.clone(),
            label: instance.name.clone().unwrap_or_else(|| instance.id.clone()),
            lab: instance.lab_name.clone(),
            instance_dir: vm::instance_dir_for(paths, &instance.id)?,
        })
    }

    /// Identifiant affiché d'une panne de cette VM (`web/2`).
    pub fn fault_id(&self, id: u32) -> String {
        format!("{}/{id}", self.label)
    }
}

/// Résout une VM par son nom ou son id.
pub async fn resolve(reference: &str) -> Result<Target> {
    let paths = config::ensure_layout().await?;
    let metadata = metadata::load_metadata(&paths.metadata).await?;
    let instance = metadata::resolve_instance_ref(&metadata, reference)?;
    Target::from_instance(&paths, instance)
}

/// Résultat d'une panne appliquée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// Identifiant affiché (`web/2`).
    pub id: String,
    pub fault: Fault,
    /// Panne du même type remplacée.
    pub replaced: Option<String>,
    /// La panne était déjà en place : rien n'a changé.
    pub already: bool,
}

/// Présence réelle d'une panne enregistrée.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultPresence {
    Present,
    /// Enregistrée mais absente (VM arrêtée ou redémarrée hors de Virtum, réglage retiré).
    Missing,
    /// Vérification impossible (moteur injoignable).
    Unknown,
}

/// Panne active, avec sa présence vérifiée.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveFault {
    pub target: Target,
    pub stored: StoredFault,
    pub presence: FaultPresence,
}

impl ActiveFault {
    pub fn id(&self) -> String {
        self.target.fault_id(self.stored.id)
    }
}

/// VM visées par `status` et `heal`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// Toutes les VM de l'état Virtum.
    All,
    /// Les VM d'un lab.
    Lab(String),
    /// Des VM précises, et éventuellement une seule de leurs pannes (`web/2`).
    Targets(Vec<(Target, Option<u32>)>),
}

/// Panne levée (ou retirée de l'état parce qu'elle avait déjà disparu).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Healed {
    pub id: String,
    pub fault: Fault,
    /// Elle avait déjà disparu (VM arrêtée) : seule l'entrée a été retirée.
    pub vanished: bool,
}

/// Pannes de l'état illisible remises à zéro.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reset {
    pub label: String,
}

/// Résultat de `heal`.
#[derive(Debug, Default)]
pub struct HealReport {
    pub healed: Vec<Healed>,
    pub reset: Vec<Reset>,
    /// Pannes qui n'ont pas pu être levées (restent enregistrées), avec la cause.
    pub failed: Vec<(String, String)>,
}

fn engine_supports(fault: &Fault) -> bool {
    let caps = hypervisor::current().chaos_capabilities();
    match fault {
        Fault::Bandwidth { .. } => caps.bandwidth,
        Fault::Disconnect => caps.link,
        Fault::Freeze => caps.pause,
        Fault::SlowDisk { .. } => caps.disk_limit,
        Fault::Crash => true,
    }
}

/// État de la VM, après vérification qu'elle est à cet état Virtum et en marche.
fn live_state(target: &Target) -> Result<VmState> {
    let hv = hypervisor::current();
    hv.ensure_ours(&target.vm_id, &target.instance_dir)?;
    let state = if hv.exists(&target.vm_id) {
        hv.state(&target.vm_id)?
    } else {
        VmState::ShutOff
    };
    if !matches!(state, VmState::Running | VmState::Paused) {
        bail!(tr!(
            fr: "'{}' n'est pas en marche. Démarrez-la avec : virtum start {}",
            en: "'{}' is not running. Start it with: virtum start {}",
            target.label,
            target.label
        ));
    }
    Ok(state)
}

/// Applique le réglage d'une panne côté hôte (tout sauf `crash`).
fn set_host(vm_id: &str, fault: &Fault) -> Result<()> {
    let hv = hypervisor::current();
    match fault {
        Fault::Bandwidth { rate_bits } => {
            hv.set_bandwidth(vm_id, Some(Rate::from_bits_per_sec(*rate_bits)))
        }
        Fault::Disconnect => hv.set_link(vm_id, false),
        Fault::Freeze => hv.pause(vm_id),
        Fault::SlowDisk {
            iops,
            bytes_per_sec,
        } => hv.set_disk_limit(
            vm_id,
            Some(DiskLimit {
                iops: *iops,
                bytes_per_sec: *bytes_per_sec,
            }),
        ),
        Fault::Crash => Ok(()),
    }
}

/// Retire le réglage d'une panne côté hôte (tout sauf `crash`).
fn clear_host(vm_id: &str, fault: &Fault) -> Result<()> {
    let hv = hypervisor::current();
    match fault {
        Fault::Bandwidth { .. } => hv.set_bandwidth(vm_id, None),
        Fault::Disconnect => hv.set_link(vm_id, true),
        Fault::Freeze => hv.resume(vm_id),
        Fault::SlowDisk { .. } => hv.set_disk_limit(vm_id, None),
        Fault::Crash => Ok(()),
    }
}

/// Applique une panne. L'état est écrit avant d'agir ; un échec est défait.
pub async fn apply(target: &Target, fault: Fault) -> Result<Applied> {
    let paths = config::ensure_layout().await?;
    if !engine_supports(&fault) {
        bail!(tr!(
            fr: "{} n'est pas disponible avec le moteur de VM de cet hôte.",
            en: "{} is not available with this host's VM engine.",
            fault.kind()
        ));
    }
    live_state(target)?;

    let existing = state::load(&target.instance_dir)
        .unwrap_or_default()
        .same_kind(&fault)
        .cloned();
    if let Some(existing) = &existing {
        if matches!(fault, Fault::Disconnect | Fault::Freeze) {
            return Ok(Applied {
                id: target.fault_id(existing.id),
                fault,
                replaced: None,
                already: true,
            });
        }
    }

    if fault == Fault::Crash {
        // L'arrêt efface les autres pannes (et le dit) ; l'arrêt brutal est noté ensuite.
        vm::kill_vm_async(&target.vm_id).await?;
        let id = state::update(&paths.metadata, &target.instance_dir, |s| {
            let id = s.add_pending(Fault::Crash);
            s.confirm(id);
            id
        })?;
        return Ok(Applied {
            id: target.fault_id(id),
            fault,
            replaced: None,
            already: false,
        });
    }

    let id = state::update(&paths.metadata, &target.instance_dir, |s| {
        s.add_pending(fault.clone())
    })?;
    if let Err(err) = set_host(&target.vm_id, &fault) {
        state::update(&paths.metadata, &target.instance_dir, |s| s.remove(id))?;
        return Err(err);
    }
    let replaced = state::update(&paths.metadata, &target.instance_dir, |s| {
        s.confirm(id);
        let old = s
            .faults
            .iter()
            .find(|f| f.id != id && f.fault.same_kind(&fault))
            .map(|f| f.id);
        old.and_then(|old| s.remove(old)).map(|f| f.id)
    })?;
    Ok(Applied {
        id: target.fault_id(id),
        fault,
        replaced: replaced.map(|old| target.fault_id(old)),
        already: false,
    })
}

/// Instances de l'état concernées par `scope`, avec un filtre éventuel sur une panne.
async fn scope_targets(paths: &VirtumPaths, scope: &Scope) -> Result<Vec<(Target, Option<u32>)>> {
    if let Scope::Targets(targets) = scope {
        return Ok(targets.clone());
    }
    let metadata = metadata::load_metadata(&paths.metadata).await?;
    let mut targets = Vec::new();
    for instance in &metadata.instances {
        if instance.status == InstanceStatus::Destroyed {
            continue;
        }
        if let Scope::Lab(lab) = scope {
            if instance.lab_name.as_deref() != Some(lab.as_str()) {
                continue;
            }
        }
        targets.push((Target::from_instance(paths, instance)?, None));
    }
    Ok(targets)
}

fn vm_state(vm_id: &str) -> Option<VmState> {
    let hv = hypervisor::current();
    if !hv.exists(vm_id) {
        return Some(VmState::ShutOff);
    }
    hv.state(vm_id).ok()
}

/// Présence d'une panne d'après l'état de la VM et les réglages lus dans le moteur.
fn presence(
    fault: &Fault,
    state: Option<&VmState>,
    readings: Option<&ChaosReadings>,
) -> FaultPresence {
    let Some(state) = state else {
        return FaultPresence::Unknown;
    };
    let running = matches!(state, VmState::Running | VmState::Paused);
    if let Fault::Crash = fault {
        return if running {
            FaultPresence::Missing
        } else {
            FaultPresence::Present
        };
    }
    if !running {
        return FaultPresence::Missing;
    }
    let present = match fault {
        Fault::Freeze => *state == VmState::Paused,
        Fault::Disconnect => match readings {
            Some(r) => r.link_down,
            None => return FaultPresence::Unknown,
        },
        Fault::Bandwidth { rate_bits } => match readings {
            Some(r) => r.bandwidth == Some(Rate::from_bits_per_sec(*rate_bits)),
            None => return FaultPresence::Unknown,
        },
        Fault::SlowDisk {
            iops,
            bytes_per_sec,
        } => match readings {
            Some(r) => {
                r.disk_limit
                    == Some(DiskLimit {
                        iops: *iops,
                        bytes_per_sec: *bytes_per_sec,
                    })
            }
            None => return FaultPresence::Unknown,
        },
        Fault::Crash => unreachable!("crash is handled above"),
    };
    if present {
        FaultPresence::Present
    } else {
        FaultPresence::Missing
    }
}

/// Résultat de `status` : pannes actives et états illisibles (nom de la VM, erreur).
#[derive(Debug, Default)]
pub struct StatusReport {
    pub faults: Vec<ActiveFault>,
    pub unreadable: Vec<(String, String)>,
}

/// Pannes enregistrées dans `scope`, avec leur présence vérifiée.
pub async fn status(scope: &Scope) -> Result<StatusReport> {
    let paths = config::ensure_layout().await?;
    let mut report = StatusReport::default();
    for (target, only) in scope_targets(&paths, scope).await? {
        let stored = match state::load(&target.instance_dir) {
            Ok(s) => s.faults,
            Err(err) => {
                report
                    .unreadable
                    .push((target.label.clone(), format!("{err:#}")));
                continue;
            }
        };
        let stored: Vec<StoredFault> = stored
            .into_iter()
            .filter(|f| only.is_none_or(|id| f.id == id))
            .collect();
        if stored.is_empty() {
            continue;
        }
        let state = vm_state(&target.vm_id);
        let running = matches!(state, Some(VmState::Running | VmState::Paused));
        let readings = if running {
            hypervisor::current().chaos_readings(&target.vm_id).ok()
        } else {
            None
        };
        for f in stored {
            let presence = presence(&f.fault, state.as_ref(), readings.as_ref());
            report.faults.push(ActiveFault {
                target: target.clone(),
                stored: f,
                presence,
            });
        }
    }
    Ok(report)
}

/// Ordre de levée : dégel d'abord (la VM doit tourner pour le reste), arrêt brutal en
/// dernier (redémarrage).
fn heal_order(fault: &Fault) -> u8 {
    match fault {
        Fault::Freeze => 0,
        Fault::Disconnect => 1,
        Fault::Bandwidth { .. } => 2,
        Fault::SlowDisk { .. } => 3,
        Fault::Crash => 4,
    }
}

/// Remet à zéro les réglages de panne d'une VM dont l'état est illisible, puis l'efface.
fn reset_instance(paths: &VirtumPaths, target: &Target) -> Result<()> {
    if matches!(
        vm_state(&target.vm_id),
        Some(VmState::Running | VmState::Paused)
    ) {
        for fault in [
            Fault::Freeze,
            Fault::Disconnect,
            Fault::Bandwidth { rate_bits: 0 },
            Fault::SlowDisk {
                iops: None,
                bytes_per_sec: None,
            },
        ] {
            if engine_supports(&fault) {
                clear_host(&target.vm_id, &fault)?;
            }
        }
    }
    let _lock = metadata::lock_metadata(&paths.metadata)?;
    state::save(&target.instance_dir, &state::ChaosState::default())
}

/// Lève les pannes de `scope`. Continue après un échec : la panne reste enregistrée.
pub async fn heal(scope: &Scope) -> Result<HealReport> {
    let paths = config::ensure_layout().await?;
    let mut report = HealReport::default();
    for (target, only) in scope_targets(&paths, scope).await? {
        let mut faults = match state::load(&target.instance_dir) {
            Ok(s) => s.faults,
            Err(_) => {
                match reset_instance(&paths, &target) {
                    Ok(()) => report.reset.push(Reset {
                        label: target.label.clone(),
                    }),
                    Err(err) => report
                        .failed
                        .push((target.label.clone(), format!("{err:#}"))),
                }
                continue;
            }
        };
        faults.retain(|f| only.is_none_or(|id| f.id == id));
        faults.sort_by_key(|f| heal_order(&f.fault));
        for f in faults {
            let id = target.fault_id(f.id);
            let state = vm_state(&target.vm_id);
            let running = matches!(state, Some(VmState::Running | VmState::Paused));
            let result: Result<bool> = match &f.fault {
                Fault::Crash if running => Ok(true),
                Fault::Crash => vm::start_vm_async(&target.vm_id).await.map(|()| false),
                _ if !running => Ok(true),
                fault => clear_host(&target.vm_id, fault).map(|()| false),
            };
            match result {
                Ok(vanished) => {
                    state::update(&paths.metadata, &target.instance_dir, |s| s.remove(f.id))?;
                    report.healed.push(Healed {
                        id,
                        fault: f.fault,
                        vanished,
                    });
                }
                Err(err) => report.failed.push((id, format!("{err:#}"))),
            }
        }
    }
    Ok(report)
}

/// Avant l'arrêt d'une VM : la reprend si Virtum l'a gelée (un arrêt propre en a besoin),
/// puis oublie ses pannes, qui disparaissent avec l'arrêt. Une ligne les signale.
pub(crate) fn before_stop(metadata_path: &Path, instance_dir: &Path, vm_id: &str, label: &str) {
    let frozen = state::load(instance_dir)
        .map(|s| s.same_kind(&Fault::Freeze).is_some())
        .unwrap_or(false);
    if frozen {
        let _ = hypervisor::current().resume(vm_id);
    }
    forget(metadata_path, instance_dir, label);
}

/// La VM vient de s'arrêter (ou va être supprimée) : ses pannes ont disparu.
pub(crate) fn forget(metadata_path: &Path, instance_dir: &Path, label: &str) {
    let kinds = take_all(metadata_path, instance_dir);
    if !kinds.is_empty() {
        crate::verr!(
            fr: "Pannes levées sur {label} : {}.",
            en: "Faults lifted on {label}: {}.",
            kinds.join(", ")
        );
    }
}

/// La VM vient de démarrer : aucune panne ne survit à un démarrage (un arrêt brutal est
/// levé par le démarrage même).
pub(crate) fn forget_quietly(metadata_path: &Path, instance_dir: &Path) {
    take_all(metadata_path, instance_dir);
}

fn take_all(metadata_path: &Path, instance_dir: &Path) -> Vec<&'static str> {
    if !state::state_path(instance_dir).exists() {
        return Vec::new();
    }
    state::update(metadata_path, instance_dir, |s| {
        std::mem::take(&mut s.faults)
            .into_iter()
            .map(|f| f.fault.kind())
            .collect()
    })
    .unwrap_or_default()
}

/// Pannes enregistrées par VM (`web (freeze, bandwidth)`), pour `ps` et `plan`.
fn recorded(paths: &VirtumPaths, instances: &[&Instance]) -> Vec<(String, Vec<&'static str>)> {
    instances
        .iter()
        .filter(|i| i.status != InstanceStatus::Destroyed)
        .filter_map(|i| {
            let dir = vm::instance_dir_for(paths, &i.id).ok()?;
            let kinds: Vec<&'static str> = state::load(&dir)
                .ok()?
                .faults
                .iter()
                .map(|f| f.fault.kind())
                .collect();
            (!kinds.is_empty()).then(|| (i.name.clone().unwrap_or_else(|| i.id.clone()), kinds))
        })
        .collect()
}

/// Ligne de pied de `ps` quand des pannes sont enregistrées.
pub(crate) fn ps_footer(paths: &VirtumPaths, instances: &[Instance]) -> Option<String> {
    let all: Vec<&Instance> = instances.iter().collect();
    let list = recorded(paths, &all);
    if list.is_empty() {
        return None;
    }
    let list = list
        .iter()
        .map(|(label, kinds)| format!("{label} ({})", kinds.join(", ")))
        .collect::<Vec<_>>()
        .join(", ");
    Some(tr!(
        fr: "Pannes actives : {list}. Détail : virtum chaos status",
        en: "Active faults: {list}. Details: virtum chaos status"
    ))
}

/// Avertissements de `plan` : une ligne par machine du lab qui a des pannes.
pub(crate) fn plan_warnings(paths: &VirtumPaths, instances: &[&Instance]) -> Vec<String> {
    recorded(paths, instances)
        .into_iter()
        .map(|(label, kinds)| {
            tr!(
                fr: "{label} : pannes actives ({}). Voir : virtum chaos status",
                en: "{label}: active faults ({}). See: virtum chaos status",
                kinds.join(", ")
            )
        })
        .collect()
}

/// Instance d'un id `machine/n` ou d'un nom : `(référence, numéro de panne)`.
pub(crate) fn split_fault_ref(text: &str) -> Result<(&str, Option<u32>)> {
    match text.rsplit_once('/') {
        Some((reference, number)) => {
            let id = number.parse::<u32>().ok().filter(|_| !reference.is_empty()).with_context(|| {
                tr!(
                    fr: "Panne '{text}' illisible : attendu machine/numéro (ex. web/2). Voir : virtum chaos status",
                    en: "Cannot read the fault '{text}': expected machine/number (e.g. web/2). See: virtum chaos status",
                )
            })?;
            Ok((reference, Some(id)))
        }
        None => Ok((text, None)),
    }
}

#[cfg(test)]
mod tests;
