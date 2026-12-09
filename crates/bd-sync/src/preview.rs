//! Dry-run preview aggregation backed by the shared three-tree planner.

use std::collections::BTreeMap;

use bd_graph::RemoteDrive;
use bd_model::names::{self, NameProblem};
use bd_store::{LocalRow, RemoteRow};

use crate::checks;
use crate::engine::{Engine, BATCH};
use crate::planner::{
    classify_synced_remote_collision, plan_three_tree, CompareMode, ContentDecision, Decision, LocalCollision,
    MoveDecision, StoreFacts,
};
use crate::{observe_mounts, observe_remote, SyncError};

type Result<T> = std::result::Result<T, SyncError>;

/// What a sync would do, by category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// File to download.
    Download,
    /// File to upload.
    Upload,
    /// Present on both sides with no known link: compared by hash, adopted
    /// without a transfer if identical, otherwise both versions are kept.
    Compare,
    /// Folder to create locally.
    FolderLocal,
    /// Folder to create on the server.
    FolderRemote,
    /// Rename or move to replay locally.
    MoveLocal,
    /// Rename or move to send to the server.
    MoveRemote,
    /// Deleted on the server: will go to BetterDrive's local trash.
    TrashLocal,
    /// Deleted locally: will go to the OneDrive recycle bin.
    DeleteRemote,
    /// Modified on both sides: both versions will be kept.
    Conflict,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    pub count: u64,
    pub bytes: u64,
}

/// Result of a dry-run preview.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Plan {
    pub totals: BTreeMap<Kind, Tally>,
    /// A few paths per category, as examples.
    pub samples: BTreeMap<Kind, Vec<String>>,
    /// Items OneDrive would refuse: path and reason.
    pub blocked: BTreeMap<String, NameProblem>,
    /// Local folders that did not answer: their content is not counted in the preview.
    pub unreadable: BTreeMap<String, String>,
}

impl Plan {
    pub const SAMPLES: usize = 10;

    pub(crate) fn note(&mut self, kind: Kind, path: String, bytes: u64) {
        let t = self.totals.entry(kind).or_default();
        t.count += 1;
        t.bytes += bytes;
        let s = self.samples.entry(kind).or_default();
        if s.len() < Self::SAMPLES {
            s.push(path);
        }
    }

    pub fn count(&self, kind: Kind) -> u64 {
        self.totals.get(&kind).map_or(0, |t| t.count)
    }

    pub fn is_empty(&self) -> bool {
        self.totals.is_empty() && self.blocked.is_empty() && self.unreadable.is_empty()
    }
}

