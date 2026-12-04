//! Réseau isolé par lab (`virtum-lab-<name>`, étape 30) : nom, sous-réseau, adresses
//! déclarées, MAC déterministe et conflits. Le réseau lui-même est créé par le moteur, via
//! `crate::hypervisor::current()` (réseau libvirt sous Linux).

use std::net::Ipv4Addr;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

use crate::metadata;
use crate::tr;

pub const LAB_NETWORK_PREFIX: &str = "virtum-lab-";

/// Nom du réseau libvirt pour un lab Virtumfile (`name:`).
pub fn lab_network_name(lab_name: &str) -> Result<String> {
    metadata::validate_name(lab_name)?;
    let slug = lab_name.trim();
    let full = format!("{LAB_NETWORK_PREFIX}{slug}");
    if full.len() > 64 {
        bail!(tr!(
            fr: "Le nom de lab '{lab_name}' est trop long pour le réseau libvirt (max 64 \
                 caractères avec le préfixe).",
            en: "Lab name '{lab_name}' is too long for the libvirt network (max 64 characters \
                 including the prefix)."
        ));
    }
    Ok(full)
}

/// Pont Linux (max 15 caractères) dérivé du nom du lab.
pub fn lab_bridge_name(lab_name: &str) -> String {
    let digest = Sha256::digest(lab_name.as_bytes());
    format!("vbr{}", hex::encode(&digest[..4]))
}

/// Sous-réseau NAT calculé : 192.168.<octet>.0/24 (évite 122 = réseau `default`).
pub fn lab_subnet_third_octet(lab_name: &str) -> u8 {
    let digest = Sha256::digest(lab_name.as_bytes());
    64 + (digest[1] % 160)
}

/// Sous-réseau /24 d'un lab : `a.b.c.0/24` (`subnet:` déclaré ou calculé depuis le nom).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LabSubnet {
    pub prefix: [u8; 3],
}

impl LabSubnet {
    /// Calcul par défaut (hash du nom du lab, v0.2).
    pub fn hashed(lab_name: &str) -> Self {
        Self {
            prefix: [192, 168, lab_subnet_third_octet(lab_name)],
        }
    }

    /// `subnet:` du Virtumfile : `a.b.c.0/24`, dans une plage privée, hors `default`.
    pub fn parse(value: &str) -> Result<Self> {
        let value = value.trim();
        let (addr, len) = value.split_once('/').with_context(|| {
            tr!(
                fr: "subnet: '{value}' attendu au format a.b.c.0/24",
                en: "subnet: '{value}' must use the format a.b.c.0/24"
            )
        })?;
        if len != "24" {
            bail!(tr!(
                fr: "subnet: '{value}' : seul le préfixe /24 est accepté (ex. 192.168.50.0/24).",
                en: "subnet: '{value}': only the /24 prefix is accepted (e.g. 192.168.50.0/24)."
            ));
        }
        let ip: Ipv4Addr = addr.parse().map_err(|_| {
            anyhow::anyhow!(tr!(
                fr: "subnet: '{value}' : adresse IPv4 invalide",
                en: "subnet: '{value}': invalid IPv4 address"
            ))
        })?;
        let [a, b, c, d] = ip.octets();
        if d != 0 {
            bail!(tr!(
                fr: "subnet: '{value}' : l'adresse de réseau doit finir par .0 ({a}.{b}.{c}.0/24).",
                en: "subnet: '{value}': the network address must end in .0 ({a}.{b}.{c}.0/24)."
            ));
        }
        if !ip.is_private() {
            bail!(tr!(
                fr: "subnet: '{value}' : plage privée attendue (10.0.0.0/8, 172.16.0.0/12, \
                     192.168.0.0/16).",
                en: "subnet: '{value}': a private range is required (10.0.0.0/8, 172.16.0.0/12, \
                     192.168.0.0/16)."
            ));
        }
        if [a, b, c] == [192, 168, 122] {
            bail!(tr!(
                fr: "subnet: '{value}' est le réseau `default` de libvirt.",
                en: "subnet: '{value}' is libvirt's `default` network."
            ));
        }
        Ok(Self { prefix: [a, b, c] })
    }

    pub fn network(&self) -> Ipv4Addr {
        let [a, b, c] = self.prefix;
        Ipv4Addr::new(a, b, c, 0)
    }

