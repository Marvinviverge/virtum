//! Windows 11 avec WSL2 : Virtum y tourne tel quel (libvirt et KVM dans la distribution),
//! à deux pièges près, que `virtum doctor` signale.
//!
//! - **Arrêt automatique** : WSL arrête la distribution quelques secondes après la fermeture
//!   de la dernière session, même si libvirtd et des VM tournent (les services systemd ne la
//!   gardent pas en vie). Les VM s'arrêtent avec elle. Deux réglages de `%USERPROFILE%\.wslconfig`
//!   l'empêchent : `[general] instanceIdleTimeout=-1` et `[wsl2] vmIdleTimeout=-1`.
//! - **Ponts orphelins** : quand seule la distribution redémarre (arrêt automatique,
//!   `wsl --terminate`), la VM de WSL et ses interfaces réseau restent. Les ponts libvirt
//!   (`virbr0`, ceux des labs) traînent, et libvirt refuse de recréer les réseaux
//!   (« Network is already in use by interface … »). Seul `wsl --shutdown` les efface.
//!
//! Le réseau de WSL est derrière un NAT : le réseau bridge (`network: bridge`) n'atteint pas
//! le réseau local physique.
//!
//! Validé sur Windows 11 Famille 26H2, WSL 2.6.1, Ubuntu 24.04, Virtum 1.4.2 (19/12/2026).

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::doctor::CheckResult;
use crate::tr;

const OSRELEASE: &str = "/proc/sys/kernel/osrelease";

/// Réglages de `.wslconfig` qui empêchent l'arrêt automatique : (section, clé).
const KEEP_ALIVE: [(&str, &str); 2] = [
    ("general", "instanceIdleTimeout"),
    ("wsl2", "vmIdleTimeout"),
];

/// Vrai dans une distribution WSL2 (noyau `…-microsoft-standard-WSL2`).
pub(super) fn is_wsl() -> bool {
    std::fs::read_to_string(OSRELEASE).is_ok_and(|s| osrelease_is_wsl(&s))
}

fn osrelease_is_wsl(osrelease: &str) -> bool {
    osrelease.to_ascii_lowercase().contains("microsoft")
}

/// Contrôles propres à WSL2 ; aucun hors de WSL.
pub(super) fn checks() -> Vec<CheckResult> {
    if !is_wsl() {
        return Vec::new();
    }
    vec![check_wslconfig()]
}

fn check_wslconfig() -> CheckResult {
    let name = tr!(
        fr: "WSL2 : arrêt automatique (.wslconfig)",
        en: "WSL2: automatic shutdown (.wslconfig)"
    );
    let Some(path) = windows_profile().map(|p| p.join(".wslconfig")) else {
        return CheckResult {
            name,
            ok: true,
            detail: tr!(
                fr: "profil Windows introuvable (interopérabilité désactivée ?) : vérifiez \
                     vous-même %USERPROFILE%\\.wslconfig. {}",
                en: "Windows profile not found (interop disabled?): check \
                     %USERPROFILE%\\.wslconfig yourself. {}",
                keep_alive_help()
            ),
        };
    };
    let content = std::fs::read_to_string(&path).unwrap_or_default();
    let missing = missing_keep_alive(&content);
    if missing.is_empty() {
        return CheckResult {
            name,
            ok: true,
            detail: path.display().to_string(),
        };
    }
    let missing = missing.join(", ");
    let path = path.display();
    CheckResult {
        name,
        ok: false,
        detail: tr!(
            fr: "{path} : manque {missing}. Sans ces réglages, WSL s'arrête quelques secondes \
                 après la fermeture du dernier terminal, et vos VM avec lui. {}",
            en: "{path}: missing {missing}. Without these settings, WSL shuts down a few \
                 seconds after the last terminal closes, and your VMs with it. {}",
            keep_alive_help()
        ),
    }
}

fn keep_alive_help() -> String {
    tr!(
        fr: "Ajoutez dans .wslconfig :\n  [general]\n  instanceIdleTimeout=-1\n  [wsl2]\n  \
             vmIdleTimeout=-1\npuis, dans PowerShell : wsl --shutdown",
        en: "Add to .wslconfig:\n  [general]\n  instanceIdleTimeout=-1\n  [wsl2]\n  \
             vmIdleTimeout=-1\nthen, in PowerShell: wsl --shutdown"
    )
}

