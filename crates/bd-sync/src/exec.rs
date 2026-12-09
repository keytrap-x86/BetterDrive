//! Live execution of three-tree reconciliation decisions.

use std::path::Path;

use bd_graph::{DownloadExpectation, GraphError, RemoteDrive};
use bd_model::names::{self, NameProblem};
use bd_model::RemoteItem;
use bd_store::{LocalRow, RemoteRow, SyncedRow};

use crate::checks;
use crate::engine::{Engine, Outcome};
use crate::fs::{remove_dir_ignoring_junk, stat, tmp_beside, TempGuard};
use crate::planner::{
    classify_synced_remote_collision, plan_three_tree, CompareMode, ContentDecision, Decision, LocalCollision,
    MoveDecision, StoreFacts,
};
use crate::SyncError;

type Result<T> = std::result::Result<T, SyncError>;

impl<R: RemoteDrive> Engine<R> {
    pub(crate) async fn reconcile_remote(&mut self, r: RemoteRow) -> Result<Outcome> {
        let s = self.store.synced_by_remote(self.drive, &r.id)?;
        if r.parent_id.is_none() && !r.deleted {
            // The drive root matches the root of the local folder.
            if s.is_none() {
                let root = self.store.local_root(self.drive)?;
                let Some(l) = self.store.local_get(root)? else {
                    return Ok(Outcome::Deferred);
                };
                self.link(&r, &l)?;
            } else {
                self.store.remote_set_dirty(self.drive, &r.id, false)?;
            }
            return Ok(Outcome::Done);
        }
        // Defend against path traversal or malformed remote names before any filesystem operation.
        if !r.deleted && !names::is_safe_filename(&r.name) {
            tracing::warn!(id = %r.id, name = %r.name, "ignoring remote item with unsafe filename");
            self.store.remote_set_dirty(self.drive, &r.id, false)?;
            return Ok(Outcome::Blocked);
        }
        if s.is_none()
            && !r.deleted
            && checks::in_package(&self.store, self.drive, &mut self.package_cache, &r)?
        {
            self.store.remote_set_dirty(self.drive, &r.id, false)?;
            return Ok(Outcome::Done);
        }
        let l = match &s {
            Some(s) => self.store.local_get(s.node_id)?,
            None if r.deleted => None,
            None => match checks::node_of_remote(&self.store, self.drive, r.parent_id.as_deref())? {
                Some(parent) => self
                    .store
                    .local_child(self.drive, parent.node_id, &r.name)?
                    .filter(|l| l.present),
                None => None,
            },
        };
        // A local namesake already linked to another remote item is not “the same”.
        let l = match (l, &s) {
            (Some(l), None) if self.store.synced_by_node(l.node_id)?.is_some() => {
                return self.make_room(&l);
            }
            (l, _) => l,
        };
        self.execute_decision(Some(r), s, l).await
    }

    pub(crate) async fn reconcile_local(&mut self, l: LocalRow) -> Result<Outcome> {
        let Some(parent) = l.parent_node else {
            self.store.local_set_dirty(l.node_id, false)?;
            return Ok(Outcome::Done);
        };
        let s = self.store.synced_by_node(l.node_id)?;
        let r = match &s {
            Some(s) => self.store.remote_get(self.drive, &s.remote_id)?,
            None if !l.present => None,
            None => match self.store.synced_by_node(parent)? {
                Some(ps) => self.store.remote_child(self.drive, &ps.remote_id, &l.name)?,
                None => None,
            },
        };
        let r = match (r, &s) {
            (Some(r), None) => match self.store.synced_by_remote(self.drive, &r.id)? {
                Some(mut os) => {
                    return match classify_synced_remote_collision(&self.store, &l, &r, &os)? {
                        LocalCollision::TakeOverFolder => {
                            // The linked folder is gone from disk and an unknown folder sits
                            // exactly where the server puts its own: it is the same folder
                            // (rename not recognised by the scan). It takes the link over.
                            let old = os.node_id;
                            os.node_id = l.node_id;
                            os.parent_remote_id = r.parent_id.clone();
                            os.name = r.name.clone();
                            self.store.in_transaction(|| -> Result<()> {
                                self.store.synced_put(self.drive, &os)?;
                                if !self.store.local_has_children(old)? {
                                    self.store.local_forget(old)?;
                                } else {
                                    self.store.local_set_dirty(old, true)?;
                                }
                                self.store.local_set_dirty(l.node_id, true)?;
                                self.store.remote_set_dirty(self.drive, &r.id, true)?;
                                Ok(())
                            })?;
                            Ok(Outcome::Requeued)
                        }
                        LocalCollision::CaseCollision { path } => {
                            self.blocked.insert(path, NameProblem::CaseCollision);
                            Ok(Outcome::Blocked)
                        }
                        LocalCollision::ParkRemote => self.park_remote(&r, os).await,
                        LocalCollision::Deferred => Ok(Outcome::Deferred),
                    };
                }
                None => Some(r),
            },
            (r, _) => r,
        };
        self.execute_decision(r, s, Some(l)).await
    }

