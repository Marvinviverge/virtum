//! Dossiers partagés hôte ↔ VM sous libvirt : virtiofsd, lancé par Virtum (sous
//! bubblewrap pour la lecture seule quand virtiofsd n'a pas `--readonly`), SELinux. La
//! résolution, la validation et l'état des partages sont communs (`crate::mounts`).

use std::fs::OpenOptions;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

use super::access as libvirt_access;
use super::setid_filter;
use crate::mounts::{
    load_mounts_state, restrict_share_root, save_mounts_state, socket_path_for,
    validate_stored_share, ResolvedMount, MOUNTS_STATE_FILE,
};
use crate::tr;

/// Emplacements courants hors du `PATH` : `/usr/libexec` (Debian, Ubuntu, Fedora),
/// `/usr/lib/qemu` (anciens paquets Debian/Ubuntu), `/usr/lib` (Arch).
const VIRTIOFSD_CANDIDATES: &[&str] = &[
    "/usr/libexec/virtiofsd",
    "/usr/lib/qemu/virtiofsd",
    "/usr/lib/virtiofsd",
];

/// Résout le binaire `virtiofsd` (`PATH` puis chemins connus).
pub fn resolve_virtiofsd_path() -> Option<PathBuf> {
    if let Some(path) = crate::command::find_in_path("virtiofsd") {
        return Some(path);
    }
    VIRTIOFSD_CANDIDATES
        .iter()
        .map(Path::new)
        .find(|p| p.is_file())
        .map(|p| p.to_path_buf())
}

/// virtiofsd utilisable pour les dossiers partagés, vérifié avant de créer la VM.
///
/// Il faut le virtiofsd en Rust (paquet `virtiofsd`). Debian 12 et Ubuntu 22.04 n'ont que
/// l'ancien virtiofsd en C de QEMU, qui ne répond pas à `--version` et n'accepte pas les
/// options de Virtum : sans cette vérification, la VM attendrait son socket en vain.
pub fn ensure_virtiofsd_usable() -> Result<PathBuf> {
    if selinux_enforcing() {
        bail!(tr!(
            fr: "Dossiers partagés (`mounts:`) indisponibles : SELinux est en mode enforcing \
             (Fedora, RHEL…) et empêche QEMU de se connecter au virtiofsd lancé par Virtum. \
             Les VM et les labs fonctionnent : retirez `mounts:` du Virtumfile.",
            en: "Shared folders (`mounts:`) unavailable: SELinux is in enforcing mode \
             (Fedora, RHEL…) and prevents QEMU from connecting to the virtiofsd started by \
             Virtum. VMs and labs work: remove `mounts:` from the Virtumfile."
        ));
    }
    let Some(path) = resolve_virtiofsd_path() else {
        bail!(tr!(
            fr: "Dossiers partagés (`mounts:`) indisponibles : virtiofsd est absent. \
             Installez-le ({}) ; le paquet n'existe pas sur Debian 12 \
             ni Ubuntu 22.04. Sinon, retirez `mounts:` du Virtumfile.",
            en: "Shared folders (`mounts:`) unavailable: virtiofsd is missing. \
             Install it ({}); the package does not exist on Debian 12 \
             or Ubuntu 22.04. Otherwise, remove `mounts:` from the Virtumfile.",
            crate::host_packages::install_command(super::packages::VIRTIOFSD)
        ));
    };
    let works = Command::new(&path)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !works {
        bail!(tr!(
            fr: "Dossiers partagés (`mounts:`) indisponibles : {} est l'ancien virtiofsd en C \
             fourni par QEMU, incompatible. Il faut le virtiofsd en Rust (paquet virtiofsd, \
             absent de Debian 12 et d'Ubuntu 22.04). Sinon, retirez `mounts:` du Virtumfile.",
            en: "Shared folders (`mounts:`) unavailable: {} is the old C virtiofsd \
             shipped with QEMU, which is incompatible. The Rust virtiofsd is required (virtiofsd \
             package, missing from Debian 12 and Ubuntu 22.04). Otherwise, remove `mounts:` \
             from the Virtumfile.",
            path.display()
        ));
    }
    Ok(path)
}

