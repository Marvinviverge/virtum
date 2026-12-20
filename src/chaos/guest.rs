//! Pannes dans l'invité : latence, perte et partition par `tc`, via le SSH de Virtum.
//!
//! L'arbre `tc` de la carte du lab est reconstruit en entier à partir de l'état à chaque
//! changement, et envoyé par `sudo -n tc -batch -` (commandes sur l'entrée standard, aucun
//! shell distant). Le trafic SSH de contrôle de Virtum (vers l'hôte, depuis le port de
//! `sshd`) passe toujours par une bande intacte : `status` et `heal` restent possibles.

use std::net::Ipv4Addr;
use std::path::Path;

use anyhow::{bail, Context, Result};

use super::fault::{format_per_mille, Fault};
use super::FaultPresence;
use crate::metadata::Instance;
use crate::ssh::{self, ExecOutput, SshSessionOpts};
use crate::tr;
use crate::virtumfile::DEFAULT_SSH_PORT;

/// Modules du noyau dont l'arbre a besoin.
const MODULES: [&str; 4] = ["sch_prio", "sch_netem", "cls_u32", "act_gact"];

/// Lecture de l'invité : texte fixe, sans valeur venue de l'utilisateur.
/// `tc` passe par `sudo -n`, comme l'écriture : sous Debian, `/usr/sbin` n'est pas dans le
/// `PATH` de l'utilisateur.
/// Limites des échanges `tc` avec l'invité (lecture de l'arbre, application, levée).
const GUEST_TC_LIMITS: ssh::ExecLimits = ssh::ExecLimits {
    deadline: std::time::Duration::from_secs(60),
    max_output: 1024 * 1024,
};

const READ_SCRIPT: &str = r#"printf 'conn %s\n' "$SSH_CONNECTION"
sudo -n tc -V >/dev/null 2>&1 && echo tc-ok
for m in sch_prio sch_netem cls_u32 act_gact; do sudo -n modprobe -n "$m" 2>/dev/null && echo "mod-ok $m"; done
for d in /sys/class/net/*; do n=${d##*/}; [ "$n" = lo ] && continue; echo "if $n $(cat "$d/address" 2>/dev/null)"; sudo -n tc qdisc show dev "$n" 2>/dev/null | sed 's/^/q /'; sudo -n tc filter show dev "$n" parent 1: 2>/dev/null | sed 's/^/f /'; done"#;

/// Accès SSH à une VM en marche.
pub(crate) struct GuestAccess {
    key: std::path::PathBuf,
    user: String,
    host: String,
    /// Port déclaré ; le port joignable est cherché à la connexion (sondage TCP, jusqu'à
    /// 2 s par port si la VM ne répond pas), dans le fil de chaque machine.
    configured_port: u16,
    opts: SshSessionOpts,
    label: String,
}

impl GuestAccess {
    pub(crate) fn new(keys_dir: &Path, instance_dir: &Path, instance: &Instance) -> Result<Self> {
        let label = instance.name.clone().unwrap_or_else(|| instance.id.clone());
        let host = instance
            .ip
            .clone()
            .filter(|ip| ip.parse::<Ipv4Addr>().is_ok())
            .with_context(|| {
                tr!(
                    fr: "Aucune adresse IPv4 enregistrée pour '{label}'. Relancez-la : virtum stop {label} puis virtum start {label}",
                    en: "No IPv4 address recorded for '{label}'. Restart it: virtum stop {label}, then virtum start {label}",
                )
            })?;
        Ok(Self {
            key: ssh::private_key_path(keys_dir),
            user: instance.user.clone(),
            configured_port: instance.ssh_port.unwrap_or(DEFAULT_SSH_PORT),
            host,
            opts: SshSessionOpts::new(instance_dir, false),
            label,
        })
    }

    /// Lecture ou écriture de l'arbre `tc` : réponse de quelques Kio, attendue en quelques
    /// secondes. Un invité qui bloque ou répond sans fin est coupé : heal, status et lift
    /// passent aux autres machines.
    pub(crate) fn exec(&self, remote: &str, stdin: Option<&[u8]>) -> Result<ExecOutput> {
        self.exec_with(remote, stdin, GUEST_TC_LIMITS)
    }

