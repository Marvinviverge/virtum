//! Disques des VM avec qemu-img : disque COW sur l'image de base (qcow2), taille,
//! instantanés internes (tags `virtum-…`), contrôle des images en cache ; disque
//! d'amorçage cloud-init avec `cloud-localds`.
//!
//! Code déplacé de `disk.rs`, `snapshot.rs`, `images.rs` et `cloud_init.rs`, sans
//! changement de comportement.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::Value;

use super::super::ImageInfo;
use crate::command::{path_arg, run_command};
use crate::disk::{format_virtual_size_label, DiskSize};
use crate::snapshot::{DiskInfo, DiskSnapshot};
use crate::tr;

// --- Disques ---------------------------------------------------------------------

/// Taille virtuelle d'une image (`qemu-img info -U` : lisible même VM allumée).
pub(super) fn image_virtual_size_bytes(path: &Path) -> Result<u64> {
    let output = run_command(
        "qemu-img",
        &["info", "-U", "--output=json", path_arg(path)?],
    )?;
    if !output.status.success() {
        bail!(tr!(
            fr: "qemu-img info a échoué pour {} : {}",
            en: "qemu-img info failed for {}: {}",
            path.display(),
            crate::output::sanitize_terminal(&String::from_utf8_lossy(&output.stderr))
        ));
    }
    let json: Value = serde_json::from_slice(&output.stdout).context(tr!(
        fr: "Impossible de parser la sortie qemu-img info (JSON)",
        en: "Cannot parse the qemu-img info output (JSON)"
    ))?;
    json.get("virtual-size")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| {
            anyhow::anyhow!(tr!(
                fr: "Champ virtual-size absent dans qemu-img info pour {}",
                en: "Field virtual-size missing from qemu-img info for {}",
                path.display()
            ))
        })
}

/// Creates `disk.qcow2` as a COW overlay on the read-only base cloud image.
///
/// Si `size` est `Some`, la taille virtuelle du disque instance est fixée (doit être
/// >= à l'image de base). cloud-init doit agrandir la partition si `size` > base.
pub(super) fn create_cow_disk(
    base_image: &Path,
    disk_path: &Path,
    size: Option<&DiskSize>,
) -> Result<()> {
    let parent = disk_path.parent().with_context(|| {
        tr!(
            fr: "Répertoire parent absent pour {}",
            en: "No parent directory for {}",
            disk_path.display()
        )
    })?;
    if !parent.is_dir() {
        bail!(tr!(
            fr: "Le répertoire d'instance n'existe pas: {}. \
             Créez-le avant d'appeler create_cow_disk.",
            en: "The instance directory does not exist: {}. \
             Create it before calling create_cow_disk.",
            parent.display()
        ));
    }

    if disk_path.exists() {
        bail!(tr!(
            fr: "Le disque instance existe déjà: {}",
            en: "The instance disk already exists: {}",
            disk_path.display()
        ));
    }

    let mut args = vec![
        "create",
        "-f",
        "qcow2",
        "-F",
        "qcow2",
        "-b",
        path_arg(base_image)?,
        path_arg(disk_path)?,
    ];

    if let Some(sz) = size {
        args.push(sz.qemu_arg.as_str());
    }

    run_command("qemu-img", &args).with_context(|| {
        tr!(
            fr: "Impossible de créer le disque COW {} depuis {}",
            en: "Cannot create the COW disk {} from {}",
            disk_path.display(),
            base_image.display()
        )
    })?;

    Ok(())
}

/// Agrandit un disque qcow2 existant. Retourne `true` si la partition invitée doit être étendue (growpart).
pub(super) fn resize_cow_disk(disk_path: &Path, target: &DiskSize) -> Result<bool> {
    if !disk_path.is_file() {
        bail!(tr!(
            fr: "Disque instance introuvable: {}",
            en: "Instance disk not found: {}",
            disk_path.display()
        ));
    }
    let current = image_virtual_size_bytes(disk_path)?;
    if target.bytes < current {
        bail!(tr!(
            fr: "Réduction du disque non supportée (actuel {}, demandé {}). \
             Utilisez `virtum down --destroy` puis `virtum up` pour recréer la machine.",
            en: "Shrinking the disk is not supported (current {}, requested {}). \
             Run `virtum down --destroy` then `virtum up` to recreate the machine.",
            format_virtual_size_label(current),
            target.qemu_arg
        ));
    }
    if target.bytes == current {
        return Ok(false);
    }
    run_command(
        "qemu-img",
        &["resize", path_arg(disk_path)?, target.qemu_arg.as_str()],
    )
    .with_context(|| {
        tr!(
            fr: "qemu-img resize a échoué pour {} → {}",
            en: "qemu-img resize failed for {} → {}",
            disk_path.display(),
            target.qemu_arg
        )
    })?;
    Ok(true)
}

