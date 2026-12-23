//! `virtum chaos` : analyse des sous-commandes et affichage.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};

use super::fault::{self, Fault};
use super::{ActiveFault, Applied, FaultPresence, Scope, Target};
use crate::cli::{ChaosAction, HoldArgs};
use crate::metadata;
use crate::tr;
use crate::virtumfile;

fn block_on<T>(future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .context(tr!(
            fr: "Impossible de démarrer le runtime Tokio",
            en: "Cannot start the Tokio runtime"
        ))?
        .block_on(future)
}

pub fn command(action: ChaosAction) -> Result<()> {
    block_on(run(action))
}

async fn run(action: ChaosAction) -> Result<()> {
    match action {
        ChaosAction::Bandwidth { vm, rate, hold } => {
            let hold = hold_duration(&hold)?;
            let fault = Fault::Bandwidth {
                rate_bits: fault::parse_rate(&rate)?,
            };
            finish(vec![apply_one(&vm, fault).await?], hold).await
        }
        ChaosAction::Disconnect { vm, hold } => {
            let hold = hold_duration(&hold)?;
            finish(vec![apply_one(&vm, Fault::Disconnect).await?], hold).await
        }
        ChaosAction::Freeze { vm, hold } => {
            let hold = hold_duration(&hold)?;
            finish(vec![apply_one(&vm, Fault::Freeze).await?], hold).await
        }
        ChaosAction::Crash { vm, yes, hold } => {
            let hold = hold_duration(&hold)?;
            let target = super::resolve(&vm).await?;
            if !yes && !confirm_crash(&target.label)? {
                crate::verr!(fr: "Arrêt brutal annulé.", en: "Crash cancelled.");
                return Ok(());
            }
            finish(vec![apply_target(&target, Fault::Crash).await?], hold).await
        }
        ChaosAction::SlowDisk {
            vm,
            iops,
            bps,
            hold,
        } => {
            let hold = hold_duration(&hold)?;
            let fault = fault::slow_disk(iops, bps.as_deref())?;
            finish(vec![apply_one(&vm, fault).await?], hold).await
        }
        ChaosAction::Latency {
            vm,
            delay,
            jitter,
            to,
            hold,
        } => {
            let hold = hold_duration(&hold)?;
            let to = vm_ids(&to).await?;
            let fault = fault::latency(&delay, jitter.as_deref(), to)?;
            finish(vec![apply_one(&vm, fault).await?], hold).await
        }
        ChaosAction::Loss {
            vm,
            percent,
            to,
            hold,
        } => {
            let hold = hold_duration(&hold)?;
            let fault = Fault::Loss {
                per_mille: fault::parse_percent(&percent)?,
                to: vm_ids(&to).await?,
            };
            finish(vec![apply_one(&vm, fault).await?], hold).await
        }
        ChaosAction::Partition { vms, hold } => {
            let hold = hold_duration(&hold)?;
            let mut targets = Vec::new();
            for vm in &vms {
                targets.push(super::resolve(vm).await?);
            }
            let applied = super::apply_partition(&targets).await?;
            let names = names().await?;
            for a in &applied {
                print_applied(a, &names);
            }
            finish(applied, hold).await
        }
        ChaosAction::Run {
            scenario,
            file,
            hold,
        } => run_scenario(&scenario, file, hold_duration(&hold)?).await,
        ChaosAction::Status {
            targets,
            file,
            json,
        } => {
            let scope = scope(&targets, file).await?;
            let report = super::status(&scope).await?;
            let names = names().await?;
            if json {
                print_unreadable(&report);
                let value = super::json::status(&report, &namer(&names));
                println!("{}", serde_json::to_string_pretty(&value)?);
                Ok(())
            } else {
                print_status(&report, &names)
            }
        }
        ChaosAction::Heal { targets, file } => {
            let scope = scope(&targets, file).await?;
            heal(&scope).await
        }
    }
}

fn hold_duration(hold: &HoldArgs) -> Result<Option<Duration>> {
    hold.duration.as_deref().map(fault::parse_hold).transpose()
}

async fn apply_one(reference: &str, fault: Fault) -> Result<Applied> {
    let target = super::resolve(reference).await?;
    apply_target(&target, fault).await
}

