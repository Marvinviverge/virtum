//! Contrôles de `virtum doctor` propres au moteur libvirt : ses outils, KVM, groupes,
//! réseau `default`, virtiofsd et AppArmor, bridge LAN, stockage pour le QEMU système.
//!
//! Code déplacé de `doctor.rs`, sans changement ; l'ordre des contrôles est celui
//! d'avant (voir `crate::doctor::run`).

use std::fs::OpenOptions;
use std::io;
use std::process::Command;

use crate::bridge_network;
use crate::config;
use crate::doctor::{check_binary, CheckResult};
use crate::host_packages::{install_command, install_hint};
use crate::tr;

use super::packages;

/// Outils du moteur, contrôlés avant `ssh`.
pub(super) fn tool_checks() -> Vec<CheckResult> {
    vec![
        check_binary(
            "qemu-img",
            &["--version"],
            &install_hint(packages::QEMU_IMG),
        ),
        check_binary(
            "virsh",
            &["--version"],
            &install_hint(packages::LIBVIRT_CLIENT),
        ),
        check_binary(
            "cloud-localds",
            &["--help"],
            &install_hint(packages::CLOUD_LOCALDS),
        ),
        // Sans ACL, un disque de VM en marche est illisible là où libvirt l'attribue à un
        // groupe propre à QEMU (Debian, Fedora, Arch) : plus d'instantanés.
        check_binary("setfacl", &["--version"], &install_hint(packages::ACL)),
    ]
}

/// Hôte et moteur, contrôlés après `ssh`.
pub(super) fn host_checks(paths: &config::VirtumPaths) -> Vec<CheckResult> {
    vec![
        check_binary(
            "socat",
            &["-V"],
            &tr!(
                fr: "Requis pour `ports:` dans le Virtumfile ({}).",
                en: "Required for `ports:` in the Virtumfile ({}).",
                install_command(packages::SOCAT)
            ),
        ),
        check_virtiofsd(),
        check_apparmor_virtiofs(),
        check_kvm(),
        check_groups(),
        check_libvirt_default_network(),
        check_bridge_lan(),
        check_virtum_storage(paths),
    ]
    .into_iter()
    .chain(super::wsl::checks())
    .collect()
}

/// Outils manquants pour ce que `plan` s'apprête à faire (messages bloquants).
pub(super) fn missing_tools(ports: bool, create: bool) -> Vec<String> {
    let mut errors = Vec::new();
    if ports && !crate::command::command_exists("socat") {
        errors.push(tr!(
            fr: "socat est introuvable (requis pour `ports:`). Installez-le \
                 ou lancez `virtum doctor`.",
            en: "socat not found (required for `ports:`). Install it or run `virtum doctor`."
        ));
    }
    if create && !crate::command::command_exists("cloud-localds") {
        errors.push(tr!(
            fr: "cloud-localds est introuvable (création de nouvelles VM). \
             Installez cloud-image-utils ou `virtum doctor`.",
            en: "cloud-localds not found (needed to create new VMs). \
             Install cloud-image-utils or run `virtum doctor`."
        ));
    }
    errors
}

const KVM_DEVICE: &str = "/dev/kvm";