impl<R: RemoteDrive> Engine<R> {
    /// Dry-run preview: reads the server (delta) and the local folder, then
    /// describes what a sync would do. Nothing is written on the server or in
    /// the folder; only BetterDrive's state database is updated.
    ///
    /// It is a first-order estimate: cascading effects (a folder recreated
    /// because a file arrives in it, for example) are not simulated.
    pub async fn preview(&mut self) -> Result<Plan> {
        self.blocked.clear();
        self.package_cache.clear();
        self.store.local_root(self.drive)?;
        observe_remote(&mut self.remote, &mut self.store, self.drive, |_| {}).await?;
        observe_mounts(&mut self.remote, &mut self.store, self.drive, |_| {}).await?;
        self.scan_local()?;
        let mut plan = Plan::default();

        let mut after = 0;
        loop {
            let batch = self.store.dirty_remote(self.drive, after, BATCH)?;
            let Some(last) = batch.last() else { break };
            after = last.local_id;
            for r in batch {
                if r.parent_id.is_none() {
                    continue;
                }
                if !r.deleted && !names::is_safe_filename(&r.name) {
                    continue;
                }
                let mut s = self.store.synced_by_remote(self.drive, &r.id)?;
                if s.is_none()
                    && !r.deleted
                    && checks::in_package(&self.store, self.drive, &mut self.package_cache, &r)?
                {
                    continue;
                }
                let l = match &s {
                    Some(s) => self.store.local_get(s.node_id)?,
                    None if r.deleted => None,
                    None => match self.preview_local_twin(&r)? {
                        Some(t) if self.store.synced_by_node(t.node_id)?.is_some() => None,
                        other => other,
                    },
                };
                let mut facts = StoreFacts::new(&self.store, &self.root, self.drive, CompareMode::DeferToCompare);
                let decision = plan_three_tree(Some(&r), s.as_mut(), l.as_ref(), &mut facts)?;
                self.record_decision(&mut plan, Some(&r), l.as_ref(), decision)?;
            }
        }

        let mut after = 0;
        loop {
            let batch = self.store.dirty_local(self.drive, after, BATCH)?;
            let Some(last) = batch.last() else { break };
            after = last.node_id;
            for l in batch {
                let Some(parent) = l.parent_node else { continue };
                match self.store.synced_by_node(l.node_id)? {
                    Some(mut s) => {
                        // Already counted in the previous loop if the server moved too.
                        if self.store.remote_is_dirty(self.drive, &s.remote_id)? {
                            continue;
                        }
                        let Some(r) = self.store.remote_get(self.drive, &s.remote_id)? else {
                            continue;
                        };
                        let mut facts =
                            StoreFacts::new(&self.store, &self.root, self.drive, CompareMode::DeferToCompare);
                        let decision = plan_three_tree(Some(&r), Some(&mut s), Some(&l), &mut facts)?;
                        self.record_decision(&mut plan, Some(&r), Some(&l), decision)?;
                    }
                    None if !l.present => {}
                    None => {
                        if let Some(t) = self.preview_remote_twin(&l, parent)? {
                            if let Some(os) = self.store.synced_by_remote(self.drive, &t.id)? {
                                if let LocalCollision::CaseCollision { path } =
                                    classify_synced_remote_collision(&self.store, &l, &t, &os)?
                                {
                                    self.blocked.insert(path, NameProblem::CaseCollision);
                                }
                            }
                            // Unlinked remote twins are counted on the remote side (Compare/Conflict);
                            // synced collisions are either CaseCollision or deferred/taken over.
                            continue;
                        }
                        let mut facts =
                            StoreFacts::new(&self.store, &self.root, self.drive, CompareMode::DeferToCompare);
                        let decision = plan_three_tree(None, None, Some(&l), &mut facts)?;
                        self.record_decision(&mut plan, None, Some(&l), decision)?;
                    }
                }
            }
        }
        plan.blocked = self.blocked.clone();
        plan.unreadable = self.unreadable.clone();
        Ok(plan)
    }