    async fn execute_decision(
        &mut self,
        r_row: Option<RemoteRow>,
        mut s: Option<SyncedRow>,
        l_row: Option<LocalRow>,
    ) -> Result<Outcome> {
        let decision = {
            let mut facts = StoreFacts::new(&self.store, &self.root, self.drive, CompareMode::VerifyHash);
            plan_three_tree(r_row.as_ref(), s.as_mut(), l_row.as_ref(), &mut facts)?
        };

        let r = r_row.as_ref().filter(|r| !r.deleted);
        let l = l_row.as_ref().filter(|l| l.present);

        match decision {
            Decision::UnsafeRemoteName => {
                if let Some(r) = r {
                    tracing::warn!(id = %r.id, name = %r.name, "ignoring remote item with unsafe filename");
                    self.store.remote_set_dirty(self.drive, &r.id, false)?;
                }
                Ok(Outcome::Blocked)
            }
            Decision::Forget => {
                if self.forget(r_row.as_ref(), s.as_ref(), l_row.as_ref())? {
                    Ok(Outcome::Done)
                } else {
                    Ok(Outcome::Deferred)
                }
            }
            Decision::AdoptFolder | Decision::AdoptFile => {
                let (Some(r), Some(l)) = (r, l) else {
                    return Ok(Outcome::Deferred);
                };
                self.link(r, l)?;
                Ok(Outcome::Done)
            }
            Decision::CompareUnlinked => {
                // Only emitted in `CompareMode::DeferToCompare`.
                Ok(Outcome::Deferred)
            }
            Decision::ConflictUnlinked => {
                let (Some(r), Some(l)) = (r, l) else {
                    return Ok(Outcome::Deferred);
                };
                let moved = self.rename_for_set_aside(l)?;
                self.store.in_transaction(|| -> Result<()> {
                    if let Some((parent, new_name)) = &moved {
                        self.store.local_move(l.node_id, *parent, new_name, false)?;
                        self.store.local_set_dirty(l.node_id, true)?;
                    }
                    self.store.remote_set_dirty(self.drive, &r.id, true)?;
                    Ok(())
                })?;
                if moved.is_some() {
                    self.report.conflicts += 1;
                }
                Ok(Outcome::Requeued)
            }
            Decision::Materialize { .. } => {
                let Some(r) = r else { return Ok(Outcome::Deferred) };
                if !self.forget(None, None, l_row.as_ref())? {
                    return Ok(Outcome::Deferred);
                }
                self.materialize(r).await
            }
            Decision::Blocked { path, problem } => {
                self.blocked.insert(path, problem);
                Ok(Outcome::Blocked)
            }
            Decision::IgnorePackageShortcut => {
                if let Some(l) = l {
                    self.store.local_set_dirty(l.node_id, false)?;
                }
                Ok(Outcome::Done)
            }
            Decision::PushNew { .. } => {
                let Some(l) = l else { return Ok(Outcome::Deferred) };
                if let Some(tomb) = r_row.as_ref() {
                    self.store.remote_forget(self.drive, &tomb.id)?;
                }
                self.push_new(l).await
            }
            Decision::ReplaceDeletedWithLocal { .. } | Decision::KeepModifiedLocal => {
                let (Some(s), Some(l)) = (s.as_ref(), l) else {
                    return Ok(Outcome::Deferred);
                };
                self.store.in_transaction(|| -> Result<()> {
                    self.store.synced_forget(self.drive, &s.remote_id)?;
                    self.store.remote_forget(self.drive, &s.remote_id)?;
                    self.store.local_set_dirty(l.node_id, true)?;
                    Ok(())
                })?;
                Ok(Outcome::Requeued)
            }
            Decision::TrashLocalFolder => {
                let (Some(s), Some(l)) = (s.as_ref(), l) else {
                    return Ok(Outcome::Deferred);
                };
                if self.store.remote_cascade_delete(self.drive, &s.remote_id)? > 0 {
                    return Ok(Outcome::Requeued);
                }
                if self.store.local_has_present_children(l.node_id)? {
                    return Ok(Outcome::Deferred);
                }
                match remove_dir_ignoring_junk(&checks::path_of(&self.store, &self.root, l.node_id)?) {
                    Ok(()) => {}
                    // Not empty: real files appeared since the scan.
                    Err(_) => return Ok(Outcome::Deferred),
                }
                self.forget(r_row.as_ref(), Some(s), Some(l))?;
                self.report.deleted_local += 1;
                Ok(Outcome::Done)
            }
            Decision::TrashLocalFile => {
                let (Some(s), Some(l)) = (s.as_ref(), l) else {
                    return Ok(Outcome::Deferred);
                };
                if !checks::unchanged_on_disk(&self.store, &self.root, l)? {
                    return Ok(Outcome::Deferred);
                }
                self.move_to_trash(l)?;
                self.forget(r_row.as_ref(), Some(s), Some(l))?;
                self.report.deleted_local += 1;
                Ok(Outcome::Done)
            }
            Decision::DeleteRemoteFolder => {
                let (Some(r), Some(s)) = (r, s.as_ref()) else {
                    return Ok(Outcome::Deferred);
                };
                if !self.deletes_open {
                    return Ok(Outcome::Postponed);
                }
                if self.store.remote_has_live_children(self.drive, &r.id)? {
                    return Ok(Outcome::Deferred);
                }
                match self.delete_remote(r, None).await {
                    Ok(()) | Err(GraphError::NotFound) => {}
                    Err(GraphError::PreconditionFailed) => return Ok(Outcome::Deferred),
                    Err(GraphError::AccessDenied(_)) => {
                        self.note_access_denied(r)?;
                        return Ok(Outcome::Blocked);
                    }
                    Err(e) => return Err(e.into()),
                }
                self.forget(Some(r), Some(s), l_row.as_ref())?;
                self.report.deleted_remote += 1;
                Ok(Outcome::Done)
            }
            Decision::RestoreModifiedRemote => {
                let (Some(r), Some(s)) = (r, s.as_ref()) else {
                    return Ok(Outcome::Deferred);
                };
                self.store.in_transaction(|| -> Result<()> {
                    self.store.synced_forget(self.drive, &s.remote_id)?;
                    if let Some(tomb) = l_row.as_ref() {
                        self.store.local_forget(tomb.node_id)?;
                    }
                    self.store.remote_set_dirty(self.drive, &r.id, true)?;
                    Ok(())
                })?;
                Ok(Outcome::Requeued)
            }
            Decision::DeleteRemoteFile => {
                let (Some(r), Some(s)) = (r, s.as_ref()) else {
                    return Ok(Outcome::Deferred);
                };
                if !self.deletes_open {
                    return Ok(Outcome::Postponed);
                }
                match self.delete_remote(r, r.etag.as_deref()).await {
                    Ok(()) | Err(GraphError::NotFound) => {}
                    // Modified in the meantime: the next delta will tell us.
                    Err(GraphError::PreconditionFailed) => return Ok(Outcome::Deferred),
                    Err(GraphError::AccessDenied(_)) => {
                        self.note_access_denied(r)?;
                        return Ok(Outcome::Blocked);
                    }
                    Err(e) => return Err(e.into()),
                }
                self.forget(Some(r), Some(s), l_row.as_ref())?;
                self.report.deleted_remote += 1;
                Ok(Outcome::Done)
            }
            Decision::BothPresent {
                move_decision,
                content_decision,
            } => {
                let (Some(r), Some(s), Some(l)) = (r, s, l) else {
                    return Ok(Outcome::Deferred);
                };
                self.execute_both_present(r, s, l, move_decision, content_decision)
                    .await
            }
            Decision::Deferred => Ok(Outcome::Deferred),
        }
    }

