//! `virtum chaos` : analyse des sous-commandes et affichage.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};

use super::fault::{self, Fault};
use super::{ActiveFault, FaultPresence, Scope, Target};
use crate::cli::ChaosAction;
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
        ChaosAction::Bandwidth { vm, rate } => {
            let fault = Fault::Bandwidth {
                rate_bits: fault::parse_rate(&rate)?,
            };
            apply_one(&vm, fault).await
        }
        ChaosAction::Disconnect { vm } => apply_one(&vm, Fault::Disconnect).await,
        ChaosAction::Freeze { vm } => apply_one(&vm, Fault::Freeze).await,
        ChaosAction::Crash { vm, yes } => {
            let target = super::resolve(&vm).await?;
            if !yes && !confirm_crash(&target.label)? {
                crate::verr!(fr: "Arrêt brutal annulé.", en: "Crash cancelled.");
                return Ok(());
            }
            apply_target(&target, Fault::Crash).await
        }
        ChaosAction::SlowDisk { vm, iops, bps } => {
            apply_one(&vm, fault::slow_disk(iops, bps.as_deref())?).await
        }
        ChaosAction::Latency {
            vm,
            delay,
            jitter,
            to,
        } => {
            let to = vm_ids(&to).await?;
            apply_one(&vm, fault::latency(&delay, jitter.as_deref(), to)?).await
        }
        ChaosAction::Loss { vm, percent, to } => {
            let fault = Fault::Loss {
                per_mille: fault::parse_percent(&percent)?,
                to: vm_ids(&to).await?,
            };
            apply_one(&vm, fault).await
        }
        ChaosAction::Partition { vms } => {
            let mut targets = Vec::new();
            for vm in &vms {
                targets.push(super::resolve(vm).await?);
            }
            let names = names().await?;
            let applied = super::apply_partition(&targets).await?;
            for a in &applied {
                print_applied(a, &names);
            }
            if let Some(first) = applied.first() {
                lift_hint(&first.id);
            }
            Ok(())
        }
        ChaosAction::Status { targets, file } => {
            let scope = scope(&targets, file).await?;
            print_status(&super::status(&scope).await?, &names().await?)
        }
        ChaosAction::Heal { targets, file } => {
            let scope = scope(&targets, file).await?;
            heal(&scope).await
        }
    }
}

async fn apply_one(reference: &str, fault: Fault) -> Result<()> {
    let target = super::resolve(reference).await?;
    apply_target(&target, fault).await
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

fn namer(names: &BTreeMap<String, String>) -> impl Fn(&str) -> String + '_ {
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

async fn apply_target(target: &Target, fault: Fault) -> Result<()> {
    let applied = super::apply(target, fault).await?;
    print_applied(&applied, &names().await?);
    if !applied.already {
        lift_hint(&applied.id);
    }
    Ok(())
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

fn print_status(report: &super::StatusReport, names: &BTreeMap<String, String>) -> Result<()> {
    for (label, err) in &report.unreadable {
        crate::verr!(
            fr: "État des pannes de {label} illisible ({err}). virtum chaos heal {label} remet tout à zéro.",
            en: "Fault state of {label} is unreadable ({err}). virtum chaos heal {label} resets everything."
        );
    }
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
