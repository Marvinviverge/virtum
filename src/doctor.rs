use std::io::{self, Write};
use std::path::Path;
use std::process::Command;

use crate::config;
use crate::hypervisor;
use crate::metadata::{self, Instance, InstanceStatus};
use crate::tr;
use crate::vm;
/// Résultat d'un contrôle de `virtum doctor`.
pub(crate) struct CheckResult {
    pub(crate) name: String,
    pub(crate) ok: bool,
    pub(crate) detail: String,
}

pub fn run() -> i32 {
    let paths = match config::ensure_layout_blocking() {
        Ok(paths) => paths,
        Err(err) => {
            let mut stdout = io::stdout().lock();
            let _ = writeln!(stdout, "Virtum doctor\n"); // i18n-ok
            let _ = writeln!(
                stdout,
                "{}",
                tr!(
                    fr: "  [FAIL] Arborescence Virtum — {err:#}",
                    en: "  [FAIL] Virtum directory tree — {err:#}"
                )
            );
            let _ = writeln!(
                stdout,
                "{}",
                tr!(
                    fr: "\nRésumé: impossible d'initialiser le répertoire Virtum.",
                    en: "\nSummary: cannot initialize the Virtum directory."
                )
            );
            return 1;
        }
    };

    // Même ordre qu'avant la couche hyperviseur : outils du moteur, ssh, hôte, puis
    // l'état des VM.
    let hv = hypervisor::current();
    let mut results = hv.doctor_tool_checks();
    results.push(check_binary(
        "ssh",
        &["-V"],
        &crate::host_packages::install_hint(crate::host_packages::SSH_CLIENT),
    ));
    results.extend(hv.doctor_host_checks(&paths));
    results.push(check_vm_base_images(&paths));
    results.push(check_orphans(&paths));
    results.push(check_ansible());

    print_report(&results)
}

pub(crate) fn check_binary(name: &str, version_args: &[&str], install_hint: &str) -> CheckResult {
    match Command::new(name).args(version_args).output() {
        Ok(output) if output.status.success() => CheckResult {
            name: name.to_string(),
            ok: true,
            detail: String::new(),
        },
        Ok(_) => CheckResult {
            name: name.to_string(),
            ok: false,
            detail: tr!(
                fr: "{name} est présent mais a échoué ({install_hint})",
                en: "{name} is present but failed ({install_hint})"
            ),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => CheckResult {
            name: name.to_string(),
            ok: false,
            detail: tr!(
                fr: "{name} introuvable dans le PATH. {install_hint}",
                en: "{name} not found in PATH. {install_hint}"
            ),
        },
        Err(e) => CheckResult {
            name: name.to_string(),
            ok: false,
            detail: tr!(fr: "Impossible d'exécuter {name}: {e}", en: "Cannot run {name}: {e}"),
        },
    }
}

/// Ansible est optionnel (section `ansible:`, v0.8) : jamais bloquant.
fn check_ansible() -> CheckResult {
    let detail = match Command::new("ansible-playbook").arg("--version").output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or(&tr!(fr: "présent", en: "present"))
            .trim()
            .to_string(),
        _ => tr!(
            fr: "absent (optionnel : requis seulement pour la section `ansible:` du Virtumfile ; \
                 {})",
            en: "missing (optional: only required for the `ansible:` section of the Virtumfile; \
                 {})",
            crate::host_packages::install_command(crate::host_packages::ANSIBLE)
        ),
    };
    CheckResult {
        name: "ansible-playbook".to_string(),
        ok: true,
        detail,
    }
}

fn check_vm_base_images(paths: &config::VirtumPaths) -> CheckResult {
    let metadata = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|rt| rt.block_on(metadata::load_metadata(&paths.metadata)));
    match metadata {
        Ok(metadata) => base_images_result(&metadata.instances, &paths.instances),
        Err(err) => CheckResult {
            name: base_images_check(),
            ok: false,
            detail: format!("{err:#}"),
        },
    }
}

fn base_images_check() -> String {
    tr!(fr: "Images de base des VM", en: "VM base images")
}

