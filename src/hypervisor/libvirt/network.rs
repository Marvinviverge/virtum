//! Réseau d'un lab sous libvirt (`virtum-lab-<name>`, étape 30) : définition du réseau,
//! baux et réservations DHCP, réseaux déjà utilisés sur l'hôte. Le nom, le sous-réseau et
//! la validation des adresses sont communs (`crate::lab_network`).

use std::net::Ipv4Addr;
use std::process::Command;

use anyhow::{bail, Context, Result};

use crate::command::{path_arg, run_command};
use crate::lab_network::{
    conflict_messages, lab_bridge_name, lab_network_name, lab_subnet, DhcpHost, DhcpLease,
    LabSubnet,
};
use crate::tr;

pub fn generate_lab_network_xml(lab_name: &str, subnet: LabSubnet) -> Result<String> {
    let net_name = lab_network_name(lab_name)?;
    let bridge = lab_bridge_name(lab_name);
    let gateway = subnet.host(1);
    let netmask = "255.255.255.0";
    let range_start = subnet.host(2);
    let range_end = subnet.host(254);

    let owner = super::ownership::metadata_xml("  ");
    // dnsmasq (v0.9) : `no-ping` — pas de ping de 3 s avant d'attribuer une adresse ;
    // `dhcp-ignore-clid` — baux indexés par la seule MAC : une VM recréée (MAC stable,
    // nouvel identifiant client) retrouve son adresse au lieu d'en prendre une autre.
    Ok(format!(
        r#"<network xmlns:dnsmasq='{DNSMASQ_NS}'>
  <name>{net_name}</name>
{owner}  <forward mode='nat'/>
  <bridge name='{bridge}' stp='on' delay='0'/>
  <domain name='{net_name}'/>
  <ip address='{gateway}' netmask='{netmask}'>
    <dhcp>
      <range start='{range_start}' end='{range_end}'/>
    </dhcp>
  </ip>
  <dnsmasq:options>
    <dnsmasq:option value='no-ping'/>
    <dnsmasq:option value='dhcp-ignore-clid'/>
  </dnsmasq:options>
</network>
"#
    ))
}

/// Espace de noms libvirt des options dnsmasq.
const DNSMASQ_NS: &str = "http://libvirt.org/schemas/network/dnsmasq/1.0";

/// Le réseau défini porte les réglages DHCP de la v0.9 (`no-ping`, `dhcp-ignore-clid`).
pub fn has_dhcp_tuning(network_xml: &str) -> bool {
    network_xml.contains("value='no-ping'") && network_xml.contains("value='dhcp-ignore-clid'")
}

fn defined_network_xml(net_name: &str) -> Result<Option<String>> {
    if !net_is_defined(net_name)? {
        return Ok(None);
    }
    let output = run_virsh(&["net-dumpxml", "--inactive", net_name])?;
    Ok(Some(String::from_utf8_lossy(&output.stdout).into_owned()))
}

fn run_virsh(args: &[&str]) -> Result<std::process::Output> {
    run_command("virsh", &super::domain::virsh_args(args))
}

/// `virsh` sans erreur si le réseau/domaine n'existe pas encore (ex. `net-info` → 1).
fn run_virsh_output(args: &[&str]) -> Result<std::process::Output> {
    super::domain::virsh_command()
        .args(args)
        .output()
        .with_context(|| {
            tr!(
                fr: "Impossible d'exécuter virsh {}",
                en: "Cannot run virsh {}",
                args.join(" ")
            )
        })
}

fn net_is_defined(net_name: &str) -> Result<bool> {
    let output = run_virsh_output(&["net-info", net_name])?;
    Ok(output.status.success())
}

/// Réseau libvirt du lab déjà défini (`virsh net-info`).
pub fn lab_network_is_defined(net_name: &str) -> Result<bool> {
    net_is_defined(net_name)
}

/// Réseau libvirt du lab actif (`Active: yes`).
pub fn lab_network_is_active(net_name: &str) -> Result<bool> {
    net_is_active(net_name)
}

fn net_is_active(net_name: &str) -> Result<bool> {
    let output = run_virsh_output(&["net-info", net_name])?;
    if !output.status.success() {
        return Ok(false);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text
        .lines()
        .find(|l| l.trim_start().starts_with("Active:"))
        .is_some_and(|l| {
            l.split(':')
                .nth(1)
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("yes"))
        }))
}