/// Après l'application : indication pour lever, ou attente de l'échéance `--duration`
/// (ou d'un signal) puis levée des pannes que la commande a posées.
async fn finish(applied: Vec<Applied>, hold: Option<Duration>) -> Result<()> {
    let fresh: Vec<Applied> = applied.into_iter().filter(|a| !a.already).collect();
    let Some(first) = fresh.first() else {
        return Ok(());
    };
    let Some(duration) = hold else {
        lift_hint(&first.id);
        return Ok(());
    };
    let until = jiff::SignedDuration::try_from(duration)
        .ok()
        .and_then(|d| jiff::Timestamp::now().checked_add(d).ok())
        .context(tr!(fr: "Durée trop longue.", en: "Duration too long."))?;
    super::set_until(&fresh, until).await?;
    crate::verr!(
        fr: "Levée automatique dans {} (Ctrl-C pour lever maintenant)…",
        en: "Automatic lift in {} (Ctrl-C to lift now)…",
        fault::format_hold(duration)
    );
    wait_or_signal(duration).await;
    let report = super::lift(&fresh).await?;
    report_lift(&report)
}

/// Attend `duration`, ou `SIGINT` (Ctrl-C), `SIGTERM` ou `SIGHUP` (terminal fermé). Les
/// gestionnaires restent en place ensuite : un second Ctrl-C n'interrompt pas la levée.
async fn wait_or_signal(duration: Duration) {
    use tokio::signal::unix::{signal, Signal, SignalKind};
    async fn recv(signal: &mut Option<Signal>) {
        match signal {
            Some(s) => {
                s.recv().await;
            }
            None => std::future::pending().await,
        }
    }
    let mut interrupt = signal(SignalKind::interrupt()).ok();
    let mut terminate = signal(SignalKind::terminate()).ok();
    let mut hangup = signal(SignalKind::hangup()).ok();
    tokio::select! {
        () = tokio::time::sleep(duration) => {}
        () = recv(&mut interrupt) => {}
        () = recv(&mut terminate) => {}
        () = recv(&mut hangup) => {}
    }
}

/// Sortie de la levée automatique. Écrite sans paniquer : après `SIGHUP`, le terminal
/// n'existe plus.
fn report_lift(report: &super::HealReport) -> Result<()> {
    use std::io::Write;
    let mut out = std::io::stdout();
    for healed in &report.healed {
        let _ = writeln!(
            out,
            "{}",
            tr!(fr: "Panne {} levée.", en: "Fault {} lifted.", healed.id)
        );
    }
    if report.failed.is_empty() {
        return Ok(());
    }
    let mut err = std::io::stderr();
    for (id, cause) in &report.failed {
        let _ = writeln!(
            err,
            "{}",
            tr!(fr: "erreur [{id}] : {cause}", en: "error [{id}]: {cause}")
        );
    }
    bail!(tr!(
        fr: "{} panne(s) n'ont pas pu être levées ; elles restent enregistrées (virtum chaos status).",
        en: "{} fault(s) could not be lifted; they stay recorded (virtum chaos status).",
        report.failed.len()
    ));
}

/// `virtum chaos run` : tout est validé avant ; un échec en route défait ce que la
/// commande a déjà appliqué.
async fn run_scenario(
    path: &std::path::Path,
    file: Option<PathBuf>,
    hold: Option<Duration>,
) -> Result<()> {
    let scenario = super::scenario::load(path, file).await?;
    let hold = hold.or(scenario.duration);
    let names = names().await?;
    let mut applied: Vec<Applied> = Vec::new();
    for step in scenario.steps {
        if let Some((after, machine)) = &step.deferred {
            crate::verr!(
                fr: "{}:{} posée après la ligne {after} : celle-ci passe par SSH dans {machine}.",
                en: "{}:{} applied after line {after}: that one goes through SSH into {machine}.",
                path.display(),
                step.line
            );
        }
        let result = match step.action {
            super::scenario::Action::One(target, fault) => {
                super::apply(&target, fault).await.map(|a| vec![a])
            }
            super::scenario::Action::Partition(targets) => super::apply_partition(&targets).await,
        };
        match result {
            Ok(list) => {
                for a in &list {
                    print_applied(a, &names);
                }
                applied.extend(list);
            }
            Err(err) => {
                let fresh: Vec<Applied> = applied.into_iter().filter(|a| !a.already).collect();
                if !fresh.is_empty() {
                    let ids: Vec<&str> = fresh.iter().map(|a| a.id.as_str()).collect();
                    match super::lift(&fresh).await {
                        Ok(report) if report.failed.is_empty() => crate::verr!(
                            fr: "Pannes déjà appliquées défaites : {}.",
                            en: "Faults already applied were undone: {}.",
                            ids.join(", ")
                        ),
                        _ => crate::verr!(
                            fr: "Pannes déjà appliquées, à lever : virtum chaos heal {}",
                            en: "Faults already applied, to lift: virtum chaos heal {}",
                            ids.join(" ")
                        ),
                    }
                }
                return Err(err.context(format!("{}:{}", path.display(), step.line)));
            }
        }
    }
    finish(applied, hold).await
}