/// virtiofsd sert seulement aux dossiers partagés (`mounts:`) : jamais bloquant. Sans lui,
/// VM et labs fonctionnent ; seuls les partages sont indisponibles (Debian 12, Ubuntu 22.04 :
/// pas de paquet `virtiofsd`, et l'ancien virtiofsd en C de QEMU n'est pas compatible).
fn check_virtiofsd() -> CheckResult {
    let name = tr!(
        fr: "virtiofsd (dossiers partagés, optionnel)",
        en: "virtiofsd (shared folders, optional)"
    );
    let unavailable = |reason: String| CheckResult {
        name: name.clone(),
        ok: true,
        detail: tr!(
            fr: "{reason} : les VM et les labs fonctionnent, mais pas les dossiers partagés \
                 (`mounts:`).",
            en: "{reason}: VMs and labs work, but shared folders (`mounts:`) do not."
        ),
    };
    if super::shares::selinux_enforcing() {
        return unavailable(tr!(
            fr: "SELinux en mode enforcing (il bloque le virtiofsd lancé par Virtum)",
            en: "SELinux in enforcing mode (it blocks the virtiofsd started by Virtum)"
        ));
    }
    let Some(path) = super::shares::resolve_virtiofsd_path() else {
        return unavailable(tr!(
            fr: "absent ({} ; paquet inexistant sur Debian 12 et Ubuntu 22.04)",
            en: "missing ({}; no such package on Debian 12 and Ubuntu 22.04)",
            install_command(packages::VIRTIOFSD)
        ));
    };
    match Command::new(&path).arg("--version").output() {
        Ok(output) if output.status.success() => {
            // Pas de note uidmap : Virtum lance toujours virtiofsd avec --sandbox=none
            // (SECURITY.md, Limites) ; installer uidmap n'y change rien.
            // Les partages sont en lecture seule par défaut : sans moyen de l'imposer côté
            // hôte, seuls les partages `rw` fonctionnent.
            if super::shares::read_only_backend(&path).is_none() {
                return CheckResult {
                    name: format!("{name} ({})", path.display()),
                    ok: true,
                    detail: tr!(
                        fr: "partages en lecture seule impossibles : ce virtiofsd n'a pas \
                             --readonly et bubblewrap est absent ou bloqué (sur Ubuntu 24.04, \
                             AppArmor restreint les espaces de noms utilisateur). Seuls les \
                             partages `rw` fonctionnent.",
                        en: "read-only shares unavailable: this virtiofsd has no \
                             --readonly and bubblewrap is missing or blocked (on Ubuntu 24.04, \
                             AppArmor restricts user namespaces). Only `rw` shares work."
                    ),
                };
            }
            CheckResult {
                name: format!("{name} ({})", path.display()),
                ok: true,
                detail: String::new(),
            }
        }
        Ok(_) => {
            let path = path.display();
            unavailable(tr!(
                fr: "{path} ne répond pas à --version (ancien virtiofsd en C fourni par QEMU, \
                     incompatible ; il faut le virtiofsd en Rust, paquet virtiofsd)",
                en: "{path} does not answer --version (old C virtiofsd shipped with QEMU, \
                     incompatible; the Rust virtiofsd is required, package virtiofsd)"
            ))
        }
        Err(e) => {
            let path = path.display();
            unavailable(tr!(
                fr: "impossible d'exécuter {path} ({e})",
                en: "cannot run {path} ({e})"
            ))
        }
    }
}

/// Fedora (SELinux) et Arch n'ont pas AppArmor : leur réclamer sa règle n'aurait pas de sens.
fn apparmor_enabled() -> bool {
    std::fs::read_to_string("/sys/module/apparmor/parameters/enabled")
        .is_ok_and(|v| v.trim() == "Y")
}

fn check_apparmor_virtiofs() -> CheckResult {
    const NAME: &str = "AppArmor virtiofs (Virtum)"; // i18n-ok
    if !config::uses_var_lib_storage() {
        return CheckResult {
            name: NAME.to_string(),
            ok: true,
            detail: tr!(
                fr: "Stockage sous ~/.virtum — règle dédiée non requise.",
                en: "Storage under ~/.virtum — no dedicated rule required."
            ),
        };
    }
    if !apparmor_enabled() {
        return CheckResult {
            name: NAME.to_string(),
            ok: true,
            detail: tr!(
                fr: "AppArmor n'est pas actif sur cet hôte — règle non requise.",
                en: "AppArmor is not active on this host — no rule required."
            ),
        };
    }
    let snippet =
        std::path::Path::new("/etc/apparmor.d/abstractions/libvirt-qemu.d/virtum-virtiofs");
    if !snippet.is_file() {
        return CheckResult {
            name: NAME.to_string(),
            ok: false,
            detail: {
                let script = crate::command::host_script_hint("setup-apparmor-virtiofs.sh");
                tr!(
                    fr: "Les sockets virtiofsd sous /var/lib/virtum sont bloqués par AppArmor \
                         tant que la règle n'est pas installée :\n\
                           sudo {script}",
                    en: "virtiofsd sockets under /var/lib/virtum are blocked by AppArmor \
                         until the rule is installed:\n\
                           sudo {script}"
                )
            },
        };
    }
    let content = std::fs::read_to_string(snippet).unwrap_or_default();
    if content.contains("/var/lib/virtum/instances") && content.contains("virtiofs-") {
        CheckResult {
            name: NAME.to_string(),
            ok: true,
            detail: snippet.display().to_string(),
        }
    } else {
        CheckResult {
            name: NAME.to_string(),
            ok: false,
            detail: {
                let snippet = snippet.display();
                let script = crate::command::host_script_hint("setup-apparmor-virtiofs.sh");
                tr!(
                    fr: "{snippet} existe mais ne contient pas la règle Virtum attendue. \
                         Réinstallez : sudo {script}",
                    en: "{snippet} exists but does not contain the expected Virtum rule. \
                         Reinstall: sudo {script}"
                )
            },
        }
    }
}

