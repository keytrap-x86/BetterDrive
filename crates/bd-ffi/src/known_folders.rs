//! Windows Known Folders belong to the user, not to an individual drive.
//! The app, command line and sync engine share this write-ahead record so a
//! disconnect cannot strand a redirected Desktop. Independent of OneDrive takeover.
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

use bd_model::private_fs::{open_private, write_private_atomic_synced};
use serde::{Deserialize, Serialize};

use crate::profiles;

pub mod online;

const FILE: &str = "profile-folders.json";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Folder {
    Desktop,
    Documents,
    Pictures,
    Music,
    Videos,
    Downloads,
}

impl Folder {
    pub const ALL: [Self; 6] = [
        Self::Desktop,
        Self::Documents,
        Self::Pictures,
        Self::Music,
        Self::Videos,
        Self::Downloads,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Desktop => "Desktop",
            Self::Documents => "Documents",
            Self::Pictures => "Pictures",
            Self::Music => "Music",
            Self::Videos => "Videos",
            Self::Downloads => "Downloads",
        }
    }

    /// Generated names are the only top-level locations the local importer
    /// can claim. Keep the validation independent of the UI language.
    pub fn destinations(self) -> impl Iterator<Item = String> {
        let name = self.id();
        (0..100).map(move |index| match index {
            0 => name.to_owned(),
            1 => format!("{name} (BetterDrive)"),
            _ => format!("{name} (BetterDrive {index})"),
        })
    }
}

/// Only a confirmed move has a sealed inventory of the original files.
/// Older imports explicitly promised a permanent backup. Missing fields must
/// never opt those folders into automatic removal after an upgrade.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub enum MoveState {
    #[default]
    Keep,
    Pending(String),
    /// Written and flushed *before* removing anything. The old directory
    /// might now be incomplete, even if the previous process died.
    Removing(String),
    /// Upload directly from the original directory. Windows still points
    /// there, but individual files may already live only in BetterDrive.
    Progressive {
        seal: String,
        files: u64,
    },
    /// Every file has a receipt. Flush this phase before calling the shell so
    /// a restart can distinguish our own switch from an external redirection.
    Switching {
        seal: String,
        files: u64,
    },
    Complete {
        leftovers: bool,
    },
}

impl MoveState {
    pub fn pending(&self) -> bool {
        matches!(self, Self::Pending(_) | Self::Removing(_)) || self.progressive()
    }

    pub fn progressive(&self) -> bool {
        matches!(self, Self::Progressive { .. } | Self::Switching { .. })
    }

    pub fn can_use_original(&self) -> bool {
        matches!(self, Self::Keep | Self::Pending(_))
    }

    pub fn seal(&self) -> Option<&str> {
        match self {
            Self::Pending(digest) | Self::Removing(digest) => Some(digest),
            Self::Progressive { seal, .. } | Self::Switching { seal, .. } => Some(seal),
            _ => None,
        }
    }

    pub fn inventory_path(&self, data_dir: &Path) -> Option<PathBuf> {
        let seal = self.seal()?;
        (seal.len() == 64 && seal.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| data_dir.join(format!(".profile-move-{seal}.jsonl")))
    }

    pub fn receipts_path(&self, data_dir: &Path) -> Option<PathBuf> {
        if !self.progressive() {
            return None;
        }
        Some(self.inventory_path(data_dir)?.with_extension("sqlite"))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub folder: Folder,
    pub account: u32,
    pub drive_id: String,
    /// Assigned by OneDrive when reserving this specific folder. Never a
    /// provisional outbox ID or an identity inferred from a display name.
    pub remote_id: String,
    pub original: PathBuf,
    pub target: PathBuf,
    #[serde(default)]
    pub movement: MoveState,
}

impl Record {
    pub fn belongs_to(&self, data_dir: &Path) -> bool {
        self.account == profiles::number(data_dir)
    }

    fn valid(&self) -> bool {
        self.account > 0
            && (!self.movement.pending() || self.movement.inventory_path(Path::new("")).is_some())
            && !self.drive_id.trim().is_empty()
            && !self.remote_id.trim().is_empty()
            && !bd_store::is_provisional_id(&self.remote_id)
            && self
                .target
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| self.folder.destinations().any(|candidate| name == candidate))
            && self.original != self.target
            && [&self.original, &self.target].iter().all(|p| {
                p.is_absolute()
                    && p.file_name().is_some()
                    && !p.components().any(|c| matches!(c, std::path::Component::ParentDir))
            })
    }

    fn conflicts(&self, other: &Self) -> bool {
        self.folder == other.folder
            || self.target == other.target
            || self.original == other.original
            || (self.drive_id == other.drive_id && self.remote_id == other.remote_id)
            || (self.account == other.account
                && (self.drive_id != other.drive_id || self.target.parent() != other.target.parent()))
    }
}

