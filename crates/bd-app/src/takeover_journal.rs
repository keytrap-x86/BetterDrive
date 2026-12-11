//! Shared multi-root takeover journal stored in the app's shared data folder
//! (`takeover-journal.json`). Tracks every BetterDrive profile root taken over
//! in-place from OneDrive (primary, secondary, and SharePoint libraries) so
//! Settings exposes one atomic rollback action that unregisters every root and
//! relaunches OneDrive cleanly.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const JOURNAL_FILE: &str = "takeover-journal.json";
pub const JOURNAL_VERSION: u32 = 2;

fn default_version() -> u32 {
    1
}

/// Batch transaction lifecycle state persisted in `takeover-journal.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchTransactionState {
    InProgress,
    Committed,
    RollingBack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TakenOverRoot {
    /// Profile data directory for the BetterDrive account/library serving this root.
    pub account_data_dir: PathBuf,
    /// Exact local folder path taken over in-place from OneDrive.
    pub folder: PathBuf,
    /// Optional backup directory path (used on Linux FUSE takeover).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<PathBuf>,
    /// Optional kind label (`"personal"`, `"business"`, `"sharepoint"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Lifecycle checkpoint: `"preparing"`, `"adopted"`, or `"mounted"`.
    pub phase: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiRootTakeoverJournal {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<BatchTransactionState>,
    #[serde(default)]
    pub roots: Vec<TakenOverRoot>,
}

pub fn journal_path(data_dir: &Path) -> PathBuf {
    bd_ffi::profiles::shared_dir(data_dir).join(JOURNAL_FILE)
}

pub fn load_journal(data_dir: &Path) -> MultiRootTakeoverJournal {
    std::fs::read(journal_path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(MultiRootTakeoverJournal {
            version: JOURNAL_VERSION,
            state: None,
            roots: Vec::new(),
        })
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn save_journal(data_dir: &Path, journal: &MultiRootTakeoverJournal) -> Result<(), String> {
    let path = journal_path(data_dir);
    let keep_empty = matches!(journal.state, Some(BatchTransactionState::InProgress));
    if journal.roots.is_empty() && !keep_empty {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => return Ok(()),
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(journal).map_err(|e| e.to_string())?;
    bd_model::private_fs::write_private_atomic_synced(&path, &bytes).map_err(|e| e.to_string())
}

/// Persists the batch transaction state while preserving existing root entries.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn set_batch_state(data_dir: &Path, state: Option<BatchTransactionState>) -> Result<(), String> {
    let mut journal = load_journal(data_dir);
    journal.version = JOURNAL_VERSION;
    journal.state = state;
    let roots = journal.roots.len();
    let res = save_journal(data_dir, &journal);
    match &res {
        Ok(()) => tracing::info!(target: "bd::migration", state = ?state, roots, "takeover batch state updated"),
        Err(err) => {
            tracing::warn!(target: "bd::migration", state = ?state, err = %err, "takeover batch state update failed")
        }
    }
    res
}

/// Returns true if the journal indicates an interrupted batch (`in_progress` or
/// `rolling_back`) or any root stuck in a non-mounted phase (`preparing`, `adopted`, …).
pub fn has_interrupted_takeover(journal: &MultiRootTakeoverJournal) -> bool {
    matches!(
        journal.state,
        Some(BatchTransactionState::InProgress | BatchTransactionState::RollingBack)
    ) || journal.roots.iter().any(|r| r.phase != "mounted")
}

/// Inserts or updates a taken-over root entry keyed by `account_data_dir`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn upsert_root(data_dir: &Path, entry: TakenOverRoot) -> Result<(), String> {
    let mut journal = load_journal(data_dir);
    journal.version = JOURNAL_VERSION;
    let phase = entry.phase.clone();
    if let Some(existing) = journal
        .roots
        .iter_mut()
        .find(|r| r.account_data_dir == entry.account_data_dir)
    {
        *existing = entry;
    } else {
        journal.roots.push(entry);
    }
    let roots = journal.roots.len();
    let res = save_journal(data_dir, &journal);
    match &res {
        Ok(()) => tracing::info!(target: "bd::migration", phase = %phase, roots, "takeover root journal updated"),
        Err(err) => {
            tracing::warn!(target: "bd::migration", phase = %phase, err = %err, "takeover root journal update failed")
        }
    }
    res
}

/// Removes one account's entry from the shared multi-root journal.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn remove_root(data_dir: &Path, account_data_dir: &Path) -> Result<(), String> {
    let mut journal = load_journal(data_dir);
    let before = journal.roots.len();
    journal.roots.retain(|r| r.account_data_dir != account_data_dir);
    if journal.roots.len() != before {
        save_journal(data_dir, &journal)?;
        tracing::info!(target: "bd::migration", remaining = journal.roots.len(), "takeover root removed from journal");
    }
    Ok(())
}

/// Clears the entire shared multi-root takeover journal.
pub fn clear_journal(data_dir: &Path) {
    let _ = std::fs::remove_file(journal_path(data_dir));
}

/// Returns true if at least one root is recorded in the shared takeover journal.
pub fn has_active_takeover(data_dir: &Path) -> bool {
    !load_journal(data_dir).roots.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_root_journal_round_trips_and_clears() {
        let root = std::env::temp_dir().join(format!("bd-journal-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let acc2 = root.join("accounts/2");
        let acc3 = root.join("accounts/3");
        std::fs::create_dir_all(&acc2).unwrap();
        std::fs::create_dir_all(&acc3).unwrap();

        assert!(!has_active_takeover(&root));

        upsert_root(
            &root,
            TakenOverRoot {
                account_data_dir: root.clone(),
                folder: PathBuf::from("/tmp/OneDrive-Personal"),
                backup: None,
                kind: Some("personal".into()),
                phase: "mounted".into(),
            },
        )
        .unwrap();
        upsert_root(
            &acc2,
            TakenOverRoot {
                account_data_dir: acc2.clone(),
                folder: PathBuf::from("/tmp/OneDrive-Contoso"),
                backup: None,
                kind: Some("business".into()),
                phase: "preparing".into(),
            },
        )
        .unwrap();
        // Update phase in-place.
        upsert_root(
            &acc2,
            TakenOverRoot {
                account_data_dir: acc2.clone(),
                folder: PathBuf::from("/tmp/OneDrive-Contoso"),
                backup: None,
                kind: Some("business".into()),
                phase: "mounted".into(),
            },
        )
        .unwrap();
        upsert_root(
            &acc3,
            TakenOverRoot {
                account_data_dir: acc3.clone(),
                folder: PathBuf::from("/tmp/Contoso-Engineering"),
                backup: Some(PathBuf::from("/tmp/Contoso-Engineering.onedrive-backup")),
                kind: Some("sharepoint".into()),
                phase: "mounted".into(),
            },
        )
        .unwrap();

        assert!(has_active_takeover(&root));
        let j = load_journal(&acc3);
        assert_eq!(j.roots.len(), 3);
        assert_eq!(j.roots[1].phase, "mounted");
        assert_eq!(j.roots[2].kind.as_deref(), Some("sharepoint"));

        remove_root(&root, &acc2).unwrap();
        assert_eq!(load_journal(&root).roots.len(), 2);

        clear_journal(&root);
        assert!(!has_active_takeover(&root));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn loads_legacy_v1_journal_without_state_and_round_trips_batch_states() {
        let root = std::env::temp_dir().join(format!("bd-journal-v1-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        // Simulate a v0.3.36 version-1 journal file without the `state` field.
        let v1_json = serde_json::json!({
            "version": 1,
            "roots": [
                {
                    "accountDataDir": root,
                    "folder": "/tmp/OneDrive-Personal",
                    "kind": "personal",
                    "phase": "mounted"
                }
            ]
        });
        std::fs::write(journal_path(&root), serde_json::to_vec_pretty(&v1_json).unwrap()).unwrap();

        let loaded = load_journal(&root);
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.state, None);
        assert_eq!(loaded.roots.len(), 1);
        assert_eq!(loaded.roots[0].phase, "mounted");
        assert!(!has_interrupted_takeover(&loaded));

        // Transition through in_progress -> committed -> rolling_back using atomic writes.
        set_batch_state(&root, Some(BatchTransactionState::InProgress)).unwrap();
        let in_prog = load_journal(&root);
        assert_eq!(in_prog.version, JOURNAL_VERSION);
        assert_eq!(in_prog.state, Some(BatchTransactionState::InProgress));
        assert!(has_interrupted_takeover(&in_prog));

        set_batch_state(&root, Some(BatchTransactionState::Committed)).unwrap();
        let committed = load_journal(&root);
        assert_eq!(committed.state, Some(BatchTransactionState::Committed));
        assert!(!has_interrupted_takeover(&committed));

        set_batch_state(&root, Some(BatchTransactionState::RollingBack)).unwrap();
        let rolling = load_journal(&root);
        assert_eq!(rolling.state, Some(BatchTransactionState::RollingBack));
        assert!(has_interrupted_takeover(&rolling));

        // A root stuck in `preparing` or `adopted` is flagged even if state is None.
        let preparing = MultiRootTakeoverJournal {
            version: 1,
            state: None,
            roots: vec![TakenOverRoot {
                account_data_dir: root.clone(),
                folder: PathBuf::from("/tmp/OneDrive-Personal"),
                backup: None,
                kind: Some("personal".into()),
                phase: "preparing".into(),
            }],
        };
        assert!(has_interrupted_takeover(&preparing));

        let adopted = MultiRootTakeoverJournal {
            version: 1,
            state: Some(BatchTransactionState::Committed),
            roots: vec![TakenOverRoot {
                account_data_dir: root.clone(),
                folder: PathBuf::from("/tmp/OneDrive-Personal"),
                backup: None,
                kind: Some("personal".into()),
                phase: "adopted".into(),
            }],
        };
        assert!(has_interrupted_takeover(&adopted));

        clear_journal(&root);
        let _ = std::fs::remove_dir_all(&root);
    }
}
