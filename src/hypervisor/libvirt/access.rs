//! Permissions pour que QEMU système (voir [`QEMU_USERS`]) lise les disques Virtum.

use std::fs::{self, Permissions};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::sync::OnceLock;

use anyhow::{Context, Result};

use crate::command::{path_arg, run_command};
use crate::config::{self, VirtumPaths};
use crate::tr;

pub const LIBVIRT_GROUP: &str = "libvirt";
/// Groupe partagé par l'utilisateur Virtum et QEMU (sockets virtiofs).
pub const KVM_GROUP: &str = "kvm";
/// Compte sous lequel libvirt lance QEMU : `libvirt-qemu` sur Debian, Ubuntu et Arch, `qemu`
/// sur Fedora, RHEL et openSUSE.
const QEMU_USERS: [&str; 2] = ["libvirt-qemu", "qemu"];
/// Image de base partagée : lisible par tous, modifiable par personne.
const BASE_IMAGE_MODE: u32 = 0o444;
/// Disque et ISO cloud-init d'une VM : propriétaire et groupe `libvirt`, rien pour les
/// « autres ». L'ISO contient la clé privée d'hôte de l'invité et le disque ses données ;
/// QEMU y accède par l'ACL à son nom ou par la réattribution dynamique de libvirt
/// (`dynamic_ownership`), jamais par les bits « autres ».
const DATA_FILE_MODE: u32 = 0o660;

/// Prépare arborescence + disques avant `virsh start` (réseau `default`, QEMU système).
pub fn prepare_storage_for_system_qemu(
    paths: &VirtumPaths,
    base_image: &Path,
    instance_dir: &Path,
    disk_path: &Path,
    iso_path: &Path,
) -> Result<()> {
    if config::uses_var_lib_storage() {
        prepare_var_lib_storage(paths, base_image, instance_dir, disk_path, iso_path)
    } else {
        prepare_home_storage(paths, base_image, instance_dir, disk_path, iso_path)
    }
}

/// Message d'aide si `virsh start` échoue sur Permission denied.
pub fn permission_denied_hint(paths: &VirtumPaths) -> String {
    if config::uses_var_lib_storage() {
        return tr!(
            fr: "QEMU système ne peut pas accéder aux fichiers ou sockets virtiofs sous {}.\n\
             Sur Ubuntu/Debian, AppArmor bloque souvent les sockets virtiofsd externes :\n\
               sudo {}\n\
             Puis vérifiez les groupes libvirt et kvm (virtum doctor). Si besoin :\n\
               sudo chown -R \"$USER:libvirt\" {}\n\
               sudo chgrp -R kvm {}/instances\n\
             Relancez ensuite virtum up.",
            en: "System QEMU cannot access the files or virtiofs sockets under {}.\n\
             On Ubuntu/Debian, AppArmor often blocks external virtiofsd sockets:\n\
               sudo {}\n\
             Then check the libvirt and kvm groups (virtum doctor). If needed:\n\
               sudo chown -R \"$USER:libvirt\" {}\n\
               sudo chgrp -R kvm {}/instances\n\
             Then run virtum up again.",
            paths.root.display(),
            crate::command::host_script_hint("setup-apparmor-virtiofs.sh"),
            paths.root.display(),
            paths.root.display()
        );
    }

    tr!(
        fr: "QEMU système ne peut pas lire les disques sous {} (AppArmor bloque souvent $HOME).\n\
         Solution recommandée (une fois) :\n\
           sudo {}\n\
         Puis relancez virtum run (stockage dans /var/lib/virtum).\n\
         Alternative : setfacl sur $HOME + chown de l'image — voir README.",
        en: "System QEMU cannot read the disks under {} (AppArmor often blocks $HOME).\n\
         Recommended fix (once):\n\
           sudo {}\n\
         Then run virtum run again (storage in /var/lib/virtum).\n\
         Alternative: setfacl on $HOME + chown of the image — see README.",
        paths.root.display(),
        crate::command::host_script_hint("setup-var-lib.sh")
    )
}

