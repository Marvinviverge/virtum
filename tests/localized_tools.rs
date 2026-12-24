//! Issue 36 : sur un poste en français, `virsh` traduit sa sortie. Virtum doit la demander
//! en anglais.

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// `virsh` traduit, comme celui de Fedora, sauf avec `LC_ALL=C`.
const FAKE_VIRSH: &str = r#"#!/bin/sh
if [ "$LC_ALL" = C ]; then
  printf 'Name:           default\nActive:         yes\nPersistent:     yes\nAutostart:      yes\nBridge:         virbr0\n'
else
  printf 'Nom :          default\nActif :        oui\nPersistant :    oui\nDémarrage automatique : oui\nPont :          virbr0\n'
fi
"#;

#[test]
fn doctor_reads_the_network_state_on_a_french_host() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("localized-tools-{}", std::process::id()));
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let virsh = bin.join("virsh");
    std::fs::write(&virsh, FAKE_VIRSH).unwrap();
    std::fs::set_permissions(&virsh, std::fs::Permissions::from_mode(0o755)).unwrap();

    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = Command::new(env!("CARGO_BIN_EXE_virtum"))
        .arg("doctor")
        .env("PATH", path)
        .env("VIRTUM_STATE_DIR", dir.join("state"))
        .env("VIRTUM_LANG", "en")
        .env("LANG", "fr_FR.UTF-8")
        .env_remove("LC_ALL")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .find(|l| l.contains("libvirt network 'default'"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(line.contains("[ok]"), "{line}");
}
