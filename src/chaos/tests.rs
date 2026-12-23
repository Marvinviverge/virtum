//! Orchestration des pannes avec le faux moteur et un état Virtum isolé.

// Marque ce fichier comme du code de test pour tests/i18n_coverage.rs (le module est
// déjà compilé seulement pour les tests).
#[cfg(test)]
use super::*;
use crate::hypervisor::fake::{FakeHypervisor, FakeVm, Installed};
use crate::hypervisor::ChaosCaps;
use crate::metadata::Metadata;

struct Env {
    _state: crate::test_env::IsolatedVirtumState,
    hv: Installed,
    paths: VirtumPaths,
    rt: tokio::runtime::Runtime,
}

fn instance(id: &str, name: &str, lab: Option<&str>) -> Instance {
    let lab = lab.map_or(String::new(), |l| format!(r#","lab_name":"{l}""#));
    serde_json::from_str(&format!(
        r#"{{"id":"{id}","name":"{name}","os":"debian-13","status":"running","user":"virtum",
            "hostname":"{name}","created_at":"2026-12-19T09:00:00Z"{lab}}}"#
    ))
    .unwrap()
}

/// `web` et `db` (lab `demo`) et `solo` (hors lab), en marche.
fn env() -> Env {
    let state = crate::test_env::isolated_virtum_state();
    let paths = config::ensure_layout_blocking().unwrap();
    let hv = FakeHypervisor::install();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let instances = vec![
        instance("vm-aaaa00000001", "web", Some("demo")),
        instance("vm-aaaa00000002", "db", Some("demo")),
        instance("vm-aaaa00000003", "solo", None),
    ];
    for i in &instances {
        hv.add_vm(&i.id, FakeVm::new(VmState::Running));
        std::fs::create_dir_all(paths.instances.join(&i.id)).unwrap();
    }
    rt.block_on(metadata::save_metadata(
        &paths.metadata,
        &Metadata { instances },
    ))
    .unwrap();
    Env {
        _state: state,
        hv,
        paths,
        rt,
    }
}

impl Env {
    fn target(&self, name: &str) -> Target {
        self.rt.block_on(resolve(name)).unwrap()
    }

    fn apply(&self, name: &str, fault: Fault) -> Result<Applied> {
        let target = self.target(name);
        self.rt.block_on(apply(&target, fault))
    }

    fn status(&self, scope: Scope) -> Vec<ActiveFault> {
        self.rt.block_on(status(&scope)).unwrap().faults
    }

    fn heal(&self, scope: Scope) -> HealReport {
        self.rt.block_on(heal(&scope)).unwrap()
    }

    fn state_file(&self, name: &str) -> PathBuf {
        state::state_path(&self.target(name).instance_dir)
    }
}

const MBIT2: Fault = Fault::Bandwidth {
    rate_bits: 2_000_000,
};

#[test]
fn apply_check_and_heal_a_host_fault() {
    let env = env();
    let applied = env.apply("web", MBIT2).unwrap();
    assert_eq!(applied.id, "web/1");
    assert!(!applied.already && applied.replaced.is_none());
    let readings = env.hv.vm("vm-aaaa00000001").unwrap().chaos;
    assert_eq!(readings.bandwidth, Some(Rate::from_kib_per_sec(244)));

    let active = env.status(Scope::All);
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id(), "web/1");
    assert_eq!(active[0].presence, FaultPresence::Present);
    assert!(!active[0].stored.pending);

    let report = env.heal(Scope::All);
    assert_eq!(report.healed.len(), 1);
    assert!(!report.healed[0].vanished);
    assert_eq!(
        env.hv.vm("vm-aaaa00000001").unwrap().chaos,
        ChaosReadings::default()
    );
    assert!(!env.state_file("web").exists(), "état supprimé");

    let again = env.heal(Scope::All);
    assert!(
        again.healed.is_empty() && again.failed.is_empty(),
        "idempotent"
    );
}