/// Chaque disque COW doit retrouver son image de base (sinon la VM ne démarre plus).
fn base_images_result(instances: &[Instance], instances_dir: &Path) -> CheckResult {
    let mut checked = 0;
    let mut broken = Vec::new();
    let mut unreadable = Vec::new();
    for instance in instances
        .iter()
        .filter(|i| i.status != InstanceStatus::Destroyed)
    {
        let disk_path = instances_dir.join(&instance.id).join("disk.qcow2");
        if !disk_path.is_file() {
            continue;
        }
        let label = instance.name.as_deref().unwrap_or(&instance.id);
        match crate::hypervisor::current().disk_base(&disk_path) {
            Ok(Some(base)) if !base.is_file() => {
                let base = base.display();
                broken.push(
                    tr!(fr: "{label} → {base} introuvable", en: "{label} → {base} not found"),
                );
            }
            Ok(_) => checked += 1,
            Err(err) => unreadable.push(format!("{label} : {err}")),
        }
    }

    // Disque illisible : on ne sait rien de son image de base. Surtout ne pas conseiller de
    // recréer une VM en bon état.
    if broken.is_empty() && !unreadable.is_empty() {
        return CheckResult {
            name: base_images_check(),
            ok: false,
            detail: unreadable.join(&tr!(fr: " ; ", en: "; ")),
        };
    }
    if broken.is_empty() {
        return CheckResult {
            name: base_images_check(),
            ok: true,
            detail: tr!(
                fr: "{checked} disque(s) de VM vérifié(s)",
                en: "{checked} VM disk(s) checked"
            ),
        };
    }
    let broken = broken.join(&crate::tr!(fr: " ; ", en: "; "));
    let mut detail = vec![tr!(
            fr: "{broken}. Restaurez le fichier d'origine ; ne le re-téléchargez pas avec \
                 `virtum pull` (une image différente rendrait le disque incohérent) — sinon \
                 recréez la VM.",
            en: "{broken}. Restore the original file; do not download it again with \
                 `virtum pull` (a different image would make the disk inconsistent) — otherwise \
                 recreate the VM."
    )];
    detail.extend(unreadable);
    CheckResult {
        name: base_images_check(),
        ok: false,
        detail: detail.join(" "),
    }
}

fn orphans_check() -> String {
    tr!(fr: "Restes orphelins", en: "Orphaned leftovers")
}

/// Domaines `vm-…` et dossiers `instances/vm-…` sans entrée `metadata.json` (rien n'est supprimé).
fn check_orphans(paths: &config::VirtumPaths) -> CheckResult {
    let metadata = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|rt| rt.block_on(metadata::load_metadata(&paths.metadata)));
    let hv = hypervisor::current();
    let (metadata, domains) = match (metadata, hv.vm_names()) {
        (Ok(metadata), Ok(domains)) => (metadata, domains),
        (Err(err), _) | (_, Err(err)) => {
            return CheckResult {
                name: orphans_check(),
                ok: true,
                detail: tr!(fr: "non vérifié ({err})", en: "not checked ({err})"),
            };
        }
    };
    let known: Vec<&str> = metadata
        .instances
        .iter()
        .filter(|i| i.status != InstanceStatus::Destroyed)
        .map(|i| i.id.as_str())
        .collect();
    let dirs: Vec<String> = std::fs::read_dir(&paths.instances)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| e.path().is_dir())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    let mut orphans = find_orphans(&known, &domains, &dirs);
    // Domaines d'un autre Virtum (même libvirt, même nom de lab) : pas des orphelins à
    // nettoyer, et `virtum destroy` les refuserait.
    let (foreign, own): (Vec<String>, Vec<String>) = orphans
        .domains
        .into_iter()
        .partition(|d| hv.foreign_owner(d).is_some());
    orphans.domains = own;
    let mut result = orphans_result(&orphans, &paths.instances);
    if !foreign.is_empty() {
        let foreign = foreign.join(", ");
        result.detail.push_str(&tr!(
            fr: " (ignorés, à un autre Virtum : {foreign})",
            en: " (ignored, owned by another Virtum: {foreign})"
        ));
    }
    result
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Orphans {
    /// Domaines libvirt `vm-…` inconnus de `metadata.json`.
    domains: Vec<String>,
    /// Dossiers `instances/vm-…` sans metadata ni domaine.
    dirs: Vec<String>,
}

fn find_orphans(known: &[&str], domains: &[String], dirs: &[String]) -> Orphans {
    let is_orphan = |name: &String| name.starts_with("vm-") && !known.contains(&name.as_str());
    let mut orphans = Orphans {
        domains: domains.iter().filter(|d| is_orphan(d)).cloned().collect(),
        dirs: dirs
            .iter()
            .filter(|d| is_orphan(d) && !domains.contains(d))
            .cloned()
            .collect(),
    };
    orphans.domains.sort();
    orphans.dirs.sort();
    orphans
}

