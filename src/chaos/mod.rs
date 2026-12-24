//! Pannes provoquées (`virtum chaos`) : appliquer une panne à une VM en marche, lister les
//! pannes actives en vérifiant qu'elles sont en place, les lever.
//!
//! Pannes côté hôte : débit limité, coupure réseau, gel, arrêt brutal, disque lent, par la
//! couche hyperviseur. Pannes dans l'invité : latence, perte, partition, par `tc` via le
//! SSH de Virtum (`guest.rs`). Toutes visent la VM en marche seulement ; un arrêt les
//! efface : `stop`, `snapshot`, `down` et `destroy` les retirent de l'état et le disent.
//!
//! L'API ne fait aucun affichage : la commande (`command.rs`) s'en charge.
//!
//! # Utiliser le moteur depuis un autre programme
//!
//! Le module est public et stable au sein d'une version mineure : [`resolve`] trouve une
//! VM, [`apply`] et [`apply_partition`] posent des pannes, [`status`] les liste avec leur
//! présence vérifiée, [`lift`] et [`heal`] les lèvent, [`exec`] lance une commande dans
//! une VM pour vérifier son état réel. Exemple complet : `examples/chaos_api.rs`.
//!
//! ```no_run
//! use virtum::chaos::{self, fault, Scope};
//!
//! # async fn demo() -> anyhow::Result<()> {
//! let web = chaos::resolve("web").await?;
//! let db = chaos::resolve("db").await?;
//! // 200 ms de latence de web vers db.
//! let latency = fault::latency("200ms", None, vec![db.vm_id.clone()])?;
//! let applied = chaos::apply(&web, latency).await?;
//!
//! // Le service tient-il ? Commande lancée dans la VM, arguments passés tels quels.
//! let out = chaos::exec(&web, &["curl", "-s", "-o", "/dev/null", "-w", "%{http_code}", "http://localhost/"], None).await?;
//! println!("HTTP {}", out.stdout);
//!
//! let report = chaos::status(&Scope::Targets(vec![(web.clone(), None)])).await?;
//! for f in &report.faults {
//!     println!("{} {} {:?}", f.id(), f.stored.fault.kind(), f.presence);
//! }
//! chaos::lift(&[applied]).await?;
//! # Ok(())
//! # }
//! ```

pub mod fault;
pub(crate) mod state;

mod command;
mod guest;
mod json;
mod scenario;

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

pub use command::command;
pub use fault::Fault;
pub use state::StoredFault;

use crate::config::{self, VirtumPaths};
use crate::hypervisor::{self, ChaosReadings, DiskLimit, Rate, VmState};
use crate::metadata::{self, Instance, InstanceStatus, Metadata};
use crate::ssh;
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
    /// VM de la panne.
    pub target: Target,
    /// Numéro de la panne dans la VM (le `2` de `web/2`).
    pub number: u32,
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
        // Arrêt par le moteur ; pannes invité par SSH, quel que soit le moteur.
        Fault::Crash | Fault::Latency { .. } | Fault::Loss { .. } | Fault::Partition { .. } => true,
    }
}

/// VM en marche et non gelée : une panne invité passe par SSH.
fn ensure_running(target: &Target) -> Result<()> {
    if live_state(target)? == VmState::Paused {
        bail!(tr!(
            fr: "'{}' est gelée : impossible d'y appliquer une panne réseau. Levez le gel : virtum chaos heal {}",
            en: "'{}' is frozen: cannot apply a network fault to it. Lift the freeze: virtum chaos heal {}",
            target.label,
            target.label
        ));
    }
    Ok(())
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
        Fault::Crash | Fault::Latency { .. } | Fault::Loss { .. } | Fault::Partition { .. } => {
            Ok(())
        }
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
        Fault::Crash | Fault::Latency { .. } | Fault::Loss { .. } | Fault::Partition { .. } => {
            Ok(())
        }
    }
}

