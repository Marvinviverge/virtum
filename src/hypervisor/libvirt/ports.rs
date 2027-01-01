//! Redirections de ports du moteur libvirt : processus `socat` détachés, qui survivent à
//! la fin de `virtum up`. Les types et contrôles communs sont dans `crate::port_forward`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::bridge_network;
use crate::port_forward::{ensure_ports_available, listen_bind_address, PortBind, PortForward};
use crate::tr;

const FORWARD_PID_FILE: &str = "port-forwards.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ForwardPid {
    host_port: u16,
    guest_port: u16,
    bind: PortBind,
    pid: u32,
}

fn pid_file(instance_dir: &Path) -> PathBuf {
    instance_dir.join(FORWARD_PID_FILE)
}

fn ensure_socat() -> Result<()> {
    if crate::command::command_exists("socat") {
        return Ok(());
    }
    bail!(tr!(
        fr: "socat est requis pour le mapping de ports (`ports:` dans le Virtumfile). \
         Installez-le : {}",
        en: "socat is required for port mapping (`ports:` in the Virtumfile). \
         Install it: {}",
        crate::host_packages::install_command(super::packages::SOCAT)
    ));
}

/// Démarre les redirections TCP (processus `socat` détachés).
pub fn start_instance_proxies(
    instance_dir: &Path,
    guest_ip: &str,
    forwards: &[PortForward],
    bind: PortBind,
) -> Result<()> {
    stop_instance_proxies(instance_dir);
    if forwards.is_empty() {
        return Ok(());
    }
    ensure_socat()?;
    ensure_ports_available(forwards, bind)?;

    if bind == PortBind::Lan {
        if let Some(ip) = bridge_network::host_primary_ipv4() {
            crate::verr!(
                fr: "Ports exposés sur le LAN (écoute 0.0.0.0) — IP hôte typique : {ip}",
                en: "Ports exposed on the LAN (listening on 0.0.0.0) — typical host IP: {ip}"
            );
        } else {
            crate::verr!(
                fr: "Ports exposés sur le LAN (0.0.0.0) ; impossible de détecter l'IP hôte (ip route).",
                en: "Ports exposed on the LAN (0.0.0.0); cannot detect the host IP (ip route)."
            );
        }
        crate::verr!(
            fr: "Si un pare-feu bloque l'accès (ufw), autorisez le port ou testez depuis le même réseau.",
            en: "If a firewall blocks access (ufw), allow the port or test from the same network."
        );
    }

    let mut records = Vec::new();
    for &pf in forwards {
        let pid = spawn_socat_forward(guest_ip, pf, bind)?;
        records.push(ForwardPid {
            host_port: pf.host_port,
            guest_port: pf.guest_port,
            bind,
            pid,
        });
    }

    let path = pid_file(instance_dir);
    let content = serde_json::to_string_pretty(&records)
        .context(tr!(fr: "sérialisation port-forwards", en: "serializing port forwards"))?;
    crate::fsutil::write_atomic(&path, format!("{content}\n").as_bytes(), 0o644)?;
    Ok(())
}

/// Version de socat (`socat -V`), ex. `(1, 8)`.
fn socat_version() -> Option<(u32, u32)> {
    let output = crate::command::tool("socat").arg("-V").output().ok()?;
    parse_socat_version(&String::from_utf8_lossy(&output.stdout))
}

