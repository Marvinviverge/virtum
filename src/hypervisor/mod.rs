//! Couche hyperviseur : contrat entre les commandes de Virtum et le moteur qui fait tourner
//! les VM.
//!
//! Les commandes (`plan`, `ps`, `up`, `apply`…) passent par [`current()`] au lieu d'appeler
//! libvirt directement. Le moteur Linux ([`libvirt::Libvirt`]) reprend le code existant
//! sans le modifier ; un autre moteur (macOS) pourra remplir le même contrat. Le contrat ne
//! parle ni de XML, ni de `virsh`, ni de qcow2.
//!
//! La migration se fait par étapes : ce module couvre pour l'instant l'état des VM, leur
//! arrêt brutal et leur suppression, le démarrage au boot et les ressources (RAM, vCPU).
//! `tests/hypervisor_boundary.rs` liste ce qui appelle encore libvirt directement.

use std::path::Path;

use anyhow::Result;

#[cfg(test)]
pub(crate) mod fake;
mod libvirt;
#[cfg(not(target_os = "linux"))]
mod unsupported;

/// État d'une VM, tel que l'affiche `virtum ps`.
///
/// Les libellés sont ceux de libvirt (`running`, `shut off`…) : ils apparaissent dans la
/// sortie de `ps`, que des scripts peuvent lire. Un état inconnu garde son libellé exact.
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
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct NetworkArgs<'a> {
    /// Réseau virtuel (réseau d'un lab ou réseau par défaut).
    pub network: Option<&'a str>,
    /// Interface physique de l'hôte, pour une carte sur le réseau local.
    pub bridge_interface: Option<&'a str>,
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