/// A missing journal is normal. An unreadable, malformed or ambiguous one must
/// never be replaced with a fresh file during a migration.
pub fn read(data_dir: &Path) -> io::Result<Vec<Record>> {
    let path = profiles::shared_dir(data_dir).join(FILE);
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let records: Vec<Record> = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    for (index, record) in records.iter().enumerate() {
        if !record.valid() || records[..index].iter().any(|r| r.conflicts(record)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid profile-folders.json",
            ));
        }
    }
    Ok(records)
}

/// All records for one account must agree on the drive and root, even if a
/// damaged state.db was recreated and no longer contains any drive rows.
pub fn binding(data_dir: &Path) -> io::Result<Option<Record>> {
    Ok(read(data_dir)?.into_iter().find(|r| r.belongs_to(data_dir)))
}

pub fn protected(data_dir: &Path, id: &str) -> io::Result<bool> {
    Ok(read(data_dir)?
        .iter()
        .any(|r| r.belongs_to(data_dir) && r.remote_id == id))
}

/// Keep recovery accessible when a token expires, including if reading the
/// journal fails. The actual operation will report the error and stop.
pub fn needs_recovery(data_dir: &Path) -> bool {
    read(data_dir).map_or(true, |records| records.iter().any(|r| r.belongs_to(data_dir)))
}

pub struct Journal {
    _lock: File,
    path: PathBuf,
    records: Vec<Record>,
}

impl Journal {
    /// Non-blocking, process-wide and cross-process. An OS lock is released
    /// automatically on process exit, including a crash.
    pub fn open(data_dir: &Path) -> io::Result<Self> {
        let root = profiles::shared_dir(data_dir);
        let lock = open_private(&root.join("profile-folders.lock"))?;
        lock.try_lock().map_err(io::Error::from)?;
        Ok(Self {
            _lock: lock,
            path: root.join(FILE),
            records: read(data_dir)?,
        })
    }

    pub fn records(&self) -> &[Record] {
        &self.records
    }

    pub fn protects(&self, data_dir: &Path) -> bool {
        // A lock for a different install is never proof it is safe to disconnect.
        self.path != profiles::shared_dir(data_dir).join(FILE) || self.records.iter().any(|r| r.belongs_to(data_dir))
    }