    pub(crate) fn exec_with(
        &self,
        remote: &str,
        stdin: Option<&[u8]>,
        limits: ssh::ExecLimits,
    ) -> Result<ExecOutput> {
        ssh::ssh_exec_limited(
            &self.key,
            &self.user,
            &self.host,
            ssh::reachable_ssh_port(&self.host, self.configured_port),
            remote,
            stdin,
            &self.opts,
            limits,
        )
    }
}

/// Carte réseau de l'invité, avec son arbre `tc`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Iface {
    pub name: String,
    pub mac: String,
    /// Lignes de `tc qdisc show`.
    pub qdiscs: Vec<String>,
    /// Lignes de `tc filter show … parent 1:`.
    pub filters: Vec<String>,
}

impl Iface {
    /// Racine posée par Virtum (`prio`, handle `1:`).
    fn has_virtum_root(&self) -> bool {
        self.qdiscs
            .iter()
            .any(|q| q.starts_with("qdisc prio 1: root"))
    }

    /// Une racine non par défaut (handle non nul) : à supprimer avant d'en poser une.
    fn has_custom_root(&self) -> bool {
        self.qdiscs
            .iter()
            .any(|q| q.contains(" root") && !q.split_whitespace().nth(2).is_some_and(|h| h == "0:"))
    }

    fn netem(&self) -> Option<&str> {
        self.qdiscs
            .iter()
            .find(|q| q.starts_with("qdisc netem 30: parent 1:3"))
            .map(String::as_str)
    }

    fn drop_filters(&self) -> usize {
        self.filters
            .iter()
            .filter(|f| f.contains("gact action drop"))
            .count()
    }
}

/// Ce que Virtum lit dans l'invité.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GuestView {
    /// IP de l'hôte vue par l'invité et port de `sshd` (session de Virtum).
    pub control: Option<(Ipv4Addr, u16)>,
    pub tc: bool,
    pub modules: Vec<String>,
    pub ifaces: Vec<Iface>,
}

impl GuestView {
    fn iface(&self, mac: &str) -> Option<&Iface> {
        self.ifaces.iter().find(|i| i.mac.eq_ignore_ascii_case(mac))
    }
}

/// Nom de carte acceptable dans une commande (`enp1s0`, `eth0.10`).
fn valid_iface_name(name: &str) -> bool {
    (1..=15).contains(&name.len())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

pub(crate) fn parse_view(text: &str) -> GuestView {
    let mut view = GuestView::default();
    for line in text.lines() {
        if let Some(conn) = line.strip_prefix("conn ") {
            let parts: Vec<&str> = conn.split_whitespace().collect();
            if let [client, _, _, server_port] = parts[..] {
                if let (Ok(ip), Ok(port)) = (client.parse(), server_port.parse()) {
                    view.control = Some((ip, port));
                }
            }
        } else if line == "tc-ok" {
            view.tc = true;
        } else if let Some(module) = line.strip_prefix("mod-ok ") {
            view.modules.push(module.trim().to_string());
        } else if let Some(rest) = line.strip_prefix("if ") {
            let mut parts = rest.split_whitespace();
            if let (Some(name), Some(mac)) = (parts.next(), parts.next()) {
                if valid_iface_name(name) {
                    view.ifaces.push(Iface {
                        name: name.to_string(),
                        mac: mac.to_string(),
                        ..Default::default()
                    });
                }
            }
        } else if let Some(q) = line.strip_prefix("q ") {
            if let Some(iface) = view.ifaces.last_mut() {
                iface.qdiscs.push(q.trim().to_string());
            }
        } else if let Some(f) = line.strip_prefix("f ") {
            if let Some(iface) = view.ifaces.last_mut() {
                iface.filters.push(f.trim().to_string());
            }
        }
    }
    view
}

pub(crate) fn read(access: &GuestAccess) -> Result<GuestView> {
    let output = access.exec(READ_SCRIPT, None)?;
    Ok(parse_view(&output.stdout))
}

/// Pannes invité d'une machine, ramenées à ce que l'arbre doit contenir.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct TreePlan {
    pub delay_ms: Option<u32>,
    pub jitter_ms: Option<u32>,
    pub loss_per_mille: Option<u32>,
    /// `netem` seulement vers ces adresses ; vide : tout le trafic.
    pub to: Vec<Ipv4Addr>,
    /// Plus aucun paquet vers ces adresses (partitions).
    pub drop: Vec<Ipv4Addr>,
}

