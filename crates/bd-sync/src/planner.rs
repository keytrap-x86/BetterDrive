//! Shared three-tree reconciliation decision planner.
//!
//! Both live sync (`exec`) and dry-run preview (`preview`) call into this
//! module so every classification rule lives in one place.

use std::path::Path;

use bd_model::names::{self, NameProblem};
use bd_store::{LocalRow, RemoteRow, Store, SyncedRow};

use crate::checks;
use crate::SyncError;

type Result<T> = std::result::Result<T, SyncError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompareMode {
    /// Dry-run preview: report unlinked file twins as `CompareUnlinked` without hashing.
    DeferToCompare,
    /// Live sync: hash unlinked file twins to decide between `AdoptFile` and `ConflictUnlinked`.
    VerifyHash,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MoveDecision {
    None,
    PushRemote,
    ReplayLocal,
    Blocked { path: String, problem: NameProblem },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ContentDecision {
    None,
    Deferred,
    TypeMismatch,
    Download,
    Upload,
    AdoptIdentical,
    Conflict,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    /// Remote item carries an unsafe filename (`!names::is_safe_filename`).
    UnsafeRemoteName,
    /// Neither side has a live item: forget tombstones and sync link.
    Forget,
    /// Both sides have unlinked folders at the same path: adopt.
    AdoptFolder,
    /// Both sides have unlinked files with identical content: adopt.
    AdoptFile,
    /// Both sides have unlinked files; preview defers hashing to `Kind::Compare`.
    CompareUnlinked,
    /// Unlinked local/remote twins differ in type or content: keep both.
    ConflictUnlinked,
    /// Only remote exists (unlinked): create folder or download file locally.
    Materialize { is_folder: bool },
    /// Only local exists (unlinked): create folder or upload file remotely.
    PushNew { is_folder: bool },
    /// Local item is blocked by a OneDrive naming rule.
    Blocked { path: String, problem: NameProblem },
    /// Local `.url` shortcut for a remote OneNote package: ignore.
    IgnorePackageShortcut,
    /// Linked item deleted remotely, replaced locally by an item of the other type.
    ReplaceDeletedWithLocal { is_folder: bool },
    /// Linked folder deleted remotely: remove local folder.
    TrashLocalFolder,
    /// Linked file deleted remotely, unchanged locally: move local file to trash.
    TrashLocalFile,
    /// Linked file deleted remotely, modified locally: detach and upload as new file.
    KeepModifiedLocal,
    /// Linked folder deleted locally: delete remote folder.
    DeleteRemoteFolder,
    /// Linked file deleted locally, unchanged remotely: delete remote file.
    DeleteRemoteFile,
    /// Linked file deleted locally, modified remotely: detach and download new version.
    RestoreModifiedRemote,
    /// Both sides present and linked: move and content decisions.
    BothPresent {
        move_decision: MoveDecision,
        content_decision: ContentDecision,
    },
    /// Cannot decide right now (e.g. local file vanished since scan).
    Deferred,
}

/// Classification of an unlinked local item colliding with an already-synced remote item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LocalCollision {
    /// Linked local folder disappeared and an unlinked local folder sits at its exact spot.
    TakeOverFolder,
    /// Another synced item with the same name (ignoring case) is still present in the same folder.
    CaseCollision { path: String },
    /// The remote item holds the name of a new local folder that now contains it (`Project` -> `Project/Project`).
    ParkRemote,
    /// Wait for the other item to move or delete first.
    Deferred,
}

/// Lazy fact queries required by `plan_three_tree`.
pub(crate) trait PlannerFacts {
    fn compare_mode(&self) -> CompareMode;
    fn local_parent_of_remote(&self, r: &RemoteRow) -> Result<Option<i64>>;
    fn move_would_cycle(&self, r: &RemoteRow, l: &LocalRow) -> Result<bool>;
    fn name_block(&self, l: &LocalRow) -> Result<Option<(String, NameProblem)>>;
    fn is_package_shortcut(&self, l: &LocalRow) -> Result<bool>;
    fn local_hash(&mut self, l: &LocalRow) -> Result<Option<String>>;
    fn local_changed(&mut self, l: &LocalRow, s: &mut SyncedRow) -> Result<Option<bool>>;
}

/// `PlannerFacts` backed by the local `Store` and filesystem root.
pub(crate) struct StoreFacts<'a> {
    store: &'a Store,
    root: &'a Path,
    drive: i64,
    mode: CompareMode,
}

impl<'a> StoreFacts<'a> {
    pub(crate) fn new(store: &'a Store, root: &'a Path, drive: i64, mode: CompareMode) -> Self {
        Self {
            store,
            root,
            drive,
            mode,
        }
    }
}