/// Adresse IPv4 d'une VM de l'état, par son id.
fn vm_ip(metadata: &Metadata, vm_id: &str) -> Result<Ipv4Addr> {
    let instance = metadata::find_instance(metadata, vm_id).with_context(|| {
        tr!(
            fr: "VM {vm_id} introuvable dans l'état de Virtum.",
            en: "VM {vm_id} not found in Virtum's state.",
        )
    })?;
    let label = instance.name.as_deref().unwrap_or(vm_id);
    instance
        .ip
        .as_deref()
        .and_then(|ip| ip.parse().ok())
        .with_context(|| {
            tr!(
                fr: "'{label}' n'a pas d'adresse IPv4 enregistrée. Démarrez-la : virtum start {label}",
                en: "'{label}' has no IPv4 address recorded. Start it: virtum start {label}",
            )
        })
}

/// Reconstruit l'arbre `tc` de la VM d'après `faults` (ses pannes invité).
fn sync_guest(
    paths: &VirtumPaths,
    metadata: &Metadata,
    target: &Target,
    faults: &[&Fault],
) -> Result<()> {
    let instance = metadata::find_instance(metadata, &target.vm_id).with_context(|| {
        tr!(
            fr: "VM {} introuvable dans l'état de Virtum.",
            en: "VM {} not found in Virtum's state.",
            target.vm_id
        )
    })?;
    let access = guest::GuestAccess::new(&paths.keys, &target.instance_dir, instance)?;
    let mac = lab_mac(target)?;
    let guest: Vec<&Fault> = faults.iter().copied().filter(|f| f.is_guest()).collect();
    let plan = guest::plan(&guest, &|id| vm_ip(metadata, id))?;
    guest::sync(&access, &mac, &plan)
}

/// MAC de la carte du lab (première carte de la VM).
fn lab_mac(target: &Target) -> Result<String> {
    hypervisor::current()
        .nic_mac(&target.instance_dir, &target.vm_id)
        .with_context(|| {
            tr!(
                fr: "Carte réseau de '{}' introuvable.",
                en: "Cannot find the network card of '{}'.",
                target.label
            )
        })
}

/// Machines visées par `--to` ou une partition : autres VM du même lab.
fn check_peers(metadata: &Metadata, target: &Target, peers: &[String]) -> Result<()> {
    for peer in peers {
        let instance = metadata::find_instance(metadata, peer).with_context(|| {
            tr!(
                fr: "VM {peer} introuvable dans l'état de Virtum.",
                en: "VM {peer} not found in Virtum's state.",
            )
        })?;
        let label = instance.name.as_deref().unwrap_or(peer);
        if peer == &target.vm_id {
            bail!(tr!(
                fr: "'{label}' ne peut pas se viser elle-même.",
                en: "'{label}' cannot target itself.",
            ));
        }
        if target.lab.is_none() || instance.lab_name != target.lab {
            bail!(tr!(
                fr: "'{}' et '{label}' doivent appartenir au même lab.",
                en: "'{}' and '{label}' must belong to the same lab.",
                target.label
            ));
        }
        vm_ip(metadata, peer)?;
    }
    Ok(())
}

/// Applique une panne. L'état est écrit avant d'agir ; un échec est défait.
pub async fn apply(target: &Target, fault: Fault) -> Result<Applied> {
    let paths = config::ensure_layout().await?;
    if let Fault::Partition { .. } = fault {
        bail!(tr!(
            fr: "Une partition se pose sur plusieurs machines à la fois : virtum chaos partition <VM> <VM>…",
            en: "A partition spans several machines at once: virtum chaos partition <VM> <VM>…",
        ));
    }
    if fault.is_guest() {
        return apply_guest(&paths, target, fault).await;
    }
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
                target: target.clone(),
                number: existing.id,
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
            target: target.clone(),
            number: id,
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
        target: target.clone(),
        number: id,
        fault,
        replaced: replaced.map(|old| target.fault_id(old)),
        already: false,
    })
}