/// Ids des VM citées par `--to`.
async fn vm_ids(references: &[String]) -> Result<Vec<String>> {
    let mut ids = Vec::new();
    for reference in references {
        let id = super::resolve(reference).await?.vm_id;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Nom affiché de chaque VM de l'état, par id.
async fn names() -> Result<BTreeMap<String, String>> {
    let paths = crate::config::ensure_layout().await?;
    let metadata = metadata::load_metadata(&paths.metadata).await?;
    Ok(metadata
        .instances
        .iter()
        .map(|i| (i.id.clone(), i.name.clone().unwrap_or_else(|| i.id.clone())))
        .collect())
}

pub(super) fn namer(names: &BTreeMap<String, String>) -> impl Fn(&str) -> String + '_ {
    |id| names.get(id).cloned().unwrap_or_else(|| id.to_string())
}

fn print_applied(applied: &super::Applied, names: &BTreeMap<String, String>) {
    let detail = applied.fault.detail(&namer(names));
    let line = format!("{}  {}  {detail}", applied.id, applied.fault.kind());
    let line = line.trim_end();
    if applied.already {
        println!(
            "{line}  {}",
            tr!(fr: "(déjà en place)", en: "(already in place)")
        );
        return;
    }
    match &applied.replaced {
        Some(old) => println!(
            "{line}  {}",
            tr!(fr: "(remplace {old})", en: "(replaces {old})")
        ),
        None => println!("{line}"),
    }
}

fn lift_hint(id: &str) {
    crate::verr!(
        fr: "Levez-la avec : virtum chaos heal {id}   (ou : virtum chaos heal)",
        en: "Lift it with: virtum chaos heal {id}   (or: virtum chaos heal)"
    );
}

async fn apply_target(target: &Target, fault: Fault) -> Result<Applied> {
    let applied = super::apply(target, fault).await?;
    print_applied(&applied, &names().await?);
    Ok(applied)
}

/// Confirmation de l'arrêt brutal ; sans terminal, refus (il faut `--yes`).
fn confirm_crash(label: &str) -> Result<bool> {
    use std::io::{self, IsTerminal, Write};
    if !io::stdin().is_terminal() {
        bail!(tr!(
            fr: "Arrêt brutal de '{label}' refusé sans terminal interactif : ajoutez --yes pour confirmer.",
            en: "Refusing to crash '{label}' without an interactive terminal: add --yes to confirm.",
        ));
    }
    eprint!(
        "{}",
        tr!(
            fr: "L'arrêt brutal de '{label}' peut faire perdre des données non écrites sur son disque. Continuer ? [o/N] ",
            en: "Crashing '{label}' can lose data not yet written to its disk. Continue? [y/N] ",
        )
    );
    io::stderr().flush().ok();
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_err() {
        return Ok(false);
    }
    Ok(crate::i18n::confirmed(&line))
}

/// VM visées : celles citées (nom, id, ou `machine/n`), sinon le lab du Virtumfile (`-f`
/// ou `./Virtumfile`), sinon toutes les VM.
async fn scope(targets: &[String], file: Option<PathBuf>) -> Result<Scope> {
    if targets.is_empty() {
        let path = file.unwrap_or_else(|| PathBuf::from(virtumfile::DEFAULT_VIRTUMFILE));
        if path.is_file() {
            crate::mounts::ensure_virtumfile_outside_writable_shares(&path)?;
            return Ok(Scope::Lab(virtumfile::load(&path)?.name));
        }
        return Ok(Scope::All);
    }
    let paths = crate::config::ensure_layout().await?;
    let metadata = metadata::load_metadata(&paths.metadata).await?;
    let mut resolved = Vec::new();
    for text in targets {
        let (reference, id) = super::split_fault_ref(text)?;
        let instance = metadata::resolve_instance_ref(&metadata, reference)?;
        resolved.push((Target::from_instance(&paths, instance)?, id));
    }
    Ok(Scope::Targets(resolved))
}

fn since_label(since: &str) -> String {
    let Ok(ts) = since.parse::<jiff::Timestamp>() else {
        return "-".to_string();
    };
    let tz = jiff::tz::TimeZone::system();
    let at = ts.to_zoned_datetime(tz.clone());
    let today = jiff::Timestamp::now().to_zoned_datetime(tz).date();
    if at.date() == today {
        at.strftime("%H:%M").to_string()
    } else {
        at.strftime("%Y-%m-%d %H:%M").to_string()
    }
}

fn presence_note(fault: &ActiveFault) -> String {
    match (fault.presence, &fault.stored.fault) {
        (FaultPresence::Present, _) => String::new(),
        (FaultPresence::Missing, Fault::Crash) => {
            tr!(fr: "⚠ VM redémarrée", en: "⚠ VM restarted")
        }
        (FaultPresence::Missing, fault) if fault.is_guest() => tr!(
            fr: "⚠ absente (redémarrage de l'invité ?)",
            en: "⚠ missing (guest rebooted?)"
        ),
        (FaultPresence::Missing, _) => tr!(
            fr: "⚠ absente (VM arrêtée ou réglage retiré)",
            en: "⚠ missing (VM stopped or setting removed)"
        ),
        (FaultPresence::Unknown, _) => tr!(fr: "? invérifiable", en: "? unverifiable"),
    }
}

fn print_unreadable(report: &super::StatusReport) {
    for (label, err) in &report.unreadable {
        crate::verr!(
            fr: "État des pannes de {label} illisible ({err}). virtum chaos heal {label} remet tout à zéro.",
            en: "Fault state of {label} is unreadable ({err}). virtum chaos heal {label} resets everything."
        );
    }
}

fn print_status(report: &super::StatusReport, names: &BTreeMap<String, String>) -> Result<()> {
    print_unreadable(report);
    if report.faults.is_empty() {
        crate::vout!(fr: "Aucune panne active.", en: "No active fault.");
        return Ok(());
    }
    let rows: Vec<[String; 6]> = report
        .faults
        .iter()
        .map(|f| {
            let detail = [f.stored.fault.detail(&namer(names)), presence_note(f)]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("  ");
            [
                f.id(),
                f.target.label.clone(),
                f.stored.fault.kind().to_string(),
                if detail.is_empty() {
                    "-".into()
                } else {
                    detail
                },
                since_label(&f.stored.since),
                f.stored
                    .until
                    .as_deref()
                    .map_or_else(|| "-".to_string(), since_label),
            ]
        })
        .collect();
    let headers = [
        "ID",      // i18n-ok : en-tête lu par des scripts
        "MACHINE", // i18n-ok : en-tête lu par des scripts
        "FAULT",   // i18n-ok : en-tête lu par des scripts
        "DETAIL",  // i18n-ok : en-tête lu par des scripts
        "SINCE",   // i18n-ok : en-tête lu par des scripts
        "UNTIL",   // i18n-ok : en-tête lu par des scripts
    ];
    let mut widths = headers.map(|h| h.chars().count());
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let line = |cells: &[String]| {
        cells
            .iter()
            .zip(widths)
            .map(|(c, w)| format!("{c:<w$}"))
            .collect::<Vec<_>>()
            .join("  ")
            .trim_end()
            .to_string()
    };
    println!("{}", line(&headers.map(String::from)));
    for row in &rows {
        println!("{}", line(row));
    }
    Ok(())
}

async fn heal(scope: &Scope) -> Result<()> {
    // Une panne citée par son numéro doit exister.
    if let Scope::Targets(targets) = scope {
        for (target, id) in targets {
            let Some(id) = id else { continue };
            let known = super::state::load(&target.instance_dir)
                .map(|s| s.faults.iter().any(|f| f.id == *id))
                .unwrap_or(false);
            if !known {
                bail!(tr!(
                    fr: "Panne '{}' introuvable. Voir : virtum chaos status",
                    en: "Fault '{}' not found. See: virtum chaos status",
                    target.fault_id(*id)
                ));
            }
        }
    }
    let report = super::heal(scope).await?;
    for reset in &report.reset {
        crate::vout!(
            fr: "{}  état illisible : réglages de panne remis à zéro",
            en: "{}  unreadable state: fault settings reset",
            reset.label
        );
    }
    for healed in &report.healed {
        let note = if healed.vanished {
            tr!(fr: "retirée (déjà disparue)", en: "removed (already gone)")
        } else {
            tr!(fr: "levée", en: "lifted")
        };
        println!("{}  {}  {note}", healed.id, healed.fault.kind());
    }
    if report.healed.is_empty() && report.reset.is_empty() && report.failed.is_empty() {
        crate::vout!(fr: "Aucune panne active.", en: "No active fault.");
    }
    if report.failed.is_empty() {
        return Ok(());
    }
    for (id, err) in &report.failed {
        crate::verr!(fr: "erreur [{id}] : {err}", en: "error [{id}]: {err}");
    }
    bail!(tr!(
        fr: "{} panne(s) n'ont pas pu être levées ; elles restent enregistrées (virtum chaos status).",
        en: "{} fault(s) could not be lifted; they stay recorded (virtum chaos status).",
        report.failed.len()
    ));
}