fn parse_socat_version(text: &str) -> Option<(u32, u32)> {
    let rest = text
        .lines()
        .find_map(|l| l.trim().strip_prefix("socat version "))?;
    let mut parts = rest.split(|c: char| !c.is_ascii_digit());
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

/// `ACCEPT-FD` (socket d'écoute transmis par Virtum) existe depuis socat 1.8.
fn socat_accepts_fd(version: Option<(u32, u32)>) -> bool {
    version.is_some_and(|v| v >= (1, 8))
}

/// Lance socat pour une redirection de port.
///
/// Avec socat ≥ 1.8, Virtum lie lui-même le port (`TcpListener`) puis transmet le socket à
/// socat (`ACCEPT-FD:3`) : le port n'est jamais libre entre la vérification et l'écoute.
/// Avec un socat plus ancien (Debian 12, Ubuntu 22.04), socat lie le port lui-même
/// (`TCP-LISTEN`) : un autre utilisateur local qui prendrait le port dans l'intervalle
/// empêche socat de démarrer, ce qui fait échouer la commande (refus de service possible,
/// pas de détournement). Dans les deux cas, socat qui s'arrête tout de suite fait échouer
/// la commande au lieu d'annoncer une redirection morte.
fn spawn_socat_forward(guest_ip: &str, pf: PortForward, bind: PortBind) -> Result<u32> {
    use std::net::TcpListener;
    use std::os::fd::AsRawFd;
    use std::os::unix::process::CommandExt;

    let listen_addr = listen_bind_address(bind);
    let listener = TcpListener::bind((listen_addr, pf.host_port)).with_context(|| {
        tr!(
            fr: "Le port hôte {} est déjà utilisé sur {listen_addr}. \
             Choisissez un autre port dans le Virtumfile ou arrêtez le processus qui l'occupe.",
            en: "Host port {} is already in use on {listen_addr}. \
             Choose another port in the Virtumfile or stop the process using it.",
            pf.host_port
        )
    })?;
    let accept_fd = socat_accepts_fd(socat_version());
    let mut cmd = Command::new("socat");
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if !accept_fd {
        // socat < 1.8 : il lie le port lui-même ; Virtum libère le sien juste avant.
        drop(listener);
        cmd.args(socat_args(listen_addr, pf, guest_ip, false));
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let child = cmd.spawn().with_context(|| {
            tr!(
                fr: "Impossible de lancer socat pour {listen_addr}:{} → {guest_ip}:{}",
                en: "Cannot start socat for {listen_addr}:{} → {guest_ip}:{}",
                pf.host_port,
                pf.guest_port
            )
        })?;
        return confirm_socat_started(child, listen_addr, guest_ip, pf);
    }
    let fd = listener.as_raw_fd();
    cmd.args(socat_args(listen_addr, pf, guest_ip, true));
    unsafe {
        cmd.pre_exec(move || {
            // Le socket devient le descripteur 3 de socat, sans FD_CLOEXEC.
            if fd == SOCAT_LISTEN_FD {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(fd, SOCAT_LISTEN_FD) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd.spawn().with_context(|| {
        tr!(
            fr: "Impossible de lancer socat pour {listen_addr}:{} → {guest_ip}:{}",
            en: "Cannot start socat for {listen_addr}:{} → {guest_ip}:{}",
            pf.host_port,
            pf.guest_port
        )
    })?;
    // socat détient maintenant le socket ; Virtum peut fermer sa copie.
    drop(listener);
    confirm_socat_started(child, listen_addr, guest_ip, pf)
}

/// Nombre maximal de connexions relayées à la fois par une redirection. socat crée un
/// processus par connexion : sans plafond, des clients non fiables (autre compte local sur
/// 127.0.0.1, machines du LAN avec `bind: lan`) épuiseraient les processus et la mémoire
/// de l'utilisateur.
const SOCAT_MAX_CHILDREN: u32 = 64;
/// Délai de connexion vers l'invité pour chaque connexion relayée.
const SOCAT_CONNECT_TIMEOUT_SECS: u32 = 10;

/// Arguments de socat pour une redirection : adresse d'écoute (socket transmis par Virtum,
/// ou port lié par socat) avec plafond de connexions, puis cible dans l'invité.
fn socat_args(listen_addr: &str, pf: PortForward, guest_ip: &str, accept_fd: bool) -> [String; 2] {
    let listen = if accept_fd {
        format!("ACCEPT-FD:{SOCAT_LISTEN_FD},fork,max-children={SOCAT_MAX_CHILDREN}")
    } else {
        format!(
            "TCP-LISTEN:{},bind={listen_addr},reuseaddr,fork,max-children={SOCAT_MAX_CHILDREN}",
            pf.host_port
        )
    };
    let target = format!(
        "TCP:{guest_ip}:{},connect-timeout={SOCAT_CONNECT_TIMEOUT_SECS}",
        pf.guest_port
    );
    [listen, target]
}

/// socat encore en vie après un court délai : la redirection écoute.
fn confirm_socat_started(
    mut child: std::process::Child,
    listen_addr: &str,
    guest_ip: &str,
    pf: PortForward,
) -> Result<u32> {
    let deadline = std::time::Instant::now() + SOCAT_STARTUP_CHECK;
    while std::time::Instant::now() < deadline {
        if let Some(status) = child
            .try_wait()
            .context(tr!(fr: "Impossible de suivre socat", en: "Cannot monitor socat"))?
        {
            bail!(tr!(
                fr: "socat s'est arrêté au démarrage ({status}) pour {listen_addr}:{} → {guest_ip}:{}. \
                 Le port a peut-être été pris entre-temps ; vérifiez-le (ss -ltnp) et relancez.",
                en: "socat stopped at startup ({status}) for {listen_addr}:{} → {guest_ip}:{}. \
                 The port may have been taken in the meantime; check it (ss -ltnp) and retry.",
                pf.host_port,
                pf.guest_port
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Ok(child.id())
}

/// Descripteur sur lequel socat reçoit le socket d'écoute.
const SOCAT_LISTEN_FD: i32 = 3;
/// Délai pendant lequel un arrêt immédiat de socat est détecté.
const SOCAT_STARTUP_CHECK: std::time::Duration = std::time::Duration::from_millis(250);

/// Arrête les processus socat enregistrés pour cette instance.
///
/// Un PID n'est signalé que s'il s'agit bien d'un socat de l'utilisateur courant vers le
/// port invité enregistré (PID réutilisé ou fichier altéré : ignoré).
pub fn stop_instance_proxies(instance_dir: &Path) {
    let path = pid_file(instance_dir);
    if let Ok(Some(content)) = crate::fsutil::read_owned(&path) {
        if let Ok(records) = serde_json::from_str::<Vec<ForwardPid>>(&content) {
            for record in records {
                let needle = format!(":{}", record.guest_port);
                if crate::procs::signal_if_matches(record.pid, libc::SIGTERM, "socat", &needle) {
                    // socat a été lancé avec setsid : son groupe porte son PID et contient
                    // les relais en cours (un processus par connexion), arrêtés avec lui.
                    unsafe {
                        libc::kill(-(record.pid as i32), libc::SIGTERM);
                    }
                    wait_for_exit(record.pid);
                }
            }
        }
    }
    let _ = std::fs::remove_file(&path);
}

/// Attend brièvement la fin d'un socat signalé (le port est libéré pour la relance).
fn wait_for_exit(pid: u32) {
    for _ in 0..50 {
        if !crate::procs::alive(pid) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Audit run-5 : chaque redirection plafonne ses connexions simultanées et borne la
    /// connexion vers l'invité.
    #[test]
    fn socat_args_bound_children_and_connect_time() {
        let pf = PortForward {
            host_port: 8080,
            guest_port: 80,
        };
        for accept_fd in [true, false] {
            let [listen, target] = socat_args("127.0.0.1", pf, "10.0.0.5", accept_fd);
            assert!(listen.contains(",fork,max-children=64"), "{listen}");
            assert_eq!(target, "TCP:10.0.0.5:80,connect-timeout=10");
        }
    }

    fn socat_installed() -> bool {
        Command::new("socat").arg("-V").output().is_ok()
    }

    /// Audit : le port n'est jamais libre entre la vérification et l'écoute de socat, et
    /// un port déjà pris fait échouer le lancement au lieu d'annoncer une redirection morte.
    #[test]
    fn socat_inherits_bound_port_and_refuses_taken_port() {
        if !socat_installed() {
            return;
        }
        let forward = |host_port| PortForward {
            host_port,
            guest_port: 9,
        };
        // Un port libre peut être repris avant socat : par un autre test, ou par un processus
        // qu'il lance et qui hérite un instant du socket. On en essaie alors un autre.
        let mut attempts = 0;
        let (port, pid) = loop {
            let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = probe.local_addr().unwrap().port();
            drop(probe);
            match spawn_socat_forward("127.0.0.1", forward(port), PortBind::Local) {
                Ok(pid) => break (port, pid),
                Err(e) if attempts == 10 => panic!("socat ne démarre sur aucun port : {e:#}"),
                Err(_) => attempts += 1,
            }
        };
        // Le port est tenu par socat : un autre bind échoue.
        assert!(std::net::TcpListener::bind(("127.0.0.1", port)).is_err());
        assert!(crate::procs::process_matches(pid, "socat", ":9"));
        assert!(crate::procs::signal_if_matches(
            pid,
            libc::SIGTERM,
            "socat",
            ":9"
        ));
        wait_for_exit(pid);

        let squatter = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = squatter.local_addr().unwrap().port();
        assert!(spawn_socat_forward("127.0.0.1", forward(taken), PortBind::Local).is_err());
        drop(squatter);
    }

    #[test]
    fn socat_version_selects_accept_fd_or_tcp_listen() {
        let debian12 = "socat by Gerhard Rieger and contributors - see www.dest-unreach.org\n\
                        socat version 1.7.4.4 on 06 Nov 2022 08:15:51\n";
        let ubuntu2404 = "socat version 1.8.0.0 on 03 Jul 2026 12:45:49\n";
        assert_eq!(parse_socat_version(debian12), Some((1, 7)));
        assert_eq!(parse_socat_version(ubuntu2404), Some((1, 8)));
        assert_eq!(parse_socat_version("autre chose"), None);
        assert!(!socat_accepts_fd(Some((1, 7))));
        assert!(socat_accepts_fd(Some((1, 8))));
        assert!(socat_accepts_fd(Some((2, 0))));
        // Version illisible : repli TCP-LISTEN, qui fonctionne avec tout socat.
        assert!(!socat_accepts_fd(None));
    }
}
