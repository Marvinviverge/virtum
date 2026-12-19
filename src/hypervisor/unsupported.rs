//! Systèmes sans moteur de VM (tout sauf Linux pour l'instant) : Virtum compile, et chaque
//! opération refuse avec un message clair.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Result};

use super::{
    ChaosCaps, ChaosReadings, Definition, DiskLimit, Hypervisor, ImageInfo, IpLookup, NetworkArgs,
    Rate, Resources, VmSpec, VmState,
};
use crate::lab_network::{DhcpHost, DhcpLease, LabSubnet};
use crate::tr;
use crate::virtumfile::Virtumfile;

pub(crate) struct Unsupported;

fn refuse<T>() -> Result<T> {
    bail!(tr!(
        fr: "Virtum ne prend en charge que Linux pour l'instant.",
        en: "Virtum only supports Linux for now."
    ))
}

impl Hypervisor for Unsupported {
    fn exists(&self, _vm_id: &str) -> bool {
        false
    }

    fn state(&self, _vm_id: &str) -> Result<VmState> {
        refuse()
    }

    fn start(&self, _vm_id: &str) -> Result<()> {
        refuse()
    }

    fn shutdown(&self, _vm_id: &str) -> Result<()> {
        refuse()
    }

    fn kill(&self, _vm_id: &str) -> Result<()> {
        refuse()
    }

    fn remove(&self, _vm_id: &str) -> Result<()> {
        refuse()
    }

    fn set_autostart(&self, _vm_id: &str, _enabled: bool) -> Result<()> {
        refuse()
    }

    fn resources(&self, _vm_id: &str) -> Result<Resources> {
        refuse()
    }

    fn stored_resources(&self, _instance_dir: &Path) -> Result<Option<Resources>> {
        refuse()
    }

    fn set_resources(
        &self,
        _instance_dir: &Path,
        _vm_id: &str,
        _resources: Resources,
        _network: NetworkArgs<'_>,
    ) -> Result<()> {
        refuse()
    }

    fn is_ours(&self, _vm_id: &str, _instance_dir: &Path) -> bool {
        false
    }

    fn ensure_ours(&self, _vm_id: &str, _instance_dir: &Path) -> Result<()> {
        refuse()
    }

    fn foreign_owner(&self, _vm_id: &str) -> Option<String> {
        None
    }