/// SELinux en mode enforcing : QEMU, confiné (`svirt_t`), ne peut pas se connecter au
/// socket du virtiofsd que Virtum lance lui-même (vérifié sur Fedora 45).
pub fn selinux_enforcing() -> bool {
    selinux_enforce_value(
        std::fs::read_to_string("/sys/fs/selinux/enforce")
            .ok()
            .as_deref(),
    )
}

fn selinux_enforce_value(content: Option<&str>) -> bool {
    content.is_some_and(|c| c.trim() == "1")
}

fn path_is_socket(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.file_type().is_socket())
        .unwrap_or(false)
}

/// virtiofsd tourne encore (PID enregistré + socket présent).
/// Ne jamais se connecter au socket : virtiofsd s'arrête à la déconnexion du client.
fn virtiofs_daemon_alive(socket_path: &Path, pid: Option<u32>) -> bool {
    path_is_socket(socket_path) && pid.is_some_and(|p| is_our_virtiofsd(p, socket_path))
}

/// Le PID est bien un virtiofsd de l'utilisateur servant ce socket (PID réutilisé ou
/// état altéré : on ne le considère pas comme le nôtre).
fn is_our_virtiofsd(pid: u32, socket_path: &Path) -> bool {
    crate::procs::process_matches(pid, "virtiofsd", &socket_path.to_string_lossy())
}

/// Démarre virtiofsd pour chaque mount ; remplit `socket_path` et écrit `mounts-state.json`.
pub fn ensure_virtiofs_servers(instance_dir: &Path, mounts: &mut [ResolvedMount]) -> Result<()> {
    libvirt_access::prepare_instance_dir_for_virtiofs(instance_dir)?;
    for mount in mounts.iter_mut() {
        mount.socket_path = socket_path_for(instance_dir, &mount.name);
        ensure_virtiofs_socket_running(instance_dir, mount)?;
    }
    save_mounts_state(instance_dir, mounts)?;
    Ok(())
}

fn ensure_virtiofs_socket_running(instance_dir: &Path, mount: &mut ResolvedMount) -> Result<()> {
    if virtiofs_daemon_alive(&mount.socket_path, mount.virtiofsd_pid) {
        libvirt_access::prepare_virtiofs_socket(&mount.socket_path)?;
        return Ok(());
    }
    if let Some(pid) = mount.virtiofsd_pid.take() {
        stop_virtiofsd_pid(pid, &mount.socket_path);
    }
    if mount.socket_path.exists() {
        std::fs::remove_file(&mount.socket_path).with_context(|| {
            tr!(
                fr: "Socket virtiofs orphelin (démon arrêté) : {}",
                en: "Orphaned virtiofs socket (daemon stopped): {}",
                mount.socket_path.display()
            )
        })?;
    }
    validate_stored_share(mount)?;
    restrict_share_root(&mount.name, &mount.host_abs)?;
    mount.virtiofsd_pid = Some(start_virtiofsd(
        instance_dir,
        &mount.name,
        &mount.host_abs,
        &mount.socket_path,
        mount.read_only,
    )?);
    Ok(())
}

/// `virtiofsd --readonly` existe (virtiofsd ≥ 1.11).
fn virtiofsd_supports_readonly(virtiofsd: &Path) -> bool {
    crate::command::tool(virtiofsd)
        .arg("--help")
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout).contains("--readonly")
                || String::from_utf8_lossy(&o.stderr).contains("--readonly")
        })
        .unwrap_or(false)
}