fn check_kvm() -> CheckResult {
    const NAME: &str = "KVM (/dev/kvm)"; // i18n-ok
    match OpenOptions::new().read(true).write(true).open(KVM_DEVICE) {
        Ok(_) => CheckResult {
            name: NAME.to_string(),
            ok: true,
            detail: String::new(),
        },
        Err(e) => CheckResult {
            name: NAME.to_string(),
            ok: false,
            detail: tr!(
                fr: "Accès lecture/écriture à {KVM_DEVICE} impossible ({e}). \
                     Vérifiez que la virtualisation KVM est activée dans le BIOS/UEFI \
                     et que votre utilisateur est dans le groupe kvm \
                     (sudo usermod -aG kvm $USER, puis reconnectez la session).",
                en: "Cannot open {KVM_DEVICE} for reading and writing ({e}). \
                     Check that KVM virtualization is enabled in the BIOS/UEFI \
                     and that your user is in the kvm group \
                     (sudo usermod -aG kvm $USER, then log in again)."
            ),
        },
    }
}

fn check_groups() -> CheckResult {
    let name = tr!(fr: "Groupes libvirt et kvm", en: "libvirt and kvm groups");
    let groups = match user_groups() {
        Ok(g) => g,
        Err(e) => {
            return CheckResult {
                name,
                ok: false,
                detail: tr!(
                    fr: "Impossible de lire les groupes de l'utilisateur: {e}",
                    en: "Cannot read the user's groups: {e}"
                ),
            };
        }
    };

    let mut missing = Vec::new();
    if !groups.iter().any(|g| g == "libvirt") {
        missing.push("libvirt");
    }
    if !groups.iter().any(|g| g == "kvm") {
        missing.push("kvm");
    }

    if missing.is_empty() {
        CheckResult {
            name,
            ok: true,
            detail: String::new(),
        }
    } else {
        let listed = missing.join(", ");
        let joined = missing.join(",");
        CheckResult {
            name,
            ok: false,
            detail: tr!(
                fr: "Groupes manquants: {listed}. Ajoutez-vous avec \
                     sudo usermod -aG {joined} $USER puis reconnectez votre session.",
                en: "Missing groups: {listed}. Add yourself with \
                     sudo usermod -aG {joined} $USER then log in again."
            ),
        }
    }
}

