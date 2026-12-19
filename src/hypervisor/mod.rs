//! Couche hyperviseur : contrat entre les commandes de Virtum et le moteur qui fait tourner
//! les VM.
//!
//! Les commandes (`plan`, `ps`, `up`, `apply`…) passent par [`current()`] au lieu d'appeler
//! libvirt directement. Le moteur Linux ([`libvirt::Libvirt`]) reprend le code existant
//! sans le modifier ; un autre moteur (macOS) pourra remplir le même contrat. Le contrat ne
//! parle ni de XML, ni de `virsh`, ni de qcow2.
//!
//! La migration se fait par étapes : ce module couvre pour l'instant l'état des VM, leur
//! démarrage, leur arrêt et leur suppression, leur appartenance à cet état Virtum, le
//! démarrage au boot, les ressources (RAM, vCPU), le réseau des labs, les baux et
//! réservations DHCP, la recherche de l'adresse IP d'une VM, les disques, les instantanés,
//! les images de base et le disque d'amorçage cloud-init, la définition des VM, les
//! dossiers partagés, les ports redirigés, le diagnostic de l'hôte (`virtum doctor`) et
//! les pannes provoquées côté hôte (`virtum chaos`).
//! `tests/hypervisor_boundary.rs` liste ce qui appelle encore libvirt directement.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::Result;

#[cfg(test)]
pub(crate) mod fake;
#[cfg(target_os = "linux")]
mod libvirt;
// Compilé aussi pour les tests : il reste vérifié sur Linux.
#[cfg(any(test, not(target_os = "linux")))]
mod unsupported;

/// État d'une VM, tel que l'affiche `virtum ps`.
///
/// Les libellés sont ceux de libvirt (`running`, `shut off`…) : ils apparaissent dans la
/// sortie de `ps`, que des scripts peuvent lire. Un état inconnu garde son libellé exact.
// Seul le moteur libvirt s'en sert pour l'instant : inutilisé hors de Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VmState {
    Running,
    Paused,
    /// Arrêt demandé, pas encore terminé : la VM tient encore son disque.
    ShuttingDown,
    ShutOff,
    Other(String),
}

impl VmState {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn from_label(label: &str) -> Self {
        match label {
            "running" => Self::Running,
            "paused" => Self::Paused,
            "in shutdown" => Self::ShuttingDown,
            "shut off" => Self::ShutOff,
            other => Self::Other(other.to_string()),
        }
    }

    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::ShuttingDown => "in shutdown",
            Self::ShutOff => "shut off",
            Self::Other(label) => label,
        }
    }

    /// La VM tourne encore (ou son état est incertain) : il faut l'arrêter avant de
    /// toucher à son disque ou à sa définition.
    pub(crate) fn is_active(&self) -> bool {
        match self {
            Self::Running | Self::Paused | Self::ShuttingDown => true,
            Self::ShutOff => false,
            Self::Other(label) => matches!(label.as_str(), "pmsuspended" | "blocked" | "unknown"),
        }
    }
}

/// RAM (MiB) et vCPU d'une VM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Resources {
    pub ram_mb: u32,
    pub vcpus: u32,
}

impl From<(u32, u32)> for Resources {
    fn from((ram_mb, vcpus): (u32, u32)) -> Self {
        Self { ram_mb, vcpus }
    }
}

/// Réseaux d'une VM, quand sa définition est réécrite (`None` : garder l'existant).
/// Hors de Linux, aucun moteur ne lit ces champs.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct NetworkArgs<'a> {
    /// Réseau virtuel (réseau d'un lab ou réseau par défaut).
    pub network: Option<&'a str>,
    /// Interface physique de l'hôte, pour une carte sur le réseau local.
    pub bridge_interface: Option<&'a str>,
}

/// Où chercher l'adresse IP d'une VM. Hors de Linux, aucun moteur ne lit ces champs.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Copy)]
pub(crate) enum IpLookup<'a> {
    /// Carte sur un réseau virtuel (réseau d'un lab ou réseau par défaut).
    Network { name: &'a str },
    /// Carte sur le réseau local de l'hôte.
    Bridge { host_interface: &'a str },
}

/// Carte réseau d'une VM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Nic {
    /// Réseau virtuel (réseau d'un lab ou réseau par défaut).
    Network { name: String },
    /// Réseau local de l'hôte, par son interface physique.
    Bridge { host_interface: String },
}

