//! Pannes : types, paramètres validés, analyse des valeurs saisies, libellés.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::tr;

/// Débit minimal accepté (`--rate`), en bits par seconde.
const MIN_RATE_BITS: u64 = 8_000;
/// Octets par seconde minimaux pour un disque lent (`--bps`).
const MIN_DISK_BYTES: u64 = 4_096;
/// Délai maximal (`--delay`), en millisecondes.
const MAX_DELAY_MS: u32 = 60_000;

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
    /// Délai ajouté au trafic sortant (dans l'invité, `tc netem`).
    Latency {
        delay_ms: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        jitter_ms: Option<u32>,
        /// Seulement vers ces VM (ids) ; vide : tout le trafic.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        to: Vec<String>,
    },
    /// Perte de paquets sortants (dans l'invité, `tc netem`), en pour mille.
    Loss {
        per_mille: u32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        to: Vec<String>,
    },
    /// Plus aucun échange avec ces VM (dans l'invité, sur chaque machine citée).
    Partition {
        /// Ids des autres VM de la partition.
        peers: Vec<String>,
        /// Commun aux entrées de la même partition sur chaque machine.
        group: String,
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
            Self::Latency { .. } => "latency",
            Self::Loss { .. } => "loss",
            Self::Partition { .. } => "partition",
        }
    }

    /// Panne appliquée dans l'invité (`tc`), et non par le moteur de VM.
    pub fn is_guest(&self) -> bool {
        matches!(
            self,
            Self::Latency { .. } | Self::Loss { .. } | Self::Partition { .. }
        )
    }

    /// Paramètres lisibles (`2 Mbit/s`, `200 ms vers db`), vide sans paramètre. `name`
    /// donne le nom affiché d'une VM à partir de son id.
    pub fn detail(&self, name: &dyn Fn(&str) -> String) -> String {
        let names = |ids: &[String]| ids.iter().map(|id| name(id)).collect::<Vec<_>>().join(", ");
        let towards = |ids: &[String]| {
            if ids.is_empty() {
                String::new()
            } else {
                tr!(fr: " vers {}", en: " to {}", names(ids))
            }
        };
        match self {
            Self::Latency {
                delay_ms,
                jitter_ms,
                to,
            } => {
                let jitter = jitter_ms.map_or(String::new(), |j| format!(" ±{j} ms"));
                format!("{delay_ms} ms{jitter}{}", towards(to))
            }
            Self::Loss { per_mille, to } => {
                format!("{} %{}", format_per_mille(*per_mille), towards(to))
            }
            Self::Partition { peers, .. } => format!("↔ {}", names(peers)),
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

    /// Une seule panne de ce type par machine : une nouvelle demande la remplace. Les
    /// partitions s'additionnent (une par groupe de machines).
    pub(crate) fn same_kind(&self, other: &Fault) -> bool {
        self.kind() == other.kind() && !matches!(self, Self::Partition { .. })
    }
}

/// Durée saisie (`200ms`, `2s`, `1min`), en millisecondes.
pub fn parse_duration_ms(text: &str, option: &str) -> Result<u32> {
    let lower = text.trim().to_ascii_lowercase();
    let (number, factor) = if let Some(n) = lower.strip_suffix("ms") {
        (n, 1)
    } else if let Some(n) = lower.strip_suffix("min") {
        (n, 60_000)
    } else if let Some(n) = lower.strip_suffix('s') {
        (n, 1_000)
    } else {
        (lower.as_str(), 1)
    };
    let ms = number
        .trim()
        .parse::<u32>()
        .ok()
        .and_then(|n| n.checked_mul(factor));
    match ms {
        Some(ms) if (1..=MAX_DELAY_MS).contains(&ms) => Ok(ms),
        Some(_) => bail!(tr!(
            fr: "{option} : {text} hors de 1 ms à 60 s. Exemple : {option} 200ms",
            en: "{option}: {text} is outside 1 ms to 60 s. Example: {option} 200ms",
        )),
        None => bail!(tr!(
            fr: "{option} : durée illisible '{text}'. Unités : ms, s, min. Exemple : {option} 200ms",
            en: "{option}: cannot read the duration '{text}'. Units: ms, s, min. Example: {option} 200ms",
        )),
    }
}

/// Pourcentage saisi (`10`, `2.5`, `10%`), au dixième près, en pour mille (1 à 1000).
/// Durée de `--duration` : `30s`, `5min`, `1h`, de 1 s à 24 h.
pub fn parse_hold(text: &str) -> Result<std::time::Duration> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let seconds = number.parse::<u64>().ok().and_then(|n| match unit {
        "s" => Some(n),
        "min" | "m" => n.checked_mul(60),
        "h" => n.checked_mul(3600),
        _ => None,
    });
    match seconds {
        Some(s) if (1..=86_400).contains(&s) => Ok(std::time::Duration::from_secs(s)),
        Some(_) => bail!(tr!(
            fr: "--duration : {text} hors de 1 s à 24 h.",
            en: "--duration: {text} is outside 1 s to 24 h.",
        )),
        None => bail!(tr!(
            fr: "--duration : '{text}' illisible. Exemples : 30s, 5min, 1h",
            en: "--duration: cannot read '{text}'. Examples: 30s, 5min, 1h",
        )),
    }
}