fn prepare_var_lib_storage(
    paths: &VirtumPaths,
    base_image: &Path,
    instance_dir: &Path,
    disk_path: &Path,
    iso_path: &Path,
) -> Result<()> {
    for dir in [&paths.root, &paths.images, &paths.instances] {
        set_libvirt_group_readable(dir, true)?;
    }
    for file in [base_image, disk_path, iso_path] {
        set_libvirt_group_readable(file, false)?;
    }
    keep_user_access(disk_path)?;
    set_base_image_read_only(base_image)?;
    // Ne pas passer instance_dir en groupe « libvirt » : QEMU n'y est pas.
    if config::uses_var_lib_storage() {
        ensure_qemu_can_traverse(&paths.root)?;
        ensure_qemu_can_traverse(&paths.instances)?;
    }
    prepare_instance_dir_for_virtiofs(instance_dir)?;
    refresh_virtiofs_sockets_in_dir(instance_dir)?;
    Ok(())
}

/// Réapplique kvm + ACL sur les sockets après d'autres chmod/chgrp.
pub fn refresh_virtiofs_sockets_in_dir(instance_dir: &Path) -> Result<()> {
    prepare_instance_dir_for_virtiofs(instance_dir)?;
    let Ok(entries) = std::fs::read_dir(instance_dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path_is_socket(&path) {
            prepare_virtiofs_socket(&path)?;
        }
    }
    Ok(())
}

fn prepare_home_storage(
    paths: &VirtumPaths,
    base_image: &Path,
    instance_dir: &Path,
    disk_path: &Path,
    iso_path: &Path,
) -> Result<()> {
    let home = paths.root.parent().context(
        tr!(fr: "~/.virtum sans répertoire parent", en: "~/.virtum has no parent directory"),
    )?;

    // Avec setfacl, l'ACL nominative suffit : pas de o+x sur $HOME (sinon tout compte
    // local pourrait traverser $HOME et atteindre les dossiers partagés). Sans setfacl,
    // seul o+x permet à QEMU d'atteindre les disques.
    if acl_user().is_none() {
        for dir in [
            home,
            &paths.root,
            &paths.images,
            &paths.instances,
            instance_dir,
        ] {
            ensure_others_traverse(dir)?;
        }
    }

    grant_qemu_traverse_acl(home)?;
    grant_qemu_acl(&paths.root, true)?;
    grant_qemu_acl(&paths.images, true)?;
    grant_qemu_acl(&paths.instances, true)?;
    grant_qemu_acl(instance_dir, true)?;
    set_default_qemu_acl(&paths.images)?;
    set_default_qemu_acl(&paths.instances)?;
    set_default_qemu_acl(instance_dir)?;

    for file in [base_image, disk_path, iso_path] {
        prepare_data_file_for_qemu(file)?;
    }
    keep_user_access(disk_path)?;
    set_base_image_read_only(base_image)
}

fn prepare_data_file_for_qemu(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let meta = fs::metadata(path).with_context(|| {
        tr!(
            fr: "Impossible de lire les métadonnées de {}",
            en: "Cannot read the metadata of {}",
            path.display(),
        )
    })?;
    let current_uid = unsafe { libc::getuid() };

    if meta.uid() != current_uid {
        anyhow::bail!(tr!(
            fr: "Le fichier {} appartient à uid {} (souvent le compte de QEMU après un run libvirt). \
             Repassez-le sous votre utilisateur :\n\
               sudo chown \"$USER:{LIBVIRT_GROUP}\" {}\n\
               chmod 660 {}\n\
             Ou migrez vers /var/lib/virtum : sudo ./scripts/setup-var-lib.sh",
            en: "The file {} belongs to uid {} (often the QEMU account after a libvirt run). \
             Give it back to your user:\n\
               sudo chown \"$USER:{LIBVIRT_GROUP}\" {}\n\
               chmod 660 {}\n\
             Or migrate to /var/lib/virtum: sudo ./scripts/setup-var-lib.sh",
            path.display(),
            meta.uid(),
            path.display(),
            path.display()
        ));
    }

    let _ = grant_qemu_acl(path, false);
    set_group_access(path, LIBVIRT_GROUP, false, false)
}