/// Dossier partagé avec la VM : tag vu par l'invité et point de connexion préparé par
/// [`Hypervisor::prepare_shares`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ShareSpec {
    pub tag: String,
    pub socket: PathBuf,
}

/// Description d'une nouvelle VM, indépendante du moteur.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VmSpec {
    pub vm_id: String,
    pub ram_mb: u32,
    pub vcpus: u32,
    pub disk: PathBuf,
    /// Disque d'amorçage cloud-init.
    pub seed: PathBuf,
    pub nics: Vec<Nic>,
    /// MAC de la première carte (gardée d'une définition à l'autre).
    pub mac: Option<String>,
    pub shares: Vec<ShareSpec>,
}

/// Définition d'une VM enregistrée dans son dossier d'instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Definition {
    pub path: PathBuf,
    /// MAC de la première carte, si la définition en contient une.
    pub mac: Option<String>,
}

/// Image téléchargée ou en cache, telle que la voit le moteur.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ImageInfo {
    /// Format attendu par le moteur (qcow2 pour libvirt).
    pub expected_format: bool,
    /// L'image dépend d'une autre image (refusée comme image de base).
    pub has_base_image: bool,
}

/// Débit maximal d'une carte réseau, en Kio/s (l'unité de libvirt).
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by `virtum chaos` (step 71)")
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rate {
    kib_per_sec: u64,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by `virtum chaos` (step 71)")
)]
impl Rate {
    /// Débit en bits par seconde (`2mbit` → 2 000 000), arrondi au Kio/s inférieur, au
    /// moins 1 Kio/s.
    pub(crate) fn from_bits_per_sec(bits: u64) -> Self {
        Self {
            kib_per_sec: (bits / 8 / 1024).max(1),
        }
    }

    // Lu dans les réglages du moteur : seul le moteur libvirt s'en sert.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn from_kib_per_sec(kib_per_sec: u64) -> Self {
        Self {
            kib_per_sec: kib_per_sec.max(1),
        }
    }

    pub(crate) fn kib_per_sec(self) -> u64 {
        self.kib_per_sec
    }
}

/// Limite du disque racine d'une VM : opérations et octets par seconde (lecture et
/// écriture confondues). `None` : pas de limite sur ce critère.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by `virtum chaos` (step 71)")
)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DiskLimit {
    pub iops: Option<u64>,
    pub bytes_per_sec: Option<u64>,
}

/// Pannes que le moteur sait provoquer (`virtum chaos`) ; une panne absente est refusée
/// clairement avant toute action.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by `virtum chaos` (step 71)")
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChaosCaps {
    /// Coupure des cartes réseau ([`Hypervisor::set_link`]).
    pub link: bool,
    /// Gel ([`Hypervisor::pause`], [`Hypervisor::resume`]).
    pub pause: bool,
    /// Débit limité ([`Hypervisor::set_bandwidth`]).
    pub bandwidth: bool,
    /// Disque lent ([`Hypervisor::set_disk_limit`]).
    pub disk_limit: bool,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by `virtum chaos` (step 71)")
)]
impl ChaosCaps {
    pub(crate) const ALL: Self = Self {
        link: true,
        pause: true,
        bandwidth: true,
        disk_limit: true,
    };
    pub(crate) const NONE: Self = Self {
        link: false,
        pause: false,
        bandwidth: false,
        disk_limit: false,
    };
}

/// Réglages de panne en place sur une VM en marche, lus dans le moteur (`virtum chaos
/// status` vérifie ce que l'état enregistré annonce). Le gel se lit avec
/// [`Hypervisor::state`].
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by `virtum chaos` (step 71)")
)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ChaosReadings {
    /// Au moins une carte a son lien coupé.
    pub link_down: bool,
    /// Débit limité d'au moins une carte (le plus bas des deux sens).
    pub bandwidth: Option<Rate>,
    pub disk_limit: Option<DiskLimit>,
}

/// Contrat d'un moteur de VM.
///
/// Toutes les opérations sont appelables depuis des invocations successives de la CLI :
/// l'état d'une VM ne vit jamais seulement dans la mémoire du processus `virtum`.
pub(crate) trait Hypervisor: Sync {
    /// La VM est connue du moteur (en marche ou arrêtée).
    fn exists(&self, vm_id: &str) -> bool;

