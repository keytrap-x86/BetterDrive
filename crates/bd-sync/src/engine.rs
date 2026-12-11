//! Three-tree reconciliation orchestration.
//!
//! For each item we compare the remote state (R), the local state (L) and
//! the last synced state (S). A difference on one side propagates to the
//! other; a difference on both sides is a conflict, resolved without ever
//! destroying content: when in doubt, both versions are kept.
//!
//! Known limits of the prototype:
//! - a local rename is only recognised if the system provides a stable
//!   file identifier (done on Unix, to do on Windows);
//! - names are compared as they are on the local side (no case handling);
//! - the disk is scanned in full on each pass (no events yet).

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use bd_graph::RemoteDrive;
use bd_model::names::NameProblem;
use bd_store::Store;

pub use crate::preview::{Kind, Plan, Tally};
use crate::{observe_mounts, observe_remote, SyncError};

type Result<T> = std::result::Result<T, SyncError>;

pub(crate) const BATCH: u32 = 500;
const MAX_PASSES: u32 = 10_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SyncReport {
    pub downloaded: u64,
    pub uploaded: u64,
    pub folders_created_local: u64,
    pub folders_created_remote: u64,
    pub moved_local: u64,
    /// Local renames and moves sent to the server.
    pub moved_remote: u64,
    pub deleted_local: u64,
    pub deleted_remote: u64,
    pub conflicts: u64,
    /// Items left for the next pass (concurrent change, unresolved dependency).
    pub deferred: u64,
    /// Local items not sent because OneDrive refuses their name (see `Engine::blocked`).
    pub blocked: u64,
}

impl SyncReport {
    pub fn actions(&self) -> u64 {
        self.downloaded
            + self.uploaded
            + self.folders_created_local
            + self.folders_created_remote
            + self.moved_local
            + self.moved_remote
            + self.deleted_local
            + self.deleted_remote
            + self.conflicts
    }
}

pub(crate) enum Outcome {
    /// The item is settled.
    Done,
    /// The state changed but work remains: counts as progress.
    Requeued,
    /// Nothing could be done for now.
    Deferred,
    /// Server-side deletion postponed to the second half of the pass, after uploads.
    Postponed,
    /// Name refused by OneDrive: reported, left in place, never renamed.
    Blocked,
}

pub struct Engine<R: RemoteDrive> {
    pub store: Store,
    pub remote: R,
    pub(crate) drive: i64,
    pub(crate) root: PathBuf,
    pub(crate) trash: PathBuf,
    pub(crate) conflict_label: String,
    pub(crate) trash_seq: u64,
    pub(crate) report: SyncReport,
    /// Server-side deletions only go out after the uploads and moves of the
    /// same pass: an unrecognised rename thus never leaves the server without
    /// any copy of the file.
    pub(crate) deletes_open: bool,
    /// Items reported during the last sync: relative path and reason.
    pub(crate) blocked: BTreeMap<String, NameProblem>,
    /// Local folders or files the last scan could not read: path and error.
    pub(crate) unreadable: BTreeMap<String, String>,
    #[doc(hidden)]
    pub simulate_unreadable: Vec<PathBuf>,
    /// Bring local names to the composed Unicode form (NFC), the server's.
    /// macOS often returns decomposed names (“e” + accent): without this,
    /// a local “Vidéos” and a remote “Vidéos” pass for two different names.
    /// On by default on macOS only, whose file system finds a file whatever
    /// form of the name is requested.
    pub normalize_names: bool,
    /// Memo, for the duration of one sync: is this remote folder a OneNote
    /// notebook, or inside one?
    pub(crate) package_cache: HashMap<String, bool>,
}

impl<R: RemoteDrive> Engine<R> {
    /// `root` is the synced folder; `trash` receives the files the engine
    /// removes from disk (never a permanent deletion).
    pub fn new(
        store: Store,
        remote: R,
        drive: i64,
        root: impl Into<PathBuf>,
        trash: impl Into<PathBuf>,
        conflict_label: impl Into<String>,
    ) -> Self {
        Self {
            store,
            remote,
            drive,
            root: root.into(),
            trash: trash.into(),
            conflict_label: conflict_label.into(),
            trash_seq: 0,
            report: SyncReport::default(),
            deletes_open: true,
            blocked: Default::default(),
            unreadable: Default::default(),
            simulate_unreadable: Vec::new(),
            normalize_names: cfg!(target_os = "macos"),
            package_cache: Default::default(),
        }
    }