fn set_libvirt_group_readable(path: &Path, is_dir: bool) -> Result<()> {
    set_group_access(path, LIBVIRT_GROUP, is_dir, false)
}

fn set_group_access(path: &Path, group: &str, is_dir: bool, is_socket: bool) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let meta = fs::metadata(path).with_context(|| {
        tr!(
            fr: "Impossible de lire les métadonnées de {}",
            en: "Cannot read the metadata of {}",
            path.display(),
        )
    })?;
    let current_uid = unsafe { libc::getuid() };

    if meta.uid() != current_uid {
        return Ok(());
    }

    // Rien à changer : ne pas toucher au fichier (un chgrp/chmod modifie le ctime, utilisé
    // pour savoir si une image de base doit être revérifiée).
    let mode = group_access_mode(is_dir, is_socket);
    let current_mode = meta.permissions().mode() & 0o7777;
    // Une image de base déjà en lecture seule (0444) le reste.
    let mode_ok =
        current_mode == mode || (!is_dir && !is_socket && current_mode == BASE_IMAGE_MODE);
    if group_gid(group) == Some(meta.gid()) && mode_ok {
        return Ok(());
    }

    run_command("chgrp", &[group, path_arg(path)?]).with_context(|| {
        tr!(
            fr: "chgrp {group} a échoué sur {}. \
             Ajoutez-vous aux groupes libvirt et kvm (virtum doctor).",
            en: "chgrp {group} failed on {}. \
             Add yourself to the libvirt and kvm groups (virtum doctor).",
            path.display()
        )
    })?;

    // Répertoires partagés (racine, images, instances) : sticky bit (cf. `mode` ci-dessus),
    // pour qu'un membre du groupe ne puisse ni renommer ni supprimer les fichiers de
    // l'utilisateur Virtum.
    let mut perms = meta.permissions();
    perms.set_mode(mode);
    fs::set_permissions(path, perms).with_context(|| {
        tr!(
            fr: "Impossible de chmod {mode:o} sur {}",
            en: "Cannot chmod {mode:o} {}",
            path.display(),
        )
    })?;
    Ok(())
}

/// Mode visé par [`set_group_access`]. Les répertoires partagés (racine, images, instances)
/// gardent la traversée pour tous ; un fichier ou un socket n'est jamais ouvert aux
/// « autres ».
fn group_access_mode(is_dir: bool, is_socket: bool) -> u32 {
    if is_dir {
        0o1775
    } else if is_socket {
        0o660
    } else {
        DATA_FILE_MODE
    }
}

/// Gid d'un groupe système (`getgrnam`).
fn group_gid(name: &str) -> Option<u32> {
    let c = std::ffi::CString::new(name).ok()?;
    let gr = unsafe { libc::getgrnam(c.as_ptr()) };
    if gr.is_null() {
        None
    } else {
        Some(unsafe { (*gr).gr_gid })
    }
}

fn grant_qemu_acl(path: &Path, is_dir: bool) -> Result<()> {
    let Some(user) = acl_user() else {
        return Ok(());
    };
    let spec = if is_dir {
        format!("u:{user}:rx")
    } else {
        format!("u:{user}:r")
    };
    run_command("setfacl", &["-m", &spec, path_arg(path)?]).with_context(|| {
        tr!(
            fr: "setfacl {spec} a échoué sur {}. \
             {user} doit traverser ce chemin pour virtiofs.",
            en: "setfacl {spec} failed on {}. \
             {user} must traverse this path for virtiofs.",
            path.display()
        )
    })?;
    Ok(())
}

/// ACL traversée seule (`x`) : QEMU atteint les chemins sans lister le répertoire.
fn grant_qemu_traverse_acl(path: &Path) -> Result<()> {
    let Some(user) = acl_user() else {
        return Ok(());
    };
    let spec = format!("u:{user}:x");
    run_command("setfacl", &["-m", &spec, path_arg(path)?]).with_context(|| {
        tr!(
            fr: "setfacl {spec} a échoué sur {}.",
            en: "setfacl {spec} failed on {}.",
            path.display(),
        )
    })?;
    Ok(())
}