/// Sous-réseau d'un réseau libvirt déjà défini (`None` s'il n'existe pas).
pub fn defined_subnet(net_name: &str) -> Result<Option<(Ipv4Addr, u8)>> {
    Ok(defined_network_xml(net_name)?.and_then(|xml| parse_network_ip(&xml)))
}

/// Crée ou démarre le réseau isolé du lab ; retourne le nom libvirt (`virtum-lab-…`).
///
/// Si le réseau existe avec un autre sous-réseau (`subnet:` ajouté ou modifié) : recréé
/// quand le lab n'a aucune VM (`can_recreate`), refusé sinon.
pub fn ensure_lab_network(lab_name: &str, subnet: LabSubnet, can_recreate: bool) -> Result<String> {
    let net_name = lab_network_name(lab_name)?;

    if let Some(xml) = defined_network_xml(&net_name)? {
        // Réseau d'un autre Virtum (même nom de lab) : ni réutilisé ni modifié.
        if let super::ownership::Owner::Other(id) = super::ownership::network_owner(&net_name) {
            bail!(tr!(
                fr: "Le réseau {net_name} appartient à un autre Virtum ({id}) : refus de \
                     l'utiliser. Renommez le lab (`name:`).",
                en: "Network {net_name} belongs to another Virtum ({id}): refusing to use it. \
                     Rename the lab (`name:`)."
            ));
        }
        // Réseau non marqué : réutilisable seulement si aucun domaine d'un autre compte
        // n'y est attaché (sinon nos VM rejoindraient son réseau isolé).
        if matches!(
            super::ownership::network_owner(&net_name),
            super::ownership::Owner::Unknown
        ) && super::ownership::network_has_attached_domains(&net_name)
            && !super::ownership::network_may_modify(&net_name)
        {
            bail!(tr!(
                fr: "Le réseau {net_name} existe sans marqueur Virtum et sert des VM qui ne \
                     sont pas à cet état Virtum : refus de le réutiliser. Renommez le lab \
                     (`name:`).",
                en: "Network {net_name} exists without a Virtum marker and serves VMs that do not \
                     belong to this Virtum state: refusing to reuse it. Rename the lab (`name:`)."
            ));
        }
        let current = parse_network_ip(&xml);
        let subnet_differs = !current.is_some_and(|(addr, len)| len == 24 && subnet.contains(addr));
        if subnet_differs && !can_recreate {
            let (addr, len) = current.unwrap_or((Ipv4Addr::UNSPECIFIED, 0));
            bail!(tr!(
                fr: "Le réseau {net_name} existe en {addr}/{len}, le Virtumfile demande {subnet}. \
                     Les VM du lab en dépendent : `virtum down -f … --destroy` puis `virtum up` \
                     pour changer de sous-réseau.",
                en: "Network {net_name} exists as {addr}/{len}, the Virtumfile asks for {subnet}. \
                     The lab's VMs depend on it: run `virtum down -f … --destroy` then `virtum up` \
                     to change the subnet."
            ));
        }
        // Sans VM, le réseau est recréé (sous-réseau changé ou réglages DHCP d'avant la
        // v0.9) ; avec des VM, un réseau sans réglages DHCP reste tel quel.
        // Réseau partagé sur qemu:///system : ne recréer qu'un réseau marqué par ce Virtum,
        // ou un réseau non marqué (créé avant le marqueur) qu'aucune VM n'utilise.
        let ours = match super::ownership::network_owner(&net_name) {
            super::ownership::Owner::Us => true,
            super::ownership::Owner::Other(_) => false,
            super::ownership::Owner::Unknown => {
                !super::ownership::network_has_attached_domains(&net_name)
            }
        };
        if can_recreate && !ours && subnet_differs {
            bail!(tr!(
                fr: "Le réseau {net_name} existe déjà (autre utilisateur ou VM attachées) avec \
                     un autre sous-réseau : refus de le recréer. Renommez le lab (`name:`) ou \
                     supprimez ce réseau explicitement.",
                en: "Network {net_name} already exists (another user or attached VMs) with a \
                     different subnet: refusing to recreate it. Rename the lab (`name:`) or \
                     delete this network explicitly."
            ));
        }
        if can_recreate && ours && (subnet_differs || !has_dhcp_tuning(&xml)) {
            let why = if subnet_differs {
                tr!(fr: "sous-réseau changé", en: "subnet changed")
            } else {
                tr!(fr: "réglages DHCP v0.9", en: "v0.9 DHCP settings")
            };
            crate::verr!(
                fr: "Réseau {net_name} recréé en {subnet} ({why}, aucune VM).",
                en: "Network {net_name} recreated as {subnet} ({why}, no VMs)."
            );
            let _ = run_virsh(&["net-destroy", &net_name]);
            run_virsh(&["net-undefine", &net_name]).with_context(|| {
                tr!(
                    fr: "virsh net-undefine a échoué pour '{net_name}'",
                    en: "virsh net-undefine failed for '{net_name}'"
                )
            })?;
        }
    }

    if net_is_active(&net_name)? {
        return Ok(net_name);
    }

    if !net_is_defined(&net_name)? {
        let xml = generate_lab_network_xml(lab_name, subnet)?;
        // Fichier temporaire au nom imprévisible, créé en exclusif (pas de lien suivi).
        let tmp = crate::fsutil::write_new_temp(
            &std::env::temp_dir(),
            &format!("virtum-{net_name}"),
            xml.as_bytes(),
        )?;
        run_virsh(&["net-define", path_arg(&tmp)?]).with_context(|| {
            tr!(
                fr: "virsh net-define a échoué pour le réseau '{net_name}'. \
                     Vérifiez les droits libvirt (virtum doctor).",
                en: "virsh net-define failed for network '{net_name}'. \
                     Check libvirt permissions (virtum doctor)."
            )
        })?;
        let _ = std::fs::remove_file(&tmp);
        run_virsh(&["net-autostart", &net_name]).context(tr!(
            fr: "virsh net-autostart a échoué",
            en: "virsh net-autostart failed"
        ))?;
    }

    run_virsh(&["net-start", &net_name]).map_err(|e| {
        // Sous WSL2, un pont resté d'une session précédente : relancer `net-start` n'y
        // change rien, seul `wsl --shutdown` l'efface.
        let wsl = super::wsl::stale_bridge_hint(&format!("{e:#}"));
        if !wsl.is_empty() {
            return e.context(tr!(
                fr: "virsh net-start a échoué pour '{net_name}'.{wsl}",
                en: "virsh net-start failed for '{net_name}'.{wsl}"
            ));
        }
        e.context(tr!(
            fr: "virsh net-start a échoué pour '{net_name}'. \
                 Essayez: sudo virsh net-start {net_name}",
            en: "virsh net-start failed for '{net_name}'. \
                 Try: sudo virsh net-start {net_name}"
        ))
    })?;

    if !net_is_active(&net_name)? {
        bail!(tr!(
            fr: "Le réseau '{net_name}' n'est pas actif après net-start.",
            en: "Network '{net_name}' is not active after net-start."
        ));
    }

    crate::verr!(
        fr: "Réseau lab actif: {net_name} (NAT {subnet}, pont {})",
        en: "Lab network active: {net_name} (NAT {subnet}, bridge {})",
        lab_bridge_name(lab_name)
    );
    Ok(net_name)
}

