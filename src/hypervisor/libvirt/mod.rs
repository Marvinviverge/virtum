//! Moteur Linux : libvirt (`qemu:///system`) et KVM.
//!
//! Délègue au code libvirt existant (`crate::libvirt`), sans le modifier : il rejoindra ce
//! dossier à la fin de la migration.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::{
    Definition, Hypervisor, ImageInfo, IpLookup, NetworkArgs, Nic, Resources, VmSpec, VmState,
};
use crate::config::VirtumPaths;
use crate::disk::DiskSize;
use crate::lab_network::{self, DhcpHost, DhcpLease, LabSubnet};
use crate::mounts::{self, ResolvedMount};
use crate::port_forward::{self, PortBind, PortForward};
use crate::snapshot::DiskInfo;
use crate::virtumfile::Virtumfile;
use crate::{libvirt, ownership, tr};

mod disk;
mod doctor;

pub(crate) struct Libvirt;

impl Hypervisor for Libvirt {
    fn exists(&self, vm_id: &str) -> bool {
        libvirt::domain_exists(vm_id)
    }

    fn state(&self, vm_id: &str) -> Result<VmState> {
        libvirt::domain_state(vm_id).map(|label| VmState::from_label(&label))
    }

    fn start(&self, vm_id: &str) -> Result<()> {
        libvirt::start_domain(vm_id)
    }

    fn shutdown(&self, vm_id: &str) -> Result<()> {
        libvirt::shutdown_domain(vm_id)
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

    fn is_ours(&self, vm_id: &str, instance_dir: &Path) -> bool {
        ownership::domain_is_ours_for_instance(vm_id, instance_dir)
    }

    fn ensure_ours(&self, vm_id: &str, instance_dir: &Path) -> Result<()> {
        ownership::ensure_domain_ours(vm_id, instance_dir)
    }

    fn foreign_owner(&self, vm_id: &str) -> Option<String> {
        match ownership::domain_owner(vm_id) {
            ownership::Owner::Other(id) => Some(id),
            ownership::Owner::Us | ownership::Owner::Unknown => None,
        }
    }

    fn default_network(&self) -> &'static str {
        libvirt::LIBVIRT_DEFAULT_NETWORK
    }

    fn ensure_lab_network(
        &self,
        lab_name: &str,
        subnet: LabSubnet,
        can_recreate: bool,
    ) -> Result<String> {
        lab_network::ensure_lab_network(lab_name, subnet, can_recreate)
    }

    fn remove_lab_network(&self, lab_name: &str) -> Result<()> {
        lab_network::destroy_lab_network(lab_name)
    }

    fn network_defined(&self, network: &str) -> Result<bool> {
        lab_network::lab_network_is_defined(network)
    }

    fn network_active(&self, network: &str) -> Result<bool> {
        lab_network::lab_network_is_active(network)
    }

    fn network_subnet(&self, network: &str) -> Result<Option<(Ipv4Addr, u8)>> {
        lab_network::defined_subnet(network)
    }

    fn subnet_conflicts(&self, lab: &Virtumfile) -> Result<Vec<String>> {
        lab_network::subnet_conflicts(lab)
    }

    fn leases(&self, network: &str) -> Vec<DhcpLease> {
        lab_network::dhcp_leases(network)
    }

    fn reservations(&self, network: &str) -> Result<Vec<DhcpHost>> {
        lab_network::dhcp_hosts(network)
    }

    fn reserve_ip(&self, network: &str, mac: &str, name: &str, ip: &str) -> Result<()> {
        lab_network::ensure_dhcp_reservation(network, mac, name, ip)
    }

    fn release_ips(&self, network: &str, mac: &str) -> Result<usize> {
        lab_network::remove_dhcp_reservations(network, mac)
    }

    fn nic_mac(&self, instance_dir: &Path, vm_id: &str) -> Option<String> {
        libvirt::resolve_nic_mac(instance_dir, vm_id)
    }

