//! Moteur Linux : libvirt (`qemu:///system`) et KVM.
//!
//! Délègue au code libvirt existant (`crate::libvirt`), sans le modifier : il rejoindra ce
//! dossier à la fin de la migration.

use std::path::Path;

use anyhow::Result;

use super::{Hypervisor, NetworkArgs, Resources, VmState};
use crate::libvirt;

pub(crate) struct Libvirt;

impl Hypervisor for Libvirt {
    fn exists(&self, vm_id: &str) -> bool {
        libvirt::domain_exists(vm_id)
    }

    fn state(&self, vm_id: &str) -> Result<VmState> {
        libvirt::domain_state(vm_id).map(|label| VmState::from_label(&label))
    }

    fn kill(&self, vm_id: &str) -> Result<()> {
        libvirt::destroy_domain(vm_id)
    }

    fn remove(&self, vm_id: &str) -> Result<()> {
        libvirt::undefine_domain(vm_id)
    }

    fn set_autostart(&self, vm_id: &str, enabled: bool) -> Result<()> {
        libvirt::set_domain_autostart(vm_id, enabled)
    }

    fn resources(&self, vm_id: &str) -> Result<Resources> {
        libvirt::read_ram_vcpu_from_domain(vm_id).map(Resources::from)
    }

    fn stored_resources(&self, instance_dir: &Path) -> Result<Option<Resources>> {
        if !instance_dir.join("config.xml").is_file() {
            return Ok(None);
        }
        libvirt::read_ram_vcpu_from_instance(instance_dir).map(|r| Some(Resources::from(r)))
    }

    fn set_resources(
        &self,
        instance_dir: &Path,
        vm_id: &str,
        resources: Resources,
        network: NetworkArgs<'_>,
    ) -> Result<()> {
        libvirt::redefine_domain_resources(
            instance_dir,
            vm_id,
            resources.ram_mb,
            resources.vcpus,
            network.network,
            network.bridge_interface,
        )
    }
}
