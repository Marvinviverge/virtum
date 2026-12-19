//! Pannes : types, paramètres validés, analyse des valeurs saisies, libellés.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::tr;

/// Débit minimal accepté (`--rate`), en bits par seconde.
const MIN_RATE_BITS: u64 = 8_000;
/// Octets par seconde minimaux pour un disque lent (`--bps`).
const MIN_DISK_BYTES: u64 = 4_096;

/// Une panne et ses paramètres, tels qu'enregistrés dans `chaos.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Fault {
    /// Débit maximal de chaque carte, en entrée et en sortie.
    Bandwidth {
        /// Bits par seconde (`2mbit` → 2 000 000).
        rate_bits: u64,
    },
    /// Lien de toutes les cartes coupé.
    Disconnect,
    /// VM gelée (processeurs arrêtés, mémoire gardée).
    Freeze,
    /// Arrêt brutal ; levé en redémarrant la VM.
    Crash,
    /// Disque racine limité (opérations et/ou octets par seconde).
    SlowDisk {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        iops: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        bytes_per_sec: Option<u64>,
    },
}

impl Fault {
    /// Nom de la panne, identique dans les deux langues (nom de la commande).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Bandwidth { .. } => "bandwidth",
            Self::Disconnect => "disconnect",
            Self::Freeze => "freeze",
            Self::Crash => "crash",
            Self::SlowDisk { .. } => "slow-disk",
        }
    }

    /// Paramètres lisibles (`2 Mbit/s`, `50 IOPS`), vide sans paramètre.
    pub fn detail(&self) -> String {
        match self {
            Self::Bandwidth { rate_bits } => format_rate(*rate_bits),
            Self::SlowDisk {
                iops,
                bytes_per_sec,
            } => {
                let mut parts = Vec::new();
                if let Some(iops) = iops {
                    parts.push(format!("{iops} IOPS"));
                }
                if let Some(bytes) = bytes_per_sec {
                    parts.push(format!("{}/s", format_bytes(*bytes)));
                }
                parts.join(", ")
            }
            Self::Disconnect | Self::Freeze | Self::Crash => String::new(),
        }
    }

    /// Une seule panne de ce type par machine : une nouvelle demande la remplace.
    pub(crate) fn same_kind(&self, other: &Fault) -> bool {
        self.kind() == other.kind()
    }
}

/// Débit saisi (`2mbit`, `512kbit`, `1gbit`, ou un nombre de bits par seconde).
pub fn parse_rate(text: &str) -> Result<u64> {
    let lower = text.trim().to_ascii_lowercase();
    let (number, factor) = if let Some(n) = lower.strip_suffix("gbit") {
        (n, 1_000_000_000)
    } else if let Some(n) = lower.strip_suffix("mbit") {
        (n, 1_000_000)
    } else if let Some(n) = lower.strip_suffix("kbit") {
        (n, 1_000)
    } else if let Some(n) = lower.strip_suffix("bit") {
        (n, 1)
    } else {
        (lower.as_str(), 1)
    };
    let bits = number
        .trim()
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(factor));
    match bits {
        Some(bits) if bits >= MIN_RATE_BITS => Ok(bits),
        Some(_) => bail!(tr!(
            fr: "--rate : {text} est trop bas (au moins 8kbit). Exemple : --rate 2mbit",
            en: "--rate: {text} is too low (at least 8kbit). Example: --rate 2mbit",
        )),
        None => bail!(tr!(
            fr: "--rate : débit illisible '{text}'. Unités : kbit, mbit, gbit. Exemple : --rate 2mbit",
            en: "--rate: cannot read the rate '{text}'. Units: kbit, mbit, gbit. Example: --rate 2mbit",
        )),
    }
}

/// Octets par seconde saisis (`1m`, `512k`, `1g`, puissances de 1024, ou un nombre d'octets).
pub fn parse_disk_bytes(text: &str) -> Result<u64> {
    let lower = text.trim().to_ascii_lowercase();
    let (number, factor) = match lower.chars().last() {
        Some('k') => (&lower[..lower.len() - 1], 1u64 << 10),
        Some('m') => (&lower[..lower.len() - 1], 1 << 20),
        Some('g') => (&lower[..lower.len() - 1], 1 << 30),
        _ => (lower.as_str(), 1),
    };
    let bytes = number
        .trim()
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(factor));
    match bytes {
        Some(bytes) if bytes >= MIN_DISK_BYTES => Ok(bytes),
        Some(_) => bail!(tr!(
            fr: "--bps : {text} est trop bas (au moins 4k). Exemple : --bps 1m",
            en: "--bps: {text} is too low (at least 4k). Example: --bps 1m",
        )),
        None => bail!(tr!(
            fr: "--bps : valeur illisible '{text}'. Unités : k, m, g. Exemple : --bps 1m",
            en: "--bps: cannot read the value '{text}'. Units: k, m, g. Example: --bps 1m",
        )),
    }
}