/// Latence ou perte : état écrit, arbre reconstruit, échec défait.
async fn apply_guest(paths: &VirtumPaths, target: &Target, fault: Fault) -> Result<Applied> {
    ensure_running(target)?;
    let metadata = metadata::load_metadata(&paths.metadata).await?;
    if let Fault::Latency { to, .. } | Fault::Loss { to, .. } = &fault {
        check_peers(&metadata, target, to)?;
    }
    let current = state::load(&target.instance_dir).unwrap_or_default();
    let replaced = current.same_kind(&fault).map(|f| f.id);
    let previous: Vec<Fault> = current.faults.iter().map(|f| f.fault.clone()).collect();
    let mut wanted: Vec<&Fault> = current
        .faults
        .iter()
        .filter(|f| Some(f.id) != replaced)
        .map(|f| &f.fault)
        .collect();
    wanted.push(&fault);
    // Contradiction (--to différents) refusée avant d'écrire quoi que ce soit.
    guest::plan(
        &wanted
            .iter()
            .copied()
            .filter(|f| f.is_guest())
            .collect::<Vec<_>>(),
        &|id| vm_ip(&metadata, id),
    )?;

    let id = state::update(&paths.metadata, &target.instance_dir, |s| {
        s.add_pending(fault.clone())
    })?;
    if let Err(err) = sync_guest(paths, &metadata, target, &wanted) {
        state::update(&paths.metadata, &target.instance_dir, |s| s.remove(id))?;
        let _ = sync_guest(
            paths,
            &metadata,
            target,
            &previous.iter().collect::<Vec<_>>(),
        );
        return Err(err);
    }
    state::update(&paths.metadata, &target.instance_dir, |s| {
        s.confirm(id);
        if let Some(old) = replaced {
            s.remove(old);
        }
    })?;
    Ok(Applied {
        id: target.fault_id(id),
        target: target.clone(),
        number: id,
        fault,
        replaced: replaced.map(|old| target.fault_id(old)),
        already: false,
    })
}

