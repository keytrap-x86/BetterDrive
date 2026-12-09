//! Three-tree reconciliation.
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

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use bd_graph::{DownloadExpectation, GraphError, RemoteDrive};
use bd_model::RemoteItem;
use bd_store::{LocalRow, RemoteRow, Store, SyncedRow};

use bd_model::names::{self, NameProblem};
use unicode_normalization::UnicodeNormalization;

use crate::{observe_mounts, observe_remote, SyncError};

type Result<T> = std::result::Result<T, SyncError>;

/// Prefix of the engine's temporary files, ignored by the scan.
const TMP_PREFIX: &str = ".~bd-";
const BATCH: u32 = 500;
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
    pub totals: std::collections::BTreeMap<Kind, Tally>,
    /// A few paths per category, as examples.
    pub samples: std::collections::BTreeMap<Kind, Vec<String>>,
    /// Items OneDrive would refuse: path and reason.
    pub blocked: std::collections::BTreeMap<String, NameProblem>,
    /// Local folders that did not answer: their content is not counted in the preview.
    pub unreadable: std::collections::BTreeMap<String, String>,
}

impl Plan {
    pub const SAMPLES: usize = 10;

    fn note(&mut self, kind: Kind, path: String, bytes: u64) {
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

enum Outcome {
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
    drive: i64,
    root: PathBuf,
    trash: PathBuf,
    conflict_label: String,
    trash_seq: u64,
    report: SyncReport,
    /// Server-side deletions only go out after the uploads and moves of the
    /// same pass: an unrecognised rename thus never leaves the server without
    /// any copy of the file.
    deletes_open: bool,
    /// Items reported during the last sync: relative path and reason.
    blocked: std::collections::BTreeMap<String, NameProblem>,
    /// Local folders or files the last scan could not read: path and error.
    unreadable: std::collections::BTreeMap<String, String>,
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
    package_cache: std::collections::HashMap<String, bool>,
}

struct Stat {
    is_folder: bool,
    is_regular_or_dir: bool,
    size: u64,
    mtime_ns: i64,
    file_id: u64,
}

/// Removes a temporary download file on drop unless disarmed after commit.
struct TempGuard(Option<PathBuf>);

impl TempGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn path(&self) -> &Path {
        self.0.as_deref().expect("temp path active")
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Stable identifier of the file on its volume: it survives renames and
/// moves, which lets us recognise them. 0 if unknown.
#[cfg(unix)]
fn file_id(_: &Path, m: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(m)
}

/// On Windows: the NTFS file index. The item has to be opened (without
/// reading its content, so without recalling an “online-only” file).
#[cfg(windows)]
fn file_id(path: &Path, _: &std::fs::Metadata) -> u64 {
    winapi_util::Handle::from_path_any(path)
        .and_then(|h| winapi_util::file::information(&h))
        .map(|info| info.file_index())
        .unwrap_or(0)
}

#[cfg(not(any(unix, windows)))]
fn file_id(_: &Path, _: &std::fs::Metadata) -> u64 {
    0
}

fn stat(path: &Path) -> std::io::Result<Stat> {
    let m = std::fs::symlink_metadata(path)?;
    let ft = m.file_type();
    let mtime_ns = m
        .modified()
        .ok()
        .map(|t| match t.duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
            Err(e) => -(i64::try_from(e.duration().as_nanos()).unwrap_or(i64::MAX)),
        })
        .unwrap_or(0);
    Ok(Stat {
        is_folder: ft.is_dir(),
        is_regular_or_dir: !ft.is_symlink() && (ft.is_dir() || ft.is_file()),
        size: if ft.is_dir() { 0 } else { m.len() },
        mtime_ns,
        file_id: file_id(path, &m),
    })
}

/// Removes `dir`, first clearing any OS-ignored junk files (such as `.DS_Store`
/// or `Thumbs.db`) that would otherwise keep a remotely deleted folder stuck forever.
fn remove_dir_ignoring_junk(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(orig) => {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return Err(orig);
            };
            let mut junk = Vec::new();
            for entry in entries {
                let Ok(entry) = entry else { return Err(orig) };
                let Ok(name) = entry.file_name().into_string() else {
                    return Err(orig);
                };
                if names::is_ignored(&name) || name.starts_with(TMP_PREFIX) {
                    junk.push(entry.path());
                } else {
                    return Err(orig);
                }
            }
            for p in junk {
                let _ = std::fs::remove_file(p);
            }
            match std::fs::remove_dir(dir) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
    }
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
        self.report = SyncReport::default();
        self.blocked.clear();
        self.package_cache.clear();
        std::fs::create_dir_all(&self.root)?;
        std::fs::create_dir_all(&self.trash)?;
        self.store.local_root(self.drive)?;
        observe_remote(&mut self.remote, &mut self.store, self.drive, |_| {}).await?;
        observe_mounts(&mut self.remote, &mut self.store, self.drive, |_| {}).await?;
        self.scan_local()?;
        if let Some((path, why)) = self.unreadable.iter().next() {
            // Syncing without seeing the whole folder would put the files we did
            // not see at risk: stop before any action.
            return Err(SyncError::Unreadable {
                path: path.clone(),
                why: why.clone(),
                count: self.unreadable.len(),
            });
        }

        for _ in 0..MAX_PASSES {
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
                return Ok(self.report);
            }
        }
        Err(SyncError::NoConvergence(MAX_PASSES))
    }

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
                let s = self.store.synced_by_remote(self.drive, &r.id)?;
                let l = match &s {
                    Some(s) => self.store.local_get(s.node_id)?.filter(|l| l.present),
                    None => None,
                };
                if s.is_none() && !r.deleted && self.in_package(&r)? {
                    continue;
                }
                let path = || {
                    self.store
                        .path_of(self.drive, &r.id)
                        .map(|p| p.unwrap_or_else(|| r.name.clone()))
                };
                match (s, l) {
                    (None, _) if r.deleted => {}
                    (None, _) => match self.preview_local_twin(&r)? {
                        Some(t) if t.is_folder && r.is_folder => {}
                        Some(t) if t.is_folder != r.is_folder => plan.note(Kind::Conflict, path()?, 0),
                        Some(_) => plan.note(Kind::Compare, path()?, r.size),
                        None if r.is_folder => plan.note(Kind::FolderLocal, path()?, 0),
                        None => plan.note(Kind::Download, path()?, r.size),
                    },
                    (Some(s), None) if r.deleted => drop(s),
                    (Some(s), None) => {
                        if !r.is_folder && self.remote_changed(&r, &s) {
                            plan.note(Kind::Download, path()?, r.size);
                        } else {
                            plan.note(Kind::DeleteRemote, path()?, r.size);
                        }
                    }
                    (Some(s), Some(l)) if r.deleted => {
                        let edited = !l.is_folder && (l.size != s.local_size || l.mtime_ns != s.local_mtime_ns);
                        let p = self.store.local_path(l.node_id)?.join("/");
                        if edited {
                            plan.note(Kind::Upload, p, l.size);
                        } else if !l.is_folder {
                            plan.note(Kind::TrashLocal, p, l.size);
                        } else {
                            plan.note(Kind::TrashLocal, p, 0);
                        }
                    }
                    (Some(s), Some(l)) => self.preview_pair(&mut plan, &r, &s, &l)?,
                }
            }
        }

        let mut after = 0;
        loop {
            let batch = self.store.dirty_local(self.drive, after, BATCH)?;
            let Some(last) = batch.last() else { break };
            after = last.node_id;
            for l in batch {
                let Some(parent) = l.parent_node else { continue };
                let path = self.store.local_path(l.node_id)?.join("/");
                match self.store.synced_by_node(l.node_id)? {
                    Some(s) => {
                        // Already counted in the previous loop if the server moved too.
                        if self.store.remote_is_dirty(self.drive, &s.remote_id)? {
                            continue;
                        }
                        let Some(r) = self.store.remote_get(self.drive, &s.remote_id)? else {
                            continue;
                        };
                        if !l.present {
                            plan.note(Kind::DeleteRemote, path, r.size);
                        } else {
                            self.preview_pair(&mut plan, &r, &s, &l)?;
                        }
                    }
                    None if !l.present => {}
                    None => {
                        if self.name_block(&l)? {
                            continue;
                        }
                        if let Some(pr) = self.preview_remote_at(parent)? {
                            if self.is_package_shortcut(&l, &pr.id)? {
                                continue;
                            }
                        }
                        match self.preview_remote_twin(&l, parent)? {
                            // Counted on the server side (comparison), or a case collision.
                            Some(t) if self.store.synced_by_remote(self.drive, &t.id)?.is_none() => {}
                            Some(t) if t.name != l.name => {
                                self.blocked.insert(path, NameProblem::CaseCollision);
                            }
                            Some(_) => {}
                            None if l.is_folder => plan.note(Kind::FolderRemote, path, 0),
                            None => plan.note(Kind::Upload, path, l.size),
                        }
                    }
                }
            }
        }
        plan.blocked = self.blocked.clone();
        plan.unreadable = self.unreadable.clone();
        Ok(plan)
    }

    /// The local item present at the place of a remote item not linked yet.
    /// As long as the parent folder is not linked either (first sync of an
    /// already filled folder), we go by the path.
    fn preview_local_twin(&self, r: &RemoteRow) -> Result<Option<LocalRow>> {
        if let Some(p) = self.node_of_remote(r.parent_id.as_deref())? {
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
        match self.preview_remote_at(parent)? {
            Some(pr) => Ok(self.store.remote_child(self.drive, &pr.id, &l.name)?),
            None => Ok(None),
        }
    }

    /// The remote item matching a local node: through its link if it has
    /// one, otherwise through the same path from the root.
    fn preview_remote_at(&self, node: i64) -> Result<Option<RemoteRow>> {
        if let Some(s) = self.store.synced_by_node(node)? {
            return Ok(self.store.remote_get(self.drive, &s.remote_id)?);
        }
        let Some(root) = self.store.remote_root(self.drive)? else {
            return Ok(None);
        };
        let mut cur = self.store.remote_get(self.drive, &root)?;
        for part in self.store.local_path(node)? {
            let Some(r) = cur else { return Ok(None) };
            cur = self.store.remote_child(self.drive, &r.id, &part)?;
        }
        Ok(cur)
    }

    fn preview_pair(&mut self, plan: &mut Plan, r: &RemoteRow, s: &SyncedRow, l: &LocalRow) -> Result<()> {
        let path = self.store.local_path(l.node_id)?.join("/");
        let remote_moved = r.parent_id != s.parent_remote_id || r.name != s.name;
        let local_parent = self.node_of_remote(r.parent_id.as_deref())?.map(|p| p.node_id);
        let misplaced = l.parent_node != local_parent || l.name != r.name;
        if remote_moved {
            plan.note(Kind::MoveLocal, path.clone(), 0);
        } else if misplaced {
            if self.name_block(l)? {
                return Ok(());
            }
            plan.note(Kind::MoveRemote, path.clone(), 0);
        }
        if r.is_folder || l.is_folder {
            if r.is_folder != l.is_folder {
                plan.note(Kind::Conflict, path, 0);
            }
            return Ok(());
        }
        let remote_changed = self.remote_changed(r, s);
        let local_changed = l.size != s.local_size || l.mtime_ns != s.local_mtime_ns;
        match (remote_changed, local_changed) {
            (true, true) => plan.note(Kind::Conflict, path, l.size),
            (true, false) => plan.note(Kind::Download, path, r.size),
            (false, true) => plan.note(Kind::Upload, path, l.size),
            (false, false) => {}
        }
        Ok(())
    }

    /// Local items OneDrive would refuse, noted during the last sync:
    /// relative path and reason. They stay on disk, as they are, and are
    /// not sent.
    pub fn blocked(&self) -> &std::collections::BTreeMap<String, NameProblem> {
        &self.blocked
    }

    /// Does this item, or a not-yet-sent folder containing it, carry a name
    /// OneDrive refuses? If so, it is noted and nothing is sent.
    fn name_block(&mut self, l: &LocalRow) -> Result<bool> {
        // Walk ancestors once to build the relative path and check unchecked names.
        let mut chain: Vec<LocalRow> = Vec::new();
        let mut cur = Some(l.clone());
        let mut guard = 0;
        while let Some(n) = cur {
            if n.parent_node.is_none() {
                break;
            }
            let next_parent = n.parent_node;
            chain.push(n);
            guard += 1;
            if guard > 4096 {
                break;
            }
            cur = match next_parent {
                Some(p) => self.store.local_get(p)?,
                None => None,
            };
        }
        // `chain` is child -> ... -> top-level; reverse to build path prefixes cheaply.
        chain.reverse();
        let mut path_parts: Vec<String> = Vec::with_capacity(chain.len());
        let mut check_from = 0usize;
        for (idx, n) in chain.iter().enumerate() {
            path_parts.push(bd_store::clean_name(&n.name).to_owned());
            if n.node_id != l.node_id {
                if let Some(s) = self.store.synced_by_node(n.node_id)? {
                    if s.name == n.name {
                        check_from = idx + 1;
                    }
                }
            }
        }
        for idx in (check_from..chain.len()).rev() {
            if let Some(problem) = names::check_name(&chain[idx].name) {
                self.blocked.insert(path_parts[..=idx].join("/"), problem);
                return Ok(true);
            }
        }
        if let Some(problem) = names::check_path(&path_parts) {
            self.blocked.insert(path_parts.join("/"), problem);
            return Ok(true);
        }
        Ok(false)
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

    // ----- Disk scan -----

    /// Path relative to the synced folder, for messages.
    fn rel(&self, path: &Path) -> String {
        let rel = path.strip_prefix(&self.root).unwrap_or(path);
        if rel.as_os_str().is_empty() {
            ".".into()
        } else {
            rel.to_string_lossy().replace('\\', "/")
        }
    }

    fn scan_local(&mut self) -> Result<()> {
        self.unreadable.clear();
        let scan = self.store.next_scan_id(self.drive)?;
        let root = self.store.local_root(self.drive)?;
        let mut stack = vec![(self.root.clone(), root)];
        let mut in_tx = 0u32;
        self.store.begin()?;
        let result = (|| -> Result<()> {
            while let Some((dir, node)) = stack.pop() {
                let listing = if self.simulate_unreadable.contains(&dir) {
                    Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "simulated"))
                } else {
                    std::fs::read_dir(&dir)
                };
                let entries = match listing {
                    Ok(e) => e,
                    // Folder gone during the scan: it will be seen as deleted.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        // The folder exists but does not answer (permissions, timeout of a
                        // network disk or a File Provider). Conclude nothing: everything we
                        // knew in it is kept as is, and the folder is reported.
                        self.unreadable.insert(self.rel(&dir), e.to_string());
                        self.store.local_keep_subtree(self.drive, node, scan)?;
                        continue;
                    }
                };
                for entry in entries {
                    let entry = match entry {
                        Ok(e) => e,
                        Err(e) => {
                            self.unreadable.insert(self.rel(&dir), e.to_string());
                            self.store.local_keep_subtree(self.drive, node, scan)?;
                            break;
                        }
                    };
                    let Ok(mut name) = entry.file_name().into_string() else {
                        continue;
                    };
                    if self.normalize_names && !unicode_normalization::is_nfc(&name) {
                        name = name.nfc().collect();
                    }
                    if name.starts_with(TMP_PREFIX) {
                        continue;
                    }
                    // Temporary and system files: never sent. Only exception, those
                    // that come from the server and are already synced at this place.
                    if names::is_ignored(&name) {
                        let synced = match self.store.local_child(self.drive, node, &name)? {
                            Some(known) => self.store.synced_by_node(known.node_id)?.is_some(),
                            None => false,
                        };
                        if !synced {
                            continue;
                        }
                    }
                    let entry_path = entry.path();
                    let st = match stat(&entry_path) {
                        Ok(st) => st,
                        // Gone between the listing and the read: will be seen as deleted.
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => {
                            // Unreadable is not deleted: keep what we knew about it.
                            self.unreadable.insert(self.rel(&entry_path), e.to_string());
                            if let Some(known) = self.store.local_child(self.drive, node, &name)? {
                                self.store.local_keep_subtree(self.drive, known.node_id, scan)?;
                            }
                            continue;
                        }
                    };
                    if !st.is_regular_or_dir {
                        continue;
                    }
                    let child = match self.renamed_from(node, &name, &st, scan)? {
                        Some(moved) => moved,
                        None => self.store.local_seen(
                            self.drive,
                            node,
                            &name,
                            st.is_folder,
                            st.size,
                            st.mtime_ns,
                            st.file_id,
                            scan,
                        )?,
                    };
                    if st.is_folder {
                        stack.push((entry_path, child));
                    }
                    in_tx += 1;
                    if in_tx >= 2000 {
                        self.store.commit()?;
                        self.store.begin()?;
                        in_tx = 0;
                    }
                }
            }
            self.store.local_finish_scan(self.drive, scan)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.store.commit()?;
                Ok(())
            }
            Err(e) => {
                let _ = self.store.rollback();
                Err(e)
            }
        }
    }

    /// Is an unknown entry at this place a known item, renamed or moved?
    /// Yes if it carries the file identifier of a node that is no longer at
    /// its old place. For a file we also require the same size and date: an
    /// identifier reused by a brand-new file does not pass.
    fn renamed_from(&mut self, parent: i64, name: &str, st: &Stat, scan: i64) -> Result<Option<i64>> {
        if st.file_id == 0 || self.store.local_child(self.drive, parent, name)?.is_some() {
            return Ok(None);
        }
        for cand in self
            .store
            .local_rename_candidates(self.drive, st.file_id, st.is_folder, scan)?
        {
            if !st.is_folder && (cand.size != st.size || cand.mtime_ns != st.mtime_ns) {
                continue;
            }
            // The old place still exists with the same identifier: a hard link, not a rename.
            // On case-insensitive volumes (APFS, NTFS), `stat(old_path)` succeeds after a
            // case-only rename (`Report.docx` -> `report.docx`) with the same inode; verify
            // the directory listing actually contains the exact old filename before treating
            // it as a hard link.
            let old_path = self.path_of(cand.node_id)?;
            let still_there = stat(&old_path).is_ok_and(|old| old.file_id == st.file_id)
                && exact_entry_exists(&old_path);
            if still_there {
                continue;
            }
            self.store
                .local_renamed(cand.node_id, parent, name, st.mtime_ns, scan)?;
            return Ok(Some(cand.node_id));
        }
        Ok(None)
    }

    // ----- Reconciliation entry points -----

    async fn reconcile_remote(&mut self, r: RemoteRow) -> Result<Outcome> {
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
        if s.is_none() && !r.deleted && self.in_package(&r)? {
            self.store.remote_set_dirty(self.drive, &r.id, false)?;
            return Ok(Outcome::Done);
        }
        let l = match &s {
            Some(s) => self.store.local_get(s.node_id)?,
            None if r.deleted => None,
            None => match self.node_of_remote(r.parent_id.as_deref())? {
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
        self.resolve(Some(r), s, l).await
    }

    async fn reconcile_local(&mut self, l: LocalRow) -> Result<Outcome> {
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
                    let gone = self.store.local_get(os.node_id)?.filter(|o| o.present).is_none();
                    if gone && l.present && l.is_folder && r.is_folder && !r.deleted {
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
                        return Ok(Outcome::Requeued);
                    }
                    if l.present && r.name != l.name {
                        // OneDrive ignores case: “A.txt” cannot coexist with “a.txt”
                        // already synced in the same folder.
                        let twin = self.store.local_get(os.node_id)?;
                        if twin.is_some_and(|o| o.present && o.parent_node == l.parent_node && o.name == r.name) {
                            self.blocked
                                .insert(self.store.local_path(l.node_id)?.join("/"), NameProblem::CaseCollision);
                            return Ok(Outcome::Blocked);
                        }
                    }
                    return if l.present && self.holds_name_of_own_container(&r, &os, &l)? {
                        self.park_remote(&r, os).await
                    } else {
                        Ok(Outcome::Deferred)
                    };
                }
                None => Some(r),
            },
            (r, _) => r,
        };
        self.resolve(r, s, Some(l)).await
    }

    fn node_of_remote(&self, remote_id: Option<&str>) -> Result<Option<LocalRow>> {
        let Some(id) = remote_id else { return Ok(None) };
        match self.store.synced_by_remote(self.drive, id)? {
            Some(s) => Ok(self.store.local_get(s.node_id)?),
            None => Ok(None),
        }
    }

    // ----- The decision table -----

    async fn resolve(
        &mut self,
        r_row: Option<RemoteRow>,
        s: Option<SyncedRow>,
        l_row: Option<LocalRow>,
    ) -> Result<Outcome> {
        let r = r_row.as_ref().filter(|r| !r.deleted);
        let l = l_row.as_ref().filter(|l| l.present);

        let Some(mut s) = s else {
            return match (r, l) {
                (None, None) => {
                    if self.forget(r_row.as_ref(), None, l_row.as_ref())? {
                        Ok(Outcome::Done)
                    } else {
                        Ok(Outcome::Deferred)
                    }
                }
                (Some(r), Some(l)) => {
                    let same = match (r.is_folder, l.is_folder) {
                        (true, true) => true,
                        (false, false) => self.local_hash(l)?.is_some_and(|h| Some(h) == r.hash),
                        _ => false,
                    };
                    if same {
                        // Same content on both sides, appeared independently: adopt it.
                        self.link(r, l)?;
                        Ok(Outcome::Done)
                    } else {
                        // Two different items with the same name: keep both.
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
                }
                (Some(r), None) => {
                    if !self.forget(None, None, l_row.as_ref())? {
                        return Ok(Outcome::Deferred);
                    }
                    self.materialize(r).await
                }
                (None, Some(l)) => {
                    if let Some(tomb) = r_row.as_ref() {
                        self.store.remote_forget(self.drive, &tomb.id)?;
                    }
                    self.push_new(l).await
                }
            };
        };

        match (r, l) {
            (None, None) => {
                self.forget(r_row.as_ref(), Some(&s), l_row.as_ref())?;
                Ok(Outcome::Done)
            }

            // Deleted on the server.
            (None, Some(l)) => {
                if l.is_folder != s.is_folder {
                    // Replaced locally by an item of another type: it is a new local item.
                    self.store.in_transaction(|| -> Result<()> {
                        self.store.synced_forget(self.drive, &s.remote_id)?;
                        self.store.remote_forget(self.drive, &s.remote_id)?;
                        self.store.local_set_dirty(l.node_id, true)?;
                        Ok(())
                    })?;
                    return Ok(Outcome::Requeued);
                }
                if l.is_folder {
                    if self.store.remote_cascade_delete(self.drive, &s.remote_id)? > 0 {
                        return Ok(Outcome::Requeued);
                    }
                    if self.store.local_has_present_children(l.node_id)? {
                        return Ok(Outcome::Deferred);
                    }
                    match remove_dir_ignoring_junk(&self.path_of(l.node_id)?) {
                        Ok(()) => {}
                        // Not empty: real files appeared since the scan.
                        Err(_) => return Ok(Outcome::Deferred),
                    }
                    self.forget(r_row.as_ref(), Some(&s), Some(l))?;
                    self.report.deleted_local += 1;
                    Ok(Outcome::Done)
                } else {
                    let Some(changed) = self.local_changed(l, &mut s)? else {
                        // Vanished from disk since scan: wait for the next scan.
                        return Ok(Outcome::Deferred);
                    };
                    if changed {
                        // Modified here, deleted there: the local content survives, as a new file.
                        self.store.in_transaction(|| -> Result<()> {
                            self.store.synced_forget(self.drive, &s.remote_id)?;
                            self.store.remote_forget(self.drive, &s.remote_id)?;
                            self.store.local_set_dirty(l.node_id, true)?;
                            Ok(())
                        })?;
                        Ok(Outcome::Requeued)
                    } else {
                        if !self.unchanged_on_disk(l)? {
                            return Ok(Outcome::Deferred);
                        }
                        self.move_to_trash(l)?;
                        self.forget(r_row.as_ref(), Some(&s), Some(l))?;
                        self.report.deleted_local += 1;
                        Ok(Outcome::Done)
                    }
                }
            }

            // Deleted locally.
            (Some(r), None) => {
                if !self.deletes_open && (r.is_folder || !self.remote_changed(r, &s)) {
                    return Ok(Outcome::Postponed);
                }
                if r.is_folder {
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
                    self.forget(Some(r), Some(&s), l_row.as_ref())?;
                    self.report.deleted_remote += 1;
                    Ok(Outcome::Done)
                } else if self.remote_changed(r, &s) {
                    // Deleted here, modified there: the new remote version comes back.
                    self.store.in_transaction(|| -> Result<()> {
                        self.store.synced_forget(self.drive, &s.remote_id)?;
                        if let Some(tomb) = l_row.as_ref() {
                            self.store.local_forget(tomb.node_id)?;
                        }
                        self.store.remote_set_dirty(self.drive, &r.id, true)?;
                        Ok(())
                    })?;
                    Ok(Outcome::Requeued)
                } else {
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
                    self.forget(Some(r), Some(&s), l_row.as_ref())?;
                    self.report.deleted_remote += 1;
                    Ok(Outcome::Done)
                }
            }

            (Some(r), Some(l)) => self.resolve_both_present(r, s, l).await,
        }
    }

    async fn resolve_both_present(&mut self, r: &RemoteRow, mut s: SyncedRow, l: &LocalRow) -> Result<Outcome> {
        let mut l = l.clone();

        // 1. Renames and moves. On the server side: replay it locally
        //    (including for a node parked under a temporary name). On the local
        //    side only: send a move, which keeps the item's identity on the
        //    server. On both sides: the server wins.
        let Some(new_parent) = self.node_of_remote(r.parent_id.as_deref())? else {
            return Ok(Outcome::Deferred);
        };
        let remote_moved = r.parent_id != s.parent_remote_id || r.name != s.name;
        let misplaced = l.parent_node != Some(new_parent.node_id) || l.name != r.name;
        if misplaced && !remote_moved && !l.parked && !self.move_would_cycle(r, &l)? {
            return self.push_move(r, s, &l).await;
        }
        if remote_moved || misplaced {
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
            let from = self.path_of(l.node_id)?;
            if !names::is_safe_filename(&r.name) {
                return Ok(Outcome::Blocked);
            }
            let to = self.path_of(new_parent.node_id)?.join(&r.name);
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

        if r.is_folder != l.is_folder {
            // A file replaced by a folder (or the reverse) on one side: split the two.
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
            return Ok(Outcome::Requeued);
        }
        if r.is_folder {
            self.settle(r, &l)?;
            return Ok(Outcome::Done);
        }

        // 2. Content.
        let remote_changed = self.remote_changed(r, &s);
        let Some(local_changed) = self.local_changed(&l, &mut s)? else {
            // File disappeared from disk since the scan: defer until next scan.
            return Ok(Outcome::Deferred);
        };
        match (remote_changed, local_changed) {
            (false, false) => {
                if r.etag != s.etag {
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
            (true, false) => {
                if !self.unchanged_on_disk(&l)? {
                    return Ok(Outcome::Deferred);
                }
                let dest = self.path_of(l.node_id)?;
                let mut tmp = TempGuard::new(self.tmp_beside(&dest, &r.id));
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
                if !self.unchanged_on_disk(&l)? {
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
            (false, true) => {
                if r.read_only || !r.perms.can_edit() {
                    return Ok(Outcome::Blocked);
                }
                if !self.unchanged_on_disk(&l)? {
                    return Ok(Outcome::Deferred);
                }
                let path = self.path_of(l.node_id)?;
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
            (true, true) => {
                if self.local_hash(&l)?.is_some_and(|h| Some(h) == r.hash) {
                    // Same modification on both sides.
                    self.link(r, &l)?;
                    return Ok(Outcome::Done);
                }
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

    /// Renamed or moved locally: a single move on the server.
    /// Case “Project” becomes “Project/Project”: a synced item was moved
    /// locally into a new folder that carries its old name. The folder cannot
    /// be created while the item keeps that name on the server, and the item
    /// cannot go into it while the folder does not exist.
    fn holds_name_of_own_container(&self, r: &RemoteRow, os: &SyncedRow, container: &LocalRow) -> Result<bool> {
        if r.deleted || r.parent_id != os.parent_remote_id || r.name != os.name {
            return Ok(false);
        }
        let Some(o) = self.store.local_get(os.node_id)? else {
            return Ok(false);
        };
        if !o.present || o.parked {
            return Ok(false);
        }
        let mut cur = o.parent_node;
        let mut guard = 0;
        while let Some(id) = cur {
            if id == container.node_id {
                return Ok(true);
            }
            guard += 1;
            if guard > 4096 {
                break;
            }
            cur = self.store.local_get(id)?.and_then(|p| p.parent_node);
        }
        Ok(false)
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

    /// Is the remote item a OneNote notebook, or stored inside one?
    /// Like the official client, we do not sync these items: OneNote handles
    /// them itself, and copying them file by file would corrupt the notebook.
    fn in_package(&mut self, r: &RemoteRow) -> Result<bool> {
        if r.package {
            return Ok(true);
        }
        let mut chain: Vec<String> = Vec::new();
        let mut cur = r.parent_id.clone();
        let mut found = false;
        while let Some(id) = cur {
            if let Some(&known) = self.package_cache.get(&id) {
                found = known;
                break;
            }
            let Some(p) = self.store.remote_get(self.drive, &id)? else {
                break;
            };
            chain.push(id);
            if p.package {
                found = true;
                break;
            }
            if chain.len() > 4096 {
                break;
            }
            cur = p.parent_id;
        }
        for id in chain {
            self.package_cache.insert(id, found);
        }
        Ok(found)
    }

    /// The “Notebook.url” shortcut the official client puts in place of a
    /// OneNote notebook: it must never be sent. `parent_remote` is the remote
    /// folder matching the file's local folder.
    fn is_package_shortcut(&self, l: &LocalRow, parent_remote: &str) -> Result<bool> {
        if l.is_folder || l.name.len() <= 4 || !l.name.is_char_boundary(l.name.len() - 4) {
            return Ok(false);
        }
        let (stem, ext) = l.name.split_at(l.name.len() - 4);
        if !ext.eq_ignore_ascii_case(".url") {
            return Ok(false);
        }
        Ok(self
            .store
            .remote_child(self.drive, parent_remote, stem)?
            .is_some_and(|r| r.package))
    }

    /// True if sending this move would put a folder into its own descendants
    /// on the server (the other side made the reverse move).
    /// In that case the server wins and the local move is undone.
    fn move_would_cycle(&self, r: &RemoteRow, l: &LocalRow) -> Result<bool> {
        if !r.is_folder {
            return Ok(false);
        }
        let Some(parent) = l.parent_node else { return Ok(false) };
        let Some(ps) = self.store.synced_by_node(parent)? else {
            return Ok(false);
        };
        let mut cur = Some(ps.remote_id);
        let mut guard = 0;
        while let Some(id) = cur {
            if id == r.id {
                return Ok(true);
            }
            guard += 1;
            if guard > 4096 {
                return Ok(true);
            }
            cur = self.store.remote_get(self.drive, &id)?.and_then(|p| p.parent_id);
        }
        Ok(false)
    }

    async fn push_move(&mut self, r: &RemoteRow, mut s: SyncedRow, l: &LocalRow) -> Result<Outcome> {
        if self.name_block(l)? {
            // Renamed to a refused name: the server keeps the old name.
            return Ok(Outcome::Blocked);
        }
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
        let Some(parent) = self.node_of_remote(r.parent_id.as_deref())? else {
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
        let dest = self.path_of(parent.node_id)?.join(&r.name);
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
            let mut tmp = TempGuard::new(self.tmp_beside(&dest, &r.id));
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
        if self.name_block(l)? {
            return Ok(Outcome::Blocked);
        }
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
        if self.is_package_shortcut(l, &ps.remote_id)? {
            self.store.local_set_dirty(l.node_id, false)?;
            return Ok(Outcome::Done);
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
        if !l.is_folder && !self.unchanged_on_disk(l)? {
            return Ok(Outcome::Deferred);
        }
        let path = self.path_of(l.node_id)?;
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

    // ----- Building blocks -----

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

    fn path_of(&self, node: i64) -> Result<PathBuf> {
        let mut p = self.root.clone();
        p.extend(self.store.local_path(node)?);
        Ok(p)
    }

    fn tmp_beside(&self, dest: &Path, id: &str) -> PathBuf {
        let safe: String = id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        dest.with_file_name(format!("{TMP_PREFIX}{safe}"))
    }

    fn remote_changed(&self, r: &RemoteRow, s: &SyncedRow) -> bool {
        match (&r.hash, &s.hash) {
            (Some(a), Some(b)) => a != b,
            _ => r.etag != s.etag,
        }
    }

    /// `Some(true)` if the local content differs from the last synced state,
    /// `Some(false)` if unchanged, or `None` if the file disappeared or changed
    /// on disk since the scan.
    fn local_changed(&mut self, l: &LocalRow, s: &mut SyncedRow) -> Result<Option<bool>> {
        if l.is_folder {
            return Ok(Some(false));
        }
        if !self.unchanged_on_disk(l)? {
            return Ok(None);
        }
        let Some(hash) = self.local_hash(l)? else {
            return Ok(None);
        };
        let Some(synced_hash) = &s.hash else {
            if l.size != s.local_size || l.mtime_ns != s.local_mtime_ns {
                return Ok(Some(true));
            }
            s.hash = Some(hash);
            self.store.synced_put(self.drive, s)?;
            return Ok(Some(false));
        };
        Ok(Some(&hash != synced_hash))
    }

    fn local_hash(&mut self, l: &LocalRow) -> Result<Option<String>> {
        if l.is_folder {
            return Ok(None);
        }
        if let Some(h) = &l.hash {
            return Ok(Some(h.clone()));
        }
        match bd_hash::hash_file(&self.path_of(l.node_id)?) {
            Ok(h) => {
                self.store.local_set_hash(l.node_id, &h)?;
                Ok(Some(h))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Is the file still as the scan saw it? If not, we do not touch it.
    fn unchanged_on_disk(&self, l: &LocalRow) -> Result<bool> {
        match stat(&self.path_of(l.node_id)?) {
            Ok(st) => Ok(st.is_folder == l.is_folder
                && st.size == l.size
                && st.mtime_ns == l.mtime_ns
                && st.file_id == l.file_id),
            Err(_) => Ok(false),
        }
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
        let unchanged = self.unchanged_on_disk(l)?;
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
            let path = self.path_of(parent)?.join(&name);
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
                path = self.path_of(parent)?.join(&name);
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
        let dir = self.path_of(parent)?;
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
        let dir = self.path_of(parent)?;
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
        let from = self.path_of(l.node_id)?;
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

/// Checks whether the parent directory listing contains an entry with the exact
/// filename of `path`. Distinguishes real hard links from case-only renames on
/// case-insensitive filesystems (APFS, NTFS) where `stat(old_name)` still succeeds.
fn exact_entry_exists(path: &Path) -> bool {
    let (Some(parent), Some(wanted)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| entry.file_name() == wanted)
}

#[cfg(test)]
mod tests {
    use super::exact_entry_exists;

    #[test]
    fn exact_entry_exists_distinguishes_case_only_renames() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Report.txt");
        std::fs::write(&file, b"hello").unwrap();
        assert!(exact_entry_exists(&file));
        assert!(!exact_entry_exists(&dir.path().join("report.txt")));
        assert!(!exact_entry_exists(&dir.path().join("missing.txt")));
    }
}
