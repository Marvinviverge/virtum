//! Pannes provoquées côté hôte (`virtum chaos`) : lien des cartes, débit, gel, limite du
//! disque racine.
//!
//! Tout est appliqué au domaine en marche (`--live`, ou sans option pour `domif-setlink`,
//! qui ne touche alors que la VM en marche) : la définition persistante ne change pas, et
//! un arrêt du domaine efface la panne.

use anyhow::{bail, Context, Result};

use super::super::{ChaosReadings, DiskLimit, Rate, VmState};
use super::domain::{self, virsh_args};
use crate::command::run_command;
use crate::tr;

fn virsh(args: &[&str]) -> Result<String> {
    let output = run_command("virsh", &virsh_args(args))?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Domaine présent, à nous, et en marche (ou gelé).
fn ensure_live(vm_id: &str) -> Result<VmState> {
    if !domain::domain_exists(vm_id) {
        bail!(tr!(
            fr: "La VM {vm_id} n'existe pas dans libvirt.",
            en: "The VM {vm_id} does not exist in libvirt.",
        ));
    }
    domain::refuse_foreign_domain(vm_id)?;
    let state = VmState::from_label(&domain::domain_state(vm_id)?);
    if !matches!(state, VmState::Running | VmState::Paused) {
        bail!(tr!(
            fr: "La VM {vm_id} n'est pas en marche (état : {}).",
            en: "The VM {vm_id} is not running (state: {}).",
            state.label()
        ));
    }
    Ok(state)
}

/// MAC valide (`52:54:00:a7:03:eb`), telle que libvirt l'affiche.
fn is_mac(text: &str) -> bool {
    let parts: Vec<&str> = text.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// MAC de chaque carte, depuis `virsh domiflist` (dernière colonne des lignes après le
/// trait).
fn parse_domiflist(text: &str) -> Vec<String> {
    text.lines()
        .skip_while(|line| !line.trim_start().starts_with('-'))
        .skip(1)
        .filter_map(|line| line.split_whitespace().last())
        .filter(|mac| is_mac(mac))
        .map(str::to_string)
        .collect()
}

fn nic_macs(vm_id: &str) -> Result<Vec<String>> {
    let macs = parse_domiflist(&virsh(&["domiflist", vm_id])?);
    if macs.is_empty() {
        bail!(tr!(
            fr: "La VM {vm_id} n'a aucune carte réseau.",
            en: "The VM {vm_id} has no network card.",
        ));
    }
    Ok(macs)
}

/// Cible du disque racine (`vda`) : premier périphérique de type `disk` de
/// `virsh domblklist --details` (le disque cloud-init est un `cdrom`).
fn parse_root_disk(text: &str) -> Option<String> {
    text.lines()
        .skip_while(|line| !line.trim_start().starts_with('-'))
        .skip(1)
        .find_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            (cols.len() >= 3 && cols[1] == "disk").then(|| cols[2].to_string())
        })
        .filter(|target| {
            !target.is_empty()
                && target
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        })
}

fn root_disk(vm_id: &str) -> Result<String> {
    parse_root_disk(&virsh(&["domblklist", vm_id, "--details"])?).with_context(|| {
        tr!(
            fr: "Disque racine de la VM {vm_id} introuvable.",
            en: "Cannot find the root disk of the VM {vm_id}.",
        )
    })
}

/// Valeurs `clé : nombre` de `domiftune` et `blkdeviotune` (espaces variables autour
/// des deux-points).
fn parse_values(text: &str) -> Vec<(String, u64)> {
    text.lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            Some((key.trim().to_string(), value.trim().parse().ok()?))
        })
        .collect()
}

fn value(values: &[(String, u64)], key: &str) -> u64 {
    values.iter().find(|(k, _)| k == key).map_or(0, |(_, v)| *v)
}

/// Débit le plus bas des deux sens, `None` si aucun n'est limité (0 = sans limite).
fn parse_bandwidth(text: &str) -> Option<Rate> {
    let values = parse_values(text);
    [
        value(&values, "inbound.average"),
        value(&values, "outbound.average"),
    ]
    .into_iter()
    .filter(|v| *v > 0)
    .min()
    .map(Rate::from_kib_per_sec)
}