    async fn execute_both_present(
        &mut self,
        r: &RemoteRow,
        mut s: SyncedRow,
        l: &LocalRow,
        move_decision: MoveDecision,
        content_decision: ContentDecision,
    ) -> Result<Outcome> {
        let mut l = l.clone();

        // 1. Renames and moves.
        let Some(new_parent) = checks::node_of_remote(&self.store, self.drive, r.parent_id.as_deref())? else {
            return Ok(Outcome::Deferred);
        };
        match move_decision {
            MoveDecision::Blocked { path, problem } => {
                self.blocked.insert(path, problem);
                return Ok(Outcome::Blocked);
            }
            MoveDecision::PushRemote => {
                return self.push_move(r, s, &l).await;
            }
            MoveDecision::ReplayLocal => {
                if !new_parent.is_folder {
                    return Ok(Outcome::Deferred);
                }
                if !new_parent.present {
                    return Ok(if self.revive_local_folder(&new_parent)? {
                        Outcome::Requeued
                    } else {
                        Outcome::Deferred
                    });
                }
                if let Some(occupant) = self.store.local_child(self.drive, new_parent.node_id, &r.name)? {
                    if occupant.node_id != l.node_id {
                        let linked = self.store.synced_by_node(occupant.node_id)?.is_some();
                        match (occupant.present, linked) {
                            // Another synced item holds the place: it has to move first.
                            (true, true) => return self.make_room(&occupant),
                            (false, true) => return Ok(Outcome::Deferred),
                            (true, false) => self.set_aside(&occupant)?,
                            (false, false) if self.store.local_has_children(occupant.node_id)? => {
                                return Ok(Outcome::Deferred)
                            }
                            (false, false) => self.store.local_forget(occupant.node_id)?,
                        }
                    }
                }
                let from = checks::path_of(&self.store, &self.root, l.node_id)?;
                if !names::is_safe_filename(&r.name) {
                    return Ok(Outcome::Blocked);
                }
                let to = checks::path_of(&self.store, &self.root, new_parent.node_id)?.join(&r.name);
                if to != from && to.starts_with(&from) {
                    // The destination is still under the item to move: its new parent
                    // has to get out of there first (its own move is pending).
                    return Ok(Outcome::Deferred);
                }
                if to.exists() && from != to {
                    // On case-insensitive filesystems (macOS APFS, Windows NTFS), a case-only
                    // rename sees `to.exists() == true` because `to` resolves to `from`.
                    let same_file = from.parent() == to.parent()
                        && l.name.eq_ignore_ascii_case(&r.name)
                        && stat(&from)
                            .ok()
                            .zip(stat(&to).ok())
                            .is_some_and(|(a, b)| a.file_id != 0 && a.file_id == b.file_id);
                    if !same_file {
                        // Another item appeared on disk since the scan.
                        return Ok(Outcome::Deferred);
                    }
                }
                std::fs::rename(&from, &to)?;
                s.parent_remote_id = r.parent_id.clone();
                s.name = r.name.clone();
                self.store.in_transaction(|| -> Result<()> {
                    self.store.local_move(l.node_id, new_parent.node_id, &r.name, false)?;
                    self.store.synced_put(self.drive, &s)?;
                    Ok(())
                })?;
                l.parent_node = Some(new_parent.node_id);
                l.name = r.name.clone();
                self.report.moved_local += 1;
            }
            MoveDecision::None => {}
        }

        // 2. Type mismatch & content.
        match content_decision {
            ContentDecision::TypeMismatch => {
                let moved = self.rename_for_set_aside(&l)?;
                self.store.in_transaction(|| -> Result<()> {
                    self.store.synced_forget(self.drive, &s.remote_id)?;
                    if let Some((parent, new_name)) = &moved {
                        self.store.local_move(l.node_id, *parent, new_name, false)?;
                        self.store.local_set_dirty(l.node_id, true)?;
                    }
                    self.store.remote_set_dirty(self.drive, &r.id, true)?;
                    Ok(())
                })?;
                if moved.is_some() {
                    self.report.conflicts += 1;
                }
                Ok(Outcome::Requeued)
            }
            ContentDecision::Deferred => Ok(Outcome::Deferred),
            ContentDecision::None => {
                if !r.is_folder && r.etag != s.etag {
                    s.etag = r.etag.clone();
                    self.store.in_transaction(|| -> Result<()> {
                        self.store.synced_put(self.drive, &s)?;
                        self.settle(r, &l)?;
                        Ok(())
                    })?;
                } else {
                    self.settle(r, &l)?;
                }
                Ok(Outcome::Done)
            }
            ContentDecision::AdoptIdentical => {
                self.link(r, &l)?;
                Ok(Outcome::Done)
            }
            ContentDecision::Download => {
                if !checks::unchanged_on_disk(&self.store, &self.root, &l)? {
                    return Ok(Outcome::Deferred);
                }
                let dest = checks::path_of(&self.store, &self.root, l.node_id)?;
                let mut tmp = TempGuard::new(tmp_beside(&dest, &r.id));
                let expected = DownloadExpectation {
                    size: Some(r.size),
                    quick_xor_hash: r.hash.clone(),
                    if_match: if r.mount_id.is_none() && r.remote_drive_id.is_some() {
                        None
                    } else {
                        r.etag.clone()
                    },
                };
                let receipt = match self.download_remote(r, tmp.path(), &expected).await {
                    Ok(receipt) => receipt,
                    Err(GraphError::PreconditionFailed | GraphError::NotFound) => return Ok(Outcome::Deferred),
                    Err(GraphError::AccessDenied(_)) => return Ok(Outcome::Blocked),
                    Err(e) => return Err(e.into()),
                };
                // Re-verify after download: never clobber local edits made while downloading.
                if !checks::unchanged_on_disk(&self.store, &self.root, &l)? {
                    return Ok(Outcome::Deferred);
                }
                std::fs::rename(tmp.path(), &dest)?;
                tmp.disarm();
                let st = stat(&dest)?;
                l.size = st.size;
                l.mtime_ns = st.mtime_ns;
                l.hash = Some(receipt.quick_xor_hash.clone());
                self.store.in_transaction(|| -> Result<()> {
                    self.store.local_set_stat(
                        l.node_id,
                        st.size,
                        st.mtime_ns,
                        st.file_id,
                        Some(receipt.quick_xor_hash.as_str()),
                    )?;
                    self.link_with_hash(r, &l, Some(receipt.quick_xor_hash.clone()))?;
                    Ok(())
                })?;
                self.report.downloaded += 1;
                Ok(Outcome::Done)
            }
            ContentDecision::Upload => {
                if r.read_only || !r.perms.can_edit() {
                    return Ok(Outcome::Blocked);
                }
                if !checks::unchanged_on_disk(&self.store, &self.root, &l)? {
                    return Ok(Outcome::Deferred);
                }
                let path = checks::path_of(&self.store, &self.root, l.node_id)?;
                let etag = r.etag.clone().unwrap_or_default();
                match self.upload_replace_remote(r, &etag, &path).await {
                    Ok(item) => self.after_upload(&item, &l),
                    // The server has a version we have not seen, or the local file
                    // changed while uploading: defer to the next pass.
                    Err(GraphError::PreconditionFailed | GraphError::NotFound | GraphError::LocalFileChanged) => {
                        Ok(Outcome::Deferred)
                    }
                    Err(GraphError::AccessDenied(_)) => {
                        self.note_access_denied(r)?;
                        Ok(Outcome::Blocked)
                    }
                    Err(GraphError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(Outcome::Deferred),
                    Err(e) => Err(e.into()),
                }
            }
            ContentDecision::Conflict => {
                // Real conflict: the local version is set aside under another name
                // (it will be sent as a new file), the remote version takes the place.
                let moved = self.rename_for_set_aside(&l)?;
                self.store.in_transaction(|| -> Result<()> {
                    self.store.synced_forget(self.drive, &s.remote_id)?;
                    if let Some((parent, new_name)) = &moved {
                        self.store.local_move(l.node_id, *parent, new_name, false)?;
                        self.store.local_set_dirty(l.node_id, true)?;
                    }
                    self.store.remote_set_dirty(self.drive, &r.id, true)?;
                    Ok(())
                })?;
                if moved.is_some() {
                    self.report.conflicts += 1;
                }
                Ok(Outcome::Requeued)
            }
        }
    }

    /// Frees a name on the server by giving the item a temporary name, without
    /// changing its folder. Its real move (already done locally) will follow.
    async fn park_remote(&mut self, r: &RemoteRow, mut s: SyncedRow) -> Result<Outcome> {
        let Some(parent) = r.parent_id.clone() else {
            return Ok(Outcome::Deferred);
        };
        let parent_row = self.store.remote_get(self.drive, &parent)?;
        for n in 1..=20 {
            let name = format!("{} (move in progress {n})", r.name);
            let moved = if let (Some(mid), Some(rd), Some(ri)) = (
                r.mount_id,
                r.remote_drive_id.as_deref(),
                r.remote_item_id.as_deref(),
            ) {
                let Some(parent_ri) = parent_row.as_ref().and_then(|p| p.remote_item_id.as_deref()) else {
                    return Ok(Outcome::Deferred);
                };
                self.remote
                    .move_item_in_drive(rd, ri, parent_ri, &name, None)
                    .await
                    .map(|item| (item, Some((mid, rd.to_owned()))))
            } else {
                self.remote
                    .move_item(&r.id, &parent, &name, None)
                    .await
                    .map(|item| (item, None))
            };
            match moved {
                Ok((mut item, mount_ctx)) => {
                    if let Some((mid, rd)) = mount_ctx {
                        let target_id = item.id.clone();
                        item.id = bd_store::mount_item_id(mid, &target_id);
                        item.parent_id = Some(parent.clone());
                        item.remote_drive_id = Some(rd);
                        item.remote_item_id = Some(target_id);
                        self.store.remote_record_write_in_mount(self.drive, mid, &item)?;
                    }
                    s.name = item.name.clone();
                    s.etag = item.etag.clone();
                    self.store.in_transaction(|| -> Result<()> {
                        self.store.remote_put(self.drive, &item)?;
                        self.store.synced_put(self.drive, &s)?;
                        self.store.local_set_dirty(s.node_id, true)?;
                        Ok(())
                    })?;
                    return Ok(Outcome::Requeued);
                }
                Err(GraphError::NameConflict) => continue,
                Err(GraphError::NotFound) => return Ok(Outcome::Deferred),
                Err(GraphError::AccessDenied(_)) => {
                    self.note_access_denied(r)?;
                    return Ok(Outcome::Blocked);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Ok(Outcome::Deferred)
    }

    async fn push_move(&mut self, r: &RemoteRow, mut s: SyncedRow, l: &LocalRow) -> Result<Outcome> {
        let Some(parent) = l.parent_node else {
            return Ok(Outcome::Deferred);
        };
        let Some(ps) = self.store.synced_by_node(parent)? else {
            // Moved into a folder not created on the server yet.
            return Ok(Outcome::Deferred);
        };
        let dest_row = match self.store.remote_get(self.drive, &ps.remote_id)? {
            Some(p) if !p.deleted && p.is_folder => p,
            Some(p) if !p.deleted => return Ok(Outcome::Deferred),
            _ => {
                // Moved into a folder deleted on the server: as for a new item,
                // the folder becomes purely local again and will be recreated
                // there, then the move will follow.
                self.store.in_transaction(|| -> Result<()> {
                    self.store.synced_forget(self.drive, &ps.remote_id)?;
                    self.store.remote_forget(self.drive, &ps.remote_id)?;
                    self.store.local_set_dirty(parent, true)?;
                    Ok(())
                })?;
                return Ok(Outcome::Requeued);
            }
        };
        let moved = if let (Some(mid), Some(rd), Some(ri)) = (
            r.mount_id,
            r.remote_drive_id.as_deref(),
            r.remote_item_id.as_deref(),
        ) {
            // Moves inside a mounted share must stay on the same target drive.
            let dest_same_drive = dest_row.remote_drive_id.as_deref() == Some(rd);
            let Some(dest_ri) = dest_same_drive
                .then_some(dest_row.remote_item_id.as_deref())
                .flatten()
            else {
                return Ok(Outcome::Blocked);
            };
            self.remote
                .move_item_in_drive(rd, ri, dest_ri, &l.name, None)
                .await
                .map(|item| (item, Some((mid, rd.to_owned()))))
        } else if dest_row.remote_drive_id.is_some() {
            // Cannot move a primary-drive item into a mounted remote drive.
            return Ok(Outcome::Blocked);
        } else {
            self.remote
                .move_item(&r.id, &ps.remote_id, &l.name, None)
                .await
                .map(|item| (item, None))
        };
        match moved {
            Ok((mut item, mount_ctx)) => {
                if let Some((mid, rd)) = mount_ctx {
                    let target_id = item.id.clone();
                    item.id = bd_store::mount_item_id(mid, &target_id);
                    item.parent_id = Some(ps.remote_id.clone());
                    item.remote_drive_id = Some(rd);
                    item.remote_item_id = Some(target_id);
                    self.store.remote_record_write_in_mount(self.drive, mid, &item)?;
                }
                s.parent_remote_id = item.parent_id.clone();
                s.name = item.name.clone();
                s.etag = item.etag.clone();
                self.store.in_transaction(|| -> Result<()> {
                    self.store.remote_put(self.drive, &item)?;
                    self.store.synced_put(self.drive, &s)?;
                    // The content may have changed on one side at the same time: re-evaluate.
                    self.store.local_set_dirty(l.node_id, true)?;
                    Ok(())
                })?;
                self.report.moved_remote += 1;
                Ok(Outcome::Requeued)
            }
            Err(GraphError::AccessDenied(_)) => {
                self.note_access_denied(r)?;
                Ok(Outcome::Blocked)
            }
            Err(GraphError::NameConflict) => {
                // The name is taken on the server. If it is by an item we know,
                // both must coexist: ours changes its name.
                match self.store.remote_child(self.drive, &ps.remote_id, &l.name)? {
                    Some(other) if other.id != r.id => {
                        self.set_aside(l)?;
                        Ok(Outcome::Requeued)
                    }
                    _ => Ok(Outcome::Deferred),
                }
            }
            Err(GraphError::NotFound) => Ok(Outcome::Deferred),
            Err(e) => Err(e.into()),
        }
    }

    /// Item present on the server only: create it locally.
    async fn materialize(&mut self, r: &RemoteRow) -> Result<Outcome> {
        let Some(parent) = checks::node_of_remote(&self.store, self.drive, r.parent_id.as_deref())? else {
            return Ok(Outcome::Deferred);
        };
        if !parent.is_folder {
            // The parent folder was replaced locally by a file: this type
            // conflict is settled on the parent first.
            return Ok(Outcome::Deferred);
        }
        if !parent.present {
            // New remote content in a locally deleted folder: the folder comes back.
            return Ok(if self.revive_local_folder(&parent)? {
                Outcome::Requeued
            } else {
                Outcome::Deferred
            });
        }
        if let Some(occupant) = self.store.local_child(self.drive, parent.node_id, &r.name)? {
            if occupant.present
                || self.store.synced_by_node(occupant.node_id)?.is_some()
                || self.store.local_has_children(occupant.node_id)?
            {
                return Ok(Outcome::Deferred);
            }
            self.store.local_forget(occupant.node_id)?;
        }
        if !names::is_safe_filename(&r.name) {
            return Ok(Outcome::Blocked);
        }
        let dest = checks::path_of(&self.store, &self.root, parent.node_id)?.join(&r.name);
        let mut downloaded_hash: Option<String> = None;
        if r.is_folder {
            match std::fs::create_dir(&dest) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dest.is_dir() => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(Outcome::Deferred),
                Err(e) => return Err(e.into()),
            }
        } else {
            if dest.exists() {
                // Appeared on disk since the scan: the next pass will compare.
                return Ok(Outcome::Deferred);
            }
            let mut tmp = TempGuard::new(tmp_beside(&dest, &r.id));
            let expected = DownloadExpectation {
                size: Some(r.size),
                quick_xor_hash: r.hash.clone(),
                if_match: if r.mount_id.is_none() && r.remote_drive_id.is_some() {
                    None
                } else {
                    r.etag.clone()
                },
            };
            let receipt = match self.download_remote(r, tmp.path(), &expected).await {
                Ok(receipt) => receipt,
                Err(GraphError::PreconditionFailed | GraphError::NotFound) => return Ok(Outcome::Deferred),
                Err(GraphError::AccessDenied(_)) => return Ok(Outcome::Blocked),
                Err(e) => return Err(e.into()),
            };
            downloaded_hash = Some(receipt.quick_xor_hash);
            // Place without overwriting a file created during the download.
            #[cfg(unix)]
            match std::fs::hard_link(tmp.path(), &dest) {
                Ok(()) => {
                    // `tmp` will be removed by TempGuard on drop.
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(Outcome::Deferred),
                Err(_) => {
                    if dest.exists() {
                        return Ok(Outcome::Deferred);
                    }
                    std::fs::rename(tmp.path(), &dest)?;
                    tmp.disarm();
                }
            }
            #[cfg(not(unix))]
            {
                if dest.exists() {
                    return Ok(Outcome::Deferred);
                }
                std::fs::rename(tmp.path(), &dest)?;
                tmp.disarm();
            }
        }
        let st = stat(&dest)?;
        let committed = self.store.in_transaction(|| -> Result<bool> {
            let node = self.store.local_insert(
                self.drive,
                parent.node_id,
                &r.name,
                r.is_folder,
                st.size,
                st.mtime_ns,
                st.file_id,
                downloaded_hash.as_deref(),
            )?;
            let Some(l) = self.store.local_get(node)? else {
                return Ok(false);
            };
            self.link_with_hash(r, &l, downloaded_hash.clone())?;
            Ok(true)
        })?;
        if !committed {
            return Ok(Outcome::Deferred);
        }
        if r.is_folder {
            self.report.folders_created_local += 1;
        } else {
            self.report.downloaded += 1;
        }
        Ok(Outcome::Done)
    }

    /// Item present locally only: send it.
    async fn push_new(&mut self, l: &LocalRow) -> Result<Outcome> {
        let Some(parent) = l.parent_node else {
            return Ok(Outcome::Deferred);
        };
        let Some(ps) = self.store.synced_by_node(parent)? else {
            return Ok(Outcome::Deferred);
        };
        if !ps.is_folder {
            // A file replaced locally by a folder: settle it on the parent first.
            return Ok(Outcome::Deferred);
        }
        let parent_row = match self.store.remote_get(self.drive, &ps.remote_id)? {
            Some(p) if !p.deleted => p,
            _ => {
                // New local content in a folder deleted on the server: the folder
                // becomes a purely local folder again and will be recreated there.
                self.store.in_transaction(|| -> Result<()> {
                    self.store.synced_forget(self.drive, &ps.remote_id)?;
                    self.store.remote_forget(self.drive, &ps.remote_id)?;
                    self.store.local_set_dirty(parent, true)?;
                    Ok(())
                })?;
                return Ok(Outcome::Requeued);
            }
        };
        if parent_row.read_only || !parent_row.perms.can_add() {
            return Ok(Outcome::Blocked);
        }
        if !l.is_folder && !checks::unchanged_on_disk(&self.store, &self.root, l)? {
            return Ok(Outcome::Deferred);
        }
        let path = checks::path_of(&self.store, &self.root, l.node_id)?;
        let mount_ctx = if let Some(mid) = parent_row.mount_id {
            parent_row
                .remote_drive_id
                .as_deref()
                .zip(parent_row.remote_item_id.as_deref())
                .map(|(rd, ri)| (mid, rd.to_owned(), ri.to_owned()))
        } else if let (Some(rd), Some(ri)) = (
            parent_row.remote_drive_id.as_deref(),
            parent_row.remote_item_id.as_deref(),
        ) {
            self.store
                .get_mount_by_anchor(self.drive, &parent_row.id)?
                .map(|m| (m.mount_id, rd.to_owned(), ri.to_owned()))
        } else {
            None
        };
        let result = if let Some((mid, rd, target_parent)) = mount_ctx {
            let res = if l.is_folder {
                self.remote.create_folder_in_drive(&rd, &target_parent, &l.name).await
            } else {
                self.remote.upload_new_in_drive(&rd, &target_parent, &l.name, &path).await
            };
            res.map(|mut item| {
                let raw_id = item.id;
                item.id = bd_store::mount_item_id(mid, &raw_id);
                item.parent_id = Some(ps.remote_id.clone());
                item.remote_drive_id = Some(rd);
                item.remote_item_id = Some(raw_id);
                item.shared = true;
                (Some(mid), item)
            })
        } else {
            let res = if l.is_folder {
                self.remote.create_folder(&ps.remote_id, &l.name).await
            } else {
                self.remote.upload_new(&ps.remote_id, &l.name, &path).await
            };
            res.map(|item| (None, item))
        };
        match result {
            Ok((mount_id, item)) => {
                if l.is_folder {
                    if let Some(mid) = mount_id {
                        self.store.remote_record_write_in_mount(self.drive, mid, &item)?;
                    }
                    self.store.in_transaction(|| -> Result<()> {
                        if mount_id.is_none() {
                            self.store.remote_put(self.drive, &item)?;
                        }
                        self.link_item(&item, l)?;
                        Ok(())
                    })?;
                    self.report.folders_created_remote += 1;
                    Ok(Outcome::Done)
                } else {
                    if let Some(mid) = mount_id {
                        self.store.remote_record_write_in_mount(self.drive, mid, &item)?;
                    }
                    self.after_upload(&item, l)
                }
            }
            // Name already taken, parent gone on the server, or local file changed while uploading: defer.
            Err(GraphError::NameConflict | GraphError::NotFound | GraphError::LocalFileChanged) => {
                Ok(Outcome::Deferred)
            }
            Err(GraphError::AccessDenied(_)) => {
                self.note_access_denied(&parent_row)?;
                Ok(Outcome::Blocked)
            }
            Err(GraphError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(Outcome::Deferred),
            Err(e) => Err(e.into()),
        }
    }

    // ----- State transitions and local mutations -----

    async fn download_remote(
        &mut self,
        r: &RemoteRow,
        dest: &Path,
        expected: &DownloadExpectation,
    ) -> bd_graph::Result<bd_graph::DownloadReceipt> {
        if let (Some(rd), Some(ri)) = (r.remote_drive_id.as_deref(), r.remote_item_id.as_deref()) {
            self.remote.download_from_drive(rd, ri, dest, expected).await
        } else {
            self.remote.download(&r.id, dest, expected).await
        }
    }

    async fn delete_remote(&mut self, r: &RemoteRow, if_match: Option<&str>) -> bd_graph::Result<()> {
        if r.mount_id.is_some() {
            if let (Some(rd), Some(ri)) = (r.remote_drive_id.as_deref(), r.remote_item_id.as_deref()) {
                return self.remote.delete_in_drive(rd, ri, if_match).await;
            }
        }
        self.remote.delete(&r.id, if_match).await
    }

    async fn upload_replace_remote(
        &mut self,
        r: &RemoteRow,
        etag: &str,
        path: &Path,
    ) -> bd_graph::Result<RemoteItem> {
        if let (Some(rd), Some(ri)) = (r.remote_drive_id.as_deref(), r.remote_item_id.as_deref()) {
            let mut item = self.remote.upload_replace_in_drive(rd, ri, etag, path).await?;
            item.id = r.id.clone();
            item.parent_id = r.parent_id.clone();
            item.remote_drive_id = Some(rd.to_owned());
            item.remote_item_id = Some(ri.to_owned());
            item.shared = true;
            Ok(item)
        } else {
            self.remote.upload_replace(&r.id, etag, path).await
        }
    }

    fn note_access_denied(&self, r: &RemoteRow) -> Result<()> {
        if let Some(mid) = r.mount_id {
            self.store.mark_mount_read_only(self.drive, mid)?;
        } else if let Some(m) = self.store.get_mount_by_anchor(self.drive, &r.id)? {
            self.store.mark_mount_read_only(self.drive, m.mount_id)?;
        } else {
            self.store.remote_set_read_only(self.drive, &r.id, true)?;
        }
        Ok(())
    }

    fn link(&self, r: &RemoteRow, l: &LocalRow) -> Result<()> {
        let hash = if r.is_folder {
            None
        } else {
            r.hash.clone().or_else(|| l.hash.clone())
        };
        self.link_with_hash(r, l, hash)
    }

    fn link_with_hash(&self, r: &RemoteRow, l: &LocalRow, hash: Option<String>) -> Result<()> {
        self.store.in_transaction(|| -> Result<()> {
            self.store.synced_put(
                self.drive,
                &SyncedRow {
                    remote_id: r.id.clone(),
                    node_id: l.node_id,
                    parent_remote_id: r.parent_id.clone(),
                    name: r.name.clone(),
                    is_folder: r.is_folder,
                    hash,
                    etag: r.etag.clone(),
                    local_size: l.size,
                    local_mtime_ns: l.mtime_ns,
                },
            )?;
            self.settle(r, l)
        })
    }

    fn link_item(&self, item: &RemoteItem, l: &LocalRow) -> Result<()> {
        self.store.in_transaction(|| -> Result<()> {
            self.store.synced_put(
                self.drive,
                &SyncedRow {
                    remote_id: item.id.clone(),
                    node_id: l.node_id,
                    parent_remote_id: item.parent_id.clone(),
                    name: item.name.clone(),
                    is_folder: item.is_folder,
                    hash: item.quick_xor_hash.clone(),
                    etag: item.etag.clone(),
                    local_size: l.size,
                    local_mtime_ns: l.mtime_ns,
                },
            )?;
            self.store.local_set_dirty(l.node_id, false)?;
            Ok(())
        })
    }

    fn after_upload(&mut self, item: &RemoteItem, l: &LocalRow) -> Result<Outcome> {
        let unchanged = checks::unchanged_on_disk(&self.store, &self.root, l)?;
        self.store.in_transaction(|| -> Result<()> {
            self.store.remote_put(self.drive, item)?;
            self.store.synced_put(
                self.drive,
                &SyncedRow {
                    remote_id: item.id.clone(),
                    node_id: l.node_id,
                    parent_remote_id: item.parent_id.clone(),
                    name: item.name.clone(),
                    is_folder: item.is_folder,
                    hash: item.quick_xor_hash.clone(),
                    etag: item.etag.clone(),
                    local_size: l.size,
                    local_mtime_ns: l.mtime_ns,
                },
            )?;
            if unchanged {
                if let Some(h) = &item.quick_xor_hash {
                    self.store.local_set_hash(l.node_id, h)?;
                }
                self.store.local_set_dirty(l.node_id, false)?;
            } else {
                // The local file changed while uploading: keep it dirty and do not
                // overwrite `local_nodes.hash` with the uploaded version's hash.
                self.store.local_set_dirty(l.node_id, true)?;
            }
            Ok(())
        })?;
        self.report.uploaded += 1;
        if unchanged {
            Ok(Outcome::Done)
        } else {
            Ok(Outcome::Deferred)
        }
    }

    fn settle(&self, r: &RemoteRow, l: &LocalRow) -> Result<()> {
        self.store.in_transaction(|| -> Result<()> {
            self.store.remote_set_dirty(self.drive, &r.id, false)?;
            self.store.local_set_dirty(l.node_id, false)?;
            Ok(())
        })
    }

    /// Forgets the rows of a settled item. A local tombstone that still has
    /// descendants is kept (returns `false` then): they carry links (a child
    /// may have been moved elsewhere on the server) and erasing them with it
    /// would leave orphans. It will be forgotten after them.
    fn forget(&self, r: Option<&RemoteRow>, s: Option<&SyncedRow>, l: Option<&LocalRow>) -> Result<bool> {
        self.store.in_transaction(|| -> Result<bool> {
            if let Some(s) = s {
                self.store.synced_forget(self.drive, &s.remote_id)?;
            }
            if let Some(r) = r {
                self.store.remote_forget(self.drive, &r.id)?;
            }
            if let Some(l) = l {
                if self.store.local_has_children(l.node_id)? {
                    self.store.local_mark_absent(l.node_id)?;
                    return Ok(false);
                }
                self.store.local_forget(l.node_id)?;
            }
            Ok(true)
        })
    }

    /// Recreates on disk a locally deleted folder that the server still
    /// needs. Returns `false` if that is not possible for now.
    fn revive_local_folder(&mut self, folder: &LocalRow) -> Result<bool> {
        // Ancestors first.
        let mut chain = vec![folder.clone()];
        while let Some(parent) = chain.last().and_then(|n| n.parent_node) {
            match self.store.local_get(parent)? {
                Some(p) if !p.present => chain.push(p),
                Some(p) if !p.is_folder => return Ok(false),
                _ => break,
            }
        }
        for node in chain.iter().rev() {
            let Some(parent) = node.parent_node else {
                continue;
            };
            let name = bd_store::clean_name(&node.name).to_owned();
            let path = checks::path_of(&self.store, &self.root, parent)?.join(&name);
            // If another item took this name since the deletion, the folder comes
            // back under a temporary name; its own reconciliation (it is marked
            // “dirty”) will give it the name the server has for it.
            let mut name = name;
            let mut path = path;
            let mut n = 0u32;
            loop {
                let taken = match self.store.local_child(self.drive, parent, &name)? {
                    Some(o) if o.node_id == node.node_id => false,
                    Some(_) => true,
                    None => path.exists() && !path.is_dir(),
                };
                if !taken {
                    break;
                }
                if n >= 1000 {
                    return Ok(false);
                }
                n += 1;
                name = format!("{} (move in progress {n})", bd_store::clean_name(&node.name));
                path = checks::path_of(&self.store, &self.root, parent)?.join(&name);
            }
            match std::fs::create_dir(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
                Err(e) => return Err(e.into()),
            }
            self.store.in_transaction(|| -> Result<()> {
                self.store.local_move(node.node_id, parent, &name, n > 0)?;
                self.store.local_revive(node.node_id)?;
                self.store.local_set_dirty(node.node_id, true)?;
                Ok(())
            })?;
            self.report.folders_created_local += 1;
        }
        Ok(true)
    }

    /// A synced item holds a name another one needs. If it has to leave
    /// itself (renamed, moved or deleted on the server), it is parked under a
    /// temporary name to break the cycle (name swap, folder taking the name
    /// of the file it is about to contain). Its own move will put it back in
    /// place; it stays linked, so nothing is sent or downloaded again.
    fn make_room(&mut self, occupant: &LocalRow) -> Result<Outcome> {
        let Some(os) = self.store.synced_by_node(occupant.node_id)? else {
            return Ok(Outcome::Deferred);
        };
        let leaving = match self.store.remote_get(self.drive, &os.remote_id)? {
            // Deleted on the server counts too: it can be held back by the very item
            // waiting for its place (a file leaving a deleted folder and taking its name).
            Some(o) => o.deleted || o.parent_id != os.parent_remote_id || o.name != os.name,
            None => false,
        };
        let Some(parent) = occupant.parent_node else {
            return Ok(Outcome::Deferred);
        };
        if !leaving || !occupant.present {
            return Ok(Outcome::Deferred);
        }
        let dir = checks::path_of(&self.store, &self.root, parent)?;
        let mut parked = None;
        for n in 1..=1000u32 {
            let candidate = format!("{} (move in progress {n})", occupant.name);
            if !dir.join(&candidate).exists() && self.store.local_child(self.drive, parent, &candidate)?.is_none() {
                parked = Some(candidate);
                break;
            }
        }
        let Some(parked) = parked else {
            return Ok(Outcome::Deferred);
        };
        std::fs::rename(dir.join(&occupant.name), dir.join(&parked))?;
        self.store.local_move(occupant.node_id, parent, &parked, true)?;
        Ok(Outcome::Requeued)
    }

    /// Renames a local item on disk to a conflict name without mutating the database.
    /// Returns `Some((parent_node, new_name))` if the rename succeeded, or `None` if
    /// the item has no parent or disappeared from disk.
    fn rename_for_set_aside(&self, l: &LocalRow) -> Result<Option<(i64, String)>> {
        let Some(parent) = l.parent_node else {
            return Ok(None);
        };
        let dir = checks::path_of(&self.store, &self.root, parent)?;
        let (stem, ext) = match l.name.rfind('.') {
            Some(i) if i > 0 && !l.is_folder => (&l.name[..i], &l.name[i..]),
            _ => (l.name.as_str(), ""),
        };
        let mut new_name = None;
        for n in 1..=1000u32 {
            let candidate = if n == 1 {
                format!("{stem} (conflict {}){ext}", self.conflict_label)
            } else {
                format!("{stem} (conflict {} {n}){ext}", self.conflict_label)
            };
            let taken =
                dir.join(&candidate).exists() || self.store.local_child(self.drive, parent, &candidate)?.is_some();
            if !taken {
                new_name = Some(candidate);
                break;
            }
        }
        let Some(new_name) = new_name else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "could not allocate a free conflict filename",
            )
            .into());
        };
        match std::fs::rename(dir.join(&l.name), dir.join(&new_name)) {
            Ok(()) => Ok(Some((parent, new_name))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Sets a local item aside under a conflict name. It becomes a new local
    /// item, sent to the server on the next pass.
    fn set_aside(&mut self, l: &LocalRow) -> Result<()> {
        let Some((parent, new_name)) = self.rename_for_set_aside(l)? else {
            return Ok(());
        };
        self.store.in_transaction(|| -> Result<()> {
            self.store.local_move(l.node_id, parent, &new_name, false)?;
            self.store.local_set_dirty(l.node_id, true)?;
            Ok(())
        })?;
        self.report.conflicts += 1;
        Ok(())
    }

    /// Removes a file from the synced folder without destroying it.
    fn move_to_trash(&mut self, l: &LocalRow) -> Result<()> {
        let from = checks::path_of(&self.store, &self.root, l.node_id)?;
        if !from.exists() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.trash)?;
        let safe_name = l.name.replace(['/', '\\', '\0'], "_");
        for _ in 0..10_000 {
            self.trash_seq += 1;
            let to = self.trash.join(format!("{:06}-{safe_name}", self.trash_seq));
            if to.exists() {
                continue;
            }
            return match std::fs::rename(&from, &to) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound && !from.exists() => Ok(()),
                Err(_) => {
                    // Cross-volume move fallback (EXDEV): copy + sync + remove.
                    std::fs::copy(&from, &to)?;
                    if let Ok(f) = std::fs::File::open(&to) {
                        let _ = f.sync_all();
                    }
                    match std::fs::remove_file(&from) {
                        Ok(()) => Ok(()),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                        Err(e) => Err(e.into()),
                    }
                }
            };
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate a free trash filename",
        )
        .into())
    }
}