    fn state(&self, vm_id: &str) -> Result<VmState>;

    /// La VM existe et tourne encore ; `false` si son état est illisible.
    fn is_active(&self, vm_id: &str) -> bool {
        self.exists(vm_id) && self.state(vm_id).is_ok_and(|state| state.is_active())
    }

    /// Démarre une VM définie et arrêtée.
    fn start(&self, vm_id: &str) -> Result<()>;

    /// Demande l'arrêt propre de la VM (ACPI) ; ne fait rien si elle est déjà arrêtée ou
    /// n'existe pas.
    fn shutdown(&self, vm_id: &str) -> Result<()>;

    /// Arrêt brutal. Réussit si la VM est déjà arrêtée ou n'existe plus.
    fn kill(&self, vm_id: &str) -> Result<()>;

    /// Retire la VM du moteur (le dossier d'instance reste). Réussit si elle n'existe plus.
    fn remove(&self, vm_id: &str) -> Result<()>;

    /// Démarrage de la VM au boot de l'hôte.
    fn set_autostart(&self, vm_id: &str, enabled: bool) -> Result<()>;

    /// Ressources qui s'appliqueront au prochain démarrage, lues dans le moteur.
    fn resources(&self, vm_id: &str) -> Result<Resources>;

    /// Ressources enregistrées dans le dossier d'instance ; `None` si la VM n'y a pas
    /// encore de définition.
    fn stored_resources(&self, instance_dir: &Path) -> Result<Option<Resources>>;

    /// Change les ressources d'une VM arrêtée et redéfinit la VM dans le moteur.
    fn set_resources(
        &self,
        instance_dir: &Path,
        vm_id: &str,
        resources: Resources,
        network: NetworkArgs<'_>,
    ) -> Result<()>;

    // --- Appartenance : le moteur peut être partagé avec un autre Virtum -------------

    /// La VM appartient à cet état Virtum et à cette instance.
    fn is_ours(&self, vm_id: &str, instance_dir: &Path) -> bool;

    /// Refuse (erreur explicite) si la VM existe et n'appartient pas à cette instance.
    fn ensure_ours(&self, vm_id: &str, instance_dir: &Path) -> Result<()>;

    /// Identifiant de l'autre Virtum propriétaire de la VM, s'il est connu.
    fn foreign_owner(&self, vm_id: &str) -> Option<String>;

    // --- Réseau ---------------------------------------------------------------------

    /// Réseau virtuel des VM hors lab (`virtum run`).
    fn default_network(&self) -> &'static str;

    /// Crée ou démarre le réseau isolé du lab ; renvoie son nom.
    fn ensure_lab_network(
        &self,
        lab_name: &str,
        subnet: crate::lab_network::LabSubnet,
        can_recreate: bool,
    ) -> Result<String>;

    /// Supprime le réseau du lab (après ses VM). Réussit s'il n'existe pas.
    fn remove_lab_network(&self, lab_name: &str) -> Result<()>;

    fn network_defined(&self, network: &str) -> Result<bool>;

    fn network_active(&self, network: &str) -> Result<bool>;

    /// Sous-réseau d'un réseau déjà défini.
    fn network_subnet(&self, network: &str) -> Result<Option<(Ipv4Addr, u8)>>;

    /// Chevauchements du sous-réseau du lab avec les autres réseaux de l'hôte (messages
    /// prêts à afficher), vide si aucun.
    fn subnet_conflicts(&self, lab: &crate::virtumfile::Virtumfile) -> Result<Vec<String>>;

    /// Baux DHCP en cours (vide si le réseau est absent ou inactif).
    fn leases(&self, network: &str) -> Vec<crate::lab_network::DhcpLease>;

    /// Réservations DHCP du réseau.
    fn reservations(&self, network: &str) -> Result<Vec<crate::lab_network::DhcpHost>>;

    /// Réserve `ip` pour `mac` (idempotent, remplace une réservation de la même MAC ou de
    /// la même adresse).
    fn reserve_ip(&self, network: &str, mac: &str, name: &str, ip: &str) -> Result<()>;