    pub fn host(&self, last: u8) -> Ipv4Addr {
        let [a, b, c] = self.prefix;
        Ipv4Addr::new(a, b, c, last)
    }

    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        ip.octets()[..3] == self.prefix
    }

    /// Recouvre `net/prefix_len` (n'importe quelle longueur de préfixe).
    pub fn overlaps(&self, net: Ipv4Addr, prefix_len: u8) -> bool {
        let common = prefix_len.min(24);
        let mask = if common == 0 {
            0
        } else {
            u32::MAX << (32 - u32::from(common))
        };
        (u32::from(self.network()) & mask) == (u32::from(net) & mask)
    }
}

impl std::fmt::Display for LabSubnet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/24", self.network())
    }
}

/// Sous-réseau effectif d'un lab : `subnet:` s'il est déclaré (déjà validé), sinon calculé.
pub fn lab_subnet(lab: &crate::virtumfile::Virtumfile) -> LabSubnet {
    lab.subnet
        .as_deref()
        .and_then(|s| LabSubnet::parse(s).ok())
        .unwrap_or_else(|| LabSubnet::hashed(&lab.name))
}

/// Premier 192.168.X.0/24 (X dans la plage du calcul par défaut) qui ne recouvre rien.
pub fn suggest_free_subnet(used: &[(String, Ipv4Addr, u8)]) -> Option<LabSubnet> {
    (64u8..=223)
        .map(|x| LabSubnet {
            prefix: [192, 168, x],
        })
        .find(|s| !used.iter().any(|(_, net, len)| s.overlaps(*net, *len)))
}

// Seul le moteur libvirt s'en sert pour l'instant : inutilisé hors de Linux.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn conflict_messages(
    lab: &crate::virtumfile::Virtumfile,
    subnet: LabSubnet,
    used: &[(String, Ipv4Addr, u8)],
) -> Vec<String> {
    let clashes: Vec<String> = used
        .iter()
        .filter(|(_, net, len)| subnet.overlaps(*net, *len))
        .map(|(what, net, len)| format!("{what} ({net}/{len})"))
        .collect();
    if clashes.is_empty() {
        return Vec::new();
    }
    let origin = if lab.subnet.is_some() {
        tr!(fr: "déclaré", en: "declared")
    } else {
        tr!(fr: "calculé depuis le nom du lab", en: "computed from the lab name")
    };
    let hint = suggest_free_subnet(used)
        .map(|s| {
            tr!(
                fr: " Déclarez un autre sous-réseau, ex. `subnet: {s}`.",
                en: " Declare another subnet, e.g. `subnet: {s}`."
            )
        })
        .unwrap_or_else(|| {
            tr!(
                fr: " Déclarez un autre sous-réseau avec `subnet:`.",
                en: " Declare another subnet with `subnet:`."
            )
        });
    vec![tr!(
        fr: "Le sous-réseau du lab '{}' ({subnet}, {origin}) est déjà utilisé : {}.{hint}",
        en: "The subnet of lab '{}' ({subnet}, {origin}) is already in use: {}.{hint}",
        lab.name,
        clashes.join(", ")
    )]
}

// --- Adresses déclarées (`ip:`, v0.7) ------------------------------------------------

/// Réservation DHCP `<host mac=… name=… ip=…/>` du réseau du lab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DhcpHost {
    pub mac: String,
    pub name: Option<String>,
    pub ip: String,
}

/// Vérifie qu'une adresse déclarée est utilisable sur le réseau du lab.
pub fn validate_lab_ip(subnet: LabSubnet, ip: Ipv4Addr) -> Result<()> {
    if !subnet.contains(ip) {
        bail!(tr!(
            fr: "{ip} est hors du réseau du lab ({subnet}).",
            en: "{ip} is outside the lab network ({subnet})."
        ));
    }
    match ip.octets()[3] {
        0 => bail!(tr!(
            fr: "{ip} est l'adresse du réseau.",
            en: "{ip} is the network address."
        )),
        1 => bail!(tr!(
            fr: "{ip} est réservée (passerelle du lab).",
            en: "{ip} is reserved (lab gateway)."
        )),
        255 => bail!(tr!(
            fr: "{ip} est l'adresse de diffusion.",
            en: "{ip} is the broadcast address."
        )),
        _ => Ok(()),
    }
}

