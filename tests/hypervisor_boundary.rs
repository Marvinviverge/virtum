//! Garde-fou de la couche hyperviseur (v1.5) : seul le moteur libvirt parle à libvirt.
//!
//! Les commandes passent par `crate::hypervisor::current()`. Ce test analyse les fichiers
//! `.rs` de `src/` (sous-dossiers compris) et signale, hors des fichiers du moteur libvirt :
//! - l'usage des modules propres à libvirt (`crate::libvirt`, `crate::libvirt_access`,
//!   `crate::ownership`) ;
//! - le lancement des outils du moteur (`"virsh"`, `"qemu-img"`, `"virtiofsd"`, `"bwrap"`,
//!   `"socat"`, `"cloud-localds"`) ;
//! - les fonctions de `lab_network` qui interrogent libvirt (réseau du lab, baux et
//!   réservations DHCP). Ses fonctions pures (nom et sous-réseau du lab, contrôle des
//!   adresses déclarées) restent communes.
//!
//! Les lignes de commentaire et le code de test (`#[cfg(test)]` en début de ligne, jusqu'à
//! la fin du fichier) ne sont pas analysés.

use std::path::{Path, PathBuf};

const FORBIDDEN: &[&str] = &[
    "crate::libvirt::",
    "crate::libvirt;",
    "crate::libvirt_access",
    "crate::ownership",
    "\"virsh\"",
    "\"qemu-img\"",
    "\"virtiofsd\"",
    "\"bwrap\"",
    "\"socat\"",
    "\"cloud-localds\"",
    "lab_network::ensure_lab_network",
    "lab_network::destroy_lab_network",
    "lab_network::lab_network_is_defined",
    "lab_network::lab_network_is_active",
    "lab_network::defined_subnet",
    "lab_network::subnet_conflicts",
    "lab_network::dhcp_leases",
    "lab_network::dhcp_hosts",
    "lab_network::ensure_dhcp_reservation",
    "lab_network::remove_dhcp_reservations",
    "lab_network::used_networks",
    "lab_network::network_for_lab",
];

/// Le moteur libvirt : le nouveau module et le code qu'il reprend, qui le rejoindra à la
/// fin de la migration. `lab_network.rs` mêle encore le réseau libvirt du lab et des
/// fonctions communes : il sera séparé à ce moment-là.
const ENGINE: &[&str] = &[
    "hypervisor/libvirt.rs",
    "lab_network.rs",
    "libvirt.rs",
    "libvirt_access.rs",
    "ownership.rs",
];

/// Usages pas encore migrés, par fichier. La liste raccourcit à chaque étape et doit être
/// vide à la fin de la migration ; une entrée qui ne correspond plus à rien fait échouer
/// le test (la retirer).
const TOLERATED: &[(&str, &str)] = &[
    ("cloud_init.rs", "\"cloud-localds\""),
    ("disk.rs", "\"qemu-img\""),
    ("doctor.rs", "\"cloud-localds\""),
    ("doctor.rs", "\"qemu-img\""),
    ("doctor.rs", "\"socat\""),
    ("doctor.rs", "\"virsh\""),
    ("doctor.rs", "crate::libvirt::"),
    ("doctor.rs", "crate::libvirt;"),
    ("doctor.rs", "crate::ownership"),
    ("images.rs", "\"qemu-img\""),
    ("images.rs", "crate::libvirt_access"),
    ("mounts.rs", "\"virtiofsd\""),
    ("mounts.rs", "crate::libvirt_access"),
    ("plan.rs", "\"cloud-localds\""),
    ("plan.rs", "\"socat\""),
    ("port_forward.rs", "\"socat\""),
    ("snapshot.rs", "\"qemu-img\""),
    ("vm.rs", "crate::libvirt::"),
    ("vm.rs", "crate::libvirt_access"),
];

/// Fichiers `.rs` de `dir` et de ses sous-dossiers, triés.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(rust_files(&path));
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            files.push(path);
        }
    }
    files.sort();
    files
}

/// Motifs interdits trouvés dans `src`, avec le numéro de ligne.
fn violations(src: &str) -> Vec<(usize, &'static str)> {
    let mut found = Vec::new();
    for (i, line) in src.lines().enumerate() {
        if line.starts_with("#[cfg(test)]") {
            break;
        }
        if line.trim_start().starts_with("//") {
            continue;
        }
        for pattern in FORBIDDEN {
            if line.contains(pattern) {
                found.push((i + 1, *pattern));
            }
        }
    }
    found
}

#[test]
fn only_the_libvirt_engine_talks_to_libvirt() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut report = Vec::new();
    let mut used = Vec::new();
    for path in rust_files(&dir) {
        let name = path
            .strip_prefix(&dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if ENGINE.contains(&name.as_str()) {
            continue;
        }
        let src = std::fs::read_to_string(&path).unwrap();
        for (line, pattern) in violations(&src) {
            if TOLERATED.contains(&(name.as_str(), pattern)) {
                used.push((name.clone(), pattern));
            } else {
                report.push(format!("src/{name}:{line}: {pattern}"));
            }
        }
    }
    for (name, pattern) in TOLERATED {
        assert!(
            used.iter().any(|(n, p)| n == name && p == pattern),
            "TOLERATED cite ({name}, {pattern}), qui n'apparaît plus : retirez cette entrée"
        );
    }
    assert!(
        report.is_empty(),
        "Passer par crate::hypervisor::current() au lieu d'appeler libvirt directement :\n{}",
        report.join("\n")
    );
}

#[test]
fn scanner_skips_comments_and_tests() {
    let src = r#"
use crate::hypervisor;
// crate::libvirt::domain_exists dans un commentaire
    /// Lance `virsh` : documentation
fn f() {
    let _ = std::process::Command::new("virsh");
    crate::libvirt::set_domain_autostart("vm", false);
}
#[cfg(test)]
mod tests {
    fn g() { crate::ownership::owner_tag(); }
}
"#;
    assert_eq!(violations(src), [(6, "\"virsh\""), (7, "crate::libvirt::")]);
}
