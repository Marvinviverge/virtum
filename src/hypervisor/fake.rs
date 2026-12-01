//! Faux moteur pour les tests : VM et réseaux en mémoire, sans libvirt.
//!
//! [`FakeHypervisor::install`] le rend actif pour le fil d'exécution du test (les autres
//! tests, qui tournent en parallèle, ne le voient pas) jusqu'à la fin de la portée.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, Result};

use super::{Hypervisor, IpLookup, NetworkArgs, Resources, VmState};
use crate::lab_network::{self, DhcpHost, DhcpLease, LabSubnet};
use crate::virtumfile::Virtumfile;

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
    pub mac: Option<String>,
    /// Adresses que le moteur proposerait, dans l'ordre.
    pub ip_candidates: Vec<String>,
    pub agent_ip: Option<String>,
    /// Identifiant d'un autre Virtum propriétaire de la VM.
    pub foreign_owner: Option<String>,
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
            mac: None,
            ip_candidates: Vec::new(),
            agent_ip: None,
            foreign_owner: None,
        }
    }
}

/// Réseau défini : sous-réseau (adresse de l'hôte, préfixe) et état actif.
type FakeNetwork = ((Ipv4Addr, u8), bool);

#[derive(Default)]
pub(crate) struct FakeHypervisor {
    vms: Mutex<BTreeMap<String, FakeVm>>,
    stored: Mutex<BTreeMap<PathBuf, Resources>>,
    /// Réseaux définis : sous-réseau et état actif.
    networks: Mutex<BTreeMap<String, FakeNetwork>>,
    leases: Mutex<BTreeMap<String, Vec<DhcpLease>>>,
    hosts: Mutex<BTreeMap<String, Vec<DhcpHost>>>,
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

    pub(crate) fn add_lease(&self, network: &str, lease: DhcpLease) {
        self.leases
            .lock()
            .unwrap()
            .entry(network.to_string())
            .or_default()
            .push(lease);
    }

    pub(crate) fn reservations_of(&self, network: &str) -> Vec<DhcpHost> {
        self.hosts
            .lock()
            .unwrap()
            .get(network)
            .cloned()
            .unwrap_or_default()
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

    fn start(&self, vm_id: &str) -> Result<()> {
        self.record(format!("start {vm_id}"));
        match self.vms.lock().unwrap().get_mut(vm_id) {
            Some(vm) if vm.state == VmState::Running => {
                bail!("fake: {vm_id} déjà active") // i18n-ok : tests seulement
            }
            Some(vm) => {
                vm.state = VmState::Running;
                Ok(())
            }
            None => Err(missing(vm_id)),
        }
    }

    fn shutdown(&self, vm_id: &str) -> Result<()> {
        self.record(format!("shutdown {vm_id}"));
        if let Some(vm) = self.vms.lock().unwrap().get_mut(vm_id) {
            vm.state = VmState::ShutOff;
        }
        Ok(())
    }

    fn is_ours(&self, vm_id: &str, _instance_dir: &Path) -> bool {
        self.vm(vm_id).is_some_and(|vm| vm.foreign_owner.is_none())
    }

    fn ensure_ours(&self, vm_id: &str, instance_dir: &Path) -> Result<()> {
        if self.exists(vm_id) && !self.is_ours(vm_id, instance_dir) {
            bail!("fake: {vm_id} appartient à un autre Virtum"); // i18n-ok : tests seulement
        }
        Ok(())
    }

    fn foreign_owner(&self, vm_id: &str) -> Option<String> {
        self.vm(vm_id).and_then(|vm| vm.foreign_owner)
    }

    fn default_network(&self) -> &'static str {
        "default"
    }

    fn ensure_lab_network(
        &self,
        lab_name: &str,
        subnet: LabSubnet,
        _can_recreate: bool,
    ) -> Result<String> {
        let name = lab_network::lab_network_name(lab_name)?;
        self.record(format!("ensure_lab_network {name} {subnet}"));
        let [a, b, c] = subnet.prefix;
        self.networks
            .lock()
            .unwrap()
            .insert(name.clone(), ((Ipv4Addr::new(a, b, c, 1), 24), true));
        Ok(name)
    }

    fn remove_lab_network(&self, lab_name: &str) -> Result<()> {
        let name = lab_network::lab_network_name(lab_name)?;
        self.record(format!("remove_lab_network {name}"));
        self.networks.lock().unwrap().remove(&name);
        Ok(())
    }

    fn network_defined(&self, network: &str) -> Result<bool> {
        Ok(self.networks.lock().unwrap().contains_key(network))
    }

    fn network_active(&self, network: &str) -> Result<bool> {
        Ok(self
            .networks
            .lock()
            .unwrap()
            .get(network)
            .is_some_and(|(_, active)| *active))
    }

    fn network_subnet(&self, network: &str) -> Result<Option<(Ipv4Addr, u8)>> {
        Ok(self
            .networks
            .lock()
            .unwrap()
            .get(network)
            .map(|(subnet, _)| *subnet))
    }

    fn subnet_conflicts(&self, _lab: &Virtumfile) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    fn leases(&self, network: &str) -> Vec<DhcpLease> {
        self.leases
            .lock()
            .unwrap()
            .get(network)
            .cloned()
            .unwrap_or_default()
    }

    fn reservations(&self, network: &str) -> Result<Vec<DhcpHost>> {
        Ok(self.reservations_of(network))
    }

    fn reserve_ip(&self, network: &str, mac: &str, name: &str, ip: &str) -> Result<()> {
        self.record(format!("reserve_ip {network} {mac} {ip}"));
        let mac = mac.to_lowercase();
        let mut hosts = self.hosts.lock().unwrap();
        let list = hosts.entry(network.to_string()).or_default();
        list.retain(|h| h.mac != mac && h.ip != ip);
        list.push(DhcpHost {
            mac,
            name: Some(name.to_string()),
            ip: ip.to_string(),
        });
        Ok(())
    }

    fn release_ips(&self, network: &str, mac: &str) -> Result<usize> {
        self.record(format!("release_ips {network} {mac}"));
        let mac = mac.to_lowercase();
        let mut hosts = self.hosts.lock().unwrap();
        let list = hosts.entry(network.to_string()).or_default();
        let before = list.len();
        list.retain(|h| h.mac != mac);
        Ok(before - list.len())
    }

    fn nic_mac(&self, _instance_dir: &Path, vm_id: &str) -> Option<String> {
        self.vm(vm_id).and_then(|vm| vm.mac)
    }

    fn ip_candidates<'a>(
        &'a self,
        vm_id: &'a str,
        _lookup: IpLookup<'a>,
    ) -> Box<dyn Iterator<Item = String> + 'a> {
        let ips = self
            .vm(vm_id)
            .map(|vm| vm.ip_candidates)
            .unwrap_or_default();
        Box::new(ips.into_iter())
    }

    fn guest_agent_ip(&self, vm_id: &str) -> Option<String> {
        self.vm(vm_id).and_then(|vm| vm.agent_ip)
    }

    fn ip_troubleshooting(&self, vm_id: &str, _lookup: IpLookup<'_>) -> String {
        format!("- fake: {vm_id}\n") // i18n-ok : tests seulement
    }
}