fn parse_disk_limit(text: &str) -> Option<DiskLimit> {
    let values = parse_values(text);
    let limit = DiskLimit {
        iops: Some(value(&values, "total_iops_sec")).filter(|v| *v > 0),
        bytes_per_sec: Some(value(&values, "total_bytes_sec")).filter(|v| *v > 0),
    };
    (limit != DiskLimit::default()).then_some(limit)
}

pub(super) fn set_link(vm_id: &str, up: bool) -> Result<()> {
    ensure_live(vm_id)?;
    let state = if up { "up" } else { "down" };
    for mac in nic_macs(vm_id)? {
        virsh(&["domif-setlink", vm_id, &mac, state])?;
    }
    Ok(())
}

pub(super) fn pause(vm_id: &str) -> Result<()> {
    if ensure_live(vm_id)? == VmState::Running {
        virsh(&["suspend", vm_id])?;
    }
    Ok(())
}

pub(super) fn resume(vm_id: &str) -> Result<()> {
    if ensure_live(vm_id)? == VmState::Paused {
        virsh(&["resume", vm_id])?;
    }
    Ok(())
}

fn bandwidth_args(rate: Option<Rate>) -> String {
    rate.map_or(0, Rate::kib_per_sec).to_string()
}

/// Cartes de la définition active (`virsh dumpxml`) qui ont un `<bandwidth>`, recopiées
/// sans lui : de quoi les rendre à libvirt par `update-device --live`.
fn interfaces_without_bandwidth(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<interface ") {
        let Some(len) = rest[start..].find("</interface>") else {
            break;
        };
        let end = start + len + "</interface>".len();
        let iface = &rest[start..end];
        rest = &rest[end..];
        let Some(bw) = iface.find("<bandwidth") else {
            continue;
        };
        let after = &iface[bw..];
        let bw_len = if let Some(close) = after.find("</bandwidth>") {
            close + "</bandwidth>".len()
        } else if let Some(close) = after.find("/>") {
            close + "/>".len()
        } else {
            continue;
        };
        out.push(format!("{}{}", &iface[..bw], &iface[bw + bw_len..]));
    }
    out
}

/// Retire la limite de débit. `domiftune` à 0 ne suffit pas : libvirt 10.0 (Ubuntu
/// 24.04) laisse alors le filtre de sortie (`police` sur le qdisc `ingress` du vnet), et
/// la VM reste bridée en émission sans que `domiftune` le montre. Rendre la carte sans
/// `<bandwidth>` par `update-device --live` retire les deux sens.
fn clear_bandwidth(vm_id: &str) -> Result<()> {
    for iface in interfaces_without_bandwidth(&virsh(&["dumpxml", vm_id])?) {
        let tmp = crate::fsutil::write_new_temp(
            &std::env::temp_dir(),
            &format!("virtum-{vm_id}-nic"),
            iface.as_bytes(),
        )?;
        let result = virsh(&[
            "update-device",
            vm_id,
            crate::command::path_arg(&tmp)?,
            "--live",
        ]);
        let _ = std::fs::remove_file(&tmp);
        result?;
    }
    Ok(())
}

pub(super) fn set_bandwidth(vm_id: &str, rate: Option<Rate>) -> Result<()> {
    ensure_live(vm_id)?;
    if rate.is_none() {
        return clear_bandwidth(vm_id);
    }
    let kib = bandwidth_args(rate);
    for mac in nic_macs(vm_id)? {
        virsh(&[
            "domiftune",
            vm_id,
            &mac,
            "--live",
            "--inbound",
            &kib,
            "--outbound",
            &kib,
        ])?;
    }
    Ok(())
}

/// Arguments de `blkdeviotune` : une limite absente vaut 0 (retirée).
fn disk_limit_args(limit: Option<DiskLimit>) -> [String; 2] {
    let limit = limit.unwrap_or_default();
    [
        limit.iops.unwrap_or(0).to_string(),
        limit.bytes_per_sec.unwrap_or(0).to_string(),
    ]
}

