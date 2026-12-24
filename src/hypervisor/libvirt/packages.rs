//! Paquets dont dépend le moteur libvirt, à conseiller quand un outil manque.

use crate::host_packages::{family, Family, Packages};

pub const QEMU_IMG: Packages = ["qemu-utils", "qemu-img", "qemu-img"];
pub const LIBVIRT_CLIENT: Packages = ["libvirt-clients", "libvirt-client", "libvirt"];
pub const CLOUD_LOCALDS: Packages = ["cloud-image-utils", "cloud-utils", "cloud-image-utils"];
pub const ACL: Packages = ["acl"; 3];
pub const SOCAT: Packages = ["socat"; 3];
pub const VIRTIOFSD: Packages = ["virtiofsd"; 3];

/// Démarrage de libvirt : Fedora a remplacé `libvirtd` par un démon par fonction.
pub fn start_command() -> &'static str {
    match family() {
        Family::Fedora => "sudo systemctl start virtqemud.socket virtnetworkd.socket",
        _ => "sudo systemctl enable --now libvirtd",
    }
}
