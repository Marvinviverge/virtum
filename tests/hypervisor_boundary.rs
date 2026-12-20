//! Garde-fou de la couche hyperviseur (v1.5) : seul le moteur libvirt parle à libvirt.
//!
//! Les commandes passent par `crate::hypervisor::current()`. Tout le code propre à libvirt
//! est dans `src/hypervisor/libvirt/`, module privé : le compilateur interdit déjà de
//! l'appeler d'ailleurs. Ce test analyse les fichiers `.rs` de `src/` (sous-dossiers
//! compris) et signale, hors de ce dossier, le lancement des outils du moteur (`"virsh"`,
//! `"qemu-img"`, `"virtiofsd"`, `"bwrap"`, `"socat"`, `"cloud-localds"`).
//!
//! Les lignes de commentaire et le code de test (`#[cfg(test)]` en début de ligne, jusqu'à
//! la fin du fichier) ne sont pas analysés.

use std::path::{Path, PathBuf};

const FORBIDDEN: &[&str] = &[
    "\"virsh\"",
    "\"qemu-img\"",
    "\"virtiofsd\"",
    "\"bwrap\"",
    "\"socat\"",
    "\"cloud-localds\"",
];

/// Dossier du moteur libvirt.
const ENGINE_DIR: &str = "hypervisor/libvirt/";

/// Usages pas encore migrés, par fichier. Vide depuis la fin de la migration (v1.5) : le
/// test est strict. Ne la remplir que pour une migration en cours ; une entrée qui ne
/// correspond plus à rien fait échouer le test.
const TOLERATED: &[(&str, &str)] = &[];

/// Fichiers `.rs` de `dir` et de ses sous-dossiers, triés.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(rust_files(&path));
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            files.push(path);
        }
    }
    files.sort();
    files
}

/// Motifs interdits trouvés dans `src`, avec le numéro de ligne.
fn violations(src: &str) -> Vec<(usize, &'static str)> {
    let mut found = Vec::new();
    for (i, line) in src.lines().enumerate() {
        if line.starts_with("#[cfg(test)]") {
            break;
        }
        if line.trim_start().starts_with("//") {
            continue;
        }
        for pattern in FORBIDDEN {
            if line.contains(pattern) {
                found.push((i + 1, *pattern));
            }
        }
    }
    found
}

#[test]
fn only_the_libvirt_engine_talks_to_libvirt() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut report = Vec::new();
    let mut used = Vec::new();
    for path in rust_files(&dir) {
        let name = path
            .strip_prefix(&dir)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if name.starts_with(ENGINE_DIR) {
            continue;
        }
        let src = std::fs::read_to_string(&path).unwrap();
        for (line, pattern) in violations(&src) {
            if TOLERATED.contains(&(name.as_str(), pattern)) {
                used.push((name.clone(), pattern));
            } else {
                report.push(format!("src/{name}:{line}: {pattern}"));
            }
        }
    }
    for (name, pattern) in TOLERATED {
        assert!(
            used.iter().any(|(n, p)| n == name && p == pattern),
            "TOLERATED cite ({name}, {pattern}), qui n'apparaît plus : retirez cette entrée"
        );
    }
    assert!(
        report.is_empty(),
        "Passer par crate::hypervisor::current() au lieu de lancer les outils du moteur :\n{}",
        report.join("\n")
    );
}

#[test]
fn scanner_skips_comments_and_tests() {
    let src = r#"
use crate::hypervisor;
// Command::new("virsh") dans un commentaire
    /// Lance `virsh` : documentation
fn f() {
    let _ = std::process::Command::new("virsh");
    let _ = run_command("socat", &["-V"]);
}
#[cfg(test)]
mod tests {
    fn g() { std::process::Command::new("qemu-img"); }
}
"#;
    assert_eq!(violations(src), [(6, "\"virsh\""), (7, "\"socat\"")]);
}