/// Coupe toutes les communications entre chaque paire de `targets` (même lab, en
/// marche), dans les deux sens. Tout est vérifié avant ; un échec défait tout.
pub async fn apply_partition(targets: &[Target]) -> Result<Vec<Applied>> {
    let paths = config::ensure_layout().await?;
    let mut ids: Vec<&str> = targets.iter().map(|t| t.vm_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    if ids.len() < 2 || ids.len() != targets.len() {
        bail!(tr!(
            fr: "Une partition demande au moins deux machines différentes.",
            en: "A partition needs at least two different machines.",
        ));
    }
    let metadata = metadata::load_metadata(&paths.metadata).await?;
    for target in targets {
        ensure_running(target)?;
        let peers = partition_peers(targets, target);
        check_peers(&metadata, target, &peers)?;
    }

    // Nom du groupe, commun aux entrées de chaque machine.
    let group = uuid::Uuid::new_v4().simple().to_string();
    let mut applied: Vec<(Target, u32, Fault)> = Vec::new();
    for target in targets {
        let fault = Fault::Partition {
            peers: partition_peers(targets, target),
            group: group.clone(),
        };
        let id = state::update(&paths.metadata, &target.instance_dir, |s| {
            s.add_pending(fault.clone())
        })?;
        applied.push((target.clone(), id, fault));
    }

    let mut done: Vec<&Target> = Vec::new();
    let mut failure = None;
    for (target, _, _) in &applied {
        let faults = state::load(&target.instance_dir).unwrap_or_default().faults;
        let refs: Vec<&Fault> = faults.iter().map(|f| &f.fault).collect();
        match sync_guest(&paths, &metadata, target, &refs) {
            Ok(()) => done.push(target),
            Err(err) => {
                failure = Some(err.context(tr!(
                    fr: "Partition impossible sur '{}'",
                    en: "Cannot partition '{}'",
                    target.label
                )));
                break;
            }
        }
    }
    if let Some(err) = failure {
        for (target, id, _) in &applied {
            state::update(&paths.metadata, &target.instance_dir, |s| s.remove(*id))?;
        }
        for target in done {
            let faults = state::load(&target.instance_dir).unwrap_or_default().faults;
            let refs: Vec<&Fault> = faults.iter().map(|f| &f.fault).collect();
            let _ = sync_guest(&paths, &metadata, target, &refs);
        }
        return Err(err);
    }
    let mut result = Vec::new();
    for (target, id, fault) in applied {
        state::update(&paths.metadata, &target.instance_dir, |s| s.confirm(id))?;
        result.push(Applied {
            id: target.fault_id(id),
            target: target.clone(),
            number: id,
            fault,
            replaced: None,
            already: false,
        });
    }
    Ok(result)
}

/// Enregistre l'échéance `--duration` des pannes appliquées (colonne `UNTIL` de `status`).
pub async fn set_until(applied: &[Applied], until: jiff::Timestamp) -> Result<()> {
    let paths = config::ensure_layout().await?;
    for a in applied {
        state::update(&paths.metadata, &a.target.instance_dir, |s| {
            if let Some(f) = s.faults.iter_mut().find(|f| f.id == a.number) {
                f.until = Some(until.to_string());
            }
        })?;
    }
    Ok(())
}

/// Lève exactement les pannes `applied` (une partition, sur toutes ses machines).
pub async fn lift(applied: &[Applied]) -> Result<HealReport> {
    let targets = applied
        .iter()
        .map(|a| (a.target.clone(), Some(a.number)))
        .collect();
    heal(&Scope::Targets(targets)).await
}

/// Exécute une commande dans la VM, par le SSH de Virtum (clé et clé d'hôte épinglées),
/// et renvoie sa sortie quel que soit son code de sortie. Chaque élément de `argv` est
/// passé tel quel, sans interprétation par le shell de l'invité.
///
/// Erreur si la VM n'a pas d'adresse, si SSH échoue (VM injoignable, clé d'hôte
/// différente) ou si la commande dépasse les limites de [`ssh::ExecLimits::default`]
/// (120 s, 16 Mio par flux) ; un code de sortie non nul n'est pas une erreur.
pub async fn exec(target: &Target, argv: &[&str], stdin: Option<&[u8]>) -> Result<ssh::ExecOutput> {
    if argv.is_empty() {
        bail!(tr!(fr: "Commande vide.", en: "Empty command."));
    }
    let paths = config::ensure_layout().await?;
    let metadata = metadata::load_metadata(&paths.metadata).await?;
    let instance = metadata::find_instance(&metadata, &target.vm_id).with_context(|| {
        tr!(
            fr: "VM {} introuvable dans l'état de Virtum.",
            en: "VM {} not found in Virtum's state.",
            target.vm_id
        )
    })?;
    let access = guest::GuestAccess::new(&paths.keys, &target.instance_dir, instance)?;
    access.exec_with(&ssh::quote_argv(argv), stdin, ssh::ExecLimits::default())
}

fn partition_peers(targets: &[Target], me: &Target) -> Vec<String> {
    targets
        .iter()
        .filter(|t| t.vm_id != me.vm_id)
        .map(|t| t.vm_id.clone())
        .collect()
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
        Fault::Latency { .. } | Fault::Loss { .. } | Fault::Partition { .. } => {
            return FaultPresence::Unknown
        }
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
    let metadata = metadata::load_metadata(&paths.metadata).await?;
    let mut report = StatusReport::default();

    // Premier passage : état enregistré, état de la VM et réglages du moteur ; accès SSH
    // des machines dont l'arbre `tc` doit être relu.
    struct Pending {
        target: Target,
        stored: Vec<StoredFault>,
        state: Option<VmState>,
        readings: Option<ChaosReadings>,
        guest: Option<(guest::GuestAccess, String)>,
    }
    let mut pending = Vec::new();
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
        let guest = if stored.iter().any(|f| f.fault.is_guest()) && state == Some(VmState::Running)
        {
            guest_access(&paths, &metadata, &target)
        } else {
            None
        };
        pending.push(Pending {
            target,
            stored,
            state,
            readings,
            guest,
        });
    }

    // Arbres `tc` relus en même temps : une connexion SSH par machine, en parallèle.
    let ifaces: Vec<Option<guest::Iface>> = std::thread::scope(|scope| {
        let handles: Vec<_> = pending
            .iter()
            .map(|p| {
                p.guest
                    .as_ref()
                    .map(|(access, mac)| scope.spawn(move || guest::read_iface(access, mac)))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.and_then(|h| h.join().ok().flatten()))
            .collect()
    });

    for (p, iface) in pending.into_iter().zip(ifaces) {
        let running = matches!(p.state, Some(VmState::Running | VmState::Paused));
        let drops = p
            .stored
            .iter()
            .filter_map(|f| match &f.fault {
                Fault::Partition { peers, .. } => Some(peers.clone()),
                _ => None,
            })
            .flatten()
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        for f in p.stored {
            let presence = if !f.fault.is_guest() {
                presence(&f.fault, p.state.as_ref(), p.readings.as_ref())
            } else if !running {
                FaultPresence::Missing
            } else {
                guest::presence(&f.fault, iface.as_ref(), drops)
            };
            report.faults.push(ActiveFault {
                target: p.target.clone(),
                stored: f,
                presence,
            });
        }
    }
    Ok(report)
}

/// Accès SSH et MAC de la carte du lab, `None` si la VM n'a pas d'adresse.
fn guest_access(
    paths: &VirtumPaths,
    metadata: &Metadata,
    target: &Target,
) -> Option<(guest::GuestAccess, String)> {
    let instance = metadata::find_instance(metadata, &target.vm_id)?;
    let access = guest::GuestAccess::new(&paths.keys, &target.instance_dir, instance).ok()?;
    Some((access, lab_mac(target).ok()?))
}

/// Ordre de levée : dégel et lien d'abord (la VM doit tourner et répondre par SSH pour
/// les pannes invité), arrêt brutal en dernier (redémarrage).
fn heal_order(fault: &Fault) -> u8 {
    match fault {
        Fault::Freeze => 0,
        Fault::Disconnect => 1,
        Fault::Bandwidth { .. } => 2,
        Fault::SlowDisk { .. } => 3,
        Fault::Latency { .. } | Fault::Loss { .. } | Fault::Partition { .. } => 4,
        Fault::Crash => 5,
    }
}

/// Ajoute aux pannes visées les entrées des autres machines de chaque partition visée :
/// une partition se lève partout à la fois.
fn with_partition_peers(
    paths: &VirtumPaths,
    metadata: &Metadata,
    work: Vec<(Target, Option<u32>)>,
) -> Result<Vec<(Target, Option<Vec<u32>>)>> {
    let mut merged: BTreeMap<String, (Target, Option<Vec<u32>>)> = BTreeMap::new();
    let mut order = Vec::new();
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for (target, only) in work {
        if let Some(id) = only {
            if let Ok(s) = state::load(&target.instance_dir) {
                for f in s.faults.iter().filter(|f| f.id == id) {
                    if let Fault::Partition { peers, group } = &f.fault {
                        groups.push((group.clone(), peers.clone()));
                    }
                }
            }
        }
        let entry = merged.entry(target.vm_id.clone()).or_insert_with(|| {
            order.push(target.vm_id.clone());
            (target.clone(), Some(Vec::new()))
        });
        match (only, &mut entry.1) {
            (None, ids) => *ids = None,
            (Some(id), Some(ids)) => ids.push(id),
            (Some(_), None) => {}
        }
    }
    for (group, peers) in groups {
        for peer in peers {
            let Some(instance) = metadata::find_instance(metadata, &peer) else {
                continue;
            };
            let target = Target::from_instance(paths, instance)?;
            let Ok(s) = state::load(&target.instance_dir) else {
                continue;
            };
            let ids: Vec<u32> = s
                .faults
                .iter()
                .filter(|f| matches!(&f.fault, Fault::Partition { group: g, .. } if *g == group))
                .map(|f| f.id)
                .collect();
            let entry = merged.entry(peer.clone()).or_insert_with(|| {
                order.push(peer.clone());
                (target, Some(Vec::new()))
            });
            if let Some(existing) = &mut entry.1 {
                existing.extend(ids);
            }
        }
    }
    Ok(order
        .into_iter()
        .filter_map(|id| merged.remove(&id))
        .collect())
}

/// Remet à zéro les réglages de panne d'une VM dont l'état est illisible (arbre `tc`
/// compris), puis l'efface.
fn reset_instance(paths: &VirtumPaths, metadata: &Metadata, target: &Target) -> Result<()> {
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
        // Au mieux : l'invité peut ne pas répondre (lien coupé hors de Virtum).
        let _ = sync_guest(paths, metadata, target, &[]);
    }
    let _lock = metadata::lock_metadata(&paths.metadata)?;
    state::save(&target.instance_dir, &state::ChaosState::default())
}