fn user_groups() -> io::Result<Vec<String>> {
    let output = crate::command::tool("id").arg("-Gn").output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(tr!(
            fr: "id -Gn a échoué: {stderr}",
            en: "id -Gn failed: {stderr}"
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .map(str::to_string)
        .collect())
}

fn check_virtum_storage(paths: &config::VirtumPaths) -> CheckResult {
    let name = tr!(
        fr: "Stockage Virtum (libvirt système)",
        en: "Virtum storage (system libvirt)"
    );
    let root = paths.root.display();
    if config::uses_var_lib_storage() {
        return CheckResult {
            name,
            ok: true,
            detail: tr!(fr: "Répertoire actif : {root}", en: "Active directory: {root}"),
        };
    }

    let var_lib = config::VAR_LIB_VIRTUM;
    CheckResult {
        name,
        ok: false,
        detail: tr!(
            fr: "Stockage sous {root} — QEMU système ne peut pas lire $HOME/.virtum (AppArmor). \
                 Exécutez une fois : sudo ./scripts/setup-var-lib.sh \
                 (crée {var_lib}/ et copie l'image si besoin).",
            en: "Storage under {root} — system QEMU cannot read $HOME/.virtum (AppArmor). \
                 Run once: sudo ./scripts/setup-var-lib.sh \
                 (creates {var_lib}/ and copies the image if needed)."
        ),
    }
}

fn check_bridge_lan() -> CheckResult {
    let name = tr!(fr: "Réseau bridge (LAN physique)", en: "Bridge network (physical LAN)");
    if super::wsl::is_wsl() {
        return CheckResult {
            name,
            ok: true,
            detail: tr!(
                fr: "indisponible sous WSL2 (optionnel) : le réseau de WSL est derrière un NAT, \
                     `network: bridge` n'atteindrait pas le réseau local physique. Les VM et les \
                     labs (NAT) fonctionnent.",
                en: "unavailable under WSL2 (optional): the WSL network is behind a NAT, so \
                     `network: bridge` would not reach the physical LAN. VMs and labs (NAT) \
                     work."
            ),
        };
    }
    let cap = bridge_network::scan_bridge_capability();

    if let Some(iface) = &cap.recommended_interface {
        let route_hint = bridge_network::default_route_interface()
            .map(|d| tr!(fr: " (route par défaut : {d})", en: " (default route: {d})"))
            .unwrap_or_default();
        let mut detail = tr!(
            fr: "Interface recommandée : {iface}{route_hint}",
            en: "Recommended interface: {iface}{route_hint}"
        );
        if !cap.ethernet_interfaces.is_empty() {
            let ethernet = cap.ethernet_interfaces.join(", ");
            detail.push_str(&tr!(fr: " (Ethernet : {ethernet})", en: " (Ethernet: {ethernet})"));
        }
        for w in &cap.warnings {
            detail.push_str(&format!(". {w}"));
        }
        return CheckResult {
            name,
            ok: true,
            detail,
        };
    }

    let mut detail = cap.warnings.join(". ");
    if detail.is_empty() {
        detail = tr!(
            fr: "Aucune interface Ethernet détectée. Branchez un câble ou définissez \
                 `bridge_interface:` dans le Virtumfile. Le Wi‑Fi est souvent incompatible \
                 avec le bridge libvirt vers le LAN.",
            en: "No Ethernet interface detected. Plug in a cable or set \
                 `bridge_interface:` in the Virtumfile. Wi‑Fi is often incompatible \
                 with a libvirt bridge to the LAN."
        );
    }
    detail.push_str(&tr!(
        fr: " Vérifiez aussi les groupes libvirt/kvm et un pare-feu local si les collègues \
             ne joignent pas la VM (étape 38+).",
        en: " Also check the libvirt/kvm groups and any local firewall if colleagues \
             cannot reach the VM (step 38+)."
    ));

    CheckResult {
        name,
        ok: false,
        detail,
    }
}

fn check_libvirt_default_network() -> CheckResult {
    let name = tr!(fr: "Réseau libvirt « default »", en: "libvirt network 'default'");
    let output = match super::domain::virsh_command()
        .args(["net-info", "default"])
        .output()
    {
        Ok(o) => o,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return CheckResult {
                name,
                ok: false,
                detail: tr!(
                    fr: "virsh introuvable (voir la vérification virsh ci-dessus).",
                    en: "virsh not found (see the virsh check above)."
                ),
            };
        }
        Err(e) => {
            return CheckResult {
                name,
                ok: false,
                detail: tr!(
                    fr: "Impossible d'exécuter virsh net-info default: {e}",
                    en: "Cannot run virsh net-info default: {e}"
                ),
            };
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr = stderr.trim();
        let start = packages::start_command();
        return CheckResult {
            name,
            ok: false,
            detail: tr!(
                fr: "Le réseau « default » est introuvable ou inaccessible: {stderr}. \
                     Vérifiez que libvirt est installé et démarré \
                     ({start}), puis : \
                     virsh -c qemu:///system net-list --all",
                en: "The 'default' network is missing or unreachable: {stderr}. \
                     Check that libvirt is installed and running \
                     ({start}), then: \
                     virsh -c qemu:///system net-list --all"
            ),
        };
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let active = field_value(&text, "Active:").is_some_and(|v| v.eq_ignore_ascii_case("yes"));
    let autostart = field_value(&text, "Autostart:")
        .is_some_and(|v| v.eq_ignore_ascii_case("yes") || v.eq_ignore_ascii_case("enable"));

    let mut problems = Vec::new();
    if !active {
        let bridge = field_value(&text, "Bridge:").unwrap_or_default();
        if super::wsl::stale_bridge(&bridge) {
            problems.push(tr!(
                fr: "le réseau n'est pas actif et son pont {bridge} existe encore.{}",
                en: "the network is not active and its bridge {bridge} still exists.{}",
                super::wsl::stale_bridge_advice()
            ));
        } else {
            problems.push(tr!(
                fr: "le réseau n'est pas actif (virsh -c qemu:///system net-start default)",
                en: "the network is not active (virsh -c qemu:///system net-start default)"
            ));
        }
    }
    if !autostart {
        problems.push(tr!(
            fr: "l'autostart n'est pas activé (virsh -c qemu:///system net-autostart default)",
            en: "autostart is not enabled (virsh -c qemu:///system net-autostart default)"
        ));
    }

    if problems.is_empty() {
        CheckResult {
            name,
            ok: true,
            detail: String::new(),
        }
    } else {
        CheckResult {
            name,
            ok: false,
            detail: problems.join("; "),
        }
    }
}

fn field_value(text: &str, key: &str) -> Option<String> {
    text.lines()
        .find(|line| line.starts_with(key))
        .map(|line| line[key.len()..].trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_virsh_net_info_fields() {
        let sample = r#"Name:           default
UUID:           abc
Active:         yes
Persistent:     yes
Autostart:      enable
"#;
        assert!(field_value(sample, "Active:")
            .unwrap()
            .eq_ignore_ascii_case("yes"));
        assert_eq!(field_value(sample, "Autostart:").unwrap(), "enable");
    }
}
