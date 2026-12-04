//! Port mapping hôte → invité (`ports:`, `bind: lan`) : types, validation et affichage.
//!
//! Les redirections elles-mêmes sont lancées par le moteur, via
//! `crate::hypervisor::current()` (socat sous Linux).

use std::collections::HashSet;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::bridge_network;
use crate::metadata::{Instance, InstanceStatus, Metadata};
use crate::tr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PortBind {
    /// `127.0.0.1` uniquement (défaut v0.2).
    #[default]
    Local,
    /// Toutes les interfaces — joignable depuis le LAN (Wi‑Fi, partage téléphone, Ethernet).
    Lan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortForward {
    pub host_port: u16,
    pub guest_port: u16,
}

pub(crate) fn listen_bind_address(bind: PortBind) -> &'static str {
    match bind {
        PortBind::Local => "127.0.0.1",
        PortBind::Lan => "0.0.0.0",
    }
}

/// Vérifie que le port hôte n'est pas déjà pris sur l'adresse d'écoute.
pub fn ensure_host_port_available(host_port: u16, bind: PortBind) -> Result<()> {
    use std::net::TcpListener;
    let addr = format!("{}:{host_port}", listen_bind_address(bind));
    TcpListener::bind(&addr).with_context(|| {
        let scope = match bind {
            PortBind::Local => "127.0.0.1",
            PortBind::Lan => "0.0.0.0 (LAN)", // i18n-ok : identique en anglais
        };
        tr!(
            fr: "Le port hôte {host_port} est déjà utilisé sur {scope}. \
             Choisissez un autre port dans le Virtumfile (ex. 18080:80) \
             ou arrêtez le processus qui l'occupe.",
            en: "Host port {host_port} is already in use on {scope}. \
             Choose another port in the Virtumfile (e.g. 18080:80) \
             or stop the process using it."
        )
    })?;
    Ok(())
}

pub fn ensure_ports_available(forwards: &[PortForward], bind: PortBind) -> Result<()> {
    for pf in forwards {
        ensure_host_port_available(pf.host_port, bind)?;
    }
    Ok(())
}

/// Pas de doublon de port hôte dans un Virtumfile.
pub fn validate_lab_port_uniqueness(machines: &[(String, Vec<PortForward>)]) -> Result<()> {
    let mut seen = HashSet::new();
    for (machine, forwards) in machines {
        for pf in forwards {
            if !seen.insert(pf.host_port) {
                bail!(tr!(
                    fr: "Port hôte {} en double dans le Virtumfile (machine '{machine}'). \
                     Chaque mapping doit utiliser un port hôte unique.",
                    en: "Duplicate host port {} in the Virtumfile (machine '{machine}'). \
                     Each mapping must use a unique host port.",
                    pf.host_port
                ));
            }
        }
    }
    Ok(())
}

/// Conflit avec une autre instance Virtum (metadata).
pub fn ensure_ports_not_in_metadata(
    metadata: &Metadata,
    skip_vm_id: Option<&str>,
    forwards: &[PortForward],
) -> Result<()> {
    for inst in &metadata.instances {
        if inst.status == InstanceStatus::Destroyed {
            continue;
        }
        if skip_vm_id == Some(inst.id.as_str()) {
            continue;
        }
        let Some(existing) = &inst.port_forwards else {
            continue;
        };
        for pf in forwards {
            for other in existing {
                if other.host_port == pf.host_port {
                    let label = inst.name.as_deref().unwrap_or(&inst.id);
                    bail!(tr!(
                        fr: "Le port hôte {} est déjà mappé par l'instance '{label}' ({id}).",
                        en: "Host port {} is already mapped by instance '{label}' ({id}).",
                        pf.host_port,
                        id = inst.id
                    ));
                }
            }
        }
    }
    Ok(())
}