#[test]
fn same_kind_is_replaced_and_toggles_are_not_stacked() {
    let env = env();
    env.apply("web", MBIT2).unwrap();
    let second = env
        .apply("web", Fault::Bandwidth { rate_bits: 512_000 })
        .unwrap();
    assert_eq!(second.id, "web/2");
    assert_eq!(second.replaced.as_deref(), Some("web/1"));
    assert_eq!(env.status(Scope::All).len(), 1);
    assert_eq!(
        env.hv.vm("vm-aaaa00000001").unwrap().chaos.bandwidth,
        Some(Rate::from_bits_per_sec(512_000))
    );

    env.apply("db", Fault::Disconnect).unwrap();
    let again = env.apply("db", Fault::Disconnect).unwrap();
    assert!(again.already);
    assert_eq!(again.id, "db/1");
}

#[test]
fn refusals_leave_nothing_recorded() {
    let env = env();
    env.hv.set_chaos_caps(ChaosCaps {
        disk_limit: false,
        ..ChaosCaps::ALL
    });
    let disk = Fault::SlowDisk {
        iops: Some(50),
        bytes_per_sec: None,
    };
    let err = env.apply("web", disk).unwrap_err().to_string();
    assert!(err.contains("slow-disk"), "{err}");

    env.hv
        .add_vm("vm-aaaa00000002", FakeVm::new(VmState::ShutOff));
    let err = env.apply("db", Fault::Freeze).unwrap_err().to_string();
    assert!(err.contains("virtum start db"), "{err}");

    let mut foreign = FakeVm::new(VmState::Running);
    foreign.foreign_owner = Some("autre".into());
    env.hv.add_vm("vm-aaaa00000003", foreign);
    assert!(env.apply("solo", Fault::Freeze).is_err());

    assert!(env.status(Scope::All).is_empty());
    for name in ["web", "db", "solo"] {
        assert!(!env.state_file(name).exists(), "{name}");
    }
}

#[test]
fn engine_failure_is_undone() {
    let env = env();
    env.hv.fail_chaos();
    assert!(env.apply("web", MBIT2).is_err());
    assert!(
        !env.state_file("web").exists(),
        "rien d'enregistré après l'échec"
    );

    // Une panne déjà enregistrée qu'on ne peut pas lever reste enregistrée.
    let env = {
        drop(env);
        self::env()
    };
    env.apply("web", MBIT2).unwrap();
    env.hv.fail_chaos();
    let report = env.heal(Scope::All);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, "web/1");
    assert_eq!(env.status(Scope::All).len(), 1);
}

#[test]
fn missing_and_vanished_faults() {
    let env = env();
    env.apply("web", Fault::Freeze).unwrap();
    env.apply("db", Fault::Disconnect).unwrap();
    // Reprise hors de Virtum, et `db` arrêtée hors de Virtum.
    hypervisor::current().resume("vm-aaaa00000001").unwrap();
    env.hv
        .add_vm("vm-aaaa00000002", FakeVm::new(VmState::ShutOff));

    let active = env.status(Scope::All);
    assert!(active.iter().all(|f| f.presence == FaultPresence::Missing));

    let report = env.heal(Scope::All);
    let db = report.healed.iter().find(|h| h.id == "db/1").unwrap();
    assert!(db.vanished, "VM arrêtée : entrée retirée sans action");
    assert!(env.status(Scope::All).is_empty());
}

#[test]
fn scopes_and_single_fault() {
    let env = env();
    env.apply("web", Fault::Freeze).unwrap();
    env.apply("web", MBIT2).unwrap();
    env.apply("solo", Fault::Disconnect).unwrap();

    assert_eq!(env.status(Scope::Lab("demo".into())).len(), 2);
    assert_eq!(env.status(Scope::Lab("autre".into())).len(), 0);
    let web = env.target("web");
    let one = env.status(Scope::Targets(vec![(web.clone(), Some(2))]));
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].stored.fault, MBIT2);

    let report = env.heal(Scope::Targets(vec![(web, Some(2))]));
    assert_eq!(report.healed.len(), 1);
    assert_eq!(env.status(Scope::All).len(), 2, "le gel et solo restent");

    let report = env.heal(Scope::Lab("demo".into()));
    assert_eq!(report.healed[0].fault, Fault::Freeze);
    assert_eq!(env.status(Scope::All).len(), 1, "solo hors du lab");
}