/// Avertissement non bloquant : liste les orphelins et la commande de nettoyage adaptée.
fn orphans_result(orphans: &Orphans, instances_dir: &Path) -> CheckResult {
    if orphans.domains.is_empty() && orphans.dirs.is_empty() {
        return CheckResult {
            name: orphans_check(),
            ok: true,
            detail: tr!(fr: "aucun", en: "none"),
        };
    }
    let mut parts = Vec::new();
    if !orphans.domains.is_empty() {
        let domains = orphans.domains.join(", ");
        parts.push(tr!(
            fr: "domaine(s) libvirt sans metadata : {domains}",
            en: "libvirt domain(s) without metadata: {domains}"
        ));
    }
    if !orphans.dirs.is_empty() {
        let dirs = orphans.dirs.join(", ");
        parts.push(tr!(
            fr: "dossier(s) instances/ sans VM : {dirs}",
            en: "instances/ folder(s) without a VM: {dirs}"
        ));
    }

    // `virtum destroy` ne reconnaît que les ids générés (`vm-` + hex) ; le reste se nettoie à la main.
    let all: Vec<&String> = orphans.domains.iter().chain(&orphans.dirs).collect();
    let (destroyable, manual): (Vec<&String>, Vec<&String>) =
        all.into_iter().partition(|id| vm::is_virtum_vm_id(id));
    let mut hints = Vec::new();
    if !destroyable.is_empty() {
        let ids: Vec<&str> = destroyable.iter().map(|s| s.as_str()).collect();
        hints.push(format!("`virtum destroy {}`", ids.join(" ")));
    }
    for id in manual {
        if orphans.domains.contains(id) {
            hints.push(format!("`virsh undefine {id}`"));
        }
        let dir = instances_dir.join(id);
        if dir.is_dir() {
            hints.push(format!("`rm -r {}`", dir.display()));
        }
    }

    let parts = parts.join(&crate::tr!(fr: " ; ", en: "; "));
    let hints = hints.join(", ");
    CheckResult {
        name: orphans_check(),
        ok: true,
        detail: tr!(
            fr: "{parts}. Vérifiez avant de nettoyer : {hints}",
            en: "{parts}. Check before cleaning up: {hints}"
        ),
    }
}