impl PlannerFacts for StoreFacts<'_> {
    fn compare_mode(&self) -> CompareMode {
        self.mode
    }

    fn local_parent_of_remote(&self, r: &RemoteRow) -> Result<Option<i64>> {
        Ok(checks::node_of_remote(self.store, self.drive, r.parent_id.as_deref())?.map(|p| p.node_id))
    }

    fn move_would_cycle(&self, r: &RemoteRow, l: &LocalRow) -> Result<bool> {
        checks::move_would_cycle(self.store, self.drive, r, l)
    }

    fn name_block(&self, l: &LocalRow) -> Result<Option<(String, NameProblem)>> {
        checks::name_block(self.store, l)
    }

    fn is_package_shortcut(&self, l: &LocalRow) -> Result<bool> {
        let Some(parent) = l.parent_node else {
            return Ok(false);
        };
        let parent_remote = match self.mode {
            CompareMode::VerifyHash => self.store.synced_by_node(parent)?.map(|ps| ps.remote_id),
            CompareMode::DeferToCompare => checks::preview_remote_at(self.store, self.drive, parent)?.map(|pr| pr.id),
        };
        match parent_remote {
            Some(pr) => checks::is_package_shortcut(self.store, self.drive, l, &pr),
            None => Ok(false),
        }
    }

    fn local_hash(&mut self, l: &LocalRow) -> Result<Option<String>> {
        checks::local_hash(self.store, self.root, l)
    }

    fn local_changed(&mut self, l: &LocalRow, s: &mut SyncedRow) -> Result<Option<bool>> {
        checks::local_changed(
            self.store,
            self.drive,
            self.root,
            l,
            s,
            self.mode == CompareMode::VerifyHash,
        )
    }
}

/// Evaluates the three-tree state `(R, S, L)` and returns a typed `Decision`.
pub(crate) fn plan_three_tree(
    r_row: Option<&RemoteRow>,
    s: Option<&mut SyncedRow>,
    l_row: Option<&LocalRow>,
    facts: &mut impl PlannerFacts,
) -> Result<Decision> {
    let r = r_row.filter(|r| !r.deleted);
    let l = l_row.filter(|l| l.present);

    // Reject unsafe remote filenames before any filesystem action or preview classification.
    if let Some(r) = r {
        if !names::is_safe_filename(&r.name) {
            return Ok(Decision::UnsafeRemoteName);
        }
    }

    let Some(s) = s else {
        return match (r, l) {
            (None, None) => Ok(Decision::Forget),
            (Some(r), Some(l)) => match (r.is_folder, l.is_folder) {
                (true, true) => Ok(Decision::AdoptFolder),
                (false, false) => match facts.compare_mode() {
                    CompareMode::DeferToCompare => Ok(Decision::CompareUnlinked),
                    CompareMode::VerifyHash => {
                        if facts.local_hash(l)?.is_some_and(|h| Some(h) == r.hash) {
                            Ok(Decision::AdoptFile)
                        } else {
                            Ok(Decision::ConflictUnlinked)
                        }
                    }
                },
                _ => Ok(Decision::ConflictUnlinked),
            },
            (Some(r), None) => Ok(Decision::Materialize { is_folder: r.is_folder }),
            (None, Some(l)) => {
                if let Some((path, problem)) = facts.name_block(l)? {
                    return Ok(Decision::Blocked { path, problem });
                }
                if facts.is_package_shortcut(l)? {
                    return Ok(Decision::IgnorePackageShortcut);
                }
                Ok(Decision::PushNew { is_folder: l.is_folder })
            }
        };
    };

    match (r, l) {
        (None, None) => Ok(Decision::Forget),

        // Deleted on the server.
        (None, Some(l)) => {
            if l.is_folder != s.is_folder {
                // Replaced locally by an item of another type: treat as a new local item.
                return Ok(Decision::ReplaceDeletedWithLocal { is_folder: l.is_folder });
            }
            if l.is_folder {
                Ok(Decision::TrashLocalFolder)
            } else {
                let Some(changed) = facts.local_changed(l, s)? else {
                    return Ok(Decision::Deferred);
                };
                if changed {
                    Ok(Decision::KeepModifiedLocal)
                } else {
                    Ok(Decision::TrashLocalFile)
                }
            }
        }

        // Deleted locally.
        (Some(r), None) => {
            if r.is_folder {
                Ok(Decision::DeleteRemoteFolder)
            } else if checks::remote_changed(r, s) {
                Ok(Decision::RestoreModifiedRemote)
            } else {
                Ok(Decision::DeleteRemoteFile)
            }
        }

        // Present on both sides.
        (Some(r), Some(l)) => plan_both_present(r, s, l, facts),
    }
}