/// MAC stable pour une machine de lab : `52:54:00` (préfixe QEMU) + 3 octets de
/// `sha256(vm_id)`. En cas de collision avec `taken`, essaie `vm_id-1`, `vm_id-2`…
pub fn deterministic_mac(vm_id: &str, taken: &[String]) -> String {
    let mut attempt = 0u32;
    loop {
        let seed = if attempt == 0 {
            vm_id.to_string()
        } else {
            format!("{vm_id}-{attempt}")
        };
        let digest = Sha256::digest(seed.as_bytes());
        let mac = format!(
            "52:54:00:{:02x}:{:02x}:{:02x}",
            digest[0], digest[1], digest[2]
        );
        if !taken.iter().any(|t| t.eq_ignore_ascii_case(&mac)) {
            return mac;
        }
        attempt += 1;
    }
}

/// Bail DHCP lu dans `virsh net-dhcp-leases`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DhcpLease {
    pub mac: String,
    pub ip: String,
    /// Expiration telle qu'affichée par virsh (`2026-11-12 23:43:35`, heure locale).
    pub expiry: Option<String>,
}

/// MAC de la carte lab (première carte) de chaque machine déjà déployée : `(machine, mac)`.
pub fn lab_instance_macs(
    instances_dir: &std::path::Path,
    instances: &[&metadata::Instance],
) -> Vec<(String, String)> {
    instances
        .iter()
        .filter_map(|inst| {
            let machine = inst.machine_name.clone()?;
            let mac =
                crate::hypervisor::current().nic_mac(&instances_dir.join(&inst.id), &inst.id)?;
            Some((machine, mac.to_lowercase()))
        })
        .collect()
}

/// Adresse déclarée par une machine : `(machine, ip, mac de sa carte lab si connue)`.
pub struct DeclaredIp<'a> {
    pub machine: &'a str,
    pub ip: String,
    pub mac: Option<String>,
}