    fn ip_candidates<'a>(
        &'a self,
        vm_id: &'a str,
        lookup: IpLookup<'a>,
    ) -> Box<dyn Iterator<Item = String> + 'a> {
        match lookup {
            IpLookup::Network { name } => Box::new(network_ip_candidates(vm_id, name)),
            IpLookup::Bridge { .. } => Box::new(bridge_ip_candidates(vm_id)),
        }
    }

    fn guest_agent_ip(&self, vm_id: &str) -> Option<String> {
        libvirt::guest_network_ipv4_from_agent(vm_id)
    }

    fn ip_troubleshooting(&self, vm_id: &str, lookup: IpLookup<'_>) -> String {
        match lookup {
            IpLookup::Network { name } => tr!(
                fr: "- Vérifiez `virsh domifaddr {vm_id}` et `virsh net-dhcp-leases {name}`\n",
                en: "- Check `virsh domifaddr {vm_id}` and `virsh net-dhcp-leases {name}`\n"
            ),
            IpLookup::Bridge { host_interface } => tr!(
                fr: "- Interface hôte : {host_interface} (doit être celle de la route par défaut : `ip route`)\n\
                 - Partage téléphone / Wi‑Fi : macvtap échoue souvent ; essayez `--bridge-interface <iface>`\n\
                 - Vérifiez `virsh domifaddr {vm_id}` et `ip neigh` après ~2 min (cloud-init)\n",
                en: "- Host interface: {host_interface} (must be the one of the default route: `ip route`)\n\
                 - Phone tethering / Wi‑Fi: macvtap often fails; try `--bridge-interface <iface>`\n\
                 - Check `virsh domifaddr {vm_id}` and `ip neigh` after ~2 min (cloud-init)\n"
            ),
        }
    }

    fn disk_size(&self, path: &Path) -> Result<u64> {
        disk::image_virtual_size_bytes(path)
    }

    fn create_disk(&self, base_image: &Path, disk: &Path, size: Option<&DiskSize>) -> Result<()> {
        disk::create_cow_disk(base_image, disk, size)
    }

    fn resize_disk(&self, disk: &Path, size: &DiskSize) -> Result<bool> {
        disk::resize_cow_disk(disk, size)
    }

    fn disk_base(&self, disk: &Path) -> Result<Option<PathBuf>> {
        disk::backing_file(disk)
    }

    fn snapshot_info(&self, disk: &Path) -> Result<DiskInfo> {
        disk::disk_info(disk)
    }

    fn snapshot_create(&self, disk: &Path, name: &str) -> Result<()> {
        disk::create_disk_snapshot(disk, name)
    }

    fn snapshot_apply(&self, disk: &Path, name: &str) -> Result<()> {
        disk::apply_disk_snapshot(disk, name)
    }

    fn snapshot_delete(&self, disk: &Path, name: &str) -> Result<()> {
        disk::delete_disk_snapshot(disk, name)
    }

    fn image_info(&self, path: &Path, shared: bool) -> Result<ImageInfo> {
        disk::image_info(path, shared)
    }

    fn prepare_base_image(&self, path: &Path) -> Result<()> {
        crate::libvirt_access::set_image_file_for_libvirt(path)
    }

    fn build_seed(&self, instance_dir: &Path) -> Result<PathBuf> {
        disk::build_cloud_init_iso(instance_dir)
    }

    fn write_definition(&self, instance_dir: &Path, spec: &VmSpec) -> Result<PathBuf> {
        let domain = libvirt::DomainSpec {
            vm_id: &spec.vm_id,
            ram_mb: spec.ram_mb,
            vcpus: spec.vcpus,
            disk_path: &spec.disk,
            iso_path: &spec.seed,
            nics: spec
                .nics
                .iter()
                .map(|nic| match nic {
                    Nic::Network { name } => libvirt::VmNic::LibvirtNetwork { name: name.clone() },
                    Nic::Bridge { host_interface } => libvirt::VmNic::MacvtapBridge {
                        host_interface: host_interface.clone(),
                    },
                })
                .collect(),
            nic_mac: spec.mac.clone(),
            filesystems: spec
                .shares
                .iter()
                .map(|share| libvirt::VirtiofsSpec {
                    tag: share.tag.clone(),
                    socket_path: share.socket.clone(),
                })
                .collect(),
        };
        libvirt::write_domain_xml(instance_dir, &domain)
    }

    fn refresh_definition(
        &self,
        instance_dir: &Path,
        vm_id: &str,
        network: NetworkArgs<'_>,
    ) -> Result<Definition> {
        let path = libvirt::refresh_domain_xml(
            instance_dir,
            vm_id,
            network.network,
            network.bridge_interface,
        )?;
        let mac = libvirt::parse_mac_address_from_xml(&std::fs::read_to_string(&path)?);
        Ok(Definition { path, mac })
    }

    fn stored_networks(
        &self,
        instance_dir: &Path,
    ) -> Result<Option<(Option<String>, Option<String>)>> {
        let xml_path = instance_dir.join("config.xml");
        if !xml_path.is_file() {
            return Ok(None);
        }
        let xml = std::fs::read_to_string(&xml_path).with_context(
            || tr!(fr: "Impossible de lire {}", en: "Cannot read {}", xml_path.display()),
        )?;
        let nics = libvirt::parse_nics_from_xml(&xml);
        let network = nics.iter().find_map(|nic| match nic {
            libvirt::VmNic::LibvirtNetwork { name } => Some(name.clone()),
            libvirt::VmNic::MacvtapBridge { .. } => None,
        });
        let bridge = nics.iter().find_map(|nic| match nic {
            libvirt::VmNic::MacvtapBridge { host_interface } => Some(host_interface.clone()),
            libvirt::VmNic::LibvirtNetwork { .. } => None,
        });
        Ok(Some((network, bridge)))
    }

    fn define(&self, vm_id: &str, definition: &Path, replace: bool) -> Result<()> {
        if replace {
            libvirt::define_or_replace_domain(vm_id, definition)
        } else {
            libvirt::define_domain(definition)
        }
    }

    fn prepare_instance_storage(
        &self,
        paths: &VirtumPaths,
        base_image: &Path,
        instance_dir: &Path,
        disk: &Path,
        seed: &Path,
        shares: bool,
    ) -> Result<()> {
        crate::libvirt_access::prepare_storage_for_system_qemu(
            paths,
            base_image,
            instance_dir,
            disk,
            seed,
        )?;
        if shares {
            crate::libvirt_access::refresh_virtiofs_sockets_in_dir(instance_dir)?;
        }
        Ok(())
    }

    fn start_failure_hint(&self, paths: &VirtumPaths) -> String {
        crate::libvirt_access::permission_denied_hint(paths)
    }

    fn check_shares(&self, mounts: &[ResolvedMount]) -> Result<()> {
        if mounts.is_empty() {
            return Ok(());
        }
        let virtiofsd = mounts::ensure_virtiofsd_usable()?;
        if let Some(ro) = mounts.iter().find(|m| m.read_only) {
            mounts::ensure_read_only_possible(&virtiofsd, &ro.name)?;
        }
        Ok(())
    }

    fn prepare_shares(&self, instance_dir: &Path, mounts: &mut [ResolvedMount]) -> Result<()> {
        mounts::ensure_virtiofs_servers(instance_dir, mounts)
    }

    fn teardown_shares(&self, instance_dir: &Path) {
        mounts::teardown_virtiofs(instance_dir)
    }

    fn start_port_forwards(
        &self,
        instance_dir: &Path,
        guest_ip: &str,
        forwards: &[PortForward],
        bind: PortBind,
    ) -> Result<()> {
        port_forward::start_instance_proxies(instance_dir, guest_ip, forwards, bind)
    }

    fn stop_port_forwards(&self, instance_dir: &Path) {
        port_forward::stop_instance_proxies(instance_dir)
    }

    fn vm_names(&self) -> Result<Vec<String>> {
        libvirt::list_domain_names()
    }

    fn doctor_tool_checks(&self) -> Vec<crate::doctor::CheckResult> {
        doctor::tool_checks()
    }

    fn doctor_host_checks(&self, paths: &VirtumPaths) -> Vec<crate::doctor::CheckResult> {
        doctor::host_checks(paths)
    }

    fn missing_tools(&self, ports: bool, create: bool) -> Vec<String> {
        doctor::missing_tools(ports, create)
    }
}

