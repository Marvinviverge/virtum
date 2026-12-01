//! Faux moteur pour les tests : VM en mémoire, sans libvirt.
//!
//! [`FakeHypervisor::install`] le rend actif pour le fil d'exécution du test (les autres
//! tests, qui tournent en parallèle, ne le voient pas) jusqu'à la fin de la portée.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, Result};

use super::{Hypervisor, NetworkArgs, Resources, VmState};

thread_local! {
    static OVERRIDE: Cell<Option<&'static dyn Hypervisor>> = const { Cell::new(None) };
}

pub(crate) fn overridden() -> Option<&'static dyn Hypervisor> {
    OVERRIDE.with(Cell::get)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FakeVm {
    pub state: VmState,
    pub resources: Resources,
    pub autostart: bool,
}

impl FakeVm {
    pub(crate) fn new(state: VmState) -> Self {
        Self {
            state,
            resources: Resources {
                ram_mb: 2048,
                vcpus: 2,
            },
            autostart: false,
        }
    }
}

#[derive(Default)]
pub(crate) struct FakeHypervisor {
    vms: Mutex<BTreeMap<String, FakeVm>>,
    stored: Mutex<BTreeMap<PathBuf, Resources>>,
    /// Opérations reçues, dans l'ordre (`"kill vm-1"`…), pour vérifier l'orchestration.
    calls: Mutex<Vec<String>>,
}

/// Désactive le faux moteur à la fin de la portée.
pub(crate) struct Installed(&'static FakeHypervisor);

impl std::ops::Deref for Installed {
    type Target = FakeHypervisor;
    fn deref(&self) -> &FakeHypervisor {
        self.0
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        OVERRIDE.with(|o| o.set(None));
    }
}

impl FakeHypervisor {
    /// Active un faux moteur vide pour le fil courant.
    pub(crate) fn install() -> Installed {
        let fake: &'static FakeHypervisor = Box::leak(Box::default());
        OVERRIDE.with(|o| o.set(Some(fake)));
        Installed(fake)
    }

    pub(crate) fn add_vm(&self, vm_id: &str, vm: FakeVm) {
        self.vms.lock().unwrap().insert(vm_id.to_string(), vm);
    }

    pub(crate) fn vm(&self, vm_id: &str) -> Option<FakeVm> {
        self.vms.lock().unwrap().get(vm_id).cloned()
    }

    pub(crate) fn store_resources(&self, instance_dir: &Path, resources: Resources) {
        self.stored
            .lock()
            .unwrap()
            .insert(instance_dir.to_path_buf(), resources);
    }

    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

fn missing(vm_id: &str) -> anyhow::Error {
    anyhow::anyhow!("fake: VM inconnue {vm_id}") // i18n-ok : tests seulement
}

impl Hypervisor for FakeHypervisor {
    fn exists(&self, vm_id: &str) -> bool {
        self.vms.lock().unwrap().contains_key(vm_id)
    }

    fn state(&self, vm_id: &str) -> Result<VmState> {
        self.vm(vm_id)
            .map(|vm| vm.state)
            .ok_or_else(|| missing(vm_id))
    }

    fn kill(&self, vm_id: &str) -> Result<()> {
        self.record(format!("kill {vm_id}"));
        if let Some(vm) = self.vms.lock().unwrap().get_mut(vm_id) {
            vm.state = VmState::ShutOff;
        }
        Ok(())
    }

    fn remove(&self, vm_id: &str) -> Result<()> {
        self.record(format!("remove {vm_id}"));
        self.vms.lock().unwrap().remove(vm_id);
        Ok(())
    }

    fn set_autostart(&self, vm_id: &str, enabled: bool) -> Result<()> {
        self.record(format!("autostart {vm_id} {enabled}"));
        match self.vms.lock().unwrap().get_mut(vm_id) {
            Some(vm) => {
                vm.autostart = enabled;
                Ok(())
            }
            None => Err(missing(vm_id)),
        }
    }

    fn resources(&self, vm_id: &str) -> Result<Resources> {
        self.vm(vm_id)
            .map(|vm| vm.resources)
            .ok_or_else(|| missing(vm_id))
    }

    fn stored_resources(&self, instance_dir: &Path) -> Result<Option<Resources>> {
        Ok(self.stored.lock().unwrap().get(instance_dir).copied())
    }

    fn set_resources(
        &self,
        instance_dir: &Path,
        vm_id: &str,
        resources: Resources,
        _network: NetworkArgs<'_>,
    ) -> Result<()> {
        self.record(format!(
            "set_resources {vm_id} {} {}",
            resources.ram_mb, resources.vcpus
        ));
        if self.state(vm_id).is_ok_and(|s| s.is_active()) {
            bail!("fake: {vm_id} tourne encore"); // i18n-ok : tests seulement
        }
        self.store_resources(instance_dir, resources);
        self.vms
            .lock()
            .unwrap()
            .entry(vm_id.to_string())
            .or_insert_with(|| FakeVm::new(VmState::ShutOff))
            .resources = resources;
        Ok(())
    }
}