/// ACL lecture+écriture sur un socket vhost-user (connexion QEMU).
fn grant_qemu_socket_acl(path: &Path) -> Result<()> {
    let Some(user) = acl_user() else {
        return Ok(());
    };
    let spec = format!("u:{user}:rw");
    run_command("setfacl", &["-m", &spec, path_arg(path)?]).with_context(|| {
        tr!(
            fr: "setfacl {spec} a échoué sur {}. \
             QEMU ({user}) ne pourra pas se connecter au socket virtiofs.",
            en: "setfacl {spec} failed on {}. \
             QEMU ({user}) will not be able to connect to the virtiofs socket.",
            path.display()
        )
    })?;
    Ok(())
}

/// QEMU n'est pas dans le groupe « libvirt » : traversée + ACL sur les répertoires.
fn ensure_qemu_can_traverse(dir: &Path) -> Result<()> {
    ensure_others_traverse(dir)?;
    grant_qemu_acl(dir, true)
}

fn set_default_qemu_acl(dir: &Path) -> Result<()> {
    let Some(user) = acl_user() else {
        return Ok(());
    };
    let spec = format!("u:{user}:rx");
    run_command("setfacl", &["-d", "-m", &spec, path_arg(dir)?]).map(|_| ())
}

/// Compte à inscrire dans les ACL. `None` sans setfacl, ou si aucun des comptes connus
/// n'existe : Virtum se rabat alors sur les droits Unix (groupe kvm, traversée).
fn acl_user() -> Option<&'static str> {
    static USER: OnceLock<Option<&'static str>> = OnceLock::new();
    *USER.get_or_init(|| {
        setfacl_available()
            .then(|| pick_qemu_user(user_exists))
            .flatten()
    })
}

fn setfacl_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        crate::command::tool("setfacl")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

/// Garde à l'utilisateur l'accès au disque de sa VM en marche. libvirt l'attribue alors au
/// compte de QEMU : `libvirt-qemu:kvm` sur Ubuntu (l'utilisateur est dans `kvm`), mais
/// `libvirt-qemu:libvirt-qemu` sur Debian et Arch, `qemu:qemu` sur Fedora, où le mode 0660 l'empêcherait de lire son propre disque
/// (instantanés, tailles). L'ACL nominative survit au changement de propriétaire.
fn keep_user_access(disk: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let uid = crate::fsutil::current_uid();
    if !setfacl_available() || fs::metadata(disk).map(|m| m.uid()).ok() != Some(uid) {
        return Ok(());
    }
    let spec = format!("u:{uid}:rw");
    run_command("setfacl", &["-m", &spec, path_arg(disk)?]).with_context(|| {
        tr!(
            fr: "setfacl {spec} a échoué sur {}.",
            en: "setfacl {spec} failed on {}.",
            disk.display()
        )
    })?;
    Ok(())
}

fn pick_qemu_user(exists: impl Fn(&str) -> bool) -> Option<&'static str> {
    QEMU_USERS.into_iter().find(|user| exists(user))
}

/// Le compte existe, y compris s'il vient d'un annuaire (`getpwnam`).
fn user_exists(name: &str) -> bool {
    std::ffi::CString::new(name).is_ok_and(|c| !unsafe { libc::getpwnam(c.as_ptr()) }.is_null())
}