impl TreePlan {
    fn has_netem(&self) -> bool {
        self.delay_ms.is_some() || self.loss_per_mille.is_some()
    }

    fn is_empty(&self) -> bool {
        !self.has_netem() && self.drop.is_empty()
    }
}

/// Construit le plan à partir des pannes ; `ip` donne l'adresse d'une VM par son id.
pub(crate) fn plan(faults: &[&Fault], ip: &dyn Fn(&str) -> Result<Ipv4Addr>) -> Result<TreePlan> {
    let mut plan = TreePlan::default();
    let mut netem_to: Option<&Vec<String>> = None;
    for fault in faults {
        let to = match fault {
            Fault::Latency {
                delay_ms,
                jitter_ms,
                to,
            } => {
                plan.delay_ms = Some(*delay_ms);
                plan.jitter_ms = *jitter_ms;
                to
            }
            Fault::Loss { per_mille, to } => {
                plan.loss_per_mille = Some(*per_mille);
                to
            }
            Fault::Partition { peers, .. } => {
                for peer in peers {
                    let addr = ip(peer)?;
                    if !plan.drop.contains(&addr) {
                        plan.drop.push(addr);
                    }
                }
                continue;
            }
            _ => continue,
        };
        match netem_to {
            Some(previous) if previous != to => bail!(tr!(
                fr: "La latence et la perte d'une même machine doivent viser les mêmes machines (--to) : levez l'une d'elles d'abord (virtum chaos heal).",
                en: "Latency and loss on the same machine must target the same machines (--to): lift one of them first (virtum chaos heal).",
            )),
            _ => netem_to = Some(to),
        }
    }
    if let Some(to) = netem_to {
        plan.to = to.iter().map(|id| ip(id)).collect::<Result<_>>()?;
    }
    Ok(plan)
}

/// Commandes `tc -batch` qui amènent la carte à l'état voulu (vide : rien à faire).
pub(crate) fn batch(plan: &TreePlan, iface: &Iface, control: (Ipv4Addr, u16)) -> Vec<String> {
    let dev = &iface.name;
    let mut lines = Vec::new();
    if iface.has_custom_root() {
        lines.push(format!("qdisc del dev {dev} root"));
    }
    if plan.is_empty() {
        return lines;
    }
    // Sans --to, tout le trafic va dans la bande 3 (netem) ; avec --to, dans la bande 1
    // (intacte), et seuls les filtres --to mènent à la bande 3.
    let band = if plan.to.is_empty() && plan.has_netem() {
        "2"
    } else {
        "0"
    };
    let priomap = vec![band; 16].join(" ");
    lines.push(format!(
        "qdisc add dev {dev} root handle 1: prio bands 3 priomap {priomap}"
    ));
    if plan.has_netem() {
        let mut netem = format!("qdisc add dev {dev} parent 1:3 handle 30: netem");
        if let Some(delay) = plan.delay_ms {
            netem.push_str(&format!(" delay {delay}ms"));
            if let Some(jitter) = plan.jitter_ms {
                netem.push_str(&format!(" {jitter}ms"));
            }
        }
        if let Some(loss) = plan.loss_per_mille {
            netem.push_str(&format!(" loss {}%", format_per_mille(loss)));
        }
        lines.push(netem);
    }
    let (host, port) = control;
    lines.push(format!(
        "filter add dev {dev} parent 1: protocol ip prio 1 u32 match ip dst {host}/32 match ip sport {port} 0xffff flowid 1:1"
    ));
    for addr in &plan.drop {
        lines.push(format!(
            "filter add dev {dev} parent 1: protocol ip prio 2 u32 match ip dst {addr}/32 action drop"
        ));
    }
    if plan.has_netem() {
        for addr in &plan.to {
            lines.push(format!(
                "filter add dev {dev} parent 1: protocol ip prio 3 u32 match ip dst {addr}/32 flowid 1:3"
            ));
        }
    }
    lines
}