/// Durée lisible : `30 s`, `5 min`, `1 h`, `90 s`.
pub fn format_hold(duration: std::time::Duration) -> String {
    let s = duration.as_secs();
    if s >= 3600 && s.is_multiple_of(3600) {
        format!("{} h", s / 3600)
    } else if s >= 60 && s.is_multiple_of(60) {
        format!("{} min", s / 60)
    } else {
        format!("{s} s")
    }
}

pub fn parse_percent(text: &str) -> Result<u32> {
    let clean = text.trim().trim_end_matches('%').trim().replace(',', ".");
    let per_mille = clean
        .parse::<f64>()
        .ok()
        .filter(|p| p.is_finite())
        .map(|p| (p * 10.0).round())
        .filter(|p| (1.0..=1000.0).contains(p));
    match per_mille {
        // Borné ci-dessus : la conversion est exacte.
        Some(p) => Ok(p as u32),
        None => bail!(tr!(
            fr: "--percent : {text} hors de 0,1 à 100. Exemple : --percent 10",
            en: "--percent: {text} is outside 0.1 to 100. Example: --percent 10",
        )),
    }
}

/// Latence : délai, gigue éventuelle (au plus le délai).
pub fn latency(delay: &str, jitter: Option<&str>, to: Vec<String>) -> Result<Fault> {
    let delay_ms = parse_duration_ms(delay, "--delay")?;
    let jitter_ms = jitter
        .map(|j| parse_duration_ms(j, "--jitter"))
        .transpose()?;
    if jitter_ms.is_some_and(|j| j > delay_ms) {
        bail!(tr!(
            fr: "--jitter ne peut pas dépasser --delay ({delay}).",
            en: "--jitter cannot exceed --delay ({delay}).",
        ));
    }
    Ok(Fault::Latency {
        delay_ms,
        jitter_ms,
        to,
    })
}

/// `12.5` pour 125 ‰ ; `10` pour 100 ‰.
pub(crate) fn format_per_mille(per_mille: u32) -> String {
    if per_mille.is_multiple_of(10) {
        format!("{}", per_mille / 10)
    } else {
        format!("{}.{}", per_mille / 10, per_mille % 10)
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
            .detail(&|id| id.to_string()),
            "2 Mbit/s"
        );
        assert_eq!(
            Fault::Bandwidth { rate_bits: 1_500 }.detail(&|id| id.to_string()),
            "1500 bit/s"
        );
        let disk = Fault::SlowDisk {
            iops: Some(50),
            bytes_per_sec: Some(1_048_576),
        };
        assert_eq!(disk.detail(&|id| id.to_string()), "50 IOPS, 1 Mio/s");
        assert_eq!(disk.kind(), "slow-disk");
        assert_eq!(Fault::Freeze.detail(&|id| id.to_string()), "");
    }

    #[test]
    fn hold_durations() {
        use std::time::Duration;
        assert_eq!(parse_hold("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_hold("5min").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_hold("1h").unwrap(), Duration::from_secs(3600));
        for bad in ["0s", "25h", "30", "1d", "s", "-5s", "1.5h"] {
            assert!(parse_hold(bad).is_err(), "{bad}");
        }
        assert_eq!(format_hold(Duration::from_secs(30)), "30 s");
        assert_eq!(format_hold(Duration::from_secs(300)), "5 min");
        assert_eq!(format_hold(Duration::from_secs(90)), "90 s");
        assert_eq!(format_hold(Duration::from_secs(7200)), "2 h");
    }

    #[test]
    fn durations_percents_and_latency() {
        assert_eq!(parse_duration_ms("200ms", "--delay").unwrap(), 200);
        assert_eq!(parse_duration_ms("2s", "--delay").unwrap(), 2_000);
        assert_eq!(parse_duration_ms("1min", "--delay").unwrap(), 60_000);
        assert_eq!(parse_duration_ms("50", "--delay").unwrap(), 50);
        assert!(parse_duration_ms("2h", "--delay").is_err());
        assert!(parse_duration_ms("61s", "--delay").is_err());
        assert!(parse_duration_ms("0ms", "--delay").is_err());
        assert_eq!(parse_percent("10").unwrap(), 100);
        assert_eq!(parse_percent("2.5%").unwrap(), 25);
        assert_eq!(parse_percent("0,1").unwrap(), 1);
        assert_eq!(parse_percent("100").unwrap(), 1000);
        assert!(parse_percent("0").is_err());
        assert!(parse_percent("120").is_err());
        assert!(parse_percent("NaN").is_err());
        assert!(latency("100ms", Some("200ms"), vec![]).is_err());
        let names = |id: &str| id.replace("vm-", "");
        let fault = latency("200ms", Some("50ms"), vec!["vm-db".into()]).unwrap();
        assert_eq!(fault.detail(&names), "200 ms ±50 ms vers db");
        let loss = Fault::Loss {
            per_mille: 125,
            to: vec![],
        };
        assert_eq!(loss.detail(&names), "12.5 %");
        let partition = Fault::Partition {
            peers: vec!["vm-db".into(), "vm-cache".into()],
            group: "vm-web/1".into(),
        };
        assert_eq!(partition.detail(&names), "↔ db, cache");
        assert!(
            !partition.same_kind(&partition.clone()),
            "les partitions s'additionnent"
        );
        assert!(partition.is_guest() && !Fault::Freeze.is_guest());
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
