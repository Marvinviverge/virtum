//! Faux moteur pour les tests : VM, réseaux et disques en mémoire, sans libvirt.
//!
//! [`FakeHypervisor::install`] le rend actif pour le fil d'exécution du test (les autres
//! tests, qui tournent en parallèle, ne le voient pas) jusqu'à la fin de la portée.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, Result};

use super::{
    ChaosCaps, ChaosReadings, Definition, DiskLimit, Hypervisor, ImageInfo, IpLookup, NetworkArgs,
    Nic, Rate, Resources, VmSpec, VmState,
};
use crate::config::VirtumPaths;
use crate::disk::DiskSize;
use crate::lab_network::{self, DhcpHost, DhcpLease, LabSubnet};
use crate::mounts::ResolvedMount;
use crate::port_forward::{PortBind, PortForward};
use crate::snapshot::{DiskInfo, DiskSnapshot};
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
    /// Réglages de panne (`virtum chaos`), effacés à l'arrêt comme sur un vrai moteur.
    pub chaos: ChaosReadings,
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
            chaos: ChaosReadings::default(),
        }
    }
}

/// Disque en mémoire : taille virtuelle, image de base, instantanés (avec la taille du
/// disque au moment de l'instantané).
#[derive(Debug, Clone, Default)]
pub(crate) struct FakeDisk {
    pub size: u64,
    pub base: Option<PathBuf>,
    pub snapshots: Vec<(DiskSnapshot, u64)>,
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
    disks: Mutex<BTreeMap<PathBuf, FakeDisk>>,
    /// Définitions écrites, par dossier d'instance.
    definitions: Mutex<BTreeMap<PathBuf, VmSpec>>,
    /// Partages refusés par l'hôte (comme virtiofsd absent).
    shares_refused: Mutex<bool>,
    /// Redirections actives, par dossier d'instance : adresse de la VM et ports.
    forwards: Mutex<BTreeMap<PathBuf, (String, Vec<PortForward>)>>,
    /// Opérations reçues, dans l'ordre (`"kill vm-1"`…), pour vérifier l'orchestration.
    calls: Mutex<Vec<String>>,
    /// Pannes que le faux moteur sait provoquer ; `None` : toutes.
    chaos_caps: Mutex<Option<ChaosCaps>>,
    /// Les réglages de panne échouent (moteur qui refuse au dernier moment).
    chaos_fails: Mutex<bool>,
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

    pub(crate) fn add_disk(&self, path: &Path, disk: FakeDisk) {
        self.disks.lock().unwrap().insert(path.to_path_buf(), disk);
    }

    pub(crate) fn disk(&self, path: &Path) -> Option<FakeDisk> {
        self.disks.lock().unwrap().get(path).cloned()
    }

    fn with_disk<T>(&self, path: &Path, f: impl FnOnce(&mut FakeDisk) -> Result<T>) -> Result<T> {
        match self.disks.lock().unwrap().get_mut(path) {
            Some(disk) => f(disk),
            None => bail!("fake: disque inconnu {}", path.display()), // i18n-ok : tests seulement
        }
    }

    pub(crate) fn definition(&self, instance_dir: &Path) -> Option<VmSpec> {
        self.definitions.lock().unwrap().get(instance_dir).cloned()
    }

    pub(crate) fn refuse_shares(&self) {
        *self.shares_refused.lock().unwrap() = true;
    }

    pub(crate) fn forwards_of(&self, instance_dir: &Path) -> Option<(String, Vec<PortForward>)> {
        self.forwards.lock().unwrap().get(instance_dir).cloned()
    }

    /// Limite les pannes que le faux moteur sait provoquer (moteur incomplet).
    pub(crate) fn set_chaos_caps(&self, caps: ChaosCaps) {
        *self.chaos_caps.lock().unwrap() = Some(caps);
    }

    /// Fait échouer les réglages de panne suivants.
    pub(crate) fn fail_chaos(&self) {
        *self.chaos_fails.lock().unwrap() = true;
    }