fn plan_both_present(
    r: &RemoteRow,
    s: &mut SyncedRow,
    l: &LocalRow,
    facts: &mut impl PlannerFacts,
) -> Result<Decision> {
    let remote_moved = r.parent_id != s.parent_remote_id || r.name != s.name;
    let local_parent = facts.local_parent_of_remote(r)?;
    let misplaced = local_parent.is_some_and(|p| l.parent_node != Some(p)) || l.name != r.name;

    let move_decision = if misplaced && !remote_moved && !l.parked && !facts.move_would_cycle(r, l)? {
        if let Some((path, problem)) = facts.name_block(l)? {
            return Ok(Decision::BothPresent {
                move_decision: MoveDecision::Blocked { path, problem },
                content_decision: ContentDecision::None,
            });
        }
        MoveDecision::PushRemote
    } else if remote_moved || misplaced {
        MoveDecision::ReplayLocal
    } else {
        MoveDecision::None
    };

    let content_decision = if r.is_folder != l.is_folder {
        ContentDecision::TypeMismatch
    } else if r.is_folder {
        ContentDecision::None
    } else {
        let remote_changed = checks::remote_changed(r, s);
        let Some(local_changed) = facts.local_changed(l, s)? else {
            return Ok(Decision::BothPresent {
                move_decision,
                content_decision: ContentDecision::Deferred,
            });
        };
        match (remote_changed, local_changed) {
            (false, false) => ContentDecision::None,
            (true, false) => ContentDecision::Download,
            (false, true) => ContentDecision::Upload,
            (true, true) => {
                if facts.local_hash(l)?.is_some_and(|h| Some(h) == r.hash) {
                    ContentDecision::AdoptIdentical
                } else {
                    ContentDecision::Conflict
                }
            }
        }
    };

    Ok(Decision::BothPresent {
        move_decision,
        content_decision,
    })
}