    /// Retire les réservations d'une MAC ; renvoie leur nombre.
    fn release_ips(&self, network: &str, mac: &str) -> Result<usize>;

    /// MAC de la première carte de la VM (stable d'une redéfinition à l'autre).
    fn nic_mac(&self, instance_dir: &Path, vm_id: &str) -> Option<String>;

    // --- Adresse IP -----------------------------------------------------------------

    /// Adresses candidates de la VM, dans l'ordre de confiance, calculées au fur et à
    /// mesure (l'appelant s'arrête à la première utilisable).
    fn ip_candidates<'a>(
        &'a self,
        vm_id: &'a str,
        lookup: IpLookup<'a>,
    ) -> Box<dyn Iterator<Item = String> + 'a>;

    /// Adresse annoncée par l'agent invité, s'il répond.
    fn guest_agent_ip(&self, vm_id: &str) -> Option<String>;

    /// Pistes à afficher quand aucune adresse n'a été trouvée (lignes terminées par `\n`).
    fn ip_troubleshooting(&self, vm_id: &str, lookup: IpLookup<'_>) -> String;

    // --- Disques et instantanés -----------------------------------------------------

    /// Taille virtuelle d'un disque ou d'une image (lisible VM allumée).
    fn disk_size(&self, path: &Path) -> Result<u64>;

    /// Crée le disque d'une VM à partir de l'image de base, à la taille demandée.
    fn create_disk(
        &self,
        base_image: &Path,
        disk: &Path,
        size: Option<&crate::disk::DiskSize>,
    ) -> Result<()>;

    /// Agrandit le disque (VM arrêtée) ; `true` si la partition invitée doit être étendue.
    fn resize_disk(&self, disk: &Path, size: &crate::disk::DiskSize) -> Result<bool>;

    /// Image de base dont dépend le disque (`None` si le disque est autonome).
    fn disk_base(&self, disk: &Path) -> Result<Option<PathBuf>>;

    /// Instantanés Virtum du disque et place occupée (lecture seule, VM allumée possible).
    fn snapshot_info(&self, disk: &Path) -> Result<crate::snapshot::DiskInfo>;

    /// Les trois opérations suivantes demandent une VM arrêtée (garanti par l'appelant).
    fn snapshot_create(&self, disk: &Path, name: &str) -> Result<()>;

    fn snapshot_apply(&self, disk: &Path, name: &str) -> Result<()>;

    fn snapshot_delete(&self, disk: &Path, name: &str) -> Result<()>;

    // --- Images et disque d'amorçage ------------------------------------------------

    /// Format d'une image ; `shared` : lecture possible pendant qu'une VM l'utilise.
    fn image_info(&self, path: &Path, shared: bool) -> Result<ImageInfo>;

    /// Rend l'image de base utilisable par le moteur (droits d'accès).
    fn prepare_base_image(&self, path: &Path) -> Result<()>;

    /// Construit le disque d'amorçage cloud-init à partir de `user-data` et `meta-data`
    /// du dossier d'instance ; renvoie son chemin.
    fn build_seed(&self, instance_dir: &Path) -> Result<PathBuf>;

    // --- Définition des VM ----------------------------------------------------------

    /// Enregistre la définition d'une nouvelle VM dans son dossier ; renvoie son chemin.
    fn write_definition(&self, instance_dir: &Path, spec: &VmSpec) -> Result<PathBuf>;

    /// Réécrit la définition d'une VM existante en gardant RAM, vCPU et MAC ; réseaux
    /// selon `network`, ou ceux de la définition actuelle.
    fn refresh_definition(
        &self,
        instance_dir: &Path,
        vm_id: &str,
        network: NetworkArgs<'_>,
    ) -> Result<Definition>;

    /// Réseaux de la définition enregistrée : `(réseau virtuel, interface LAN)`, `None`
    /// sans définition.
    fn stored_networks(
        &self,
        instance_dir: &Path,
    ) -> Result<Option<(Option<String>, Option<String>)>>;

    /// Déclare la VM au moteur depuis sa définition ; `replace` remplace une déclaration
    /// existante (VM arrêtée de force puis retirée).
    fn define(&self, vm_id: &str, definition: &Path, replace: bool) -> Result<()>;

    /// Droits d'accès du moteur aux fichiers de l'instance (image de base, disque, disque
    /// d'amorçage, points de connexion des partages).
    fn prepare_instance_storage(
        &self,
        paths: &crate::config::VirtumPaths,
        base_image: &Path,
        instance_dir: &Path,
        disk: &Path,
        seed: &Path,
        shares: bool,
    ) -> Result<()>;

    /// Pistes à ajouter quand le démarrage d'une VM échoue (droits d'accès).
    fn start_failure_hint(&self, paths: &crate::config::VirtumPaths) -> String;

    // --- Dossiers partagés ----------------------------------------------------------

    /// Refus clair, avant toute création, si les partages demandés sont impossibles sur
    /// cet hôte (lecture seule comprise).
    fn check_shares(&self, mounts: &[crate::mounts::ResolvedMount]) -> Result<()>;

    /// Prépare (ou relance) le service de chaque partage ; remplit leur point de
    /// connexion et enregistre l'état des partages de l'instance.
    fn prepare_shares(
        &self,
        instance_dir: &Path,
        mounts: &mut [crate::mounts::ResolvedMount],
    ) -> Result<()>;

    /// Arrête les services de partage de l'instance (sans erreur s'il n'y en a pas).
    fn teardown_shares(&self, instance_dir: &Path);

    // --- Ports redirigés ------------------------------------------------------------

    /// Redirige les ports de l'hôte vers la VM (remplace les redirections en place).
    fn start_port_forwards(
        &self,
        instance_dir: &Path,
        guest_ip: &str,
        forwards: &[crate::port_forward::PortForward],
        bind: crate::port_forward::PortBind,
    ) -> Result<()>;

    /// Arrête les redirections de l'instance (sans erreur s'il n'y en a pas).
    fn stop_port_forwards(&self, instance_dir: &Path);

    // --- Pannes provoquées (`virtum chaos`) ---------------------------------------
    //
    // Appliquées à la VM en marche seulement : rien n'est écrit dans sa définition, un
    // arrêt de la VM efface tout. Chaque opération refuse une VM d'un autre Virtum et
    // réussit si l'effet demandé est déjà en place.

    /// Pannes que ce moteur sait provoquer.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by `virtum chaos` (step 71)")
    )]
    fn chaos_capabilities(&self) -> ChaosCaps;

    /// Lien de toutes les cartes réseau de la VM : coupé (`false`) ou rétabli (`true`).
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by `virtum chaos` (step 71)")
    )]
    fn set_link(&self, vm_id: &str, up: bool) -> Result<()>;

    /// Gèle la VM (processeurs arrêtés, mémoire gardée).
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by `virtum chaos` (step 71)")
    )]
    fn pause(&self, vm_id: &str) -> Result<()>;

    /// Reprend une VM gelée.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by `virtum chaos` (step 71)")
    )]
    fn resume(&self, vm_id: &str) -> Result<()>;

    /// Débit maximal de chaque carte, en entrée et en sortie ; `None` retire la limite.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by `virtum chaos` (step 71)")
    )]
    fn set_bandwidth(&self, vm_id: &str, rate: Option<Rate>) -> Result<()>;

    /// Limite du disque racine ; `None` (ou une limite vide) la retire.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by `virtum chaos` (step 71)")
    )]
    fn set_disk_limit(&self, vm_id: &str, limit: Option<DiskLimit>) -> Result<()>;

    /// Réglages de panne en place sur la VM en marche.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "used by `virtum chaos` (step 71)")
    )]
    fn chaos_readings(&self, vm_id: &str) -> Result<ChaosReadings>;

    // --- Diagnostic -----------------------------------------------------------------

    /// Noms de toutes les VM connues du moteur (de Virtum ou non).
    fn vm_names(&self) -> Result<Vec<String>>;

    /// Outils du moteur (`virtum doctor`, avant le contrôle de `ssh`).
    fn doctor_tool_checks(&self) -> Vec<crate::doctor::CheckResult>;

    /// Hôte et moteur (`virtum doctor`, après le contrôle de `ssh`).
    fn doctor_host_checks(
        &self,
        paths: &crate::config::VirtumPaths,
    ) -> Vec<crate::doctor::CheckResult>;

    /// Outils manquants pour un `plan` : `ports` si des ports sont redirigés, `create` si
    /// des VM seront créées (messages bloquants, vide si rien ne manque).
    fn missing_tools(&self, ports: bool, create: bool) -> Vec<String>;
}