/// bubblewrap, pour servir un partage en lecture seule avec un virtiofsd sans `--readonly`.
pub fn resolve_bwrap_path() -> Option<PathBuf> {
    ["/usr/bin/bwrap", "/bin/bwrap"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

/// Comment imposer la lecture seule côté hôte : option native ou bubblewrap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadOnlyBackend {
    Native,
    Bwrap(PathBuf),
}

/// Moyen d'imposer la lecture seule avec ce virtiofsd, `None` s'il n'y en a pas.
pub fn read_only_backend(virtiofsd: &Path) -> Option<ReadOnlyBackend> {
    if virtiofsd_supports_readonly(virtiofsd) {
        return Some(ReadOnlyBackend::Native);
    }
    resolve_bwrap_path()
        .filter(|bwrap| bwrap_usable(bwrap))
        .map(ReadOnlyBackend::Bwrap)
}

/// bubblewrap peut-il créer son espace de noms ? Sur Ubuntu 24.04, AppArmor restreint les
/// espaces de noms utilisateur (`kernel.apparmor_restrict_unprivileged_userns = 1`) :
/// bwrap échoue (« setting up uid map: Permission denied ») et virtiofsd ne démarre jamais.
/// Essai réel, avec les mêmes options de montage que pour virtiofsd.
fn bwrap_usable(bwrap: &Path) -> bool {
    Command::new(bwrap)
        .args(["--dev-bind", "/", "/", "--ro-bind", "/", "/", "--", "true"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Refus avant toute création si un partage en lecture seule ne peut pas l'être.
pub fn ensure_read_only_possible(virtiofsd: &Path, mount_name: &str) -> Result<()> {
    read_only_backend(virtiofsd)
        .map(|_| ())
        .with_context(|| read_only_unavailable(mount_name))
}

fn read_only_unavailable(mount_name: &str) -> String {
    tr!(
        fr: "Volume '{mount_name}' en lecture seule : ce virtiofsd n'a pas `--readonly` et \
         bubblewrap est absent ou bloqué (sur Ubuntu 24.04, AppArmor restreint les espaces de \
         noms utilisateur). Installez bubblewrap s'il manque, ou déclarez le partage en \
         écriture (`./dossier:~/chemin:rw`) : la VM pourra alors y écrire.",
        en: "Read-only volume '{mount_name}': this virtiofsd has no `--readonly` and \
         bubblewrap is missing or blocked (on Ubuntu 24.04, AppArmor restricts user \
         namespaces). Install bubblewrap if it is missing, or declare the share writable \
         (`./folder:~/path:rw`): the VM will then be able to write to it."
    )
}

/// Virtum lancé en root : capacités retirées à virtiofsd pour un partage en écriture.
/// - `fsetid` : avec elle, le noyau n'efface plus les bits setuid à l'écriture. Un fichier
///   créé avec ces bits puis rempli par l'invité deviendrait un exécutable setuid root ;
/// - `mknod` : l'invité pourrait créer un fichier de périphérique ouvrant un disque de l'hôte.
///
/// Un compte ordinaire n'a aucune des deux.
const ROOT_DROPPED_CAPS: &str = "--modcaps=-fsetid:-mknod";

fn start_virtiofsd(
    instance_dir: &Path,
    mount_name: &str,
    shared_dir: &Path,
    socket_path: &Path,
    read_only: bool,
) -> Result<u32> {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent).with_context(
            || tr!(fr: "Impossible de créer {}", en: "Cannot create {}", parent.display()),
        )?;
    }
    let shared = shared_dir.to_path_buf();
    let socket = socket_path.to_path_buf();

    let virtiofsd = resolve_virtiofsd_path().with_context(|| {
        tr!(
            fr: "virtiofsd introuvable. Installez le paquet virtiofsd ({}) \
         puis relancez `virtum doctor`.",
            en: "virtiofsd not found. Install the virtiofsd package ({}) \
         then run `virtum doctor` again.",
            crate::host_packages::install_command(super::packages::VIRTIOFSD)
        )
    })?;

    let log_path = instance_dir.join(format!("virtiofs-{mount_name}.log"));
    let log_writer = spawn_bounded_log(&log_path, VIRTIOFSD_LOG_MAX_BYTES)?;

    // Sans --sandbox=none, virtiofsd peut quitter si uidmap/newuidmap est absent.
    // --killpriv-v2 : toute écriture, chown ou troncature par l'invité efface les bits
    // setuid/setgid (et capacités) des fichiers hôte. --socket-group seulement en repli
    // sans setfacl (sinon socket 0600 + ACL libvirt-qemu).
    //
    // Lecture seule : imposée côté hôte (l'invité est root chez lui, un `mount -o ro` dans
    // la VM ne protège rien). virtiofsd ≥ 1.11 a `--readonly` ; sinon il tourne sous
    // bubblewrap, dans un espace de noms où le dossier partagé est monté en lecture seule.
    let backend = if read_only {
        Some(read_only_backend(&virtiofsd).with_context(|| read_only_unavailable(mount_name))?)
    } else {
        None
    };
    let shared_str = shared.to_str().context(tr!(
        fr: "shared-dir non UTF-8",
        en: "shared-dir is not UTF-8"
    ))?;
    let mut cmd = match &backend {
        Some(ReadOnlyBackend::Bwrap(bwrap)) => {
            let mut c = Command::new(bwrap);
            c.args(["--dev-bind", "/", "/", "--ro-bind", shared_str, shared_str])
                .arg("--")
                .arg(&virtiofsd);
            c
        }
        _ => Command::new(&virtiofsd),
    };
    if backend == Some(ReadOnlyBackend::Native) {
        cmd.arg("--readonly");
    }
    cmd.args([
        "--sandbox=none",
        "--socket-path",
        socket.to_str().context(tr!(
            fr: "socket path non UTF-8",
            en: "socket path is not UTF-8"
        ))?,
        "--shared-dir",
        shared_str,
        "--killpriv-v2",
        "--cache=auto",
    ]);
    if !read_only && crate::fsutil::current_uid() == 0 {
        cmd.arg(ROOT_DROPPED_CAPS);
    }
    if let Some(group) = libvirt_access::virtiofs_socket_group() {
        cmd.args(["--socket-group", group]);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log_writer));
    // Écriture : l'invité ne doit pas pouvoir poser d'exécutable setuid au nom de
    // l'utilisateur. Inutile en lecture seule, où l'hôte refuse déjà tout `chmod`.
    let setid_filter = if read_only {
        None
    } else {
        Some(setid_filter::program().context(tr!(
            fr: "Filtre seccomp indisponible sur cette architecture : partage en écriture refusé",
            en: "seccomp filter unavailable on this architecture: writable share refused"
        ))?)
    };
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            if let Some(filter) = &setid_filter {
                setid_filter::install(filter)?;
            }
            Ok(())
        });
    }
    let child = cmd.spawn().with_context(|| {
        tr!(
            fr: "Impossible de démarrer virtiofsd pour {} → {}. \
                 Lancez `virtum doctor` (paquet virtiofsd).",
            en: "Cannot start virtiofsd for {} → {}. \
                 Run `virtum doctor` (virtiofsd package).",
            shared.display(),
            socket.display()
        )
    })?;

    let daemon_pid = child.id();
    // Ne garder aucune copie du bout écrivain du journal : le relais doit voir la fin de
    // fichier quand virtiofsd s'arrête.
    drop(cmd);

    // Attendre que le socket soit prêt et que le démon reste vivant
    for _ in 0..50 {
        if !daemon_running(daemon_pid) {
            let log_hint = instance_dir.join(format!("virtiofs-{mount_name}.log"));
            bail!(tr!(
                fr: "virtiofsd s'est arrêté tout de suite pour le volume '{mount_name}'. \
                 Consultez {} (souvent sandbox/uidmap ; Virtum utilise --sandbox=none).",
                en: "virtiofsd stopped immediately for volume '{mount_name}'. \
                 Check {} (often sandbox/uidmap; Virtum uses --sandbox=none).",
                log_hint.display()
            ));
        }
        if path_is_socket(&socket) && daemon_running(daemon_pid) {
            libvirt_access::prepare_virtiofs_socket(&socket)?;
            // Sous bubblewrap, on suit le virtiofsd lui-même (son enfant) : c'est lui que
            // l'état reconnaît et arrête ; bwrap se termine avec lui.
            if matches!(backend, Some(ReadOnlyBackend::Bwrap(_))) {
                let needle = socket.to_string_lossy();
                if let Some(pid) = crate::procs::find_matching("virtiofsd", &needle)
                    .into_iter()
                    .find(|p| *p != daemon_pid)
                {
                    return Ok(pid);
                }
                bail!(tr!(
                    fr: "virtiofsd introuvable sous bubblewrap pour le volume '{mount_name}' ({}).",
                    en: "virtiofsd not found under bubblewrap for volume '{mount_name}' ({}).",
                    socket.display()
                ));
            }
            return Ok(daemon_pid);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let log_path = instance_dir.join(format!("virtiofs-{mount_name}.log"));
    // Le dossier de l'instance (et ce journal) est supprimé au nettoyage de la VM ratée :
    // la fin du journal est recopiée dans le message.
    match log_tail(&log_path, VIRTIOFSD_LOG_LINES) {
        Some(tail) => bail!(tr!(
            fr: "Timeout en attendant le socket virtiofsd {}. Fin du journal de virtiofsd :\n{tail}",
            en: "Timed out waiting for the virtiofsd socket {}. End of the virtiofsd log:\n{tail}",
            socket.display()
        )),
        None => bail!(tr!(
            fr: "Timeout en attendant le socket virtiofsd {}, sans message de virtiofsd. \
             Vérifiez `virtum doctor` et `ps aux | grep virtiofsd`.",
            en: "Timed out waiting for the virtiofsd socket {}, with no message from virtiofsd. \
             Check `virtum doctor` and `ps aux | grep virtiofsd`.",
            socket.display()
        )),
    }
}

/// Nombre de lignes du journal de virtiofsd recopiées dans un message d'erreur.
const VIRTIOFSD_LOG_LINES: usize = 12;

/// Taille maximale du journal de virtiofsd. virtiofsd 1.10 (Ubuntu 24.04) écrit deux lignes
/// d'erreur par requête FUSE quand il ne tourne pas en root : sans plafond, un invité qui crée
/// des fichiers dans un partage remplirait le disque de la racine d'état.
const VIRTIOFSD_LOG_MAX_BYTES: u64 = 1024 * 1024;

/// Ouvre le journal (vidé à chaque démarrage, sans suivre de lien) et lance un relais détaché
/// qui y recopie au plus `max` octets reçus sur un tube, puis continue de lire sans écrire :
/// virtiofsd n'est jamais bloqué sur un tube plein et le journal ne dépasse jamais `max`.
/// Le relais s'arrête quand le dernier écrivain (virtiofsd) ferme le tube. Renvoie le bout
/// écrivain, à donner comme stderr à virtiofsd.
fn spawn_bounded_log(log_path: &Path, max: u64) -> Result<std::io::PipeWriter> {
    let log_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(log_path)
        .with_context(
            || tr!(fr: "Impossible d'ouvrir {}", en: "Cannot open {}", log_path.display()),
        )?;
    let (reader, writer) = std::io::pipe().context(tr!(
        fr: "Impossible de créer le tube du journal de virtiofsd",
        en: "Cannot create the virtiofsd log pipe"
    ))?;
    // Script constant ; la seule valeur (le plafond) passe en paramètre positionnel.
    let mut relay = Command::new("sh");
    relay
        .args(["-c", "head -c \"$1\"; exec cat >/dev/null", "sh"])
        .arg(max.to_string())
        .stdin(Stdio::from(reader))
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::null());
    unsafe {
        relay.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    relay.spawn().context(tr!(
        fr: "Impossible de lancer le relais du journal de virtiofsd (sh, head, cat)",
        en: "Cannot start the virtiofsd log relay (sh, head, cat)"
    ))?;
    Ok(writer)
}

/// Dernières lignes non vides d'un journal (au plus 8 Kio lus en fin de fichier), indentées,
/// caractères de contrôle neutralisés. `None` si le fichier est absent ou vide.
fn log_tail(path: &Path, lines: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(8192))).ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let text = crate::output::sanitize_terminal(&String::from_utf8_lossy(&buf));
    let kept: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = kept.len().saturating_sub(lines);
    let tail: Vec<String> = kept[start..].iter().map(|l| format!("  {l}")).collect();
    (!tail.is_empty()).then(|| tail.join("\n"))
}