/// Carte du lab dans la vue, refus clair si l'invité n'a pas ce qu'il faut.
fn lab_iface<'a>(view: &'a GuestView, mac: &str, label: &str, needs_tc: bool) -> Result<&'a Iface> {
    if needs_tc {
        if !view.tc {
            bail!(tr!(
                fr: "'{label}' n'a pas 'tc' (iproute2). Installez-le dans la VM, ou utilisez une image du catalogue.",
                en: "'{label}' has no 'tc' (iproute2). Install it in the VM, or use a catalog image.",
            ));
        }
        let missing: Vec<&str> = MODULES
            .into_iter()
            .filter(|m| !view.modules.iter().any(|v| v == m))
            .collect();
        if !missing.is_empty() {
            bail!(tr!(
                fr: "'{label}' n'a pas les modules du noyau nécessaires : {}.",
                en: "'{label}' lacks the required kernel modules: {}.",
                missing.join(", ")
            ));
        }
    }
    view.iface(mac).with_context(|| {
        tr!(
            fr: "Carte réseau du lab ({mac}) introuvable dans '{label}'.",
            en: "Cannot find the lab network card ({mac}) in '{label}'.",
        )
    })
}

/// Reconstruit l'arbre `tc` de la machine pour qu'il corresponde exactement à `plan`.
pub(crate) fn sync(access: &GuestAccess, mac: &str, plan: &TreePlan) -> Result<()> {
    let view = read(access)?;
    let iface = lab_iface(&view, mac, &access.label, !plan.is_empty())?;
    let control = view.control.with_context(|| {
        tr!(
            fr: "Connexion SSH de contrôle illisible dans '{}' ($SSH_CONNECTION).",
            en: "Cannot read the SSH control connection in '{}' ($SSH_CONNECTION).",
            access.label
        )
    })?;
    let lines = batch(plan, iface, control);
    if lines.is_empty() {
        return Ok(());
    }
    let mut input = lines.join("\n");
    input.push('\n');
    let output = access.exec("sudo -n tc -batch -", Some(input.as_bytes()))?;
    if output.code != Some(0) {
        bail!(tr!(
            fr: "tc a échoué dans '{}' : {}",
            en: "tc failed in '{}': {}",
            access.label,
            output.stderr.trim()
        ));
    }
    Ok(())
}

/// Présence d'une panne invité d'après l'arbre lu.
pub(crate) fn presence(
    fault: &Fault,
    iface: Option<&Iface>,
    expected_drops: usize,
) -> FaultPresence {
    let Some(iface) = iface else {
        return FaultPresence::Unknown;
    };
    if !iface.has_virtum_root() {
        return FaultPresence::Missing;
    }
    let present = match fault {
        Fault::Latency { .. } => iface.netem().is_some_and(|n| n.contains(" delay ")),
        Fault::Loss { .. } => iface.netem().is_some_and(|n| n.contains(" loss ")),
        Fault::Partition { .. } => iface.drop_filters() >= expected_drops,
        _ => return FaultPresence::Unknown,
    };
    if present {
        FaultPresence::Present
    } else {
        FaultPresence::Missing
    }
}