// --- Chevauchements de sous-réseaux (v0.9) --------------------------------------------

/// Adresse + longueur de préfixe de la première `<ip>` IPv4 d'un XML de réseau libvirt
/// (`netmask='255.255.255.0'` ou `prefix='24'`).
pub fn parse_network_ip(xml: &str) -> Option<(Ipv4Addr, u8)> {
    xml.lines().map(str::trim).find_map(|line| {
        if !line.starts_with("<ip ") || line.contains("family='ipv6'") {
            return None;
        }
        let addr: Ipv4Addr = xml_attr(line, "address")?.parse().ok()?;
        let len = match (xml_attr(line, "prefix"), xml_attr(line, "netmask")) {
            (Some(p), _) => p.parse().ok()?,
            (None, Some(mask)) => u32::from(mask.parse::<Ipv4Addr>().ok()?).count_ones() as u8,
            (None, None) => 24,
        };
        Some((addr, len))
    })
}

/// Pont Linux d'un XML de réseau libvirt (`<bridge name='…'/>`).
fn parse_network_bridge(xml: &str) -> Option<String> {
    xml.lines()
        .map(str::trim)
        .find(|l| l.starts_with("<bridge "))
        .and_then(|l| xml_attr(l, "name"))
}

/// Adresses IPv4 des interfaces de l'hôte (`ip -o -4 addr show`) : `(interface, adresse, préfixe)`.
pub fn parse_ip_addr(output: &str) -> Vec<(String, Ipv4Addr, u8)> {
    output
        .lines()
        .filter_map(|line| {
            let mut tokens = line.split_whitespace();
            let iface = tokens.nth(1)?.trim_end_matches(':').to_string();
            let cidr = tokens.skip_while(|t| *t != "inet").nth(1)?;
            let (addr, len) = cidr.split_once('/')?;
            Some((iface, addr.parse().ok()?, len.parse().ok()?))
        })
        .collect()
}