    /// One full pass: read the changes on both sides, then reconcile.
    pub async fn sync_once(&mut self) -> Result<SyncReport> {
        let started = std::time::Instant::now();
        self.report = SyncReport::default();
        self.blocked.clear();
        self.package_cache.clear();
        std::fs::create_dir_all(&self.root)?;
        std::fs::create_dir_all(&self.trash)?;
        self.store.local_root(self.drive)?;
        let remote_scan = observe_remote(&mut self.remote, &mut self.store, self.drive, |_| {}).await?;
        let mount_scan = observe_mounts(&mut self.remote, &mut self.store, self.drive, |_| {}).await?;
        self.scan_local()?;
        if let Some((path, why)) = self.unreadable.iter().next() {
            // Syncing without seeing the whole folder would put the files we did
            // not see at risk: stop before any action.
            tracing::warn!(
                target: "bd::sync",
                drive_id = self.drive,
                unreadable_count = self.unreadable.len(),
                err = %why,
                "sync_once aborted: unreadable local folder"
            );
            return Err(SyncError::Unreadable {
                path: path.clone(),
                why: why.clone(),
                count: self.unreadable.len(),
            });
        }

        let mut passes = 0u32;
        for _ in 0..MAX_PASSES {
            passes += 1;
            let mut progress = false;
            let mut requeued = false;
            let mut deferred = 0u64;

            // Two halves: first everything except server-side deletions, then those.
            for deletes_open in [false, true] {
                self.deletes_open = deletes_open;
                deferred = 0;

                let mut after = 0;
                loop {
                    let batch = self.store.dirty_remote(self.drive, after, BATCH)?;
                    let Some(last) = batch.last() else { break };
                    after = last.local_id;
                    for r in batch {
                        match self.reconcile_remote(r).await? {
                            Outcome::Done => progress = true,
                            Outcome::Requeued => requeued = true,
                            Outcome::Deferred => deferred += 1,
                            Outcome::Postponed | Outcome::Blocked => {}
                        }
                    }
                }

                let mut after = 0;
                loop {
                    let batch = self.store.dirty_local(self.drive, after, BATCH)?;
                    let Some(last) = batch.last() else { break };
                    after = last.node_id;
                    for l in batch {
                        match self.reconcile_local(l).await? {
                            Outcome::Done => progress = true,
                            Outcome::Requeued => requeued = true,
                            Outcome::Deferred => deferred += 1,
                            Outcome::Postponed | Outcome::Blocked => {}
                        }
                    }
                }
            }

            if requeued {
                continue;
            }
            if deferred == 0 || !progress {
                self.report.deferred = deferred;
                self.report.blocked = self.blocked.len() as u64;
                let duration_ms = started.elapsed().as_millis() as u64;
                if self.report.actions() > 0
                    || self.report.deferred > 0
                    || self.report.blocked > 0
                    || duration_ms >= 250
                {
                    tracing::info!(
                        target: "bd::sync",
                        drive_id = self.drive,
                        passes,
                        remote_upserted = remote_scan.upserted + mount_scan.upserted,
                        remote_deleted = remote_scan.deleted + mount_scan.deleted,
                        uploaded = self.report.uploaded,
                        downloaded = self.report.downloaded,
                        moved_remote = self.report.moved_remote,
                        moved_local = self.report.moved_local,
                        deleted_remote = self.report.deleted_remote,
                        deleted_local = self.report.deleted_local,
                        conflicts = self.report.conflicts,
                        deferred = self.report.deferred,
                        blocked = self.report.blocked,
                        duration_ms,
                        "sync_once complete"
                    );
                } else {
                    tracing::debug!(
                        target: "bd::sync",
                        drive_id = self.drive,
                        passes,
                        duration_ms,
                        "sync_once complete (no-op)"
                    );
                }
                return Ok(self.report);
            }
        }
        tracing::warn!(
            target: "bd::sync",
            drive_id = self.drive,
            max_passes = MAX_PASSES,
            duration_ms = started.elapsed().as_millis() as u64,
            "sync_once did not converge"
        );
        Err(SyncError::NoConvergence(MAX_PASSES))
    }

    /// Local items OneDrive would refuse, noted during the last sync:
    /// relative path and reason. They stay on disk, as they are, and are
    /// not sent.
    pub fn blocked(&self) -> &BTreeMap<String, NameProblem> {
        &self.blocked
    }

    /// What remains to reconcile, for diagnostics.
    pub fn pending(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for r in self.store.dirty_remote(self.drive, 0, 200)? {
            let linked = self.store.synced_by_remote(self.drive, &r.id)?.is_some();
            out.push(format!(
                "remote {} “{}” parent={:?} folder={} deleted={} linked={}",
                r.id, r.name, r.parent_id, r.is_folder, r.deleted, linked
            ));
        }
        for l in self.store.dirty_local(self.drive, 0, 200)? {
            let linked = self.store.synced_by_node(l.node_id)?.map(|s| s.remote_id);
            out.push(format!(
                "local #{} “{}” folder={} present={} linked={:?}",
                l.node_id,
                self.store.local_path(l.node_id)?.join("/"),
                l.is_folder,
                l.present,
                linked
            ));
        }
        Ok(out)
    }
}
