//! `virtum chaos status --json` : format stable, identique dans les deux langues.
//!
//! Ajouter un champ est compatible ; retirer ou renommer un champ change `version`.

use serde_json::{json, Map, Value};

use super::fault::Fault;
use super::{ActiveFault, FaultPresence, StatusReport};

/// Version du format.
pub(crate) const VERSION: u32 = 1;

/// Liste des pannes ; `name` donne le nom affiché d'une VM par son id.
pub(crate) fn status(report: &StatusReport, name: &dyn Fn(&str) -> String) -> Value {
    let faults: Vec<Value> = report.faults.iter().map(|f| fault(f, name)).collect();
    json!({ "version": VERSION, "faults": faults })
}

fn fault(f: &ActiveFault, name: &dyn Fn(&str) -> String) -> Value {
    let mut params = Map::new();
    let mut to: Vec<String> = Vec::new();
    let mut group = Value::Null;
    match &f.stored.fault {
        Fault::Bandwidth { rate_bits } => {
            params.insert("rate_kbit".into(), json!(rate_bits / 1000));
        }
        Fault::SlowDisk {
            iops,
            bytes_per_sec,
        } => {
            if let Some(iops) = iops {
                params.insert("iops".into(), json!(iops));
            }
            if let Some(bps) = bytes_per_sec {
                params.insert("bytes_per_sec".into(), json!(bps));
            }
        }
        Fault::Latency {
            delay_ms,
            jitter_ms,
            to: targets,
        } => {
            params.insert("delay_ms".into(), json!(delay_ms));
            if let Some(jitter) = jitter_ms {
                params.insert("jitter_ms".into(), json!(jitter));
            }
            to = targets.iter().map(|id| name(id)).collect();
        }
        Fault::Loss {
            per_mille,
            to: targets,
        } => {
            let percent = if per_mille.is_multiple_of(10) {
                json!(per_mille / 10)
            } else {
                json!(f64::from(*per_mille) / 10.0)
            };
            params.insert("percent".into(), percent);
            to = targets.iter().map(|id| name(id)).collect();
        }
        Fault::Partition { peers, group: g } => {
            to = peers.iter().map(|id| name(id)).collect();
            group = json!(g);
        }
        Fault::Disconnect | Fault::Freeze | Fault::Crash => {}
    }
    json!({
        "id": f.id(),
        "machine": f.target.label,
        "vm_id": f.target.vm_id,
        "lab": f.target.lab,
        "kind": f.stored.fault.kind(),
        "params": params,
        "to": to,
        "group": group,
        "since": rfc3339(&f.stored.since),
        "until": f.stored.until.as_deref().map(rfc3339),
        "presence": match f.presence {
            FaultPresence::Present => "present",
            FaultPresence::Missing => "missing",
            FaultPresence::Unknown => "unknown",
        },
    })
}

/// Horodatage à la seconde, en UTC (`2026-12-19T14:02:11Z`).
fn rfc3339(text: &str) -> String {
    text.parse::<jiff::Timestamp>()
        .map(|ts| ts.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|_| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chaos::{StoredFault, Target};

    fn active(label: &str, vm_id: &str, id: u32, fault: Fault, until: Option<&str>) -> ActiveFault {
        ActiveFault {
            target: Target {
                vm_id: vm_id.into(),
                label: label.into(),
                lab: Some("demo".into()),
                instance_dir: "/nonexistent".into(),
            },
            stored: StoredFault {
                id,
                fault,
                since: "2026-12-19T14:02:11.123456789Z".into(),
                until: until.map(String::from),
                pending: false,
            },
            presence: FaultPresence::Present,
        }
    }

    /// Le format est un contrat : ce test change seulement avec `version`.
    #[test]
    fn format_is_stable() {
        let report = StatusReport {
            faults: vec![
                active(
                    "web",
                    "vm-web",
                    1,
                    Fault::Latency {
                        delay_ms: 200,
                        jitter_ms: Some(50),
                        to: vec!["vm-db".into()],
                    },
                    None,
                ),
                active(
                    "db",
                    "vm-db",
                    2,
                    Fault::SlowDisk {
                        iops: Some(50),
                        bytes_per_sec: None,
                    },
                    Some("2026-12-19T14:10:40Z"),
                ),
                active(
                    "db",
                    "vm-db",
                    3,
                    Fault::Partition {
                        peers: vec!["vm-web".into()],
                        group: "g1".into(),
                    },
                    None,
                ),
                active(
                    "web",
                    "vm-web",
                    4,
                    Fault::Loss {
                        per_mille: 25,
                        to: vec![],
                    },
                    None,
                ),
                active("web", "vm-web", 5, Fault::Freeze, None),
            ],
            unreadable: vec![],
        };
        let name = |id: &str| id.trim_start_matches("vm-").to_string();
        let text = serde_json::to_string(&status(&report, &name)).unwrap();
        assert_eq!(
            text,
            concat!(
                r#"{"version":1,"faults":["#,
                r#"{"id":"web/1","machine":"web","vm_id":"vm-web","lab":"demo","kind":"latency","params":{"delay_ms":200,"jitter_ms":50},"to":["db"],"group":null,"since":"2026-12-19T14:02:11Z","until":null,"presence":"present"},"#,
                r#"{"id":"db/2","machine":"db","vm_id":"vm-db","lab":"demo","kind":"slow-disk","params":{"iops":50},"to":[],"group":null,"since":"2026-12-19T14:02:11Z","until":"2026-12-19T14:10:40Z","presence":"present"},"#,
                r#"{"id":"db/3","machine":"db","vm_id":"vm-db","lab":"demo","kind":"partition","params":{},"to":["web"],"group":"g1","since":"2026-12-19T14:02:11Z","until":null,"presence":"present"},"#,
                r#"{"id":"web/4","machine":"web","vm_id":"vm-web","lab":"demo","kind":"loss","params":{"percent":2.5},"to":[],"group":null,"since":"2026-12-19T14:02:11Z","until":null,"presence":"present"},"#,
                r#"{"id":"web/5","machine":"web","vm_id":"vm-web","lab":"demo","kind":"freeze","params":{},"to":[],"group":null,"since":"2026-12-19T14:02:11Z","until":null,"presence":"present"}"#,
                "]}"
            )
        );
    }
}
