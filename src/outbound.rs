//! VM sans accès à l'extérieur à cause de Docker : détection depuis la VM.
//!
//! Docker peut passer la politique de la chaîne iptables `FORWARD` à `DROP`. Quand libvirt
//! pose ses règles dans sa propre table nftables (défaut de Fedora depuis la 41, et d'Arch),
//! elles ne peuvent pas lever ce blocage : la VM joint l'hôte, mais rien au-delà. Lire le
//! pare-feu demande root ; Virtum compare donc ce que l'hôte et la VM arrivent à joindre. La
//! cible est la passerelle de l'hôte : aucun service extérieur n'est contacté, et un hôte hors
//! ligne (ou une passerelle muette) ne donne pas de fausse alerte.

use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::command::{host_script_hint, tool};
use crate::ssh::{ssh_exec_limited, ExecLimits, SshSessionOpts};

/// Script de l'hôte qui règle libvirt sur iptables, dans la même chaîne que Docker (root).
pub const FIX_SCRIPT: &str = "setup-docker-libvirt.sh";

/// L'explication complète ne s'affiche qu'une fois par commande, même pour un lab.
static EXPLAINED: AtomicBool = AtomicBool::new(false);

/// Avertit si l'hôte joint sa passerelle mais pas la VM, sur un hôte où Docker est présent.
/// Ne bloque jamais : dans le doute (pas de `ping`, pas de route par défaut), rien n'est dit.
pub fn warn_if_blocked(
    private_key: &Path,
    user: &str,
    ip: &str,
    ssh_port: u16,
    opts: &SshSessionOpts,
) {
    if !docker_present() {
        return;
    }
    let Some(gateway) = std::fs::read_to_string("/proc/net/route")
        .ok()
        .and_then(|routes| default_gateway(&routes))
    else {
        return;
    };
    let ping = format!("ping -c 2 -W 1 {gateway}");
    let guest = || {
        let limits = ExecLimits {
            deadline: Duration::from_secs(15),
            max_output: 64 * 1024,
        };
        ssh_exec_limited(private_key, user, ip, ssh_port, &ping, None, opts, limits)
            .ok()
            .and_then(|out| out.code)
    };
    if !is_blocked(guest(), || host_ping(gateway)) {
        return;
    }

    crate::verr!(
        fr: "Avertissement : la VM joint cette machine, mais rien au-delà ({gateway} ne lui \
             répond pas) : pas d'accès à Internet, `apt` ou `dnf` y échoueront.",
        en: "Warning: the VM reaches this machine but nothing beyond it (no answer from \
             {gateway}): no Internet access, `apt` or `dnf` will fail in it."
    );
    if !EXPLAINED.swap(true, Ordering::Relaxed) {
        crate::verr!(
            fr: "  Cause probable : Docker bloque le trafic des VM (chaîne FORWARD à DROP). \
                 Pour le corriger, une fois pour toutes :\n    sudo {}",
            en: "  Likely cause: Docker blocks the VMs' traffic (FORWARD chain set to DROP). \
                 To fix it, once and for all:\n    sudo {}",
            host_script_hint(FIX_SCRIPT)
        );
    }
}

/// Codes de `ping` : 0, une réponse ; 1, aucune ; autre (2, 127…), essai impossible.
/// L'hôte n'est essayé que si la VM n'a rien reçu.
fn is_blocked(guest: Option<i32>, host: impl FnOnce() -> Option<i32>) -> bool {
    guest == Some(1) && host() == Some(0)
}

fn host_ping(gateway: Ipv4Addr) -> Option<i32> {
    tool("ping")
        .args(["-c", "2", "-W", "1", &gateway.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?
        .code()
}

fn docker_present() -> bool {
    ["/run/docker.sock", "/sys/class/net/docker0"]
        .iter()
        .any(|p| Path::new(p).exists())
}

/// Passerelle de la route IPv4 par défaut (métrique la plus basse), d'après `/proc/net/route`.
fn default_gateway(routes: &str) -> Option<Ipv4Addr> {
    routes
        .lines()
        .skip(1)
        .filter_map(|line| {
            // Iface Destination Gateway Flags RefCnt Use Metric Mask …
            let f: Vec<&str> = line.split_whitespace().collect();
            let (dest, gateway, metric, mask) = (f.get(1)?, f.get(2)?, f.get(6)?, f.get(7)?);
            if *dest != "00000000" || *mask != "00000000" {
                return None;
            }
            // Adresse écrite dans l'ordre des octets de la machine.
            let gateway = Ipv4Addr::from(u32::from_str_radix(gateway, 16).ok()?.to_ne_bytes());
            Some((metric.parse::<u32>().ok()?, gateway))
        })
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, gateway)| gateway)
        .filter(|gateway| !gateway.is_unspecified())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str =
        "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n";

    #[test]
    fn only_a_vm_cut_off_from_a_reachable_gateway_is_blocked() {
        assert!(is_blocked(Some(1), || Some(0)));
        // Hôte hors ligne ou passerelle qui ne répond pas au ping : rien à conclure.
        assert!(!is_blocked(Some(1), || Some(1)));
        assert!(!is_blocked(Some(1), || None));
        // Pas de `ping` dans la VM (127), erreur (2), SSH en échec.
        for guest in [Some(127), Some(2), None] {
            assert!(!is_blocked(guest, || Some(0)));
        }
        // VM qui sort : l'hôte n'est même pas essayé.
        assert!(!is_blocked(Some(0), || panic!("essai inutile")));
    }

    #[test]
    #[cfg(target_endian = "little")]
    fn default_gateway_takes_the_lowest_metric() {
        let routes = format!(
            "{HEADER}\
             wlp4s0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
             enp3s0\t00000000\tFE01A8C0\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
             docker0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n"
        );
        assert_eq!(
            default_gateway(&routes),
            Some(Ipv4Addr::new(192, 168, 1, 254))
        );
    }

    #[test]
    fn no_gateway_no_test() {
        assert_eq!(default_gateway(HEADER), None);
        // Route par défaut sans passerelle (VPN point à point).
        let tun = format!("{HEADER}tun0\t00000000\t00000000\t0001\t0\t0\t50\t00000000\t0\t0\t0\n");
        assert_eq!(default_gateway(&tun), None);
        // 0.0.0.0/1 d'un VPN : ce n'est pas la route par défaut.
        let half = format!("{HEADER}tun0\t00000000\t0101A8C0\t0003\t0\t0\t0\t00000080\t0\t0\t0\n");
        assert_eq!(default_gateway(&half), None);
    }
}