/// Carte sur un réseau libvirt : `domifaddr` (toutes sources), agent invité, puis bail
/// DHCP de la MAC de la VM. Chaque source n'est interrogée que si les précédentes n'ont
/// rien donné d'utilisable.
fn network_ip_candidates<'a>(
    vm_id: &'a str,
    network: &'a str,
) -> impl Iterator<Item = String> + 'a {
    let domifaddr = std::iter::once_with(move || libvirt::domifaddr_all_sources(vm_id))
        .flatten()
        .filter_map(|output| libvirt::parse_ipv4_from_domifaddr(&output));
    let agent =
        std::iter::once_with(move || libvirt::guest_network_ipv4_from_agent(vm_id)).flatten();
    let lease = std::iter::once_with(move || {
        let mac = libvirt::domiflist(vm_id)
            .ok()
            .and_then(|output| libvirt::parse_mac_from_domiflist(&output))?;
        let leases = libvirt::net_dhcp_leases(network).ok()?;
        libvirt::parse_ipv4_from_dhcp_leases(&leases, &mac)
            .filter(|ip| dhcp_lease_mac_matches(&leases, ip, &mac))
    })
    .flatten();
    domifaddr.chain(agent).chain(lease)
}

/// Carte macvtap sur le réseau local : `domifaddr` (meilleure adresse de chaque source),
/// agent invité, puis voisins ARP de la MAC.
fn bridge_ip_candidates(vm_id: &str) -> impl Iterator<Item = String> + '_ {
    let domifaddr = std::iter::once_with(move || libvirt::domifaddr_all_sources(vm_id))
        .flatten()
        .filter_map(|output| {
            libvirt::select_best_bridge_ipv4(libvirt::parse_all_ipv4_from_domifaddr(&output))
        });
    let agent = std::iter::once_with(move || libvirt::guest_network_bridge_ipv4_from_agent(vm_id))
        .flatten();
    let neighbor = std::iter::once_with(move || {
        let output = libvirt::domiflist(vm_id).ok()?;
        let mac = libvirt::parse_mac_from_domiflist(&output)?;
        libvirt::neighbor_ipv4_for_mac(&mac)
    })
    .flatten();
    domifaddr.chain(agent).chain(neighbor)
}

/// Vérifie que l'IP du bail DHCP correspond bien au MAC de cette VM (colonne MAC,
/// jamais le client-id ou le nom d'hôte choisis par l'invité).
fn dhcp_lease_mac_matches(leases: &str, ip: &str, mac: &str) -> bool {
    let mac = mac.to_ascii_lowercase();
    leases
        .lines()
        .filter_map(libvirt::parse_dhcp_lease_line)
        .any(|l| l.mac == mac && l.ip == ip)
}
