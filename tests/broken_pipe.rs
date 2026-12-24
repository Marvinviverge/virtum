//! Une sortie fermée par son lecteur (`virtum ps | head -1`) ne fait pas planter Virtum.

use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

/// État Virtum vide, supprimé à la fin du test.
struct State(PathBuf);

impl State {
    fn new(name: &str) -> Self {
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("broken-pipe-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        State(dir)
    }

    fn virtum(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_virtum"));
        cmd.args(args)
            .env("VIRTUM_STATE_DIR", &self.0)
            .env("VIRTUM_LANG", "en")
            .stdin(Stdio::null());
        cmd
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Descripteur dont le lecteur est déjà parti : toute écriture échoue avec EPIPE.
fn closed_pipe() -> Stdio {
    let (ours, theirs) = UnixStream::pair().unwrap();
    drop(theirs);
    Stdio::from(OwnedFd::from(ours))
}

fn assert_no_panic(out: &Output) {
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!err.contains("panicked"), "{err}");
}

#[test]
fn closed_stdout_is_not_an_error() {
    let state = State::new("stdout");
    let open = state.virtum(&["ps", "-a"]).output().unwrap();
    assert!(open.status.success() && !open.stdout.is_empty(), "{open:?}");

    let out = state
        .virtum(&["ps", "-a"])
        .stdout(closed_pipe())
        .output()
        .unwrap();
    assert_no_panic(&out);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
}

#[test]
fn closed_stderr_keeps_the_exit_code() {
    let state = State::new("stderr");
    let args = ["plan", "-f", "/nonexistent/Virtumfile"];
    let status = state
        .virtum(&args)
        .stderr(closed_pipe())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
}

/// Une sortie perdue pour une autre raison (disque plein) reste une erreur.
#[test]
fn full_disk_is_still_an_error() {
    let state = State::new("full");
    let full = File::options().write(true).open("/dev/full").unwrap();
    let out = state.virtum(&["ps", "-a"]).stdout(full).output().unwrap();
    assert!(!out.status.success(), "{out:?}");
}