    fn default_network(&self) -> &'static str {
        "default"
    }

    fn ensure_lab_network(
        &self,
        _lab_name: &str,
        _subnet: LabSubnet,
        _can_recreate: bool,
    ) -> Result<String> {
        refuse()
    }

    fn remove_lab_network(&self, _lab_name: &str) -> Result<()> {
        refuse()
    }

    fn network_defined(&self, _network: &str) -> Result<bool> {
        refuse()
    }

    fn network_active(&self, _network: &str) -> Result<bool> {
        refuse()
    }

    fn network_subnet(&self, _network: &str) -> Result<Option<(Ipv4Addr, u8)>> {
        refuse()
    }

    fn subnet_conflicts(&self, _lab: &Virtumfile) -> Result<Vec<String>> {
        refuse()
    }

    fn leases(&self, _network: &str) -> Vec<DhcpLease> {
        Vec::new()
    }

    fn reservations(&self, _network: &str) -> Result<Vec<DhcpHost>> {
        refuse()
    }

    fn reserve_ip(&self, _network: &str, _mac: &str, _name: &str, _ip: &str) -> Result<()> {
        refuse()
    }

    fn release_ips(&self, _network: &str, _mac: &str) -> Result<usize> {
        refuse()
    }

    fn nic_mac(&self, _instance_dir: &Path, _vm_id: &str) -> Option<String> {
        None
    }

    fn ip_candidates<'a>(
        &'a self,
        _vm_id: &'a str,
        _lookup: IpLookup<'a>,
    ) -> Box<dyn Iterator<Item = String> + 'a> {
        Box::new(std::iter::empty())
    }

    fn guest_agent_ip(&self, _vm_id: &str) -> Option<String> {
        None
    }

    fn ip_troubleshooting(&self, _vm_id: &str, _lookup: IpLookup<'_>) -> String {
        String::new()
    }

    fn disk_size(&self, _path: &Path) -> Result<u64> {
        refuse()
    }

    fn create_disk(
        &self,
        _base_image: &Path,
        _disk: &Path,
        _size: Option<&crate::disk::DiskSize>,
    ) -> Result<()> {
        refuse()
    }

    fn resize_disk(&self, _disk: &Path, _size: &crate::disk::DiskSize) -> Result<bool> {
        refuse()
    }

    fn disk_base(&self, _disk: &Path) -> Result<Option<PathBuf>> {
        refuse()
    }

    fn snapshot_info(&self, _disk: &Path) -> Result<crate::snapshot::DiskInfo> {
        refuse()
    }

    fn snapshot_create(&self, _disk: &Path, _name: &str) -> Result<()> {
        refuse()
    }

    fn snapshot_apply(&self, _disk: &Path, _name: &str) -> Result<()> {
        refuse()
    }

    fn snapshot_delete(&self, _disk: &Path, _name: &str) -> Result<()> {
        refuse()
    }

    fn image_info(&self, _path: &Path, _shared: bool) -> Result<ImageInfo> {
        refuse()
    }

    fn prepare_base_image(&self, _path: &Path) -> Result<()> {
        refuse()
    }

    fn build_seed(&self, _instance_dir: &Path) -> Result<PathBuf> {
        refuse()
    }

    fn write_definition(&self, _instance_dir: &Path, _spec: &VmSpec) -> Result<PathBuf> {
        refuse()
    }

    fn refresh_definition(
        &self,
        _instance_dir: &Path,
        _vm_id: &str,
        _network: NetworkArgs<'_>,
    ) -> Result<Definition> {
        refuse()
    }

    fn stored_networks(
        &self,
        _instance_dir: &Path,
    ) -> Result<Option<(Option<String>, Option<String>)>> {
        refuse()
    }

    fn define(&self, _vm_id: &str, _definition: &Path, _replace: bool) -> Result<()> {
        refuse()
    }

    fn prepare_instance_storage(
        &self,
        _paths: &crate::config::VirtumPaths,
        _base_image: &Path,
        _instance_dir: &Path,
        _disk: &Path,
        _seed: &Path,
        _shares: bool,
    ) -> Result<()> {
        refuse()
    }

    fn start_failure_hint(&self, _paths: &crate::config::VirtumPaths) -> String {
        String::new()
    }

    fn check_shares(&self, _mounts: &[crate::mounts::ResolvedMount]) -> Result<()> {
        refuse()
    }

    fn prepare_shares(
        &self,
        _instance_dir: &Path,
        _mounts: &mut [crate::mounts::ResolvedMount],
    ) -> Result<()> {
        refuse()
    }

    fn teardown_shares(&self, _instance_dir: &Path) {}

    fn start_port_forwards(
        &self,
        _instance_dir: &Path,
        _guest_ip: &str,
        _forwards: &[crate::port_forward::PortForward],
        _bind: crate::port_forward::PortBind,
    ) -> Result<()> {
        refuse()
    }

    fn stop_port_forwards(&self, _instance_dir: &Path) {}

    fn chaos_capabilities(&self) -> ChaosCaps {
        ChaosCaps::NONE
    }

    fn set_link(&self, _vm_id: &str, _up: bool) -> Result<()> {
        refuse()
    }

    fn pause(&self, _vm_id: &str) -> Result<()> {
        refuse()
    }

    fn resume(&self, _vm_id: &str) -> Result<()> {
        refuse()
    }

    fn set_bandwidth(&self, _vm_id: &str, _rate: Option<Rate>) -> Result<()> {
        refuse()
    }

    fn set_disk_limit(&self, _vm_id: &str, _limit: Option<DiskLimit>) -> Result<()> {
        refuse()
    }

    fn chaos_readings(&self, _vm_id: &str) -> Result<ChaosReadings> {
        refuse()
    }

    fn vm_names(&self) -> Result<Vec<String>> {
        refuse()
    }

    fn doctor_tool_checks(&self) -> Vec<crate::doctor::CheckResult> {
        Vec::new()
    }

    fn doctor_host_checks(
        &self,
        _paths: &crate::config::VirtumPaths,
    ) -> Vec<crate::doctor::CheckResult> {
        vec![crate::doctor::CheckResult {
            name: tr!(fr: "Système hôte", en: "Host system"),
            ok: false,
            detail: refuse::<()>().unwrap_err().to_string(),
        }]
    }

    fn missing_tools(&self, _ports: bool, _create: bool) -> Vec<String> {
        vec![refuse::<()>().unwrap_err().to_string()]
    }
}