/// Réglages anti-arrêt absents ou différents de `-1`, sous la forme `[section] clé=-1`.
/// Lecture INI simple : sections et clés sans casse, commentaires `#` et `;`, la dernière
/// valeur d'une clé l'emporte.
fn missing_keep_alive(content: &str) -> Vec<String> {
    let mut section = String::new();
    let mut found = [false; KEEP_ALIVE.len()];
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name.trim().to_ascii_lowercase();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.split(['#', ';']).next().unwrap_or("").trim();
        for (i, (sec, k)) in KEEP_ALIVE.iter().enumerate() {
            if section == *sec && key.trim().eq_ignore_ascii_case(k) {
                found[i] = value == "-1";
            }
        }
    }
    KEEP_ALIVE
        .iter()
        .zip(found)
        .filter(|(_, ok)| !ok)
        .map(|((sec, k), _)| format!("[{sec}] {k}=-1"))
        .collect()
}

/// `%USERPROFILE%` de Windows, en chemin WSL (`/mnt/c/Users/…`), par l'interopérabilité.
fn windows_profile() -> Option<PathBuf> {
    let out = Command::new("cmd.exe")
        .args(["/d", "/c", "echo %USERPROFILE%"])
        .current_dir("/")
        .output()
        .ok()?;
    let win = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || win.is_empty() || win.contains('%') {
        return None;
    }
    let out = Command::new("wslpath").args(["-u", &win]).output().ok()?;
    let path = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    (out.status.success() && path.is_dir()).then_some(path)
}

/// Sous WSL, un pont réseau déjà présent alors que son réseau libvirt est inactif est un
/// reste d'une instance précédente de la distribution.
pub(super) fn stale_bridge(bridge: &str) -> bool {
    !bridge.is_empty() && is_wsl() && Path::new("/sys/class/net").join(bridge).exists()
}

/// Conseil à ajouter quand `virsh net-start` échoue : vide hors de WSL ou pour une autre
/// erreur que « Network is already in use ».
pub(super) fn stale_bridge_hint(error: &str) -> String {
    if !error.contains("already in use") || !is_wsl() {
        return String::new();
    }
    stale_bridge_advice()
}

pub(super) fn stale_bridge_advice() -> String {
    tr!(
        fr: " Sous WSL2, un pont réseau d'une session précédente est resté (la distribution a \
             redémarré sans la VM de WSL) : relancez WSL complètement avec `wsl --shutdown` \
             dans PowerShell, puis rouvrez votre terminal. Pour que cela ne se reproduise pas, \
             voir `virtum doctor` (.wslconfig).",
        en: " Under WSL2, a network bridge from a previous session was left behind (the \
             distribution restarted without the WSL VM): restart WSL fully with `wsl --shutdown` \
             in PowerShell, then reopen your terminal. To keep it from happening again, see \
             `virtum doctor` (.wslconfig)."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_wsl_kernel() {
        assert!(osrelease_is_wsl("6.6.87.2-microsoft-standard-WSL2\n"));
        assert!(osrelease_is_wsl("4.4.0-19041-Microsoft"));
        assert!(!osrelease_is_wsl("6.8.0-155-generic"));
    }

    #[test]
    fn complete_wslconfig_has_nothing_missing() {
        let cfg = "# commentaire\n[general]\ninstanceIdleTimeout=-1\n\n[wsl2]\nmemory=8GB\nvmIdleTimeout = -1 ; jamais\n";
        assert!(missing_keep_alive(cfg).is_empty());
    }

    #[test]
    fn sections_and_keys_ignore_case() {
        let cfg = "[General]\ninstanceidletimeout=-1\n[WSL2]\nVMIDLETIMEOUT=-1\n";
        assert!(missing_keep_alive(cfg).is_empty());
    }

    #[test]
    fn reports_missing_or_wrong_values() {
        assert_eq!(
            missing_keep_alive(""),
            [
                "[general] instanceIdleTimeout=-1",
                "[wsl2] vmIdleTimeout=-1"
            ]
        );
        let cfg = "[general]\ninstanceIdleTimeout=60000\n[wsl2]\nvmIdleTimeout=-1\n";
        assert_eq!(
            missing_keep_alive(cfg),
            ["[general] instanceIdleTimeout=-1"]
        );
    }

    #[test]
    fn key_in_wrong_section_does_not_count() {
        let cfg = "[wsl2]\ninstanceIdleTimeout=-1\nvmIdleTimeout=-1\n";
        assert_eq!(
            missing_keep_alive(cfg),
            ["[general] instanceIdleTimeout=-1"]
        );
    }

    #[test]
    fn last_value_wins() {
        let cfg =
            "[general]\ninstanceIdleTimeout=-1\ninstanceIdleTimeout=0\n[wsl2]\nvmIdleTimeout=-1\n";
        assert_eq!(
            missing_keep_alive(cfg),
            ["[general] instanceIdleTimeout=-1"]
        );
    }

    #[test]
    fn no_hint_for_other_errors() {
        assert!(stale_bridge_hint("error: Failed to start network: permission denied").is_empty());
    }
}