/// Conflits bloquants : l'adresse est louée ou réservée pour la carte d'une **autre**
/// machine du lab encore déployée. Un bail ou une réservation d'une MAC inconnue
/// (VM détruite) n'est pas bloquant : la réservation est remplacée au `up` / `apply`.
pub fn ip_conflicts(
    declared: &[DeclaredIp<'_>],
    owners: &[(String, String)],
    leases: &[DhcpLease],
    hosts: &[DhcpHost],
) -> Vec<String> {
    let mut errors = Vec::new();
    for d in declared {
        let holders = leases
            .iter()
            .map(|l| {
                (
                    l.mac.as_str(),
                    l.ip.as_str(),
                    tr!(fr: "louée", en: "leased"),
                )
            })
            .chain(hosts.iter().map(|h| {
                (
                    h.mac.as_str(),
                    h.ip.as_str(),
                    tr!(fr: "réservée", en: "reserved"),
                )
            }));
        for (mac, ip, how) in holders {
            if ip != d.ip
                || d.mac
                    .as_deref()
                    .is_some_and(|own| own.eq_ignore_ascii_case(mac))
            {
                continue;
            }
            if let Some((other, _)) = owners
                .iter()
                .find(|(m, owner_mac)| m != d.machine && owner_mac.eq_ignore_ascii_case(mac))
            {
                let msg = tr!(
                    fr: "Machine '{}' : {} est déjà {how} pour la machine '{other}'. \
                         Choisissez une autre adresse ou détruisez '{other}'.",
                    en: "Machine '{}': {} is already {how} for machine '{other}'. \
                         Choose another address or destroy '{other}'.",
                    d.machine,
                    d.ip
                );
                errors.push(msg);
                break; // un seul message par adresse (bail et réservation vont ensemble)
            }
        }
    }
    errors
}

/// Avertissements : l'adresse déclarée est encore louée à une MAC qu'aucune machine
/// du lab n'utilise (VM détruite). dnsmasq ne la donne qu'à l'expiration de ce bail ;
/// d'ici là, la machine reçoit une autre adresse (vérifié sur un lab réel).
pub fn stale_lease_warnings(
    declared: &[DeclaredIp<'_>],
    owners: &[(String, String)],
    leases: &[DhcpLease],
) -> Vec<String> {
    declared
        .iter()
        .filter_map(|d| {
            let lease = leases.iter().find(|l| {
                l.ip == d.ip
                    && !d
                        .mac
                        .as_deref()
                        .is_some_and(|own| own.eq_ignore_ascii_case(&l.mac))
                    && !owners
                        .iter()
                        .any(|(_, mac)| mac.eq_ignore_ascii_case(&l.mac))
            })?;
            let until = lease
                .expiry
                .as_deref()
                .map(|e| tr!(fr: " jusqu'à {e}", en: " until {e}"))
                .unwrap_or_default();
            Some(tr!(
                fr: "Machine '{m}' : {ip} est encore louée à une VM supprimée ({mac}){until}. \
                     D'ici là, la machine recevra une autre adresse ; ensuite \
                     `virtum stop {m}` / `virtum start {m}` la ramène sur {ip}.",
                en: "Machine '{m}': {ip} is still leased to a deleted VM ({mac}){until}. \
                     Until then, the machine will get another address; afterwards \
                     `virtum stop {m}` / `virtum start {m}` brings it back to {ip}.",
                m = d.machine,
                ip = d.ip,
                mac = lease.mac,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lab_network_name_from_demo_lab() {
        assert_eq!(lab_network_name("demo-lab").unwrap(), "virtum-lab-demo-lab");
    }

    #[test]
    fn bridge_name_length() {
        let b = lab_bridge_name("demo-lab");
        assert!(b.len() <= 15);
        assert!(b.starts_with("vbr"));
    }

    #[test]
    fn subnet_octet_in_private_range() {
        let o = lab_subnet_third_octet("demo-lab");
        assert!((64..=223).contains(&o));
        assert_ne!(o, 122);
    }

    #[test]
    fn subnet_parsing_rules() {
        assert_eq!(
            LabSubnet::parse("192.168.50.0/24").unwrap().to_string(),
            "192.168.50.0/24"
        );
        assert!(LabSubnet::parse("172.20.1.0/24").is_ok());
        for (bad, needle) in [
            ("192.168.50.0", "format"),
            ("192.168.50.0/16", "/24"),
            ("192.168.50.7/24", ".0"),
            ("8.8.8.0/24", "privée"),
            ("192.168.122.0/24", "default"),
            ("192.168.300.0/24", "invalide"),
        ] {
            let err = LabSubnet::parse(bad).unwrap_err().to_string();
            assert!(err.contains(needle), "{bad}: {err}");
        }
    }

    #[test]
    fn overlaps_and_free_subnet() {
        let s = LabSubnet::parse("192.168.68.0/24").unwrap();
        assert!(s.overlaps(Ipv4Addr::new(192, 168, 68, 1), 24));
        assert!(s.overlaps(Ipv4Addr::new(192, 168, 0, 0), 16));
        assert!(s.overlaps(Ipv4Addr::new(192, 168, 68, 128), 25));
        assert!(!s.overlaps(Ipv4Addr::new(192, 168, 69, 1), 24));
        assert!(!s.overlaps(Ipv4Addr::new(10, 0, 0, 1), 8));
        let used = vec![
            ("a".to_string(), Ipv4Addr::new(192, 168, 64, 1), 24),
            ("b".to_string(), Ipv4Addr::new(192, 168, 65, 1), 24),
        ];
        assert_eq!(
            suggest_free_subnet(&used).unwrap().to_string(),
            "192.168.66.0/24"
        );
    }

    #[test]
    fn conflict_message_names_the_culprit_and_a_free_subnet() {
        let lab = crate::virtumfile::load_from_str(
            "name: benchfail\nsubnet: 192.168.68.0/24\nmachines:\n  a:\n    os: debian-12\n",
        )
        .unwrap();
        let used = vec![(
            "réseau libvirt virtum-lab-demo-lab".to_string(),
            Ipv4Addr::new(192, 168, 68, 1),
            24,
        )];
        let msgs = conflict_messages(&lab, lab_subnet(&lab), &used);
        assert_eq!(msgs.len(), 1);
        assert!(
            msgs[0].contains("virtum-lab-demo-lab (192.168.68.1/24)"),
            "{}",
            msgs[0]
        );
        assert!(msgs[0].contains("déclaré"), "{}", msgs[0]);
        assert!(msgs[0].contains("`subnet: 192.168.64.0/24`"), "{}", msgs[0]);
        assert!(conflict_messages(&lab, lab_subnet(&lab), &[]).is_empty());
    }

    #[test]
    fn validate_lab_ip_rules() {
        let octet = lab_subnet_third_octet("k8s");
        let subnet = LabSubnet::hashed("k8s");
        let ip = |d: u8| std::net::Ipv4Addr::new(192, 168, octet, d);
        assert!(validate_lab_ip(subnet, ip(10)).is_ok());
        assert!(validate_lab_ip(subnet, ip(254)).is_ok());
        for bad in [0, 1, 255] {
            assert!(validate_lab_ip(subnet, ip(bad)).is_err(), "{bad}");
        }
        let other = if octet == 200 { 201 } else { 200 };
        let err = validate_lab_ip(subnet, std::net::Ipv4Addr::new(192, 168, other, 10))
            .unwrap_err()
            .to_string();
        assert!(err.contains(&subnet.to_string()), "{err}");
        assert!(validate_lab_ip(subnet, std::net::Ipv4Addr::new(10, 0, 0, 5)).is_err());
        let declared = LabSubnet::parse("10.5.5.0/24").unwrap();
        assert!(validate_lab_ip(declared, std::net::Ipv4Addr::new(10, 5, 5, 7)).is_ok());
    }

    #[test]
    fn deterministic_mac_is_stable_and_avoids_collisions() {
        let a = deterministic_mac("vm-0123456789ab", &[]);
        assert_eq!(a, deterministic_mac("vm-0123456789ab", &[]));
        assert!(a.starts_with("52:54:00:"));
        assert_eq!(a.len(), 17);
        let b = deterministic_mac("vm-0123456789ab", &[a.to_uppercase()]);
        assert_ne!(a, b);
        assert_ne!(a, deterministic_mac("vm-ba9876543210", &[]));
    }

    #[test]
    fn ip_conflicts_only_block_other_live_machines() {
        let owners = vec![
            ("cp".to_string(), "52:54:00:00:00:01".to_string()),
            ("w1".to_string(), "52:54:00:00:00:02".to_string()),
        ];
        let lease = |mac: &str, ip: &str| DhcpLease {
            mac: mac.into(),
            ip: ip.into(),
            expiry: Some("2026-11-12 23:43:35".into()),
        };
        let leases = vec![
            lease("52:54:00:00:00:02", "192.168.218.10"),
            lease("52:54:00:99:99:99", "192.168.218.20"),
        ];
        let declared = |machine, ip: &str, mac: Option<&str>| DeclaredIp {
            machine,
            ip: ip.to_string(),
            mac: mac.map(str::to_string),
        };
        // .10 louée à w1 (vivante) : bloquant pour cp.
        let errs = ip_conflicts(
            &[declared("cp", "192.168.218.10", Some("52:54:00:00:00:01"))],
            &owners,
            &leases,
            &[],
        );
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("'w1'"), "{}", errs[0]);
        // w1 garde sa propre adresse : pas de conflit.
        assert!(ip_conflicts(
            &[declared("w1", "192.168.218.10", Some("52:54:00:00:00:02"))],
            &owners,
            &leases,
            &[],
        )
        .is_empty());
        // .20 louée à une MAC inconnue (VM détruite) : non bloquant, mais averti.
        assert!(ip_conflicts(
            &[declared("cp", "192.168.218.20", None)],
            &owners,
            &leases,
            &[]
        )
        .is_empty());
        let warns =
            stale_lease_warnings(&[declared("cp", "192.168.218.20", None)], &owners, &leases);
        assert_eq!(warns.len(), 1);
        assert!(
            warns[0].contains("jusqu'à 2026-11-12 23:43:35"),
            "{}",
            warns[0]
        );
        // Bail de la machine elle-même ou d'une autre machine vivante : pas d'avertissement.
        assert!(stale_lease_warnings(
            &[declared("w1", "192.168.218.10", Some("52:54:00:00:00:02"))],
            &owners,
            &leases,
        )
        .is_empty());
        assert!(stale_lease_warnings(
            &[declared("cp", "192.168.218.10", Some("52:54:00:00:00:01"))],
            &owners,
            &leases,
        )
        .is_empty());
        // Réservation d'une autre machine vivante : bloquant.
        let hosts = vec![DhcpHost {
            mac: "52:54:00:00:00:01".into(),
            name: None,
            ip: "192.168.218.30".into(),
        }];
        assert_eq!(
            ip_conflicts(
                &[declared("w1", "192.168.218.30", None)],
                &owners,
                &[],
                &hosts
            )
            .len(),
            1
        );
    }
}