fn ensure_others_traverse(dir: &Path) -> Result<()> {
    let meta = fs::metadata(dir).with_context(|| {
        tr!(
            fr: "Impossible de lire les permissions de {}",
            en: "Cannot read the permissions of {}",
            dir.display(),
        )
    })?;
    if !meta.is_dir() {
        return Ok(());
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o001 == 0 {
        fs::set_permissions(dir, Permissions::from_mode(mode | 0o001)).with_context(|| {
            tr!(
                fr: "Impossible d'ajouter le bit traversée (o+x) sur {}.",
                en: "Cannot add the traverse bit (o+x) on {}.",
                dir.display()
            )
        })?;
    }
    Ok(())
}

/// Répertoire instance avant virtiofsd : QEMU système doit atteindre les sockets.
pub fn prepare_instance_dir_for_virtiofs(instance_dir: &Path) -> Result<()> {
    if config::uses_var_lib_storage() {
        // QEMU n'est pas dans le groupe « libvirt », seulement « kvm ».
        if let Some(instances) = instance_dir.parent() {
            ensure_qemu_can_traverse(instances)?;
            if let Some(root) = instances.parent() {
                ensure_qemu_can_traverse(root)?;
            }
        }
        set_private_instance_dir(instance_dir)?;
        return Ok(());
    }
    if instance_dir.is_dir() {
        ensure_others_traverse(instance_dir)?;
        let _ = grant_qemu_acl(instance_dir, true);
    }
    Ok(())
}

/// Mode du répertoire d'instance en stockage /var/lib : propriétaire rwx, groupe kvm
/// traversée seule. Personne d'autre ne peut y créer, renommer ou remplacer un fichier
/// (mounts-state.json, port-forwards.json, config.xml… sont relus par Virtum).
const INSTANCE_DIR_MODE: u32 = 0o710;

fn set_private_instance_dir(instance_dir: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let meta = fs::symlink_metadata(instance_dir).with_context(|| {
        tr!(
            fr: "Impossible de lire les métadonnées de {}",
            en: "Cannot read the metadata of {}",
            instance_dir.display()
        )
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        anyhow::bail!(tr!(
            fr: "{} n'est pas un répertoire d'instance valide (lien symbolique ?).",
            en: "{} is not a valid instance directory (symbolic link?).",
            instance_dir.display()
        ));
    }
    if meta.uid() != crate::fsutil::current_uid() {
        anyhow::bail!(tr!(
            fr: "Le répertoire d'instance {} appartient à l'uid {} : refus de l'utiliser.",
            en: "The instance directory {} belongs to uid {}: refusing to use it.",
            instance_dir.display(),
            meta.uid()
        ));
    }
    run_command("chgrp", &[KVM_GROUP, path_arg(instance_dir)?]).with_context(|| {
        tr!(
            fr: "chgrp {KVM_GROUP} a échoué sur {}. Ajoutez-vous au groupe kvm (virtum doctor).",
            en: "chgrp {KVM_GROUP} failed on {}. Add yourself to the kvm group (virtum doctor).",
            instance_dir.display()
        )
    })?;
    fs::set_permissions(instance_dir, Permissions::from_mode(INSTANCE_DIR_MODE)).with_context(
        || {
            tr!(
                fr: "Impossible de chmod {INSTANCE_DIR_MODE:o} sur {}",
                en: "Cannot chmod {INSTANCE_DIR_MODE:o} {}",
                instance_dir.display()
            )
        },
    )?;
    // L'ACL nominative (si setfacl existe) recalcule le masque à r-x : QEMU
    // traverse ; l'entrée du groupe kvm reste --x ; aucune écriture pour personne d'autre.
    grant_qemu_acl(instance_dir, true)
}

/// Socket vhost-user : propriétaire seul + ACL `rw` pour QEMU. Sans setfacl,
/// repli sur le groupe kvm (0660) avec un avertissement.
pub fn prepare_virtiofs_socket(socket_path: &Path) -> Result<()> {
    if !path_is_socket(socket_path) {
        return Ok(());
    }
    if acl_user().is_some() {
        fs::set_permissions(socket_path, Permissions::from_mode(0o600)).with_context(|| {
            tr!(
                fr: "Impossible de chmod 600 sur {}",
                en: "Cannot chmod 600 {}",
                socket_path.display(),
            )
        })?;
        return grant_qemu_socket_acl(socket_path);
    }
    warn_socket_group_fallback_once();
    set_group_access(socket_path, KVM_GROUP, false, true)
}

/// `--socket-group` à passer à virtiofsd : seulement sans setfacl (repli groupe kvm).
pub fn virtiofs_socket_group() -> Option<&'static str> {
    if acl_user().is_some() {
        None
    } else {
        Some(KVM_GROUP)
    }
}

fn warn_socket_group_fallback_once() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        crate::verr!(
            fr: "Avertissement : pas d'ACL possible (setfacl absent ou compte de QEMU inconnu) ; les sockets virtiofs sont ouverts au groupe kvm \
             (tout membre de kvm peut s'y connecter). Installez le paquet acl.",
            en: "Warning: ACLs are not possible (setfacl missing or unknown QEMU account); the virtiofs sockets are open to the kvm group \
             (any kvm member can connect to them). Install the acl package."
        );
    }
}