/// Lit l'arbre de la carte du lab pour `status` ; `None` si l'invité ne répond pas.
pub(crate) fn read_iface(access: &GuestAccess, mac: &str) -> Option<Iface> {
    read(access).ok()?.iface(mac).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIEW: &str = "conn 192.168.163.1 40122 192.168.163.172 22
tc-ok
mod-ok sch_prio
mod-ok sch_netem
mod-ok cls_u32
mod-ok act_gact
if enp1s0 52:54:00:7f:a3:99
q qdisc prio 1: root refcnt 2 bands 3 priomap 2 2 2 2 2 2 2 2 2 2 2 2 2 2 2 2
q qdisc netem 30: parent 1:3 limit 1000 delay 200ms  50ms loss 10%
f filter protocol ip pref 1 u32 chain 0
f filter protocol ip pref 2 u32 chain 0 fh 801::800 order 2048 key ht 801 bkt 0 terminal flowid ???  not_in_hw
f   match c0a8a336/ffffffff at 16
f \taction order 1: gact action drop
if docker0 02:42:ac:11:00:02
q qdisc noqueue 0: root refcnt 2
";

    fn ip(id: &str) -> Result<Ipv4Addr> {
        Ok(match id {
            "vm-db" => Ipv4Addr::new(192, 168, 163, 54),
            "vm-cache" => Ipv4Addr::new(192, 168, 163, 80),
            other => bail!("inconnue : {other}"),
        })
    }

    #[test]
    fn view_is_parsed() {
        let view = parse_view(VIEW);
        assert_eq!(view.control, Some((Ipv4Addr::new(192, 168, 163, 1), 22)));
        assert!(view.tc);
        assert_eq!(view.modules.len(), 4);
        let iface = view.iface("52:54:00:7F:A3:99").unwrap();
        assert_eq!(iface.name, "enp1s0");
        assert!(iface.has_virtum_root() && iface.has_custom_root());
        assert!(iface.netem().unwrap().contains("delay 200ms"));
        assert_eq!(iface.drop_filters(), 1);
        let docker = view.iface("02:42:ac:11:00:02").unwrap();
        assert!(!docker.has_custom_root(), "racine par défaut (0:)");
        assert!(parse_view("if bad;name 52:54:00:00:00:01")
            .ifaces
            .is_empty());
    }

    #[test]
    fn plan_from_faults() {
        let latency = Fault::Latency {
            delay_ms: 200,
            jitter_ms: Some(50),
            to: vec!["vm-db".into()],
        };
        let loss = Fault::Loss {
            per_mille: 100,
            to: vec!["vm-db".into()],
        };
        let partition = Fault::Partition {
            peers: vec!["vm-cache".into()],
            group: "vm-web/1".into(),
        };
        let p = plan(&[&latency, &loss, &partition], &ip).unwrap();
        assert_eq!(p.delay_ms, Some(200));
        assert_eq!(p.loss_per_mille, Some(100));
        assert_eq!(p.to, [Ipv4Addr::new(192, 168, 163, 54)]);
        assert_eq!(p.drop, [Ipv4Addr::new(192, 168, 163, 80)]);

        let everywhere = Fault::Loss {
            per_mille: 100,
            to: vec![],
        };
        let err = plan(&[&latency, &everywhere], &ip).unwrap_err().to_string();
        assert!(err.contains("--to"), "{err}");
        assert!(plan(&[&Fault::Freeze], &ip).unwrap().is_empty());
    }

    fn control() -> (Ipv4Addr, u16) {
        (Ipv4Addr::new(192, 168, 163, 1), 22)
    }

    #[test]
    fn batch_without_to_and_exemption_first() {
        let iface = Iface {
            name: "enp1s0".into(),
            qdiscs: vec!["qdisc fq_codel 0: root refcnt 2".into()],
            ..Default::default()
        };
        let p = TreePlan {
            delay_ms: Some(200),
            loss_per_mille: Some(25),
            drop: vec![Ipv4Addr::new(192, 168, 163, 80)],
            ..Default::default()
        };
        assert_eq!(
            batch(&p, &iface, control()),
            [
                "qdisc add dev enp1s0 root handle 1: prio bands 3 priomap 2 2 2 2 2 2 2 2 2 2 2 2 2 2 2 2",
                "qdisc add dev enp1s0 parent 1:3 handle 30: netem delay 200ms loss 2.5%",
                "filter add dev enp1s0 parent 1: protocol ip prio 1 u32 match ip dst 192.168.163.1/32 match ip sport 22 0xffff flowid 1:1",
                "filter add dev enp1s0 parent 1: protocol ip prio 2 u32 match ip dst 192.168.163.80/32 action drop",
            ]
        );
    }

    #[test]
    fn batch_with_to_replaces_the_previous_root() {
        let view = parse_view(VIEW);
        let iface = view.iface("52:54:00:7f:a3:99").unwrap();
        let p = TreePlan {
            delay_ms: Some(100),
            jitter_ms: Some(10),
            to: vec![Ipv4Addr::new(192, 168, 163, 54)],
            ..Default::default()
        };
        let lines = batch(&p, iface, control());
        assert_eq!(lines[0], "qdisc del dev enp1s0 root");
        assert!(lines[1].ends_with("priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0"));
        assert!(lines[2].ends_with("netem delay 100ms 10ms"));
        assert!(lines[3].contains("prio 1 u32 match ip dst 192.168.163.1/32 match ip sport 22"));
        assert!(lines[4].ends_with("match ip dst 192.168.163.54/32 flowid 1:3"));
        assert_eq!(lines.len(), 5);
    }

    #[test]
    fn partition_only_and_empty_plans() {
        let view = parse_view(VIEW);
        let iface = view.iface("52:54:00:7f:a3:99").unwrap();
        assert_eq!(
            batch(&TreePlan::default(), iface, control()),
            ["qdisc del dev enp1s0 root"],
            "plus aucune panne : la racine part"
        );
        let clean = Iface {
            name: "enp1s0".into(),
            qdiscs: vec!["qdisc noqueue 0: root refcnt 2".into()],
            ..Default::default()
        };
        assert!(batch(&TreePlan::default(), &clean, control()).is_empty());
        let p = TreePlan {
            drop: vec![Ipv4Addr::new(192, 168, 163, 54)],
            ..Default::default()
        };
        let lines = batch(&p, &clean, control());
        assert!(lines[0].ends_with("priomap 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0"));
        assert!(!lines.iter().any(|l| l.contains("netem")));
    }

    #[test]
    fn every_value_in_a_command_is_from_a_safe_set() {
        let view = parse_view(VIEW);
        let iface = view.iface("52:54:00:7f:a3:99").unwrap();
        let p = TreePlan {
            delay_ms: Some(60_000),
            jitter_ms: Some(1),
            loss_per_mille: Some(1000),
            to: vec![Ipv4Addr::new(10, 0, 0, 1)],
            drop: vec![Ipv4Addr::new(10, 0, 0, 2)],
        };
        for line in batch(&p, iface, control()) {
            assert!(
                line.chars()
                    .all(|c| c.is_ascii_alphanumeric() || " .:/%_-".contains(c)),
                "{line}"
            );
        }
    }

    #[test]
    fn presence_from_the_tree() {
        let view = parse_view(VIEW);
        let iface = view.iface("52:54:00:7f:a3:99");
        let latency = Fault::Latency {
            delay_ms: 200,
            jitter_ms: None,
            to: vec![],
        };
        assert_eq!(presence(&latency, iface, 0), FaultPresence::Present);
        let partition = Fault::Partition {
            peers: vec!["vm-db".into()],
            group: "g".into(),
        };
        assert_eq!(presence(&partition, iface, 1), FaultPresence::Present);
        assert_eq!(presence(&partition, iface, 2), FaultPresence::Missing);
        assert_eq!(presence(&latency, None, 0), FaultPresence::Unknown);
        let rebooted = Iface {
            qdiscs: vec!["qdisc fq_codel 0: root refcnt 2".into()],
            ..Default::default()
        };
        assert_eq!(
            presence(&latency, Some(&rebooted), 0),
            FaultPresence::Missing
        );
    }
}