/// Réseaux déjà utilisés sur l'hôte : `(description, réseau, préfixe)`, hors réseau du lab.
pub fn used_networks(own_net: &str, own_bridge: &str) -> Vec<(String, Ipv4Addr, u8)> {
    let mut used = Vec::new();
    let mut libvirt_bridges = vec![own_bridge.to_string()];
    let names = run_virsh_output(&["net-list", "--all", "--name"])
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    for net in names.lines().map(str::trim).filter(|n| !n.is_empty()) {
        let Ok(out) = run_virsh_output(&["net-dumpxml", "--inactive", net]) else {
            continue;
        };
        let xml = String::from_utf8_lossy(&out.stdout);
        if let Some(bridge) = parse_network_bridge(&xml) {
            libvirt_bridges.push(bridge);
        }
        if net == own_net {
            continue;
        }
        if let Some((addr, len)) = parse_network_ip(&xml) {
            used.push((
                tr!(fr: "réseau libvirt {net}", en: "libvirt network {net}"),
                addr,
                len,
            ));
        }
    }
    let addrs = Command::new("ip")
        .args(["-o", "-4", "addr", "show"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    for (iface, addr, len) in parse_ip_addr(&addrs) {
        if addr.is_loopback() || libvirt_bridges.contains(&iface) {
            continue;
        }
        used.push((format!("interface {iface}"), addr, len));
    }
    used
}
/// Chevauchements du sous-réseau du lab avec les autres réseaux de l'hôte (message prêt
/// à afficher, avec un sous-réseau libre proposé), vide si aucun.
pub fn subnet_conflicts(lab: &crate::virtumfile::Virtumfile) -> Result<Vec<String>> {
    if !crate::virtumfile::lab_needs_isolated_network(lab) {
        return Ok(Vec::new());
    }
    let subnet = lab_subnet(lab);
    let net_name = lab_network_name(&lab.name)?;
    let used = used_networks(&net_name, &lab_bridge_name(&lab.name));
    Ok(conflict_messages(lab, subnet, &used))
}

/// Détruit le réseau libvirt du lab (idempotent, après suppression des VM).
pub fn destroy_lab_network(lab_name: &str) -> Result<()> {
    let net_name = lab_network_name(lab_name)?;
    if !net_is_defined(&net_name)? {
        return Ok(());
    }
    if !super::ownership::network_may_destroy(&net_name) {
        crate::verr!(
            fr: "Réseau {net_name} conservé : il n'est pas marqué par cet état Virtum ou des VM \
                 y sont encore attachées.",
            en: "Network {net_name} kept: it is not marked by this Virtum state or VMs are still \
                 attached to it."
        );
        return Ok(());
    }
    let _ = run_virsh(&["net-destroy", &net_name]);
    run_virsh(&["net-undefine", &net_name]).ok();
    crate::verr!(fr: "Réseau lab supprimé: {net_name}", en: "Lab network deleted: {net_name}");
    Ok(())
}

impl DhcpHost {
    fn to_xml(&self) -> String {
        use super::domain::xml_escape;
        let name = self
            .name
            .as_deref()
            .map(|n| format!(" name='{}'", xml_escape(n)))
            .unwrap_or_default();
        format!(
            "<host mac='{}'{name} ip='{}'/>",
            xml_escape(&self.mac),
            xml_escape(&self.ip)
        )
    }
}

/// Réservations `<host …/>` présentes dans un XML de réseau libvirt.
pub fn parse_dhcp_hosts(network_xml: &str) -> Vec<DhcpHost> {
    network_xml
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("<host "))
        .filter_map(|l| {
            Some(DhcpHost {
                mac: xml_attr(l, "mac")?.to_lowercase(),
                name: xml_attr(l, "name"),
                ip: xml_attr(l, "ip")?,
            })
        })
        .collect()
}

fn xml_attr(line: &str, attr: &str) -> Option<String> {
    let rest = line.split(&format!(" {attr}=")).nth(1)?;
    let quote = rest.chars().next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let value = &rest[1..];
    Some(value[..value.find(quote)?].to_string())
}

pub fn parse_dhcp_leases(output: &str) -> Vec<DhcpLease> {
    output
        .lines()
        .filter_map(super::domain::parse_dhcp_lease_line)
        .map(|l| DhcpLease {
            mac: l.mac,
            ip: l.ip,
            expiry: Some(l.expiry),
        })
        .collect()
}

/// Réservations actuelles du réseau (définition persistante).
pub fn dhcp_hosts(net_name: &str) -> Result<Vec<DhcpHost>> {
    if !net_is_defined(net_name)? {
        return Ok(Vec::new());
    }
    let output = run_virsh(&["net-dumpxml", "--inactive", net_name])?;
    Ok(parse_dhcp_hosts(&String::from_utf8_lossy(&output.stdout)))
}

/// Baux en cours sur le réseau (vide si le réseau est absent ou inactif).
pub fn dhcp_leases(net_name: &str) -> Vec<DhcpLease> {
    match super::domain::net_dhcp_leases(net_name) {
        Ok(out) => parse_dhcp_leases(&out),
        Err(_) => Vec::new(),
    }
}

fn net_update(net_name: &str, command: &str, host: &DhcpHost) -> Result<()> {
    if !super::ownership::network_may_modify(net_name) {
        bail!(tr!(
            fr: "Le réseau {net_name} n'appartient pas à cet état Virtum : réservation DHCP non \
                 modifiée.",
            en: "Network {net_name} does not belong to this Virtum state: DHCP reservation left \
                 unchanged."
        ));
    }
    let xml = host.to_xml();
    let mut args = vec![
        "net-update",
        net_name,
        command,
        "ip-dhcp-host",
        xml.as_str(),
    ];
    if net_is_active(net_name)? {
        args.push("--live");
    }
    args.push("--config");
    run_virsh(&args).map(|_| ()).with_context(|| {
        tr!(
            fr: "virsh net-update {command} a échoué sur '{net_name}' ({xml})",
            en: "virsh net-update {command} failed on '{net_name}' ({xml})"
        )
    })
}

/// Réserve `ip` pour `mac` (idempotent). Retire d'abord toute réservation de cette MAC
/// ou de cette adresse (ancienne IP, VM détruite) pour éviter les doublons dnsmasq.
pub fn ensure_dhcp_reservation(net_name: &str, mac: &str, name: &str, ip: &str) -> Result<()> {
    let wanted = DhcpHost {
        mac: mac.to_lowercase(),
        name: Some(name.to_string()),
        ip: ip.to_string(),
    };
    let hosts = dhcp_hosts(net_name)?;
    if hosts.contains(&wanted) {
        return Ok(());
    }
    for host in hosts
        .iter()
        .filter(|h| h.mac == wanted.mac || h.ip == wanted.ip)
    {
        net_update(net_name, "delete", host)?;
    }
    net_update(net_name, "add-last", &wanted)
}

/// Supprime les réservations d'une MAC (retrait de `ip:`, `virtum destroy`). Idempotent.
pub fn remove_dhcp_reservations(net_name: &str, mac: &str) -> Result<usize> {
    let mac = mac.to_lowercase();
    let hosts = dhcp_hosts(net_name)?;
    let mut removed = 0;
    for host in hosts.iter().filter(|h| h.mac == mac) {
        net_update(net_name, "delete", host)?;
        removed += 1;
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_xml_contains_name_and_bridge() {
        let xml = generate_lab_network_xml("demo-lab", LabSubnet::hashed("demo-lab")).unwrap();
        assert!(xml.contains("<name>virtum-lab-demo-lab</name>"));
        assert!(xml.contains("bridge name='vbr"));
        assert!(xml.contains("192.168."));
        let declared = LabSubnet::parse("10.20.30.0/24").unwrap();
        let xml = generate_lab_network_xml("demo-lab", declared).unwrap();
        assert!(xml.contains("<ip address='10.20.30.1' netmask='255.255.255.0'>"));
        assert!(xml.contains("<range start='10.20.30.2' end='10.20.30.254'/>"));
        assert!(xml.starts_with(
            "<network xmlns:dnsmasq='http://libvirt.org/schemas/network/dnsmasq/1.0'>"
        ));
        assert!(has_dhcp_tuning(&xml));
        assert!(!has_dhcp_tuning("<network><name>old</name></network>"));
        assert_eq!(
            parse_network_ip(&xml),
            Some((Ipv4Addr::new(10, 20, 30, 1), 24))
        );
    }

    #[test]
    fn parses_host_addresses() {
        let out = "1: lo    inet 127.0.0.1/8 scope host lo\\       valid_lft forever\n\
                   3: wlp3s0    inet 192.168.1.23/24 brd 192.168.1.255 scope global dynamic wlp3s0\n";
        assert_eq!(
            parse_ip_addr(out),
            vec![
                ("lo".to_string(), Ipv4Addr::new(127, 0, 0, 1), 8),
                ("wlp3s0".to_string(), Ipv4Addr::new(192, 168, 1, 23), 24),
            ]
        );
        let xml = "<network>\n  <bridge name='virbr0' stp='on'/>\n  <ip address='192.168.122.1' prefix='24'>\n</network>";
        assert_eq!(
            parse_network_ip(xml),
            Some((Ipv4Addr::new(192, 168, 122, 1), 24))
        );
        assert_eq!(parse_network_bridge(xml).as_deref(), Some("virbr0"));
    }

    #[test]
    fn parses_dhcp_hosts_from_network_xml() {
        let xml = r#"<network>
  <name>virtum-lab-k8s</name>
  <ip address='192.168.218.1' netmask='255.255.255.0'>
    <dhcp>
      <range start='192.168.218.2' end='192.168.218.254'/>
      <host mac='52:54:00:AA:BB:CC' name='k8s-control-plane' ip='192.168.218.10'/>
      <host mac="52:54:00:11:22:33" ip="192.168.218.11"/>
    </dhcp>
  </ip>
</network>"#;
        assert_eq!(
            parse_dhcp_hosts(xml),
            vec![
                DhcpHost {
                    mac: "52:54:00:aa:bb:cc".into(),
                    name: Some("k8s-control-plane".into()),
                    ip: "192.168.218.10".into(),
                },
                DhcpHost {
                    mac: "52:54:00:11:22:33".into(),
                    name: None,
                    ip: "192.168.218.11".into(),
                },
            ]
        );
        assert_eq!(
            parse_dhcp_hosts(xml)[0].to_xml(),
            "<host mac='52:54:00:aa:bb:cc' name='k8s-control-plane' ip='192.168.218.10'/>"
        );
    }

    #[test]
    fn parses_dhcp_leases() {
        let out = r#" Expiry Time           MAC address         Protocol   IP address          Hostname   Client ID or DUID
-----------------------------------------------------------------------------------------------------------
 2026-11-12 18:01:02   52:54:00:aa:bb:cc   ipv4       192.168.218.10/24   k8s-cp     ff:00
 2026-11-12 18:03:00   52:54:00:11:22:33   ipv4       192.168.218.57/24   -          -
"#;
        assert_eq!(
            parse_dhcp_leases(out),
            vec![
                DhcpLease {
                    mac: "52:54:00:aa:bb:cc".into(),
                    ip: "192.168.218.10".into(),
                    expiry: Some("2026-11-12 18:01:02".into()),
                },
                DhcpLease {
                    mac: "52:54:00:11:22:33".into(),
                    ip: "192.168.218.57".into(),
                    expiry: Some("2026-11-12 18:03:00".into()),
                },
            ]
        );
    }

    #[test]
    fn dhcp_lease_ignores_guest_chosen_client_id_and_hostname() {
        // L'invité A (52:54:00:aa:aa:aa) annonce la MAC de B comme client-id et nom d'hôte.
        let out = r#" Expiry Time           MAC address         Protocol   IP address          Hostname            Client ID or DUID
---------------------------------------------------------------------------------------------------------------------
 2026-11-12 18:01:02   52:54:00:aa:aa:aa   ipv4       192.168.156.10/24   52:54:00:bb:bb:bb   52:54:00:bb:bb:bb
"#;
        let leases = parse_dhcp_leases(out);
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].mac, "52:54:00:aa:aa:aa");
        assert_eq!(
            super::super::domain::parse_ipv4_from_dhcp_leases(out, "52:54:00:bb:bb:bb"),
            None
        );
        assert_eq!(
            super::super::domain::parse_ipv4_from_dhcp_leases(out, "52:54:00:AA:AA:AA").as_deref(),
            Some("192.168.156.10")
        );
        // Hostname absent (« - ») et IP invalide.
        assert!(parse_dhcp_leases(
            " 2026-11-12 18:01:02   52:54:00:aa:aa:aa   ipv4   999.1.1.1/24   -   -"
        )
        .is_empty());
    }
}