    /// Applique `f` aux réglages de panne d'une VM en marche (ou gelée), comme le vrai
    /// moteur ; refuse une VM arrêtée, inconnue ou d'un autre Virtum.
    fn with_live_chaos(&self, vm_id: &str, f: impl FnOnce(&mut FakeVm)) -> Result<()> {
        if *self.chaos_fails.lock().unwrap() {
            bail!("fake: réglage de panne refusé"); // i18n-ok : tests seulement
        }
        match self.vms.lock().unwrap().get_mut(vm_id) {
            Some(vm) if vm.foreign_owner.is_some() => {
                bail!("fake: {vm_id} appartient à un autre Virtum") // i18n-ok : tests seulement
            }
            Some(vm) if matches!(vm.state, VmState::Running | VmState::Paused) => {
                f(vm);
                Ok(())
            }
            Some(_) => bail!("fake: {vm_id} n'est pas en marche"), // i18n-ok : tests seulement
            None => Err(missing(vm_id)),
        }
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
            vm.chaos = ChaosReadings::default();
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
            vm.chaos = ChaosReadings::default();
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

    fn disk_size(&self, path: &Path) -> Result<u64> {
        self.with_disk(path, |d| Ok(d.size))
    }

    fn create_disk(&self, base_image: &Path, disk: &Path, size: Option<&DiskSize>) -> Result<()> {
        self.record(format!("create_disk {}", disk.display()));
        let base_size = self.disk_size(base_image)?;
        self.add_disk(
            disk,
            FakeDisk {
                size: size.map_or(base_size, |s| s.bytes),
                base: Some(base_image.to_path_buf()),
                snapshots: Vec::new(),
            },
        );
        Ok(())
    }

    fn resize_disk(&self, disk: &Path, size: &DiskSize) -> Result<bool> {
        self.record(format!("resize_disk {} {}", disk.display(), size.bytes));
        self.with_disk(disk, |d| {
            if size.bytes < d.size {
                bail!("fake: réduction refusée"); // i18n-ok : tests seulement
            }
            let grew = size.bytes > d.size;
            d.size = size.bytes;
            Ok(grew)
        })
    }

    fn disk_base(&self, disk: &Path) -> Result<Option<PathBuf>> {
        self.with_disk(disk, |d| Ok(d.base.clone()))
    }

    fn snapshot_info(&self, disk: &Path) -> Result<DiskInfo> {
        self.with_disk(disk, |d| {
            Ok(DiskInfo {
                snapshots: d.snapshots.iter().map(|(s, _)| s.clone()).collect(),
                actual_size: d.size,
            })
        })
    }

    fn snapshot_create(&self, disk: &Path, name: &str) -> Result<()> {
        self.record(format!("snapshot_create {} {name}", disk.display()));
        self.with_disk(disk, |d| {
            let snapshot = DiskSnapshot {
                name: name.to_string(),
                date_sec: 1,
            };
            d.snapshots.push((snapshot, d.size));
            Ok(())
        })
    }

    fn snapshot_apply(&self, disk: &Path, name: &str) -> Result<()> {
        self.record(format!("snapshot_apply {} {name}", disk.display()));
        self.with_disk(disk, |d| {
            let Some((_, size)) = d.snapshots.iter().find(|(s, _)| s.name == name) else {
                bail!("fake: instantané inconnu {name}"); // i18n-ok : tests seulement
            };
            d.size = *size;
            Ok(())
        })
    }

    fn snapshot_delete(&self, disk: &Path, name: &str) -> Result<()> {
        self.record(format!("snapshot_delete {} {name}", disk.display()));
        self.with_disk(disk, |d| {
            let before = d.snapshots.len();
            d.snapshots.retain(|(s, _)| s.name != name);
            if d.snapshots.len() == before {
                bail!("fake: instantané inconnu {name}"); // i18n-ok : tests seulement
            }
            Ok(())
        })
    }

    fn image_info(&self, path: &Path, _shared: bool) -> Result<ImageInfo> {
        self.with_disk(path, |d| {
            Ok(ImageInfo {
                expected_format: true,
                has_base_image: d.base.is_some(),
            })
        })
    }

    fn prepare_base_image(&self, path: &Path) -> Result<()> {
        self.record(format!("prepare_base_image {}", path.display()));
        Ok(())
    }

    fn build_seed(&self, instance_dir: &Path) -> Result<PathBuf> {
        self.record(format!("build_seed {}", instance_dir.display()));
        Ok(instance_dir.join("cloud-init.iso"))
    }

    fn write_definition(&self, instance_dir: &Path, spec: &VmSpec) -> Result<PathBuf> {
        self.record(format!("write_definition {}", spec.vm_id));
        self.definitions
            .lock()
            .unwrap()
            .insert(instance_dir.to_path_buf(), spec.clone());
        Ok(instance_dir.join("config.xml"))
    }

    fn refresh_definition(
        &self,
        instance_dir: &Path,
        vm_id: &str,
        network: NetworkArgs<'_>,
    ) -> Result<Definition> {
        self.record(format!("refresh_definition {vm_id}"));
        let mut definitions = self.definitions.lock().unwrap();
        let Some(spec) = definitions.get_mut(instance_dir) else {
            bail!("fake: pas de définition pour {vm_id}"); // i18n-ok : tests seulement
        };
        let mut nics = Vec::new();
        if let Some(name) = network.network {
            nics.push(Nic::Network {
                name: name.to_string(),
            });
        }
        if let Some(iface) = network.bridge_interface {
            nics.push(Nic::Bridge {
                host_interface: iface.to_string(),
            });
        }
        if !nics.is_empty() {
            spec.nics = nics;
        }
        Ok(Definition {
            path: instance_dir.join("config.xml"),
            mac: spec.mac.clone(),
        })
    }

    fn stored_networks(
        &self,
        instance_dir: &Path,
    ) -> Result<Option<(Option<String>, Option<String>)>> {
        Ok(self.definition(instance_dir).map(|spec| {
            let network = spec.nics.iter().find_map(|nic| match nic {
                Nic::Network { name } => Some(name.clone()),
                Nic::Bridge { .. } => None,
            });
            let bridge = spec.nics.iter().find_map(|nic| match nic {
                Nic::Bridge { host_interface } => Some(host_interface.clone()),
                Nic::Network { .. } => None,
            });
            (network, bridge)
        }))
    }

    fn define(&self, vm_id: &str, _definition: &Path, replace: bool) -> Result<()> {
        self.record(format!("define {vm_id} replace={replace}"));
        let mut vms = self.vms.lock().unwrap();
        if vms.contains_key(vm_id) && !replace {
            bail!("fake: {vm_id} déjà définie"); // i18n-ok : tests seulement
        }
        vms.insert(vm_id.to_string(), FakeVm::new(VmState::ShutOff));
        Ok(())
    }

    fn prepare_instance_storage(
        &self,
        _paths: &VirtumPaths,
        _base_image: &Path,
        instance_dir: &Path,
        _disk: &Path,
        _seed: &Path,
        shares: bool,
    ) -> Result<()> {
        self.record(format!(
            "prepare_instance_storage {} shares={shares}",
            instance_dir.display()
        ));
        Ok(())
    }

    fn start_failure_hint(&self, _paths: &VirtumPaths) -> String {
        "fake: droits".to_string() // i18n-ok : tests seulement
    }

    fn check_shares(&self, mounts: &[ResolvedMount]) -> Result<()> {
        if !mounts.is_empty() && *self.shares_refused.lock().unwrap() {
            bail!("fake: partages impossibles"); // i18n-ok : tests seulement
        }
        Ok(())
    }

    fn prepare_shares(&self, instance_dir: &Path, mounts: &mut [ResolvedMount]) -> Result<()> {
        self.record(format!("prepare_shares {}", mounts.len()));
        for mount in mounts.iter_mut() {
            mount.socket_path = crate::mounts::socket_path_for(instance_dir, &mount.name);
        }
        Ok(())
    }

    fn teardown_shares(&self, instance_dir: &Path) {
        self.record(format!("teardown_shares {}", instance_dir.display()));
    }

    fn start_port_forwards(
        &self,
        instance_dir: &Path,
        guest_ip: &str,
        forwards: &[PortForward],
        _bind: PortBind,
    ) -> Result<()> {
        self.record(format!("start_port_forwards {guest_ip} {}", forwards.len()));
        self.forwards.lock().unwrap().insert(
            instance_dir.to_path_buf(),
            (guest_ip.to_string(), forwards.to_vec()),
        );
        Ok(())
    }

    fn stop_port_forwards(&self, instance_dir: &Path) {
        self.record(format!("stop_port_forwards {}", instance_dir.display()));
        self.forwards.lock().unwrap().remove(instance_dir);
    }

    fn chaos_capabilities(&self) -> ChaosCaps {
        self.chaos_caps.lock().unwrap().unwrap_or(ChaosCaps::ALL)
    }

    fn set_link(&self, vm_id: &str, up: bool) -> Result<()> {
        self.record(format!("set_link {vm_id} {up}"));
        self.with_live_chaos(vm_id, |vm| vm.chaos.link_down = !up)
    }

    fn pause(&self, vm_id: &str) -> Result<()> {
        self.record(format!("pause {vm_id}"));
        self.with_live_chaos(vm_id, |vm| vm.state = VmState::Paused)
    }

    fn resume(&self, vm_id: &str) -> Result<()> {
        self.record(format!("resume {vm_id}"));
        self.with_live_chaos(vm_id, |vm| vm.state = VmState::Running)
    }

    fn set_bandwidth(&self, vm_id: &str, rate: Option<Rate>) -> Result<()> {
        self.record(format!("set_bandwidth {vm_id} {rate:?}"));
        self.with_live_chaos(vm_id, |vm| vm.chaos.bandwidth = rate)
    }

    fn set_disk_limit(&self, vm_id: &str, limit: Option<DiskLimit>) -> Result<()> {
        self.record(format!("set_disk_limit {vm_id} {limit:?}"));
        let limit = limit.filter(|l| *l != DiskLimit::default());
        self.with_live_chaos(vm_id, |vm| vm.chaos.disk_limit = limit)
    }

    fn chaos_readings(&self, vm_id: &str) -> Result<ChaosReadings> {
        match self.vms.lock().unwrap().get(vm_id) {
            Some(vm) if matches!(vm.state, VmState::Running | VmState::Paused) => {
                Ok(vm.chaos.clone())
            }
            Some(_) => bail!("fake: {vm_id} n'est pas en marche"), // i18n-ok : tests seulement
            None => Err(missing(vm_id)),
        }
    }

    fn vm_names(&self) -> Result<Vec<String>> {
        Ok(self.vms.lock().unwrap().keys().cloned().collect())
    }

    fn doctor_tool_checks(&self) -> Vec<crate::doctor::CheckResult> {
        Vec::new()
    }

    fn doctor_host_checks(&self, _paths: &VirtumPaths) -> Vec<crate::doctor::CheckResult> {
        Vec::new()
    }

    fn missing_tools(&self, _ports: bool, _create: bool) -> Vec<String> {
        Vec::new()
    }
}