pub fn format_forward_list(forwards: &[PortForward], bind: PortBind) -> String {
    if forwards.is_empty() {
        return "-".to_string();
    }
    let host_ip = bridge_network::host_primary_ipv4();
    forwards
        .iter()
        .map(|pf| match bind {
            PortBind::Local => format!("127.0.0.1:{}→{}", pf.host_port, pf.guest_port),
            PortBind::Lan => {
                if let Some(ref ip) = host_ip {
                    format!("{ip}:{}→{}", pf.host_port, pf.guest_port)
                } else {
                    format!("LAN:{}→{}", pf.host_port, pf.guest_port)
                }
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn print_forward_lines(forwards: &[PortForward], bind: PortBind) {
    let lan_ip = bridge_network::host_primary_ipv4();
    for pf in forwards {
        crate::vout!(
            fr: "  Forward (local): http://127.0.0.1:{} → invité :{}",
            en: "  Forward (local): http://127.0.0.1:{} → guest :{}",
            pf.host_port,
            pf.guest_port
        );
        if bind == PortBind::Lan {
            if let Some(ref ip) = lan_ip {
                crate::vout!(
                    fr: "  Forward (LAN):   http://{ip}:{} → invité :{}  (téléphone / collègue même réseau)",
                    en: "  Forward (LAN):   http://{ip}:{} → guest :{}  (phone / colleague on the same network)",
                    pf.host_port,
                    pf.guest_port
                );
            } else {
                crate::vout!(
                    fr: "  Forward (LAN):   http://<IP-hôte>:{} → invité :{}  (écoute 0.0.0.0, voir `ip route`)",
                    en: "  Forward (LAN):   http://<host-IP>:{} → guest :{}  (listening on 0.0.0.0, see `ip route`)",
                    pf.host_port,
                    pf.guest_port
                );
            }
        }
    }
}

/// Virtumfile modifié alors que la VM existe déjà (sans recréer).
pub fn ensure_forwards_match_existing(
    machine_name: &str,
    spec_ports: &[PortForward],
    spec_bind: PortBind,
    existing: &Instance,
) -> Result<()> {
    let stored = existing.port_forwards.as_deref().unwrap_or(&[]);
    let stored_bind = existing.port_bind.unwrap_or(PortBind::Local);
    if stored == spec_ports && stored_bind == spec_bind {
        return Ok(());
    }
    if stored.is_empty() && !spec_ports.is_empty() {
        bail!(tr!(
            fr: "La machine '{machine_name}' existe sans mapping de ports. \
             Utilisez `virtum apply -f <Virtumfile>` ou `virtum down --destroy` puis `virtum up`.",
            en: "The machine '{machine_name}' exists without port mapping. \
             Run `virtum apply -f <Virtumfile>` or `virtum down --destroy` then `virtum up`."
        ));
    }
    if !stored.is_empty() && spec_ports.is_empty() {
        bail!(tr!(
            fr: "La machine '{machine_name}' a des ports mappés mais le Virtumfile n'en définit plus. \
             Utilisez `virtum apply -f <Virtumfile>` ou `virtum down --destroy` puis `virtum up`.",
            en: "The machine '{machine_name}' has mapped ports but the Virtumfile no longer defines any. \
             Run `virtum apply -f <Virtumfile>` or `virtum down --destroy` then `virtum up`."
        ));
    }
    bail!(tr!(
        fr: "Les ports ou `bind` du Virtumfile ne correspondent pas à l'instance '{machine_name}' ({id}). \
         Utilisez `virtum apply -f <Virtumfile>`.",
        en: "The Virtumfile `ports` or `bind` do not match the instance '{machine_name}' ({id}). \
         Run `virtum apply -f <Virtumfile>`.",
        id = existing.id
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listen_bind_address_local_and_lan() {
        assert_eq!(listen_bind_address(PortBind::Local), "127.0.0.1");
        assert_eq!(listen_bind_address(PortBind::Lan), "0.0.0.0");
    }

    #[test]
    fn validate_lab_port_uniqueness_rejects_duplicate() {
        let machines = vec![
            (
                "web".into(),
                vec![PortForward {
                    host_port: 18080,
                    guest_port: 80,
                }],
            ),
            (
                "api".into(),
                vec![PortForward {
                    host_port: 18080,
                    guest_port: 8080,
                }],
            ),
        ];
        assert!(validate_lab_port_uniqueness(&machines).is_err());
    }
}