/// Disque lent : au moins une limite, IOPS ≥ 1.
pub fn slow_disk(iops: Option<u64>, bps: Option<&str>) -> Result<Fault> {
    if iops.is_none() && bps.is_none() {
        bail!(tr!(
            fr: "slow-disk : indiquez --iops, --bps, ou les deux. Exemple : --iops 50",
            en: "slow-disk: give --iops, --bps, or both. Example: --iops 50",
        ));
    }
    if iops == Some(0) {
        bail!(tr!(
            fr: "--iops : au moins 1. Exemple : --iops 50",
            en: "--iops: at least 1. Example: --iops 50",
        ));
    }
    Ok(Fault::SlowDisk {
        iops,
        bytes_per_sec: bps.map(parse_disk_bytes).transpose()?,
    })
}

fn format_rate(bits: u64) -> String {
    for (factor, unit) in [
        (1_000_000_000, "Gbit/s"),
        (1_000_000, "Mbit/s"),
        (1_000, "kbit/s"),
    ] {
        if bits >= factor && bits.is_multiple_of(factor) {
            return format!("{} {unit}", bits / factor);
        }
    }
    format!("{bits} bit/s")
}

fn format_bytes(bytes: u64) -> String {
    let n = |shift: u32| {
        (bytes >= 1u64 << shift && bytes.is_multiple_of(1u64 << shift)).then(|| bytes >> shift)
    };
    if let Some(n) = n(30) {
        tr!(fr: "{n} Gio", en: "{n} GiB")
    } else if let Some(n) = n(20) {
        tr!(fr: "{n} Mio", en: "{n} MiB")
    } else if let Some(n) = n(10) {
        tr!(fr: "{n} Kio", en: "{n} KiB")
    } else {
        tr!(fr: "{bytes} o", en: "{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_in_bits() {
        assert_eq!(parse_rate("2mbit").unwrap(), 2_000_000);
        assert_eq!(parse_rate("512KBit").unwrap(), 512_000);
        assert_eq!(parse_rate("1gbit").unwrap(), 1_000_000_000);
        assert_eq!(parse_rate("8000").unwrap(), 8_000);
        assert!(parse_rate("7kbit").is_err(), "sous le minimum");
        assert!(parse_rate("3").is_err());
        assert!(parse_rate("vite").is_err());
        assert!(parse_rate("99999999999999gbit").is_err(), "débordement");
    }

    #[test]
    fn disk_bytes_in_powers_of_1024() {
        assert_eq!(parse_disk_bytes("1m").unwrap(), 1_048_576);
        assert_eq!(parse_disk_bytes("512K").unwrap(), 524_288);
        assert_eq!(parse_disk_bytes("4096").unwrap(), 4_096);
        assert!(parse_disk_bytes("1k").is_err());
        assert!(parse_disk_bytes("m").is_err());
    }

    #[test]
    fn slow_disk_needs_a_limit() {
        assert!(slow_disk(None, None).is_err());
        assert!(slow_disk(Some(0), None).is_err());
        assert_eq!(
            slow_disk(Some(50), Some("1m")).unwrap(),
            Fault::SlowDisk {
                iops: Some(50),
                bytes_per_sec: Some(1_048_576)
            }
        );
    }

    #[test]
    fn details_and_kinds() {
        assert_eq!(
            Fault::Bandwidth {
                rate_bits: 2_000_000
            }
            .detail(),
            "2 Mbit/s"
        );
        assert_eq!(Fault::Bandwidth { rate_bits: 1_500 }.detail(), "1500 bit/s");
        let disk = Fault::SlowDisk {
            iops: Some(50),
            bytes_per_sec: Some(1_048_576),
        };
        assert_eq!(disk.detail(), "50 IOPS, 1 Mio/s");
        assert_eq!(disk.kind(), "slow-disk");
        assert_eq!(Fault::Freeze.detail(), "");
    }

    #[test]
    fn stored_form_is_stable() {
        let json = serde_json::to_string(&Fault::SlowDisk {
            iops: Some(50),
            bytes_per_sec: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"kind":"slow-disk","iops":50}"#);
        let back: Fault = serde_json::from_str(r#"{"kind":"freeze"}"#).unwrap();
        assert_eq!(back, Fault::Freeze);
    }
}
