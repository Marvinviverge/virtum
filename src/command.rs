use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{bail, Context, Result};

use crate::tr;

/// Commande dont Virtum lit la sortie : `LC_ALL=C` force l'anglais. Sans lui, un poste dans
/// une autre langue reçoit une sortie traduite (« Actif : oui » au lieu de « Active: yes »
/// pour virsh) que Virtum ne reconnaît pas.
pub fn tool(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env("LC_ALL", "C");
    cmd
}

/// Runs a program with structured arguments (no shell).
pub fn run_command(program: &str, args: &[&str]) -> Result<Output> {
    let output = tool(program)
        .args(args)
        .output()
        .with_context(|| tr!(fr: "Impossible d'exécuter {program}", en: "Cannot run {program}"))?;

    if output.status.success() {
        Ok(output)
    } else {
        let stderr = crate::output::sanitize_terminal(&String::from_utf8_lossy(&output.stderr));
        let stdout = crate::output::sanitize_terminal(&String::from_utf8_lossy(&output.stdout));
        bail!(tr!(
            fr: "{program} a échoué (code {:?}).\nstdout: {stdout}\nstderr: {stderr}",
            en: "{program} failed (code {:?}).\nstdout: {stdout}\nstderr: {stderr}",
            output.status.code()
        ));
    }
}

pub fn path_arg(path: &Path) -> Result<&str> {
    path.to_str().with_context(|| {
        let path = path.display();
        tr!(
            fr: "Chemin non UTF-8 (inattendu sur Linux): {path}",
            en: "Non-UTF-8 path (unexpected on Linux): {path}"
        )
    })
}

/// Cherche un exécutable dans le `PATH`, comme `command -v`, sans dépendre de la commande
/// `which` (absente des images minimales de Fedora et d'Arch, par exemple).
pub fn find_in_path(bin: &str) -> Option<PathBuf> {
    find_in(bin, &std::env::var_os("PATH")?)
}

/// Vrai si `bin` est un exécutable du `PATH`.
pub fn command_exists(bin: &str) -> bool {
    find_in_path(bin).is_some()
}

fn find_in(bin: &str, path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    if bin.is_empty() || bin.contains('/') {
        return None;
    }
    std::env::split_paths(path_var)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(bin))
        .find(|p| is_executable_file(p))
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Dossiers des scripts de préparation de l'hôte : paquet `.deb`, puis copie faite par
/// `setup-var-lib.sh` lors d'une installation par l'archive ou les sources.
const HOST_SCRIPT_DIRS: [&str; 2] = ["/usr/share/virtum", "/usr/local/share/virtum"];

/// Suite de `sudo ` à donner à l'utilisateur pour un script de préparation de l'hôte
/// (`setup-var-lib.sh`, `setup-docker-libvirt.sh`…), en fin de ligne et à copier telle
/// quelle : son chemin s'il est installé ou à côté du binaire (archive extraite, sources),
/// sinon le chemin relatif au dossier de l'archive, dit en commentaire.
pub fn host_script_hint(name: &str) -> String {
    let exe = std::env::current_exe().ok();
    let beside_exe = exe
        .iter()
        // `virtum` dans l'archive, `target/release/virtum` dans les sources.
        .flat_map(|exe| [exe.parent(), exe.ancestors().nth(3)])
        .flatten()
        .map(|dir| dir.join("scripts"));
    let dirs = HOST_SCRIPT_DIRS.iter().map(PathBuf::from).chain(beside_exe);
    host_script_in(dirs, name).unwrap_or_else(|| {
        tr!(
            fr: "./scripts/{name}   # depuis le dossier de l'archive ou des sources",
            en: "./scripts/{name}   # from the archive or source folder"
        )
    })
}

/// Premier dossier qui contient le script ; entre apostrophes si le chemin en a besoin.
fn host_script_in(dirs: impl Iterator<Item = PathBuf>, name: &str) -> Option<String> {
    let path = dirs.map(|dir| dir.join(name)).find(|p| p.is_file())?;
    let path = path.to_str()?;
    let plain = |c: char| c.is_alphanumeric() || "/._-+".contains(c);
    Some(if path.chars().all(plain) {
        path.to_string()
    } else {
        crate::ssh::quote_argv(&[path])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    #[test]
    fn tools_answer_in_english() {
        let out = run_command("sh", &["-c", "printf %s \"$LC_ALL\""]).unwrap();
        assert_eq!(out.stdout, b"C");
    }

    #[test]
    fn find_in_finds_executables_only() {
        let dir = crate::test_env::private_temp_dir("path");
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("outil-exe");
        let plain = dir.join("outil-texte");
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        std::fs::write(&plain, "texte").unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
        let path: OsString = format!("relatif:/inexistant:{}", dir.display()).into();
        assert_eq!(find_in("outil-exe", &path), Some(exe.clone()));
        assert_eq!(find_in("outil-texte", &path), None);
        assert_eq!(find_in("absent", &path), None);
        assert_eq!(find_in("", &path), None);
        assert_eq!(find_in(&exe.display().to_string(), &path), None);
        // Un dossier relatif du PATH est ignoré.
        let rel: OsString = ".".into();
        assert_eq!(find_in("outil-exe", &rel), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn command_exists_finds_sh() {
        assert!(command_exists("sh"));
        assert!(!command_exists("binaire-virtum-inexistant"));
    }

    #[test]
    fn host_script_is_the_first_one_found() {
        let dir = crate::test_env::private_temp_dir("scripts");
        let (first, second) = (dir.join("a"), dir.join("avec espace"));
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let dirs = || [first.clone(), second.clone()].into_iter();
        assert_eq!(host_script_in(dirs(), "s.sh"), None);
        // À copier tel quel dans un terminal, même avec une espace dans le chemin.
        std::fs::write(second.join("s.sh"), "").unwrap();
        assert_eq!(
            host_script_in(dirs(), "s.sh"),
            Some(format!("'{}'", second.join("s.sh").display()))
        );
        std::fs::write(first.join("s.sh"), "").unwrap();
        assert_eq!(
            host_script_in(dirs(), "s.sh"),
            Some(first.join("s.sh").display().to_string())
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