#[test]
fn stopping_a_vm_lifts_its_faults() {
    let env = env();
    env.apply("web", Fault::Freeze).unwrap();
    env.apply("web", MBIT2).unwrap();
    env.rt.block_on(vm::stop_vm_async("web")).unwrap();

    assert!(!env.state_file("web").exists());
    let calls = env.hv.calls();
    let resume = calls.iter().position(|c| c == "resume vm-aaaa00000001");
    let shutdown = calls.iter().position(|c| c == "shutdown vm-aaaa00000001");
    assert!(resume < shutdown && resume.is_some(), "{calls:?}");
}

#[test]
fn crash_is_recorded_after_the_kill() {
    let env = env();
    env.apply("db", MBIT2).unwrap();
    let applied = env.apply("db", Fault::Crash).unwrap();
    // L'arrêt a vidé l'état : la numérotation repart de 1.
    assert_eq!(applied.id, "db/1");
    assert_eq!(
        env.hv.vm("vm-aaaa00000002").unwrap().state,
        VmState::ShutOff
    );
    let active = env.status(Scope::All);
    assert_eq!(active.len(), 1, "le débit a disparu avec l'arrêt");
    assert_eq!(active[0].stored.fault, Fault::Crash);
    assert_eq!(active[0].presence, FaultPresence::Present);
}

#[test]
fn unreadable_state_is_reset_by_heal() {
    let env = env();
    env.apply("web", MBIT2).unwrap();
    std::fs::write(env.state_file("web"), "{abîmé").unwrap();
    let report = env.rt.block_on(status(&Scope::All)).unwrap();
    assert_eq!(report.unreadable.len(), 1);

    let report = env.heal(Scope::All);
    assert_eq!(report.reset.len(), 1);
    assert!(!env.state_file("web").exists());
    assert_eq!(
        env.hv.vm("vm-aaaa00000001").unwrap().chaos,
        ChaosReadings::default()
    );
}

#[test]
fn ps_and_plan_mention_recorded_faults() {
    let env = env();
    assert!(ps_footer(&env.paths, &[]).is_none());
    env.apply("web", Fault::Freeze).unwrap();
    env.apply("web", MBIT2).unwrap();
    let metadata = env
        .rt
        .block_on(metadata::load_metadata(&env.paths.metadata))
        .unwrap();
    let footer = ps_footer(&env.paths, &metadata.instances).unwrap();
    assert!(footer.contains("web (freeze, bandwidth)"), "{footer}");
    let warnings = plan_warnings(&env.paths, &metadata::instances_for_lab(&metadata, "demo"));
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].starts_with("web"), "{}", warnings[0]);
}

#[test]
fn fault_references() {
    assert_eq!(split_fault_ref("web/2").unwrap(), ("web", Some(2)));
    assert_eq!(split_fault_ref("web").unwrap(), ("web", None));
    assert!(split_fault_ref("web/x").is_err());
    assert!(split_fault_ref("/2").is_err());
}

/// Audit run-5 : un invité injoignable (ici sans adresse) fait échouer la levée de sa
/// panne invité, sans empêcher celle des pannes hôte, les siennes comme celles des autres
/// machines (levées dans une première passe, avant toute synchronisation par l'invité).
#[test]
fn host_faults_are_lifted_everywhere_before_guest_syncs() {
    let env = env();
    env.apply("web", MBIT2).unwrap();
    env.apply("db", Fault::Disconnect).unwrap();
    // Panne invité enregistrée sur web (l'appliquer passerait par SSH).
    let web = env.target("web");
    state::update(&env.paths.metadata, &web.instance_dir, |s| {
        let id = s.add_pending(Fault::Latency {
            delay_ms: 100,
            jitter_ms: None,
            to: Vec::new(),
        });
        s.confirm(id);
    })
    .unwrap();

    let report = env.heal(Scope::All);
    let healed: Vec<&str> = report.healed.iter().map(|h| h.id.as_str()).collect();
    assert_eq!(healed, ["web/1", "db/1"]);
    assert_eq!(report.failed.len(), 1);
    assert_eq!(report.failed[0].0, "web/2");
    assert_eq!(
        env.hv.vm("vm-aaaa00000002").unwrap().chaos,
        ChaosReadings::default()
    );
}