pub(super) fn set_disk_limit(vm_id: &str, limit: Option<DiskLimit>) -> Result<()> {
    ensure_live(vm_id)?;
    let disk = root_disk(vm_id)?;
    let [iops, bytes] = disk_limit_args(limit);
    virsh(&[
        "blkdeviotune",
        vm_id,
        &disk,
        "--live",
        "--total-iops-sec",
        &iops,
        "--total-bytes-sec",
        &bytes,
    ])?;
    Ok(())
}

pub(super) fn readings(vm_id: &str) -> Result<ChaosReadings> {
    ensure_live(vm_id)?;
    let mut readings = ChaosReadings::default();
    for mac in nic_macs(vm_id)? {
        let link = virsh(&["domif-getlink", vm_id, &mac])?;
        if link.split_whitespace().last() == Some("down") {
            readings.link_down = true;
        }
        let tune = virsh(&["domiftune", vm_id, &mac, "--live"])?;
        if let Some(rate) = parse_bandwidth(&tune) {
            readings.bandwidth = Some(match readings.bandwidth {
                Some(current) if current.kib_per_sec() <= rate.kib_per_sec() => current,
                _ => rate,
            });
        }
    }
    let disk = root_disk(vm_id)?;
    readings.disk_limit = parse_disk_limit(&virsh(&["blkdeviotune", vm_id, &disk, "--live"])?);
    Ok(readings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domiflist_gives_every_mac() {
        let text = " Interface   Type      Source                  Model    MAC\n\
-------------------------------------------------------------------------\n \
vnet2       network   virtum-lab-demo         virtio   52:54:00:a7:03:eb\n \
macvtap0    direct    enp3s0                  virtio   52:54:00:11:22:33\n\n";
        assert_eq!(
            parse_domiflist(text),
            ["52:54:00:a7:03:eb", "52:54:00:11:22:33"]
        );
        assert!(parse_domiflist("").is_empty());
        assert!(
            parse_domiflist("---\n vnet0 network x virtio 52:54:00:zz:03:eb\n").is_empty(),
            "MAC invalide ignorée"
        );
    }

    #[test]
    fn root_disk_skips_cloud_init_cdrom() {
        let text = " Type   Device   Target   Source\n\
-------------------------------------------------------------\n \
file   cdrom    sda      /var/lib/virtum/instances/vm-1/cloud-init.iso\n \
file   disk     vda      /var/lib/virtum/instances/vm-1/disk.qcow2\n";
        assert_eq!(parse_root_disk(text).as_deref(), Some("vda"));
        assert_eq!(parse_root_disk("---\n file cdrom sda /x.iso\n"), None);
        assert_eq!(parse_root_disk("---\n file disk v;da /x\n"), None);
    }

    #[test]
    fn bandwidth_readings() {
        let none = "inbound.average: 0\ninbound.peak   : 0\noutbound.average: 0\n";
        assert_eq!(parse_bandwidth(none), None);
        let set = "inbound.average: 244\ninbound.peak   : 0\ninbound.burst  : 0\n\
outbound.average: 200\noutbound.peak  : 0\n";
        assert_eq!(parse_bandwidth(set), Some(Rate::from_kib_per_sec(200)));
        assert_eq!(bandwidth_args(None), "0");
        assert_eq!(
            bandwidth_args(Some(Rate::from_bits_per_sec(2_000_000))),
            "244"
        );
    }

    #[test]
    fn interfaces_lose_only_their_bandwidth() {
        let xml = "<domain type='kvm'>
  <devices>
    <interface type='network'>
      <mac address='52:54:00:8c:ad:37'/>
      <source network='virtum-lab-demo' portid='268c' bridge='vbr1'/>
      <bandwidth>
        <inbound average='244'/>
        <outbound average='244'/>
      </bandwidth>
      <target dev='vnet5'/>
      <model type='virtio'/>
    </interface>
    <interface type='bridge'>
      <mac address='52:54:00:00:00:02'/>
      <source bridge='br0'/>
    </interface>
    <interface type='network'>
      <mac address='52:54:00:00:00:03'/>
      <bandwidth/>
    </interface>
  </devices>
</domain>";
        let ifaces = interfaces_without_bandwidth(xml);
        assert_eq!(
            ifaces.len(),
            2,
            "la carte bridge sans limite n'est pas touchée"
        );
        assert!(ifaces.iter().all(|i| !i.contains("bandwidth")));
        assert!(ifaces[0].starts_with("<interface type='network'>"));
        assert!(ifaces[0].ends_with("</interface>"));
        assert!(ifaces[0].contains("<target dev='vnet5'/>") && ifaces[0].contains("portid='268c'"));
        assert!(ifaces[1].contains("52:54:00:00:00:03"));
        assert!(interfaces_without_bandwidth("<domain><devices/></domain>").is_empty());
    }

    #[test]
    fn disk_limit_readings() {
        let none = "total_bytes_sec: 0\nread_bytes_sec : 0\ntotal_iops_sec : 0\n";
        assert_eq!(parse_disk_limit(none), None);
        let iops = "total_bytes_sec: 0\ntotal_iops_sec : 50\ntotal_iops_sec_max: 0\n";
        assert_eq!(
            parse_disk_limit(iops),
            Some(DiskLimit {
                iops: Some(50),
                bytes_per_sec: None
            })
        );
        assert_eq!(disk_limit_args(None), ["0", "0"]);
        assert_eq!(
            disk_limit_args(Some(DiskLimit {
                iops: None,
                bytes_per_sec: Some(1_048_576)
            })),
            ["0", "1048576"]
        );
    }

    /// Essai réel sur une VM jetable en marche (hors CI) :
    /// `VIRTUM_CHAOS_VM=vm-… cargo test chaos_on_real_vm -- --ignored`.
    #[test]
    #[ignore = "demande une VM Virtum en marche (VIRTUM_CHAOS_VM)"]
    fn chaos_on_real_vm() {
        let vm = std::env::var("VIRTUM_CHAOS_VM").expect("VIRTUM_CHAOS_VM");
        let inactive = || virsh(&["dumpxml", "--inactive", &vm]).unwrap();
        let before = inactive();

        set_link(&vm, false).unwrap();
        assert!(readings(&vm).unwrap().link_down);
        set_link(&vm, true).unwrap();
        assert!(!readings(&vm).unwrap().link_down);

        let rate = Rate::from_kib_per_sec(200);
        set_bandwidth(&vm, Some(rate)).unwrap();
        assert_eq!(readings(&vm).unwrap().bandwidth, Some(rate));
        set_bandwidth(&vm, None).unwrap();
        assert_eq!(readings(&vm).unwrap().bandwidth, None);
        // Rien ne reste sur l'hôte, pas même le filtre de sortie (qdisc ingress du vnet).
        let iflist = virsh(&["domiflist", &vm]).unwrap();
        for dev in iflist.split_whitespace().filter(|w| w.starts_with("vnet")) {
            let out = std::process::Command::new("tc")
                .args(["qdisc", "show", "dev", dev])
                .output()
                .unwrap();
            let qdiscs = String::from_utf8_lossy(&out.stdout);
            assert!(!qdiscs.contains("ingress"), "{dev} : {qdiscs}");
        }

        let limit = DiskLimit {
            iops: Some(50),
            bytes_per_sec: None,
        };
        set_disk_limit(&vm, Some(limit)).unwrap();
        assert_eq!(readings(&vm).unwrap().disk_limit, Some(limit));
        set_disk_limit(&vm, None).unwrap();
        assert_eq!(readings(&vm).unwrap().disk_limit, None);

        pause(&vm).unwrap();
        pause(&vm).unwrap();
        assert_eq!(
            VmState::from_label(&domain::domain_state(&vm).unwrap()),
            VmState::Paused
        );
        resume(&vm).unwrap();
        resume(&vm).unwrap();
        assert_eq!(
            VmState::from_label(&domain::domain_state(&vm).unwrap()),
            VmState::Running
        );

        assert_eq!(inactive(), before, "définition persistante inchangée");
    }
}