fn print_report(results: &[CheckResult]) -> i32 {
    let mut stdout = io::stdout().lock();
    let failed = results.iter().filter(|r| !r.ok).count();
    let passed = results.len() - failed;

    let _ = writeln!(stdout, "Virtum doctor\n"); // i18n-ok

    for result in results {
        if result.ok {
            if result.detail.is_empty() {
                let _ = writeln!(stdout, "  [ok]   {}", result.name);
            } else {
                let _ = writeln!(stdout, "  [ok]   {} — {}", result.name, result.detail);
            }
        } else {
            let _ = writeln!(stdout, "  [FAIL] {} — {}", result.name, result.detail);
        }
    }

    let _ = writeln!(stdout);
    if failed == 0 {
        let total = results.len();
        let _ = writeln!(
            stdout,
            "{}",
            tr!(
                fr: "Toutes les vérifications ont réussi ({passed}/{total}).",
                en: "All checks passed ({passed}/{total})."
            )
        );
        0
    } else {
        let total = results.len();
        let _ = writeln!(
            stdout,
            "{}",
            tr!(
                fr: "Résumé: {passed} réussie(s), {failed} échec(s) sur {total} vérification(s).",
                en: "Summary: {passed} passed, {failed} failed out of {total} check(s)."
            )
        );
        let _ = writeln!(
            stdout,
            "{}",
            tr!(
                fr: "Corrigez les échecs ci-dessus avant d'utiliser virtum run.",
                en: "Fix the failures above before using virtum run."
            )
        );
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Restes orphelins : la liste des VM et leur propriétaire viennent du moteur ; une VM
    /// d'un autre Virtum est signalée à part, jamais proposée au nettoyage.
    #[test]
    fn orphans_come_from_the_hypervisor() {
        use crate::hypervisor::fake::{FakeHypervisor, FakeVm};
        use crate::hypervisor::VmState;
        let _state = crate::test_env::isolated_virtum_state();
        let paths = config::ensure_layout_blocking().unwrap();
        let hv = FakeHypervisor::install();
        hv.add_vm("vm-0123abcd", FakeVm::new(VmState::ShutOff));
        let mut foreign = FakeVm::new(VmState::Running);
        foreign.foreign_owner = Some("autre".into());
        hv.add_vm("vm-4567ef01", foreign);

        let result = check_orphans(&paths);
        assert!(result.ok, "{}", result.detail);
        assert!(
            result.detail.contains("`virtum destroy vm-0123abcd`"),
            "{}",
            result.detail
        );
        assert!(result.detail.contains("vm-4567ef01"), "{}", result.detail);
        assert!(
            !result.detail.contains("destroy vm-4567ef01"),
            "{}",
            result.detail
        );
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn find_orphans_ignores_known_and_foreign_domains() {
        let known = ["vm-39c32f26cb1b"];
        let domains = strings(&["vm-39c32f26cb1b", "vm-18a0ec445896", "vm-aa-test6", "win11"]);
        let dirs = strings(&["vm-39c32f26cb1b", "vm-aa-test6", "vm-perm-test"]);
        let orphans = find_orphans(&known, &domains, &dirs);
        assert_eq!(
            orphans.domains,
            strings(&["vm-18a0ec445896", "vm-aa-test6"])
        );
        // vm-aa-test6 a un domaine : compté une seule fois, côté domaines.
        assert_eq!(orphans.dirs, strings(&["vm-perm-test"]));
    }

    #[test]
    fn orphans_result_suggests_destroy_or_manual_cleanup() {
        let dir = crate::test_env::private_temp_dir("doctor-orph");
        std::fs::create_dir_all(dir.join("vm-perm-test")).unwrap();
        let orphans = Orphans {
            domains: strings(&["vm-18a0ec445896", "vm-aa-test6"]),
            dirs: strings(&["vm-perm-test"]),
        };
        let result = orphans_result(&orphans, &dir);
        assert!(result.ok, "avertissement non bloquant");
        assert!(result.detail.contains("`virtum destroy vm-18a0ec445896`"));
        assert!(result.detail.contains("`virsh undefine vm-aa-test6`"));
        assert!(result.detail.contains("vm-perm-test`"));
        assert!(!result.detail.contains("virsh undefine vm-perm-test"));

        let none = orphans_result(&Orphans::default(), &dir);
        assert_eq!(none.detail, "aucun");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base_images_check_detects_missing_base() {
        let dir = crate::test_env::private_temp_dir("doctor-base");
        let instance_dir = dir.join("instances").join("vm-test01");
        std::fs::create_dir_all(&instance_dir).unwrap();
        let base = dir.join("base.qcow2");
        crate::command::run_command(
            "qemu-img",
            &["create", "-f", "qcow2", base.to_str().unwrap(), "1G"],
        )
        .unwrap();
        crate::hypervisor::current()
            .create_disk(&base, &instance_dir.join("disk.qcow2"), None)
            .unwrap();
        let instance: Instance = serde_json::from_str(
            r#"{"id":"vm-test01","name":"app","os":"ubuntu-24.04","status":"stopped",
                "user":"virtum","hostname":"app","created_at":"2026-10-29T09:00:00Z"}"#,
        )
        .unwrap();
        let instances = [instance];

        let ok = base_images_result(&instances, &dir.join("instances"));
        assert!(ok.ok, "{}", ok.detail);
        assert!(ok.detail.contains("1 disque"));

        // Disque d'une VM en marche, illisible (Debian sans ACL) : dire quoi faire, sans jamais
        // conseiller de recréer une VM en bon état. Root lit tout : rien à vérifier alors.
        #[cfg(target_os = "linux")]
        if crate::fsutil::current_uid() != 0 {
            use std::os::unix::fs::PermissionsExt;
            let disk = instance_dir.join("disk.qcow2");
            let mode = |m| std::fs::set_permissions(&disk, PermissionsExt::from_mode(m)).unwrap();
            mode(0o000);
            let unreadable = base_images_result(&instances, &dir.join("instances"));
            mode(0o600);
            assert!(!unreadable.ok);
            assert!(
                unreadable.detail.contains("setfacl"),
                "{}",
                unreadable.detail
            );
            assert!(
                !unreadable.detail.contains("recréez"),
                "{}",
                unreadable.detail
            );
        }

        std::fs::remove_file(&base).unwrap();
        let broken = base_images_result(&instances, &dir.join("instances"));
        assert!(!broken.ok);
        assert!(broken.detail.contains("app →"));
        assert!(broken.detail.contains("introuvable"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