/// Lève les pannes de `scope`. Continue après un échec : la panne reste enregistrée.
pub async fn heal(scope: &Scope) -> Result<HealReport> {
    let paths = config::ensure_layout().await?;
    let mut report = HealReport::default();
    let metadata = metadata::load_metadata(&paths.metadata).await?;
    let work = with_partition_peers(&paths, &metadata, scope_targets(&paths, scope).await?)?;
    // Deux passes : d'abord les pannes levées par l'hôte seul (gel, coupure, débit, disque)
    // sur toutes les machines, puis celles qui passent par l'invité. Un invité qui bloque sa
    // session SSH ne retarde ainsi la reprise d'aucune autre machine.
    for host_pass in [true, false] {
        heal_pass(&paths, &metadata, &work, host_pass, &mut report).await?;
    }
    Ok(report)
}

/// Pannes levées sans passer par l'invité, avant toute synchronisation `tc`.
fn healed_by_host_alone(fault: &Fault) -> bool {
    matches!(
        fault,
        Fault::Freeze | Fault::Disconnect | Fault::Bandwidth { .. } | Fault::SlowDisk { .. }
    )
}

async fn heal_pass(
    paths: &VirtumPaths,
    metadata: &Metadata,
    work: &[(Target, Option<Vec<u32>>)],
    host_pass: bool,
    report: &mut HealReport,
) -> Result<()> {
    for (target, only) in work {
        let all = match state::load(&target.instance_dir) {
            Ok(s) => s.faults,
            Err(_) if !host_pass => continue,
            Err(_) => {
                match reset_instance(paths, metadata, target) {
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
        let mut faults: Vec<StoredFault> = all
            .iter()
            .filter(|f| only.as_ref().is_none_or(|ids| ids.contains(&f.id)))
            .cloned()
            .collect();
        faults.retain(|f| healed_by_host_alone(&f.fault) == host_pass);
        faults.sort_by_key(|f| heal_order(&f.fault));
        let mut guest_done = false;
        for f in &faults {
            let id = target.fault_id(f.id);
            let state = vm_state(&target.vm_id);
            let running = matches!(state, Some(VmState::Running | VmState::Paused));
            if f.fault.is_guest() && running {
                if guest_done {
                    continue;
                }
                guest_done = true;
                // Toutes les pannes invité visées d'un coup : l'arbre est reconstruit sans elles.
                let lifted: Vec<&StoredFault> =
                    faults.iter().filter(|g| g.fault.is_guest()).collect();
                let remaining_owned: Vec<Fault> = state::load(&target.instance_dir)
                    .unwrap_or_default()
                    .faults
                    .into_iter()
                    .filter(|r| !lifted.iter().any(|l| l.id == r.id))
                    .map(|r| r.fault)
                    .collect();
                let remaining: Vec<&Fault> = remaining_owned.iter().collect();
                match sync_guest(paths, metadata, target, &remaining) {
                    Ok(()) => {
                        for l in lifted {
                            state::update(&paths.metadata, &target.instance_dir, |s| {
                                s.remove(l.id)
                            })?;
                            report.healed.push(Healed {
                                id: target.fault_id(l.id),
                                fault: l.fault.clone(),
                                vanished: false,
                            });
                        }
                    }
                    Err(err) => {
                        for l in lifted {
                            report
                                .failed
                                .push((target.fault_id(l.id), format!("{err:#}")));
                        }
                    }
                }
                continue;
            }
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
                        fault: f.fault.clone(),
                        vanished,
                    });
                }
                Err(err) => report.failed.push((id, format!("{err:#}"))),
            }
        }
    }
    Ok(())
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