    fn record_decision(
        &mut self,
        plan: &mut Plan,
        r: Option<&RemoteRow>,
        l: Option<&LocalRow>,
        decision: Decision,
    ) -> Result<()> {
        let remote_path = |r: &RemoteRow| -> Result<String> {
            Ok(self
                .store
                .path_of(self.drive, &r.id)?
                .unwrap_or_else(|| r.name.clone()))
        };
        let local_path = |l: &LocalRow| -> Result<String> { Ok(self.store.local_path(l.node_id)?.join("/")) };

        match decision {
            Decision::UnsafeRemoteName
            | Decision::Forget
            | Decision::AdoptFolder
            | Decision::AdoptFile
            | Decision::IgnorePackageShortcut
            | Decision::Deferred => {}

            Decision::CompareUnlinked => {
                if let Some(r) = r {
                    plan.note(Kind::Compare, remote_path(r)?, r.size);
                }
            }
            Decision::ConflictUnlinked => {
                if let Some(r) = r {
                    plan.note(Kind::Conflict, remote_path(r)?, 0);
                }
            }
            Decision::Materialize { is_folder } => {
                if let Some(r) = r {
                    if is_folder {
                        plan.note(Kind::FolderLocal, remote_path(r)?, 0);
                    } else {
                        plan.note(Kind::Download, remote_path(r)?, r.size);
                    }
                }
            }
            Decision::PushNew { is_folder } => {
                if let Some(l) = l {
                    if is_folder {
                        plan.note(Kind::FolderRemote, local_path(l)?, 0);
                    } else {
                        plan.note(Kind::Upload, local_path(l)?, l.size);
                    }
                }
            }
            Decision::Blocked { path, problem } => {
                self.blocked.insert(path, problem);
            }
            Decision::ReplaceDeletedWithLocal { is_folder } => {
                if let Some(l) = l {
                    if let Some((path, problem)) = checks::name_block(&self.store, l)? {
                        self.blocked.insert(path, problem);
                        return Ok(());
                    }
                    if is_folder {
                        plan.note(Kind::FolderRemote, local_path(l)?, 0);
                    } else {
                        plan.note(Kind::Upload, local_path(l)?, l.size);
                    }
                }
            }
            Decision::TrashLocalFolder => {
                if let Some(l) = l {
                    plan.note(Kind::TrashLocal, local_path(l)?, 0);
                }
            }
            Decision::TrashLocalFile => {
                if let Some(l) = l {
                    plan.note(Kind::TrashLocal, local_path(l)?, l.size);
                }
            }
            Decision::KeepModifiedLocal => {
                if let Some(l) = l {
                    if let Some((path, problem)) = checks::name_block(&self.store, l)? {
                        self.blocked.insert(path, problem);
                        return Ok(());
                    }
                    plan.note(Kind::Upload, local_path(l)?, l.size);
                }
            }
            Decision::DeleteRemoteFolder => {
                let path = match (l, r) {
                    (Some(l), _) => local_path(l)?,
                    (None, Some(r)) => remote_path(r)?,
                    (None, None) => return Ok(()),
                };
                plan.note(Kind::DeleteRemote, path, 0);
            }
            Decision::DeleteRemoteFile => {
                let Some(r) = r else { return Ok(()) };
                let path = match l {
                    Some(l) => local_path(l)?,
                    None => remote_path(r)?,
                };
                plan.note(Kind::DeleteRemote, path, r.size);
            }
            Decision::RestoreModifiedRemote => {
                if let Some(r) = r {
                    plan.note(Kind::Download, remote_path(r)?, r.size);
                }
            }
            Decision::BothPresent {
                move_decision,
                content_decision,
            } => {
                let (Some(r), Some(l)) = (r, l) else { return Ok(()) };
                let path = local_path(l)?;
                match move_decision {
                    MoveDecision::None => {}
                    MoveDecision::PushRemote => plan.note(Kind::MoveRemote, path.clone(), 0),
                    MoveDecision::ReplayLocal => plan.note(Kind::MoveLocal, path.clone(), 0),
                    MoveDecision::Blocked { path, problem } => {
                        self.blocked.insert(path, problem);
                        return Ok(());
                    }
                }
                match content_decision {
                    ContentDecision::None | ContentDecision::Deferred | ContentDecision::AdoptIdentical => {}
                    ContentDecision::TypeMismatch => plan.note(Kind::Conflict, path, 0),
                    ContentDecision::Download => plan.note(Kind::Download, path, r.size),
                    ContentDecision::Upload => plan.note(Kind::Upload, path, l.size),
                    ContentDecision::Conflict => plan.note(Kind::Conflict, path, l.size),
                }
            }
        }
        Ok(())
    }

    /// The local item present at the place of a remote item not linked yet.
    /// As long as the parent folder is not linked either (first sync of an
    /// already filled folder), we go by the path.
    fn preview_local_twin(&self, r: &RemoteRow) -> Result<Option<LocalRow>> {
        if let Some(p) = checks::node_of_remote(&self.store, self.drive, r.parent_id.as_deref())? {
            return Ok(self
                .store
                .local_child(self.drive, p.node_id, &r.name)?
                .filter(|l| l.present));
        }
        let Some(path) = self.store.path_of(self.drive, &r.id)? else {
            return Ok(None);
        };
        let mut node = self.store.local_get(self.store.local_root(self.drive)?)?;
        for part in path.split('/') {
            let Some(n) = node else { return Ok(None) };
            node = self
                .store
                .local_child(self.drive, n.node_id, part)?
                .filter(|l| l.present);
        }
        Ok(node)
    }

    /// The remote item at the place of a local item not linked yet.
    fn preview_remote_twin(&self, l: &LocalRow, parent: i64) -> Result<Option<RemoteRow>> {
        match checks::preview_remote_at(&self.store, self.drive, parent)? {
            Some(pr) => Ok(self.store.remote_child(self.drive, &pr.id, &l.name)?),
            None => Ok(None),
        }
    }
}