/// Image de base d'un disque COW (`None` si le disque est autonome). Lecture seule (`-U`),
/// fonctionne VM allumée et même si l'image de base a disparu.
pub(super) fn backing_file(disk_path: &Path) -> Result<Option<PathBuf>> {
    ensure_readable(disk_path)?;
    let output = run_command(
        "qemu-img",
        &["info", "-U", "--output=json", path_arg(disk_path)?],
    )?;
    parse_backing_file(&String::from_utf8_lossy(&output.stdout))
}

fn parse_backing_file(json: &str) -> Result<Option<PathBuf>> {
    let info: Value = serde_json::from_str(json).context(tr!(
        fr: "Impossible de parser la sortie qemu-img info (JSON)",
        en: "Cannot parse the qemu-img info output (JSON)"
    ))?;
    Ok(info
        .get("full-backing-filename")
        .or_else(|| info.get("backing-filename"))
        .and_then(Value::as_str)
        .map(PathBuf::from))
}

// --- Instantanés -----------------------------------------------------------------

/// Préfixe des tags qcow2 posés par Virtum (les autres instantanés sont ignorés).
const TAG_PREFIX: &str = "virtum-";

fn tag_for(name: &str) -> String {
    format!("{TAG_PREFIX}{name}")
}

pub(super) fn disk_info(disk_path: &Path) -> Result<DiskInfo> {
    ensure_readable(disk_path)?;
    let output = run_command(
        "qemu-img",
        &["info", "-U", "--output=json", path_arg(disk_path)?],
    )?;
    parse_disk_info(&String::from_utf8_lossy(&output.stdout))
}

/// VM démarrée sans ACL (`setfacl` absent, ou Virtum 1.5.1) : son disque est au compte de
/// QEMU et le reste jusqu'à l'arrêt de la VM.
fn ensure_readable(disk_path: &Path) -> Result<()> {
    match std::fs::File::open(disk_path) {
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            Err(err).with_context(|| {
                tr!(
                    fr: "Le disque {} n'est pas lisible tant que la VM tourne. Vérifiez que \
                         setfacl est installé ({}), puis arrêtez et relancez la VM une fois \
                         (`virtum stop`, `virtum start`).",
                    en: "The disk {} cannot be read while the VM is running. Check that \
                         setfacl is installed ({}), then stop and start the VM once \
                         (`virtum stop`, `virtum start`).",
                    disk_path.display(),
                    crate::host_packages::install_command(super::packages::ACL)
                )
            })
        }
        _ => Ok(()),
    }
}

