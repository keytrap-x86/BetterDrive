//! Shared multi-root takeover journal stored in the app's shared data folder
//! (`takeover-journal.json`). Tracks every BetterDrive profile root taken over
//! in-place from OneDrive (primary, secondary, and SharePoint libraries) so
//! Settings exposes one atomic rollback action that unregisters every root and
//! relaunches OneDrive cleanly.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const JOURNAL_FILE: &str = "takeover-journal.json";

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
    pub version: u32,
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
            version: 1,
            roots: Vec::new(),
        })
}

#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn save_journal(data_dir: &Path, journal: &MultiRootTakeoverJournal) -> Result<(), String> {
    let path = journal_path(data_dir);
    if journal.roots.is_empty() {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => return Ok(()),
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(journal).map_err(|e| e.to_string())?;
    std::fs::write(&path, bytes).map_err(|e| e.to_string())
}

/// Inserts or updates a taken-over root entry keyed by `account_data_dir`.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn upsert_root(data_dir: &Path, entry: TakenOverRoot) -> Result<(), String> {
    let mut journal = load_journal(data_dir);
    journal.version = 1;
    if let Some(existing) = journal
        .roots
        .iter_mut()
        .find(|r| r.account_data_dir == entry.account_data_dir)
    {
        *existing = entry;
    } else {
        journal.roots.push(entry);
    }
    save_journal(data_dir, &journal)
}

/// Removes one account's entry from the shared multi-root journal.
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn remove_root(data_dir: &Path, account_data_dir: &Path) -> Result<(), String> {
    let mut journal = load_journal(data_dir);
    let before = journal.roots.len();
    journal.roots.retain(|r| r.account_data_dir != account_data_dir);
    if journal.roots.len() != before {
        save_journal(data_dir, &journal)?;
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
}