fn daemon_running(pid: u32) -> bool {
    crate::procs::alive(pid)
}

/// Arrête un virtiofsd seulement s'il s'agit bien du nôtre (même utilisateur, même socket).
fn stop_virtiofsd_pid(pid: u32, socket_path: &Path) -> bool {
    crate::procs::signal_if_matches(
        pid,
        libc::SIGTERM,
        "virtiofsd",
        &socket_path.to_string_lossy(),
    )
}

/// Arrête les virtiofsd et supprime sockets / état (destroy / cleanup).
pub fn teardown_virtiofs(instance_dir: &Path) {
    let mounts = load_mounts_state(instance_dir).unwrap_or_default();
    for mount in &mounts {
        if let Some(pid) = mount.virtiofsd_pid {
            stop_virtiofsd_pid(pid, &mount.socket_path);
        }
        let _ = std::fs::remove_file(socket_path_for(instance_dir, &mount.name));
    }
    let state = instance_dir.join(MOUNTS_STATE_FILE);
    let _ = std::fs::remove_file(state);
    // virtiofsd restants de cette instance (état perdu) : uniquement les nôtres, servant
    // un socket de ce répertoire (pas de regex `pkill -f` construite depuis un chemin).
    let needle = format!("{}/virtiofs-", instance_dir.display());
    for pid in crate::procs::find_matching("virtiofsd", &needle) {
        crate::procs::signal_if_matches(pid, libc::SIGTERM, "virtiofsd", &needle);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn log_tail_keeps_the_last_lines_without_control_characters() {
        let dir = crate::test_env::private_temp_dir("logtail");
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("virtiofs-src.log");
        assert_eq!(log_tail(&log, 3), None);
        std::fs::write(&log, "").unwrap();
        assert_eq!(log_tail(&log, 3), None);
        std::fs::write(&log, "a\n\nb\nc\x1b[31m rouge\x1b[0m\nd\n").unwrap();
        // Les séquences de terminal restent visibles, neutralisées (sanitize_terminal).
        assert_eq!(
            log_tail(&log, 3).unwrap(),
            "  b\n  c\\u{1b}[31m rouge\\u{1b}[0m\n  d"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Audit : le journal de virtiofsd est vidé au démarrage et plafonné ; au-delà du
    /// plafond le relais continue de lire, donc virtiofsd n'est jamais bloqué.
    #[test]
    fn virtiofsd_log_is_truncated_and_capped_while_the_pipe_keeps_draining() {
        use std::io::Write;
        let dir = crate::test_env::private_temp_dir("virtiofs-log");
        let log = dir.join("virtiofs-src.log");
        fs::write(&log, vec![b'x'; 4096]).unwrap();
        let max = 64 * 1024;
        let mut writer = spawn_bounded_log(&log, max).unwrap();
        // Bien plus que le plafond et que la capacité d'un tube (64 Kio) : sans relais qui
        // continue de lire, cette écriture bloquerait.
        let line = b"ERROR virtiofsd::passthrough::credentials failed to change uid back to root\n";
        for _ in 0..20_000 {
            writer.write_all(line).unwrap();
        }
        drop(writer);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while fs::metadata(&log).unwrap().len() < max && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
        let content = fs::read(&log).unwrap();
        assert_eq!(content.len() as u64, max);
        assert!(
            content.starts_with(b"ERROR virtiofsd"),
            "ancien contenu non vidé"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Le journal n'est jamais ouvert à travers un lien symbolique.
    #[test]
    fn virtiofsd_log_refuses_a_symlink() {
        let dir = crate::test_env::private_temp_dir("virtiofs-log-link");
        let target = dir.join("target");
        fs::write(&target, b"keep").unwrap();
        let log = dir.join("virtiofs-src.log");
        std::os::unix::fs::symlink(&target, &log).unwrap();
        assert!(spawn_bounded_log(&log, 1024).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn selinux_enforce_value_reads_sysfs_content() {
        assert!(selinux_enforce_value(Some("1")));
        assert!(selinux_enforce_value(Some("1\n")));
        assert!(!selinux_enforce_value(Some("0")));
        assert!(!selinux_enforce_value(None));
    }

    /// Le partage en lecture seule est imposé côté hôte : l'écriture échoue sous bubblewrap.
    #[test]
    fn bwrap_read_only_bind_blocks_writes() {
        let Some(bwrap) = resolve_bwrap_path() else {
            return;
        };
        let d = crate::test_env::private_temp_dir("mount-ro-bind")
            .canonicalize()
            .unwrap();
        let share = d.join("share");
        fs::create_dir_all(&share).unwrap();
        let s = share.to_str().unwrap();
        if bwrap_unusable(&bwrap) {
            let _ = fs::remove_dir_all(d);
            return; // espaces de noms refusés sur cette machine
        }
        let wrote = Command::new(&bwrap)
            .args(["--dev-bind", "/", "/", "--ro-bind", s, s, "--", "sh", "-c"])
            .arg(format!("echo x > {s}/f"))
            .status()
            .unwrap();
        assert!(!wrote.success());
        assert!(!share.join("f").exists());
        let _ = fs::remove_dir_all(d);
    }

    fn bwrap_unusable(bwrap: &Path) -> bool {
        !Command::new(bwrap)
            .args(["--dev-bind", "/", "/", "true"])
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn resolve_virtiofsd_finds_libexec_on_debian() {
        let path = resolve_virtiofsd_path();
        if std::path::Path::new("/usr/libexec/virtiofsd").is_file() {
            assert_eq!(path.as_deref(), Some(Path::new("/usr/libexec/virtiofsd")));
        }
    }
}