/// Moteur de VM de cet hôte.
pub(crate) fn current() -> &'static dyn Hypervisor {
    #[cfg(test)]
    if let Some(overridden) = fake::overridden() {
        return overridden;
    }
    platform()
}

#[cfg(target_os = "linux")]
fn platform() -> &'static dyn Hypervisor {
    &libvirt::Libvirt
}

#[cfg(not(target_os = "linux"))]
fn platform() -> &'static dyn Hypervisor {
    &unsupported::Unsupported
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Faux moteur : partages refusables, redirections remplacées puis arrêtées.
    #[test]
    fn fake_shares_and_forwards() {
        use crate::port_forward::{PortBind, PortForward};
        let hv = fake::FakeHypervisor::install();
        let dir = Path::new("/var/lib/virtum/instances/vm-1");
        let mut mounts = vec![crate::mounts::ResolvedMount {
            name: "app".into(),
            host: "./app".into(),
            guest: "~/app".into(),
            host_abs: PathBuf::from("/srv/app"),
            guest_path: "/home/virtum/app".into(),
            socket_path: PathBuf::new(),
            virtiofsd_pid: None,
            virtumfile_dir: None,
            read_only: true,
        }];
        current().check_shares(&mounts).unwrap();
        current().prepare_shares(dir, &mut mounts).unwrap();
        assert_eq!(mounts[0].socket_path, dir.join("virtiofs-app.sock"));
        hv.refuse_shares();
        assert!(current().check_shares(&mounts).is_err());
        assert!(
            current().check_shares(&[]).is_ok(),
            "aucun partage : rien à refuser"
        );

        let forward = PortForward {
            host_port: 18080,
            guest_port: 80,
        };
        current()
            .start_port_forwards(dir, "192.168.68.5", &[forward], PortBind::Local)
            .unwrap();
        assert_eq!(hv.forwards_of(dir).unwrap().0, "192.168.68.5");
        current().stop_port_forwards(dir);
        assert!(hv.forwards_of(dir).is_none());
    }

    /// Pannes côté hôte : appliquées à une VM en marche, lues, levées, effacées à l'arrêt ;
    /// refusées pour une VM arrêtée ou d'un autre Virtum.
    #[test]
    fn fake_chaos_settings() {
        let hv = fake::FakeHypervisor::install();
        hv.add_vm("vm-1", fake::FakeVm::new(VmState::Running));
        let engine = current();
        assert_eq!(engine.chaos_capabilities(), ChaosCaps::ALL);

        let rate = Rate::from_bits_per_sec(2_000_000);
        assert_eq!(rate.kib_per_sec(), 244);
        let limit = DiskLimit {
            iops: Some(50),
            bytes_per_sec: None,
        };
        engine.set_link("vm-1", false).unwrap();
        engine.set_bandwidth("vm-1", Some(rate)).unwrap();
        engine.set_disk_limit("vm-1", Some(limit)).unwrap();
        engine.pause("vm-1").unwrap();
        assert_eq!(engine.state("vm-1").unwrap(), VmState::Paused);
        assert_eq!(
            engine.chaos_readings("vm-1").unwrap(),
            ChaosReadings {
                link_down: true,
                bandwidth: Some(rate),
                disk_limit: Some(limit),
            }
        );

        engine.resume("vm-1").unwrap();
        engine.set_link("vm-1", true).unwrap();
        engine.set_bandwidth("vm-1", None).unwrap();
        engine
            .set_disk_limit("vm-1", Some(DiskLimit::default()))
            .unwrap();
        assert_eq!(
            engine.chaos_readings("vm-1").unwrap(),
            ChaosReadings::default()
        );

        engine.set_link("vm-1", false).unwrap();
        engine.kill("vm-1").unwrap();
        assert!(hv.vm("vm-1").unwrap().chaos == ChaosReadings::default());
        assert!(engine.set_link("vm-1", false).is_err(), "VM arrêtée");

        let mut foreign = fake::FakeVm::new(VmState::Running);
        foreign.foreign_owner = Some("autre".into());
        hv.add_vm("vm-2", foreign);
        assert!(engine.pause("vm-2").is_err(), "VM d'un autre Virtum");

        hv.set_chaos_caps(ChaosCaps {
            disk_limit: false,
            ..ChaosCaps::ALL
        });
        assert!(!engine.chaos_capabilities().disk_limit);
        assert!(
            Rate::from_bits_per_sec(1).kib_per_sec() == 1,
            "au moins 1 Kio/s"
        );
    }

    /// Hors de Linux, chaque opération refuse avec un message clair, sans paniquer.
    #[test]
    fn unsupported_engine_refuses_clearly() {
        let hv: &dyn Hypervisor = &unsupported::Unsupported;
        assert!(!hv.exists("vm-1"));
        assert!(!hv.is_active("vm-1"));
        let err = hv.start("vm-1").unwrap_err().to_string();
        assert!(err.contains("Linux"), "{err}");
        assert!(hv
            .ensure_lab_network("lab", crate::lab_network::LabSubnet::hashed("lab"), true)
            .is_err());
        assert_eq!(
            hv.ip_candidates("vm-1", IpLookup::Network { name: "default" })
                .count(),
            0
        );
        let host = hv.doctor_host_checks(&crate::config::VirtumPaths {
            root: PathBuf::from("/x"),
            images: PathBuf::from("/x/images"),
            instances: PathBuf::from("/x/instances"),
            keys: PathBuf::from("/x/keys"),
            metadata: PathBuf::from("/x/metadata.json"),
        });
        assert!(host.len() == 1 && !host[0].ok, "doctor échoue clairement");
        assert_eq!(hv.missing_tools(false, true).len(), 1, "plan bloque");
        assert_eq!(hv.chaos_capabilities(), ChaosCaps::NONE);
        assert!(hv.set_link("vm-1", false).is_err());
        assert!(hv.chaos_readings("vm-1").is_err());
    }

    #[test]
    fn state_labels_round_trip() {
        for label in [
            "running",
            "paused",
            "in shutdown",
            "shut off",
            "pmsuspended",
            "blocked",
            "unknown",
            "crashed",
            "",
        ] {
            assert_eq!(VmState::from_label(label).label(), label);
        }
    }

    #[test]
    fn active_states_match_libvirt() {
        for (label, active) in [
            ("running", true),
            ("paused", true),
            ("in shutdown", true),
            ("pmsuspended", true),
            ("blocked", true),
            ("unknown", true),
            ("shut off", false),
            ("crashed", false),
            ("", false),
        ] {
            assert_eq!(VmState::from_label(label).is_active(), active, "{label}");
        }
    }

    #[test]
    fn fake_is_used_by_current_then_released() {
        use fake::{FakeHypervisor, FakeVm};
        {
            let hv = FakeHypervisor::install();
            hv.add_vm("vm-1", FakeVm::new(VmState::Running));
            hv.add_vm("vm-2", FakeVm::new(VmState::ShutOff));
            assert!(current().is_active("vm-1"));
            assert!(!current().is_active("vm-2"));
            assert!(!current().is_active("vm-absente"));

            current().kill("vm-1").unwrap();
            current().remove("vm-1").unwrap();
            assert!(!current().exists("vm-1"));
            assert_eq!(hv.calls(), ["kill vm-1", "remove vm-1"]);
        }
        assert!(
            fake::overridden().is_none(),
            "faux moteur retiré en fin de portée"
        );
    }

    #[test]
    fn fake_refuses_resources_of_a_running_vm() {
        use fake::{FakeHypervisor, FakeVm};
        let hv = FakeHypervisor::install();
        hv.add_vm("vm-1", FakeVm::new(VmState::Running));
        let dir = Path::new("/nonexistent/vm-1");
        let wanted = Resources {
            ram_mb: 4096,
            vcpus: 4,
        };
        assert!(current()
            .set_resources(dir, "vm-1", wanted, NetworkArgs::default())
            .is_err());
        current().kill("vm-1").unwrap();
        current()
            .set_resources(dir, "vm-1", wanted, NetworkArgs::default())
            .unwrap();
        assert_eq!(current().resources("vm-1").unwrap(), wanted);
        assert_eq!(current().stored_resources(dir).unwrap(), Some(wanted));
        assert!(hv.vm("vm-1").is_some_and(|vm| !vm.autostart));
    }
}