    pub fn remember(&mut self, record: Record) -> io::Result<()> {
        if !record.valid() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid profile folder"));
        }
        if self.records.iter().any(|r| r.conflicts(&record)) {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, record.folder.id()));
        }
        let mut next = self.records.clone();
        next.push(record);
        self.save(next)
    }

    pub fn forget(&mut self, record: &Record) -> io::Result<()> {
        let mut next = self.records.clone();
        next.retain(|r| r != record);
        if next.len() == self.records.len() {
            return Err(io::Error::new(io::ErrorKind::NotFound, record.folder.id()));
        }
        self.save(next)?;
        self.drop_inventory(record);
        Ok(())
    }

    /// Compare the full binding including its previous phase. A stale background
    /// worker cannot modify a restored, disconnected or re-imported folder.
    pub fn transition(&mut self, record: &Record, movement: MoveState) -> io::Result<Record> {
        let allowed = match (&record.movement, &movement) {
            (MoveState::Keep, MoveState::Pending(_)) => true,
            (MoveState::Pending(old), MoveState::Removing(new)) => old == new,
            (
                MoveState::Progressive { seal, files },
                MoveState::Switching {
                    seal: next,
                    files: total,
                },
            ) => seal == next && files == total,
            (MoveState::Removing(_) | MoveState::Switching { .. }, MoveState::Complete { .. }) => true,
            _ => false,
        };
        let updated = Record {
            movement,
            ..record.clone()
        };
        if !allowed || !updated.valid() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid folder move phase"));
        }
        let mut next = self.records.clone();
        let existing = next
            .iter_mut()
            .find(|r| *r == record)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, record.folder.id()))?;
        *existing = updated.clone();
        self.save(next)?;
        if !updated.movement.pending() {
            self.drop_inventory(record);
        }
        Ok(updated)
    }

    fn drop_inventory(&self, record: &Record) {
        let Some(root) = self.path.parent() else { return };
        let dir = profiles::dir_for_number(root, record.account);
        for path in [
            record.movement.inventory_path(&dir),
            record.movement.receipts_path(&dir),
        ]
        .into_iter()
        .flatten()
        {
            // Only our sidecar, never a path stored in a user's folder.
            if let Err(e) = std::fs::remove_file(path) {
                if e.kind() != io::ErrorKind::NotFound {
                    tracing::warn!(error = %e, "could not retire folder inventory");
                }
            }
        }
    }

    fn save(&mut self, next: Vec<Record>) -> io::Result<()> {
        // The installer also checks for this file before removing BetterDrive.
        if next.is_empty() {
            std::fs::remove_file(&self.path)?;
        } else {
            let bytes = serde_json::to_vec_pretty(&next).map_err(io::Error::other)?;
            write_private_atomic_synced(&self.path, &bytes)?;
        }
        self.records = next;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_is_shared_serialized_and_never_steals_a_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let other = profiles::add(root).unwrap();
        let record = Record {
            folder: Folder::Documents,
            movement: MoveState::Keep,
            account: profiles::number(&other),
            drive_id: "B".into(),
            remote_id: "item-B".into(),
            original: root.join("Documents"),
            target: root.join("BetterDrive B/Documents"),
        };
        let mut journal = Journal::open(&other).unwrap();
        assert!(Journal::open(root).is_err());
        journal.remember(record.clone()).unwrap();
        assert_eq!(binding(&other).unwrap(), Some(record.clone()));
        assert_eq!(binding(root).unwrap(), None);
        let mut second = Record {
            folder: Folder::Pictures,
            remote_id: "item-pictures".into(),
            drive_id: "unrelated-drive".into(),
            original: root.join("Pictures"),
            target: root.join("BetterDrive B/Pictures"),
            ..record.clone()
        };
        assert!(journal.remember(second.clone()).is_err());
        second.drive_id = record.drive_id.clone();
        second.target = root.join("Other/Pictures");
        assert!(journal.remember(second).is_err());
        assert!(!journal.protects(root));
        assert!(journal.protects(&other));
        assert!(!needs_recovery(root));
        assert!(needs_recovery(&other));
        assert!(protected(&other, "item-B").unwrap());
        assert!(!protected(root, "item-B").unwrap());
        let mut stolen = record.clone();
        stolen.account = 1;
        assert!(journal.remember(stolen.clone()).is_err());
        assert!(journal.forget(&stolen).is_err());
        drop(journal);
        let mut reopened = Journal::open(root).unwrap();
        assert_eq!(reopened.records(), std::slice::from_ref(&record));
        reopened.forget(&record).unwrap();
        assert!(!needs_recovery(&other));
        assert!(!root.join(FILE).exists());
    }

    #[test]
    fn legacy_backups_require_explicit_enrollment_and_removal_cannot_go_backwards() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let other = profiles::add(root).unwrap();
        let mut saved = serde_json::to_value(Record {
            folder: Folder::Documents,
            movement: MoveState::Keep,
            account: profiles::number(&other),
            drive_id: "B".into(),
            remote_id: "documents-B".into(),
            original: root.join("Documents"),
            target: root.join("BetterDrive B/Documents"),
        })
        .unwrap();
        saved.as_object_mut().unwrap().remove("movement");
        std::fs::write(root.join(FILE), serde_json::to_vec(&[saved]).unwrap()).unwrap();

        let mut journal = Journal::open(&other).unwrap();
        let backup = journal.records()[0].clone();
        assert_eq!(backup.movement, MoveState::Keep);
        assert!(backup.movement.can_use_original());
        let seal = "a".repeat(64);
        let complete = MoveState::Complete { leftovers: false };
        assert!(journal
            .transition(&backup, MoveState::Pending("../outside".into()))
            .is_err());
        assert!(journal.transition(&backup, MoveState::Removing(seal.clone())).is_err());
        let pending = journal.transition(&backup, MoveState::Pending(seal.clone())).unwrap();
        let inventory = pending.movement.inventory_path(&other).unwrap();
        std::fs::write(&inventory, "only this account").unwrap();
        assert!(journal.forget(&backup).is_err());
        assert!(journal.transition(&pending, complete.clone()).is_err());
        assert!(journal
            .transition(&pending, MoveState::Removing("b".repeat(64)))
            .is_err());
        let removing = journal.transition(&pending, MoveState::Removing(seal)).unwrap();
        drop(journal);
        let mut reopened = Journal::open(root).unwrap();
        assert_eq!(reopened.records(), std::slice::from_ref(&removing));
        assert!(inventory.is_file());
        assert!(!removing.movement.can_use_original());
        assert!(reopened.transition(&removing, pending.movement).is_err());
        let moved = reopened.transition(&removing, complete).unwrap();
        assert!(!moved.movement.pending());
        assert!(!moved.movement.can_use_original());
        assert!(!inventory.exists());
        assert!(reopened.protects(&other));
        assert!(reopened
            .transition(&removing, MoveState::Complete { leftovers: true })
            .is_err());
    }

    #[test]
    fn broken_journal_blocks_mutation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        std::fs::write(&path, b"[{").unwrap();
        assert!(Journal::open(dir.path()).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"[{");
    }
}
