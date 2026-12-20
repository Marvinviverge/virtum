//! Taille des disques d'instance : `disk_size:` / `--disk-size`, libellés, contrôle par
//! rapport à l'image de base. Les disques eux-mêmes sont créés par le moteur de VM
//! (`crate::hypervisor`).

use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::tr;

const MIN_DISK_BYTES: u64 = 1 << 30; // 1 GiB
const MAX_DISK_BYTES: u64 = 500 << 30; // 500 GiB

/// Taille de disque parsée pour `qemu-img create` et validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskSize {
    pub bytes: u64,
    /// Argument taille pour qemu-img (ex. `10G`).
    pub qemu_arg: String,
}

/// Parse `--disk-size` : `10G`, `512M`, `20480M`, etc.
pub fn parse_disk_size(input: &str) -> Result<DiskSize> {
    let s = input.trim();
    if s.is_empty() {
        bail!(tr!(fr: "--disk-size ne peut pas être vide.", en: "--disk-size cannot be empty."));
    }
    let (num_part, unit_part) = split_size_token(s)?;
    let number: u64 = num_part.parse().with_context(
        || tr!(fr: "Taille de disque invalide: '{input}'", en: "Invalid disk size: '{input}'"),
    )?;
    if number == 0 {
        bail!(
            tr!(fr: "--disk-size doit être supérieur à zéro.", en: "--disk-size must be greater than zero.")
        );
    }
    let multiplier = match unit_part.to_ascii_uppercase().as_str() {
        "" | "B" => 1u64,
        "K" | "KB" | "KIB" => 1 << 10,
        "M" | "MB" | "MIB" => 1 << 20,
        "G" | "GB" | "GIB" => 1 << 30,
        "T" | "TB" | "TIB" => 1 << 40,
        other => bail!(tr!(
            fr: "Unité de disque inconnue dans '{input}' : '{other}'",
            en: "Unknown disk unit in '{input}': '{other}'"
        )),
    };
    let bytes = number.checked_mul(multiplier).with_context(|| {
        tr!(
            fr: "--disk-size trop grand ou invalide: '{input}'",
            en: "--disk-size too large or invalid: '{input}'"
        )
    })?;
    if bytes < MIN_DISK_BYTES {
        bail!(tr!(
            fr: "--disk-size minimal: {} (ex. --disk-size 10G)",
            en: "Minimum --disk-size: {} (e.g. --disk-size 10G)",
            format_size_gib(MIN_DISK_BYTES)
        ));
    }
    if bytes > MAX_DISK_BYTES {
        bail!(tr!(fr: "--disk-size maximal: 500G", en: "Maximum --disk-size: 500G"));
    }
    let qemu_arg = format_qemu_size_arg(number, unit_part);
    Ok(DiskSize { bytes, qemu_arg })
}

fn split_size_token(s: &str) -> Result<(&str, &str)> {
    let end_num = s
        .char_indices()
        .find(|(_, c)| !c.is_ascii_digit())
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    if end_num == 0 {
        bail!(tr!(fr: "--disk-size invalide: '{s}'", en: "Invalid --disk-size: '{s}'"));
    }
    Ok((&s[..end_num], &s[end_num..]))
}

fn format_qemu_size_arg(number: u64, unit: &str) -> String {
    if unit.is_empty() {
        format!("{number}")
    } else {
        let u = unit.to_ascii_uppercase();
        let suffix = match u.as_str() {
            "KB" | "KIB" => "K",
            "MB" | "MIB" => "M",
            "GB" | "GIB" => "G",
            "TB" | "TIB" => "T",
            other => other,
        };
        format!("{number}{suffix}")
    }
}

fn format_size_gib(bytes: u64) -> String {
    format_virtual_size_label(bytes)
}

/// Libellé lisible pour `virtum ps` (ex. `10G`, `3G`, `512M`).
pub fn format_virtual_size_label(bytes: u64) -> String {
    if bytes >= 1 << 30 && bytes.is_multiple_of(1 << 30) {
        format!("{}G", bytes >> 30)
    } else if bytes >= 1 << 20 && bytes.is_multiple_of(1 << 20) {
        format!("{}M", bytes >> 20)
    } else if bytes >= 1 << 10 && bytes.is_multiple_of(1 << 10) {
        format!("{}K", bytes >> 10)
    } else {
        format!("{bytes}B")
    }
}

/// Valide `--disk-size` par rapport à l'image de base ; indique si growpart est nécessaire.
pub fn plan_disk_size(base_image: &Path, size: &DiskSize) -> Result<bool> {
    let base_bytes = crate::hypervisor::current().disk_size(base_image)?;
    if size.bytes < base_bytes {
        bail!(tr!(
            fr: "--disk-size {} est inférieur à la taille de l'image de base ({}). \
             Utilisez au moins {}.",
            en: "--disk-size {} is smaller than the base image size ({}). \
             Use at least {}.",
            size.qemu_arg,
            format_size_gib(base_bytes),
            format_size_gib(base_bytes)
        ));
    }
    Ok(size.bytes > base_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// La taille demandée est comparée à celle de l'image de base, lue par le moteur.
    #[test]
    fn disk_size_is_checked_against_the_base_image() {
        use crate::hypervisor::fake::{FakeDisk, FakeHypervisor};
        let hv = FakeHypervisor::install();
        let base = Path::new("/var/lib/virtum/images/debian-13.qcow2");
        hv.add_disk(
            base,
            FakeDisk {
                size: 3 << 30,
                ..FakeDisk::default()
            },
        );
        assert!(plan_disk_size(base, &parse_disk_size("2G").unwrap()).is_err());
        assert!(!plan_disk_size(base, &parse_disk_size("3G").unwrap()).unwrap());
        assert!(plan_disk_size(base, &parse_disk_size("10G").unwrap()).unwrap());

        let disk = Path::new("/var/lib/virtum/instances/vm-1/disk.qcow2");
        crate::hypervisor::current()
            .create_disk(base, disk, Some(&parse_disk_size("10G").unwrap()))
            .unwrap();
        let created = hv.disk(disk).unwrap();
        assert_eq!(created.size, 10 << 30);
        assert_eq!(created.base.as_deref(), Some(base));
    }

    #[test]
    fn parse_disk_size_accepts_common_units() {
        assert_eq!(parse_disk_size("10G").unwrap().bytes, 10 << 30);
        assert_eq!(parse_disk_size("2G").unwrap().bytes, 2 << 30);
        assert_eq!(parse_disk_size("1G").unwrap().qemu_arg, "1G");
    }

    #[test]
    fn parse_disk_size_rejects_too_small() {
        assert!(parse_disk_size("512M").is_err());
    }
}