fn parse_disk_info(json: &str) -> Result<DiskInfo> {
    let info: Value = serde_json::from_str(json).context(tr!(
        fr: "Impossible de parser la sortie qemu-img info (JSON)",
        en: "Cannot parse qemu-img info output (JSON)"
    ))?;
    let snapshots = info
        .get("snapshots")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|s| {
                    let name = s.get("name")?.as_str()?.strip_prefix(TAG_PREFIX)?;
                    Some(DiskSnapshot {
                        name: name.to_string(),
                        date_sec: s.get("date-sec").and_then(Value::as_i64).unwrap_or(0),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let actual_size = info.get("actual-size").and_then(Value::as_u64).unwrap_or(0);
    Ok(DiskInfo {
        snapshots,
        actual_size,
    })
}

/// Le disque ne doit pas être ouvert par QEMU (VM arrêtée).
pub(super) fn create_disk_snapshot(disk_path: &Path, name: &str) -> Result<()> {
    run_qemu_img_snapshot("-c", disk_path, name)
}

/// Le disque ne doit pas être ouvert par QEMU (VM arrêtée).
pub(super) fn delete_disk_snapshot(disk_path: &Path, name: &str) -> Result<()> {
    run_qemu_img_snapshot("-d", disk_path, name)
}

/// Remet le disque (contenu et taille virtuelle) dans l'état de l'instantané. VM arrêtée.
pub(super) fn apply_disk_snapshot(disk_path: &Path, name: &str) -> Result<()> {
    run_qemu_img_snapshot("-a", disk_path, name)
}

fn run_qemu_img_snapshot(flag: &str, disk_path: &Path, name: &str) -> Result<()> {
    let tag = tag_for(name);
    run_command(
        "qemu-img",
        &["snapshot", flag, tag.as_str(), path_arg(disk_path)?],
    )
    .with_context(|| {
        tr!(
            fr: "qemu-img snapshot {flag} {tag} a échoué sur {}",
            en: "qemu-img snapshot {flag} {tag} failed on {}",
            disk_path.display()
        )
    })?;
    Ok(())
}

// --- Images de base --------------------------------------------------------------

/// Format d'une image lu par `qemu-img info` (`-U` : lisible même ouverte par QEMU).
pub(super) fn image_info(path: &Path, shared: bool) -> Result<ImageInfo> {
    let path = path_arg(path)?;
    let args: &[&str] = if shared {
        &["info", "-U", path]
    } else {
        &["info", path]
    };
    let output = run_command("qemu-img", args)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(ImageInfo {
        expected_format: stdout.contains("file format: qcow2"),
        has_base_image: stdout
            .lines()
            .any(|l| l.trim_start().starts_with("backing file:")),
    })
}

// --- Disque d'amorçage cloud-init -------------------------------------------------

/// Builds `cloud-init.iso` via `cloud-localds` (user-data and meta-data kept for debug).
pub(super) fn build_cloud_init_iso(instance_dir: &Path) -> Result<PathBuf> {
    let user_data = instance_dir.join("user-data");
    let meta_data = instance_dir.join("meta-data");
    let iso_path = instance_dir.join("cloud-init.iso");

    for path in [&user_data, &meta_data] {
        if !path.is_file() {
            let path = path.display();
            anyhow::bail!(tr!(
                fr: "Fichier cloud-init manquant: {path}. \
                     Générez user-data et meta-data d'abord.",
                en: "Missing cloud-init file: {path}. \
                     Generate user-data and meta-data first."
            ));
        }
    }

    run_command(
        "cloud-localds",
        &[
            path_arg(&iso_path)?,
            path_arg(&user_data)?,
            path_arg(&meta_data)?,
        ],
    )
    .map_err(|err| {
        err.context(tr!(
            fr: "cloud-localds a échoué. Installez cloud-image-utils ou exécutez `virtum doctor`.",
            en: "cloud-localds failed. Install cloud-image-utils or run `virtum doctor`."
        ))
    })?;

    Ok(iso_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cloud_init::{write_meta_data, write_user_data, GuestUser};
    use crate::disk::parse_disk_size;
    use std::fs;

    fn list_disk_snapshots(disk: &Path) -> Result<Vec<DiskSnapshot>> {
        Ok(disk_info(disk)?.snapshots)
    }

    #[test]
    fn create_cow_disk_requires_parent_directory() {
        let dir = crate::test_env::private_temp_dir("disk-test");
        let base = dir.join("base.qcow2");
        let disk = dir.join("missing-parent").join("disk.qcow2");
        let err = create_cow_disk(&base, &disk, None).unwrap_err();
        assert!(err.to_string().contains("n'existe pas"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_cow_disk_with_qemu_img() {
        let dir = crate::test_env::private_temp_dir("disk-cow");
        fs::create_dir_all(&dir).unwrap();
        let base = dir.join("base.qcow2");
        let disk = dir.join("disk.qcow2");
        run_command(
            "qemu-img",
            &["create", "-f", "qcow2", path_arg(&base).unwrap(), "1G"],
        )
        .unwrap();
        create_cow_disk(&base, &disk, None).unwrap();
        assert!(disk.is_file());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_backing_file_prefers_full_path() {
        let json = r#"{"backing-filename": "base.qcow2",
                       "full-backing-filename": "/var/lib/virtum/images/base.qcow2"}"#;
        assert_eq!(
            parse_backing_file(json).unwrap(),
            Some(PathBuf::from("/var/lib/virtum/images/base.qcow2"))
        );
        assert_eq!(parse_backing_file(r#"{"format": "qcow2"}"#).unwrap(), None);
    }

    #[test]
    fn backing_file_readable_after_base_removed() {
        let dir = crate::test_env::private_temp_dir("disk-backing");
        fs::create_dir_all(&dir).unwrap();
        let base = dir.join("base.qcow2");
        let disk = dir.join("disk.qcow2");
        run_command(
            "qemu-img",
            &["create", "-f", "qcow2", path_arg(&base).unwrap(), "1G"],
        )
        .unwrap();
        create_cow_disk(&base, &disk, None).unwrap();
        assert_eq!(backing_file(&disk).unwrap(), Some(base.clone()));
        fs::remove_file(&base).unwrap();
        assert_eq!(backing_file(&disk).unwrap(), Some(base));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_cow_disk_with_explicit_size() {
        let dir = crate::test_env::private_temp_dir("disk-sized");
        fs::create_dir_all(&dir).unwrap();
        let base = dir.join("base.qcow2");
        let disk = dir.join("disk.qcow2");
        run_command(
            "qemu-img",
            &["create", "-f", "qcow2", path_arg(&base).unwrap(), "1G"],
        )
        .unwrap();
        let size = parse_disk_size("10G").unwrap();
        create_cow_disk(&base, &disk, Some(&size)).unwrap();
        assert_eq!(image_virtual_size_bytes(&disk).unwrap(), size.bytes);
        let _ = fs::remove_dir_all(&dir);
    }
    #[test]
    fn parse_disk_info_keeps_only_virtum_tags() {
        let json = r#"{
            "actual-size": 6241124352,
            "snapshots": [
                {"id": "1", "name": "virtum-avant-tls", "date-sec": 1793260800},
                {"id": "2", "name": "manuel", "date-sec": 1793260900}
            ]
        }"#;
        let info = parse_disk_info(json).unwrap();
        assert_eq!(
            info.snapshots,
            vec![DiskSnapshot {
                name: "avant-tls".into(),
                date_sec: 1793260800
            }]
        );
        assert_eq!(info.actual_size, 6241124352);
        assert!(parse_disk_info(r#"{"actual-size": 1}"#)
            .unwrap()
            .snapshots
            .is_empty());
    }

    #[test]
    fn disk_snapshot_create_list_delete_with_qemu_img() {
        let dir = crate::test_env::private_temp_dir("snap");
        std::fs::create_dir_all(&dir).unwrap();
        let disk = dir.join("disk.qcow2");
        run_command(
            "qemu-img",
            &[
                "create",
                "-q",
                "-f",
                "qcow2",
                path_arg(&disk).unwrap(),
                "64M",
            ],
        )
        .unwrap();

        create_disk_snapshot(&disk, "base").unwrap();
        let listed = list_disk_snapshots(&disk).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "base");
        assert!(listed[0].date_sec > 0);

        // Le retour à l'instantané remet aussi la taille d'avant un resize.
        run_command(
            "qemu-img",
            &["resize", "-q", path_arg(&disk).unwrap(), "128M"],
        )
        .unwrap();
        apply_disk_snapshot(&disk, "base").unwrap();
        assert_eq!(image_virtual_size_bytes(&disk).unwrap(), 64 << 20);

        delete_disk_snapshot(&disk, "base").unwrap();
        assert!(list_disk_snapshots(&disk).unwrap().is_empty());
        assert!(delete_disk_snapshot(&disk, "base").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
    fn cloud_localds_available() -> bool {
        std::process::Command::new("cloud-localds")
            .arg("--help")
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    }

    #[test]
    fn build_cloud_init_iso_requires_cloud_localds() {
        let dir = crate::test_env::private_temp_dir("ci-iso");
        fs::create_dir_all(&dir).unwrap();

        write_user_data(
            &dir,
            GuestUser {
                name: "virtum",
                ids: None,
            },
            "ssh-ed25519 AAAATEST virtum",
            false,
            false,
            &[],
            None,
        )
        .unwrap();
        write_meta_data(&dir, "vm-test", "vm-test").unwrap();

        let result = build_cloud_init_iso(&dir);
        if cloud_localds_available() {
            assert!(result.is_ok());
            assert!(dir.join("cloud-init.iso").is_file());
        } else {
            assert!(result.is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
