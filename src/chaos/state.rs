//! `chaos.json` : pannes actives d'une instance, dans son dossier.
//!
//! Écrit avant d'appliquer une panne (`pending`), pour qu'une interruption laisse une
//! panne connue, donc levable. Lu et écrit sous le verrou des métadonnées ; jamais pendant
//! une opération qui reprend ce verrou (arrêt ou démarrage de VM).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::fault::Fault;
use crate::tr;

pub(crate) const STATE_FILE: &str = "chaos.json";
const VERSION: u32 = 1;

/// Une panne enregistrée.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredFault {
    /// Numéro dans l'instance, jamais réutilisé tant qu'elle a des pannes (le fichier,
    /// supprimé quand la liste se vide, emporte le compteur).
    pub id: u32,
    #[serde(flatten)]
    pub fault: Fault,
    /// Application (RFC 3339, UTC).
    pub since: String,
    /// Échéance `--duration`.
    #[serde(default)]
    pub until: Option<String>,
    /// Écrite, pas encore confirmée (interruption pendant l'application).
    #[serde(default)]
    pub pending: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChaosState {
    pub version: u32,
    pub next_id: u32,
    pub faults: Vec<StoredFault>,
}

impl Default for ChaosState {
    fn default() -> Self {
        Self {
            version: VERSION,
            next_id: 1,
            faults: Vec::new(),
        }
    }
}

impl ChaosState {
    /// Ajoute une panne en attente ; renvoie son numéro.
    pub fn add_pending(&mut self, fault: Fault) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        self.faults.push(StoredFault {
            id,
            fault,
            since: jiff::Timestamp::now().to_string(),
            until: None,
            pending: true,
        });
        id
    }

    pub fn confirm(&mut self, id: u32) {
        if let Some(f) = self.faults.iter_mut().find(|f| f.id == id) {
            f.pending = false;
        }
    }

    pub fn remove(&mut self, id: u32) -> Option<StoredFault> {
        let index = self.faults.iter().position(|f| f.id == id)?;
        Some(self.faults.remove(index))
    }

    /// Panne active du même type que `fault`.
    pub fn same_kind(&self, fault: &Fault) -> Option<&StoredFault> {
        self.faults.iter().find(|f| f.fault.same_kind(fault))
    }
}

pub(crate) fn state_path(instance_dir: &Path) -> PathBuf {
    instance_dir.join(STATE_FILE)
}

/// État de l'instance ; absent → vide. Un fichier illisible est signalé et traité comme
/// vide (`heal` remet alors tout à zéro).
pub(crate) fn load(instance_dir: &Path) -> Result<ChaosState> {
    let path = state_path(instance_dir);
    let Some(text) = crate::fsutil::read_owned(&path)? else {
        return Ok(ChaosState::default());
    };
    let state: ChaosState = serde_json::from_str(&text).with_context(|| {
        tr!(
            fr: "État des pannes illisible : {}",
            en: "Unreadable fault state: {}",
            path.display()
        )
    })?;
    Ok(state)
}

/// Enregistre l'état (atomique, mode 0600) ; supprime le fichier s'il n'a plus de panne.
pub(crate) fn save(instance_dir: &Path, state: &ChaosState) -> Result<()> {
    let path = state_path(instance_dir);
    if state.faults.is_empty() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).with_context(
                || tr!(fr: "Impossible de supprimer {}", en: "Cannot delete {}", path.display()),
            ),
            _ => Ok(()),
        };
    }
    let mut text = serde_json::to_string_pretty(state)?;
    text.push('\n');
    crate::fsutil::write_atomic(&path, text.as_bytes(), 0o600)
}

/// Lecture-modification-écriture sous le verrou des métadonnées.
pub(crate) fn update<T>(
    metadata_path: &Path,
    instance_dir: &Path,
    f: impl FnOnce(&mut ChaosState) -> T,
) -> Result<T> {
    let _lock = crate::metadata::lock_metadata(metadata_path)?;
    let mut state = load(instance_dir).unwrap_or_default();
    let out = f(&mut state);
    save(instance_dir, &state)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_grow_and_are_never_reused() {
        let mut state = ChaosState::default();
        let a = state.add_pending(Fault::Freeze);
        let b = state.add_pending(Fault::Disconnect);
        assert_eq!((a, b), (1, 2));
        assert!(state.faults.iter().all(|f| f.pending));
        state.confirm(a);
        assert!(!state.faults[0].pending);
        state.remove(b);
        assert_eq!(state.add_pending(Fault::Crash), 3);
        assert!(state.same_kind(&Fault::Freeze).is_some());
        assert!(state
            .same_kind(&Fault::Bandwidth { rate_bits: 8_000 })
            .is_none());
    }

    #[test]
    fn save_load_and_remove_when_empty() {
        let dir = crate::test_env::private_temp_dir("chaos-state");
        let metadata = dir.join("metadata.json");
        let id = update(&metadata, &dir, |s| {
            s.add_pending(Fault::SlowDisk {
                iops: Some(50),
                bytes_per_sec: None,
            })
        })
        .unwrap();
        let path = state_path(&dir);
        assert!(path.is_file());
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let state = load(&dir).unwrap();
        assert_eq!(state.faults[0].id, id);
        assert!(state.faults[0].pending);

        update(&metadata, &dir, |s| s.remove(id)).unwrap();
        assert!(!path.exists(), "plus de panne : fichier supprimé");
        assert_eq!(load(&dir).unwrap(), ChaosState::default());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unreadable_state_is_reported() {
        let dir = crate::test_env::private_temp_dir("chaos-bad");
        std::fs::write(state_path(&dir), "{pas du json").unwrap();
        assert!(load(&dir).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