/// Classifies an unlinked local item `l` that shares a (case-insensitive) name
/// with a remote item `r` already linked to `os`.
pub(crate) fn classify_synced_remote_collision(
    store: &Store,
    l: &LocalRow,
    r: &RemoteRow,
    os: &SyncedRow,
) -> Result<LocalCollision> {
    let twin = store.local_get(os.node_id)?;
    let gone = twin.as_ref().filter(|o| o.present).is_none();
    if gone && l.present && l.is_folder && r.is_folder && !r.deleted {
        return Ok(LocalCollision::TakeOverFolder);
    }
    if l.present && r.name != l.name {
        // OneDrive ignores case: “A.txt” cannot coexist with “a.txt”
        // already synced in the same folder. Verify the local twin is still
        // present in the same folder before reporting a case collision.
        if twin.is_some_and(|o| o.present && o.parent_node == l.parent_node && o.name == r.name) {
            return Ok(LocalCollision::CaseCollision {
                path: store.local_path(l.node_id)?.join("/"),
            });
        }
    }
    if l.present && checks::holds_name_of_own_container(store, r, os, l)? {
        return Ok(LocalCollision::ParkRemote);
    }
    Ok(LocalCollision::Deferred)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct StubFacts {
        mode: CompareMode,
        local_parent: Option<i64>,
        cycle: bool,
        blocked: Option<(String, NameProblem)>,
        shortcut: bool,
        hash: Option<String>,
        local_changed: Option<bool>,
    }

    impl Default for StubFacts {
        fn default() -> Self {
            Self {
                mode: CompareMode::DeferToCompare,
                local_parent: Some(1),
                cycle: false,
                blocked: None,
                shortcut: false,
                hash: Some("h1".into()),
                local_changed: Some(false),
            }
        }
    }

    impl PlannerFacts for StubFacts {
        fn compare_mode(&self) -> CompareMode {
            self.mode
        }
        fn local_parent_of_remote(&self, _: &RemoteRow) -> Result<Option<i64>> {
            Ok(self.local_parent)
        }
        fn move_would_cycle(&self, _: &RemoteRow, _: &LocalRow) -> Result<bool> {
            Ok(self.cycle)
        }
        fn name_block(&self, _: &LocalRow) -> Result<Option<(String, NameProblem)>> {
            Ok(self.blocked.clone())
        }
        fn is_package_shortcut(&self, _: &LocalRow) -> Result<bool> {
            Ok(self.shortcut)
        }
        fn local_hash(&mut self, _: &LocalRow) -> Result<Option<String>> {
            Ok(self.hash.clone())
        }
        fn local_changed(&mut self, _: &LocalRow, _: &mut SyncedRow) -> Result<Option<bool>> {
            Ok(self.local_changed)
        }
    }

    fn remote(name: &str, is_folder: bool) -> RemoteRow {
        RemoteRow {
            local_id: 1,
            id: "r1".into(),
            parent_id: Some("ROOT".into()),
            name: name.into(),
            is_folder,
            package: false,
            size: 10,
            etag: Some("e1".into()),
            hash: Some("h1".into()),
            deleted: false,
            modified: None,
            read_only: false,
            shared: false,
            perms: bd_model::ItemPermissions::default(),
            checked_out_by: None,
            remote_drive_id: None,
            remote_item_id: None,
            mount_id: None,
        }
    }

    fn local(name: &str, is_folder: bool) -> LocalRow {
        LocalRow {
            node_id: 2,
            parent_node: Some(1),
            name: name.into(),
            is_folder,
            size: 10,
            mtime_ns: 100,
            file_id: 42,
            hash: Some("h1".into()),
            present: true,
            parked: false,
        }
    }

    fn synced(name: &str, is_folder: bool) -> SyncedRow {
        SyncedRow {
            remote_id: "r1".into(),
            node_id: 2,
            parent_remote_id: Some("ROOT".into()),
            name: name.into(),
            is_folder,
            hash: Some("h1".into()),
            etag: Some("e1".into()),
            local_size: 10,
            local_mtime_ns: 100,
        }
    }

    #[test]
    fn unsafe_remote_name_is_rejected_in_both_modes() {
        let r = remote("../escape.txt", false);
        for mode in [CompareMode::DeferToCompare, CompareMode::VerifyHash] {
            let mut f = StubFacts {
                mode,
                ..Default::default()
            };
            assert_eq!(
                plan_three_tree(Some(&r), None, None, &mut f).unwrap(),
                Decision::UnsafeRemoteName
            );
        }
    }

    #[test]
    fn type_replacement_on_remote_delete_produces_replace_decision() {
        let mut r = remote("x", false);
        r.deleted = true;
        let mut s = synced("x", false);
        let l = local("x", true);
        let mut f = StubFacts::default();
        assert_eq!(
            plan_three_tree(Some(&r), Some(&mut s), Some(&l), &mut f).unwrap(),
            Decision::ReplaceDeletedWithLocal { is_folder: true }
        );
    }

    #[test]
    fn local_delete_respects_remote_deleted_and_remote_changed() {
        let mut s = synced("a.txt", false);
        let mut l = local("a.txt", false);
        l.present = false;
        let mut f = StubFacts::default();

        let mut r_del = remote("a.txt", false);
        r_del.deleted = true;
        assert_eq!(
            plan_three_tree(Some(&r_del), Some(&mut s), Some(&l), &mut f).unwrap(),
            Decision::Forget
        );

        let mut r_mod = remote("a.txt", false);
        r_mod.hash = Some("h2".into());
        assert_eq!(
            plan_three_tree(Some(&r_mod), Some(&mut s), Some(&l), &mut f).unwrap(),
            Decision::RestoreModifiedRemote
        );
    }

    #[test]
    fn parked_and_cyclic_moves_replay_locally_instead_of_pushing() {
        let r = remote("A", true);
        let mut s = synced("A", true);
        let mut l = local("A", true);
        l.parent_node = Some(99);

        let mut f_cycle = StubFacts {
            cycle: true,
            ..Default::default()
        };
        assert_eq!(
            plan_three_tree(Some(&r), Some(&mut s), Some(&l), &mut f_cycle).unwrap(),
            Decision::BothPresent {
                move_decision: MoveDecision::ReplayLocal,
                content_decision: ContentDecision::None,
            }
        );

        l.parked = true;
        let mut f_parked = StubFacts::default();
        assert_eq!(
            plan_three_tree(Some(&r), Some(&mut s), Some(&l), &mut f_parked).unwrap(),
            Decision::BothPresent {
                move_decision: MoveDecision::ReplayLocal,
                content_decision: ContentDecision::None,
            }
        );
    }

    #[test]
    fn identical_concurrent_edits_and_touched_files_are_not_conflicts_or_uploads() {
        let mut r = remote("a.txt", false);
        let mut s = synced("a.txt", false);
        let l = local("a.txt", false);

        // Touched file: local_changed is false despite mtime change.
        let mut f_touched = StubFacts {
            local_changed: Some(false),
            ..Default::default()
        };
        assert_eq!(
            plan_three_tree(Some(&r), Some(&mut s), Some(&l), &mut f_touched).unwrap(),
            Decision::BothPresent {
                move_decision: MoveDecision::None,
                content_decision: ContentDecision::None,
            }
        );

        // Identical concurrent edit: remote_changed and local_changed are both true, hashes match.
        r.hash = Some("h2".into());
        let mut f_same = StubFacts {
            local_changed: Some(true),
            hash: Some("h2".into()),
            ..Default::default()
        };
        assert_eq!(
            plan_three_tree(Some(&r), Some(&mut s), Some(&l), &mut f_same).unwrap(),
            Decision::BothPresent {
                move_decision: MoveDecision::None,
                content_decision: ContentDecision::AdoptIdentical,
            }
        );
    }
}