fn path_is_socket(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.file_type().is_socket())
        .unwrap_or(false)
}

/// Image de base (après téléchargement).
pub fn set_image_file_for_libvirt(path: &Path) -> Result<()> {
    if config::uses_var_lib_storage() {
        set_libvirt_group_readable(path, false)?;
    } else {
        prepare_data_file_for_qemu(path)?;
    }
    set_base_image_read_only(path)
}

/// Image de base en lecture seule (0444) : les disques COW des VM en dépendent ;
/// une écriture ou un remplacement accidentel les rendrait incohérents.
fn set_base_image_read_only(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let meta = fs::metadata(path).with_context(|| {
        tr!(
            fr: "Impossible de lire les métadonnées de {}",
            en: "Cannot read the metadata of {}",
            path.display(),
        )
    })?;
    let current_uid = unsafe { libc::getuid() };
    if meta.uid() != current_uid || meta.permissions().mode() & 0o7777 == BASE_IMAGE_MODE {
        return Ok(());
    }
    let mut perms = meta.permissions();
    perms.set_mode(BASE_IMAGE_MODE);
    fs::set_permissions(path, perms).with_context(
        || tr!(fr: "Impossible de chmod 444 sur {}", en: "Cannot chmod 444 {}", path.display()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Issue 37 : sur Fedora le compte est `qemu`, `setfacl` y refusait `libvirt-qemu`.
    #[test]
    fn qemu_account_depends_on_the_distribution() {
        assert_eq!(
            pick_qemu_user(|u| u == "libvirt-qemu"),
            Some("libvirt-qemu")
        );
        assert_eq!(pick_qemu_user(|u| u == "qemu"), Some("qemu"));
        assert_eq!(pick_qemu_user(|_| false), None);
        assert!(user_exists("root"));
        assert!(!user_exists("compte-virtum-inexistant"));
    }

    /// Fedora : le disque d'une VM en marche est à `qemu:qemu` ; l'utilisateur doit garder un
    /// accès à son nom, sans rien donner aux autres comptes.
    #[test]
    fn user_keeps_a_named_access_to_its_disk() {
        if !setfacl_available() {
            return;
        }
        let dir = crate::test_env::private_temp_dir("acl-disk");
        fs::create_dir_all(&dir).unwrap();
        let disk = dir.join("disk.qcow2");
        fs::write(&disk, b"qcow2").unwrap();
        fs::set_permissions(&disk, Permissions::from_mode(DATA_FILE_MODE)).unwrap();

        keep_user_access(&disk).unwrap();
        let acl = run_command("getfacl", &["-n", "-p", path_arg(&disk).unwrap()]).unwrap();
        let acl = String::from_utf8_lossy(&acl.stdout).into_owned();
        let entry = format!("user:{}:rw-", crate::fsutil::current_uid());
        assert!(acl.contains(&entry), "{acl}");
        assert!(acl.contains("other::---"), "{acl}");
        let mode = fs::metadata(&disk).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, DATA_FILE_MODE);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn base_image_becomes_read_only() {
        let dir = crate::test_env::private_temp_dir("ro-test");
        fs::create_dir_all(&dir).unwrap();
        let image = dir.join("base.qcow2");
        fs::write(&image, b"qcow2").unwrap();
        fs::set_permissions(&image, Permissions::from_mode(0o664)).unwrap();

        set_base_image_read_only(&image).unwrap();
        let mode = fs::metadata(&image).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o444);
        // Idempotent.
        set_base_image_read_only(&image).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    /// Audit : le disque et l'ISO cloud-init (clé privée d'hôte de l'invité) ne sont jamais
    /// lisibles par les « autres », en stockage home comme en /var/lib.
    #[test]
    fn data_files_and_sockets_get_no_other_bits() {
        assert_eq!(group_access_mode(false, false) & 0o007, 0);
        assert_eq!(group_access_mode(false, true) & 0o007, 0);
        assert_eq!(group_access_mode(false, false), 0o660);
    }
}
