use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bd_adapter_core::{Entry, ReplaceOutcome, Source, SourceError};
use bd_auth::Authenticator;
#[cfg(windows)]
use bd_cloudfiles::Presentation;
use bd_ffi::write::{self, Guard, Op, Plan, WriteError};
use bd_graph::GraphClient;
use bd_provider::Provider;
use bd_store::Store;
use bd_sync::observe_remote;
use bd_sync::push::{PushConfig, PushHandle, PushWatcher};
use tokio::sync::{watch, Notify};

/// The adapter of this system, serving the folder.
#[cfg(windows)]
type Mounted = Arc<bd_cloudfiles::Mount>;
#[cfg(target_os = "linux")]
type Mounted = Arc<bd_fuse::Mount>;

/// What the thread hands back once the folder is served.
#[cfg(windows)]
type Started = ();
#[cfg(target_os = "linux")]
type Started = Arc<bd_fuse::Mount>;

fn is_passing_code(code: &str) -> bool {
    matches!(code, "network" | "not_signed_in" | "internal" | "local_file_changed")
}

fn classify_write_error(e: WriteError) -> SourceError {
    let code = bd_ffi::write_code(&e);
    let message = e.to_string();
    SourceError::new(code, message, is_passing_code(code))
}

/// Children are read from the database this many at a time.
const PAGE: u32 = 500;
/// Local changes are looked at this often.
const TICK: Duration = Duration::from_secs(2);
/// Fallback polling cadence when Socket.IO push notifications are disconnected (every 10 s).
const POLL_EVERY_FALLBACK: u32 = 5;
/// Safety polling cadence while the Socket.IO push stream is connected and healthy (every 60 s).
const POLL_EVERY_PUSH: u32 = 30;
/// Maximum incremental changes handled by targeted folder refresh before falling back to full walk.
#[cfg(any(windows, test))]
const MAX_INCREMENTAL_CHANGES: u32 = 256;

#[cfg(any(windows, test))]
const SKIPPED_RETRY_INITIAL: Duration = Duration::from_secs(30);
#[cfg(any(windows, test))]
const SKIPPED_RETRY_MAX: Duration = Duration::from_secs(600);
#[cfg(any(windows, test))]
const MAX_SKIPPED_RETRY_FOLDERS: usize = 256;

/// Tracks specific relative directories that had skipped items during a reconcile
/// pass so retries target only those folders with exponential backoff (`30s -> 600s`)
/// instead of re-walking the entire drive tree every 30 seconds.
#[cfg(any(windows, test))]
struct SkippedRetryState {
    folders: Vec<(PathBuf, String)>,
    next_retry_at: Option<Instant>,
    backoff: Duration,
}

#[cfg(any(windows, test))]
impl SkippedRetryState {
    fn new() -> Self {
        Self {
            folders: Vec::new(),
            next_retry_at: None,
            backoff: SKIPPED_RETRY_INITIAL,
        }
    }

    fn record_skipped(&mut self, newly_skipped: Vec<(PathBuf, String)>, now: Instant) {
        if newly_skipped.is_empty() && self.folders.is_empty() {
            self.clear();
            return;
        }
        let added = newly_skipped.len();
        for pair in newly_skipped {
            if self.folders.len() >= MAX_SKIPPED_RETRY_FOLDERS {
                break;
            }
            if !self.folders.iter().any(|(_, id)| *id == pair.1) {
                self.folders.push(pair);
            }
        }
        if self.folders.is_empty() {
            self.next_retry_at = None;
            return;
        }
        self.next_retry_at = Some(now + self.backoff);
        tracing::info!(
            target: "bd::mount",
            added,
            queued_folders = self.folders.len(),
            retry_in_s = self.backoff.as_secs(),
            "scheduled retry for skipped reconcile folders"
        );
        self.backoff = (self.backoff.saturating_mul(2)).min(SKIPPED_RETRY_MAX);
    }

    fn clear(&mut self) {
        if !self.folders.is_empty() {
            tracing::debug!(
                target: "bd::mount",
                cleared_folders = self.folders.len(),
                "cleared skipped reconcile retry state"
            );
        }
        self.folders.clear();
        self.next_retry_at = None;
        self.backoff = SKIPPED_RETRY_INITIAL;
    }

    fn reset_backoff(&mut self) {
        self.backoff = SKIPPED_RETRY_INITIAL;
    }

    fn is_due(&self, now: Instant) -> bool {
        !self.folders.is_empty() && self.next_retry_at.is_some_and(|at| now >= at)
    }

    fn take_due(&mut self, now: Instant) -> Option<Vec<(PathBuf, String)>> {
        if !self.is_due(now) {
            return None;
        }
        self.next_retry_at = None;
        let folders = std::mem::take(&mut self.folders);
        tracing::debug!(
            target: "bd::mount",
            folders = folders.len(),
            "running targeted retry for skipped reconcile folders"
        );
        Some(folders)
    }
}

#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
enum RefreshPlan {
    Full,
    Incremental {
        targets: Vec<(PathBuf, String)>,
        anchor: i64,
    },
}

#[cfg(any(windows, test))]
fn rel_path_to_buf(rel: &str) -> PathBuf {
    let mut buf = PathBuf::new();
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        buf.push(part);
    }
    buf
}

#[cfg(any(windows, test))]
fn plan_incremental_refresh(provider: &Provider, drive_id: i64, root_id: &str, from_anchor: i64) -> RefreshPlan {
    let changes = match provider.changes_since(from_anchor, MAX_INCREMENTAL_CHANGES, None) {
        Ok(c) => c,
        Err(err) => {
            tracing::warn!(
                target: "bd::mount",
                drive_id,
                from_anchor,
                reason = "changes_since_failed",
                err = %err,
                "incremental refresh falling back to full"
            );
            return RefreshPlan::Full;
        }
    };
    if changes.more {
        tracing::info!(
            target: "bd::mount",
            drive_id,
            from_anchor,
            limit = MAX_INCREMENTAL_CHANGES,
            reason = "too_many_changes",
            "incremental refresh falling back to full"
        );
        return RefreshPlan::Full;
    }
    let store = provider.store();
    let mut targets: Vec<(PathBuf, String)> = Vec::new();
    match store.root_changed_since(drive_id, from_anchor) {
        Ok(true) => targets.push((PathBuf::new(), root_id.to_owned())),
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(
                target: "bd::mount",
                drive_id,
                from_anchor,
                reason = "root_check_failed",
                err = %err,
                "incremental refresh falling back to full"
            );
            return RefreshPlan::Full;
        }
    }
    for item in changes.updated {
        let Some(parent_id) = item.parent_id.as_deref() else {
            tracing::info!(
                target: "bd::mount",
                drive_id,
                from_anchor,
                reason = "missing_parent_id",
                "incremental refresh falling back to full"
            );
            return RefreshPlan::Full;
        };
        let Ok(Some(parent_rel)) = store.path_of(drive_id, parent_id) else {
            tracing::info!(
                target: "bd::mount",
                drive_id,
                from_anchor,
                reason = "missing_parent_path",
                "incremental refresh falling back to full"
            );
            return RefreshPlan::Full;
        };
        targets.push((rel_path_to_buf(&parent_rel), parent_id.to_owned()));
        if item.is_folder {
            let Ok(Some(folder_rel)) = store.path_of(drive_id, &item.id) else {
                tracing::info!(
                    target: "bd::mount",
                    drive_id,
                    from_anchor,
                    reason = "missing_folder_path",
                    "incremental refresh falling back to full"
                );
                return RefreshPlan::Full;
            };
            targets.push((rel_path_to_buf(&folder_rel), item.id));
        }
    }
    for deleted_id in changes.deleted {
        let Ok(Some(row)) = store.remote_get(drive_id, &deleted_id) else {
            tracing::info!(
                target: "bd::mount",
                drive_id,
                from_anchor,
                reason = "missing_deleted_row",
                "incremental refresh falling back to full"
            );
            return RefreshPlan::Full;
        };
        let Some(parent_id) = row.parent_id.as_deref() else {
            tracing::info!(
                target: "bd::mount",
                drive_id,
                from_anchor,
                reason = "missing_deleted_parent_id",
                "incremental refresh falling back to full"
            );
            return RefreshPlan::Full;
        };
        let Ok(Some(parent_rel)) = store.path_of(drive_id, parent_id) else {
            tracing::info!(
                target: "bd::mount",
                drive_id,
                from_anchor,
                reason = "missing_deleted_parent_path",
                "incremental refresh falling back to full"
            );
            return RefreshPlan::Full;
        };
        targets.push((rel_path_to_buf(&parent_rel), parent_id.to_owned()));
    }
    tracing::debug!(
        target: "bd::mount",
        drive_id,
        from_anchor,
        to_anchor = changes.anchor,
        target_folders = targets.len(),
        "planned incremental refresh"
    );
    RefreshPlan::Incremental {
        targets,
        anchor: changes.anchor,
    }
}

/// Where changes made in the folder may be sent to OneDrive.
#[derive(Debug, Clone)]
pub enum WriteFolder {
    /// Full drive access (default — respects OneDrive/SharePoint permissions).
    All,
    /// Nowhere: everything is read-only.
    None,
    /// The folder at this path in OneDrive, fixed for the whole run.
    Path(String),
}

/// What the engine reports while it runs.
#[derive(Debug, Clone)]
pub enum Event {
    /// A change made in the folder reached OneDrive.
    Sent { action: &'static str, what: String },
    /// A change made in the folder was not sent.
    Refused {
        action: String,
        what: String,
        reason: String,
    },
    /// The folder was brought in line with OneDrive.
    Refreshed(bd_adapter_core::Refreshed),
    /// OneDrive could not be read or the folder could not be refreshed.
    Trouble(String),
}

pub struct Config {
    /// Holds `state.db` and `token.json`.
    pub data_dir: PathBuf,
    /// The folder shown in the file manager (empty the first time; on Linux
    /// it is a mount point and stays empty on disk).
    pub folder: PathBuf,
    pub write_folder: WriteFolder,
    /// Poll OneDrive for remote changes via Microsoft Graph push notifications
    /// (60 s safety poll when connected, 10 s fallback when disconnected).
    /// `false` when someone else keeps the database up to date and calls
    /// [`Engine::signal`] after each read.
    pub poll: bool,
    /// Windows: the icon of the folder, for example `C:\\path\\app.exe,0`.
    pub icon: String,
    pub on_event: Arc<dyn Fn(Event) + Send + Sync>,
}

/// The folder being served. Dropping it (or [`Engine::stop`]) stops serving;
/// the folder and its registration stay.
pub struct Engine {
    stop: watch::Sender<bool>,
    nudge: Arc<Notify>,
    thread: Option<std::thread::JoinHandle<()>>,
    folder: PathBuf,
    #[cfg_attr(windows, allow(dead_code))]
    started: Started,
}

impl Engine {
    /// Registers the folder if needed and starts serving it. Returns once
    /// File Explorer can use it.
    pub fn start(config: Config) -> Result<Self, String> {
        let (ready, started) = std::sync::mpsc::channel();
        let (stop, stop_rx) = watch::channel(false);
        let nudge = Arc::new(Notify::new());
        let folder = config.folder.clone();
        let nudge_in = nudge.clone();
        let thread = std::thread::Builder::new()
            .name("betterdrive-mount".into())
            .spawn(move || {
                let runtime = match bd_ffi::shared_runtime() {
                    Ok(runtime) => runtime,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                runtime.block_on(serve(config, ready, stop_rx, nudge_in));
            })
            .map_err(|e| e.to_string())?;
        match started.recv() {
            Ok(Ok(started)) => Ok(Self {
                stop,
                nudge,
                thread: Some(thread),
                folder,
                started,
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("the folder service stopped while starting".into()),
        }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The database has news from OneDrive: bring the folder in line now.
    pub fn signal(&self) {
        self.nudge.notify_one();
    }

    /// Linux: frees the disk space of the contents that are safely on
    /// OneDrive. Returns files and bytes freed.
    #[cfg(target_os = "linux")]
    pub fn free_space(&self) -> (u64, u64) {
        self.started.free_space()
    }

    /// Linux: frees the disk space of one idle, clean file at `relative` path
    /// inside the mount. Returns bytes freed.
    #[cfg(target_os = "linux")]
    pub fn free_file(&self, relative: &Path) -> u64 {
        self.started.free_file(relative)
    }

    /// Linux: returns the local sync/cache state of an item at `relative` path
    /// inside the mount without triggering any download.
    #[cfg(target_os = "linux")]
    pub fn item_status(&self, relative: &Path) -> bd_fuse::ItemStatus {
        self.started.item_status(relative)
    }

    pub fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        let _ = self.stop.send(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.halt();
    }
}

enum SendOutcome {
    Wrote(Entry),
    Conflicted { server: Entry, conflict: Entry },
    Deleted,
}

#[derive(Default)]
struct DownloadCacheEntry {
    id: String,
    path: String,
    size: u64,
    etag: Option<String>,
    remote_target: Option<(String, String)>,
}

/// Caches `(id, path, size, etag, remote_target)` for the file currently being downloaded so
/// consecutive chunks reuse metadata without re-querying `state.db`, while
/// supporting offset-zero reload, invalidation on writes/syncs, and 412 recovery.
#[derive(Default)]
struct DownloadCache {
    current: Mutex<DownloadCacheEntry>,
}

impl DownloadCache {
    fn clear(&self) {
        let mut last = self.current.lock().unwrap_or_else(|p| p.into_inner());
        *last = Default::default();
    }

    #[cfg(test)]
    fn get_or_load<F>(&self, id: &str, force_reload: bool, load: F) -> (String, u64, Option<String>)
    where
        F: FnOnce() -> (String, u64, Option<String>),
    {
        let (path, size, etag, _) = self.get_or_load_with_target(id, force_reload, || {
            let (path, size, etag) = load();
            (path, size, etag, None)
        });
        (path, size, etag)
    }

    fn get_or_load_with_target<F>(
        &self,
        id: &str,
        force_reload: bool,
        load: F,
    ) -> (String, u64, Option<String>, Option<(String, String)>)
    where
        F: FnOnce() -> (String, u64, Option<String>, Option<(String, String)>),
    {
        let mut last = self.current.lock().unwrap_or_else(|p| p.into_inner());
        if last.id != id || force_reload {
            let (path, size, etag, remote_target) = load();
            *last = DownloadCacheEntry {
                id: id.to_owned(),
                path,
                size,
                etag,
                remote_target,
            };
        }
        (
            last.path.clone(),
            last.size,
            last.etag.clone(),
            last.remote_target.clone(),
        )
    }

    fn recover_precondition_failed<FetchItem, Retry>(
        &self,
        file_id: &str,
        offset: u64,
        path: &str,
        size: u64,
        fetch_item: FetchItem,
        retry: Retry,
    ) -> (u64, Result<Vec<u8>, bd_graph::GraphError>)
    where
        FetchItem: FnOnce() -> Result<(u64, Option<String>), bd_graph::GraphError>,
        Retry: FnOnce(Option<&str>) -> Result<Vec<u8>, bd_graph::GraphError>,
    {
        if offset > 0 {
            self.clear();
            return (size, Err(bd_graph::GraphError::PreconditionFailed));
        }
        let refreshed = fetch_item()
            .ok()
            .and_then(|(fresh_size, fresh_etag)| fresh_etag.filter(|e| !e.is_empty()).map(|e| (fresh_size, e)));
        if let Some((fresh_size, fresh_etag)) = refreshed {
            {
                let mut last = self.current.lock().unwrap_or_else(|p| p.into_inner());
                let remote_target = if last.id == file_id {
                    last.remote_target.clone()
                } else {
                    None
                };
                *last = DownloadCacheEntry {
                    id: file_id.to_owned(),
                    path: path.to_owned(),
                    size: fresh_size,
                    etag: Some(fresh_etag.clone()),
                    remote_target,
                };
            }
            (fresh_size, retry(Some(fresh_etag.as_str())))
        } else {
            {
                let mut last = self.current.lock().unwrap_or_else(|p| p.into_inner());
                let remote_target = if last.id == file_id {
                    last.remote_target.clone()
                } else {
                    None
                };
                *last = DownloadCacheEntry {
                    id: file_id.to_owned(),
                    path: path.to_owned(),
                    size,
                    etag: None,
                    remote_target,
                };
            }
            (size, retry(None))
        }
    }
}

struct Drive {
    provider: Mutex<Provider>,
    graph: GraphClient,
    runtime: tokio::runtime::Handle,
    drive_id: i64,
    root_id: String,
    write_folder: WriteFolder,
    /// Identifier of the write folder when it is fixed for the run.
    fixed: Option<String>,
    data_dir: PathBuf,
    on_event: Arc<dyn Fn(Event) + Send + Sync>,
    /// The file whose content was last asked for: identifier, path, size, etag, target.
    downloading: DownloadCache,
    /// In-flight on-demand folder fetches deduplicated by `folder_id`.
    loading_folders: Arc<Mutex<HashMap<String, watch::Receiver<bool>>>>,
    /// The account's data folder, as the activity list names accounts.
    account: String,
}

impl Drive {
    fn locked(&self) -> Result<std::sync::MutexGuard<'_, Provider>, String> {
        self.provider.lock().map_err(|_| "engine unavailable".to_string())
    }

    fn scope(&self) -> write::WriteScope<'_> {
        match self.write_folder {
            WriteFolder::All => write::WriteScope::All,
            WriteFolder::None => write::WriteScope::ReadOnly,
            WriteFolder::Path(_) => match self.fixed.as_deref() {
                Some(id) => write::WriteScope::Folder(id),
                None => write::WriteScope::ReadOnly,
            },
        }
    }

    fn fail(&self, e: WriteError) -> SourceError {
        classify_write_error(e)
    }

    /// Checks a change against permissions and any configured write scope, without any network call.
    fn check(&self, op: Op) -> Result<Plan, SourceError> {
        #[cfg(windows)]
        if let Op::Delete { id, .. } | Op::Move { id, .. } = &op {
            if bd_ffi::known_folders::protected(&self.data_dir, id)
                .map_err(|e| SourceError::new("internal", e.to_string(), true))?
            {
                return Err(SourceError::new(
                    "profile_in_use",
                    "Restore this Windows folder in BetterDrive before moving or deleting it.",
                    false,
                ));
            }
        }
        let provider = self.locked().map_err(|m| SourceError::new("internal", m, true))?;
        let guard = Guard {
            store: provider.store(),
            drive: self.drive_id,
            scope: self.scope(),
        };
        guard.check(op).map_err(|e| self.fail(e))
    }

    fn clear_downloading(&self) {
        self.downloading.clear();
    }

    /// Ensures a lazily-indexed folder's direct children have been fetched from Graph
    /// and committed into SQLite before serving `children()` or `child()`.
    ///
    /// Concurrent opens of the same unloaded folder share a single Graph request without
    /// holding `self.provider` across network I/O.
    fn ensure_folder_loaded(&self, folder_id: &str) -> Result<(), String> {
        if bd_store::is_provisional_id(folder_id) {
            return Ok(());
        }
        {
            let provider = self.locked()?;
            if provider
                .store()
                .is_folder_loaded(self.drive_id, folder_id)
                .unwrap_or(true)
            {
                return Ok(());
            }
            if let Ok(Some(row)) = provider.store().remote_get(self.drive_id, folder_id) {
                if row.remote_drive_id.is_some() {
                    return Ok(());
                }
            }
        }

        struct LoadGuard {
            map: Arc<Mutex<HashMap<String, watch::Receiver<bool>>>>,
            key: String,
            tx: Option<watch::Sender<bool>>,
        }
        impl Drop for LoadGuard {
            fn drop(&mut self) {
                if let Ok(mut map) = self.map.lock() {
                    map.remove(&self.key);
                }
                if let Some(tx) = self.tx.take() {
                    let _ = tx.send(true);
                }
            }
        }

        loop {
            let existing_rx = {
                let mut map = self
                    .loading_folders
                    .lock()
                    .map_err(|_| "engine unavailable".to_string())?;
                if let Some(rx) = map.get(folder_id) {
                    Some(rx.clone())
                } else {
                    let (tx, rx) = watch::channel(false);
                    map.insert(folder_id.to_owned(), rx);
                    let _guard = LoadGuard {
                        map: self.loading_folders.clone(),
                        key: folder_id.to_owned(),
                        tx: Some(tx),
                    };
                    drop(map);
                    match self.runtime.block_on(self.graph.list_all_children(folder_id)) {
                        Ok(children) => {
                            let mut provider = self.locked()?;
                            provider
                                .store_mut()
                                .apply_folder_children(self.drive_id, folder_id, &children, true)
                                .map_err(|e| e.to_string())?;
                            return Ok(());
                        }
                        Err(bd_graph::GraphError::NotFound) => {
                            if let Ok(provider) = self.locked() {
                                let _ = provider.store().mark_folder_loaded(self.drive_id, folder_id);
                            }
                            return Ok(());
                        }
                        Err(e) => return Err(e.to_string()),
                    }
                }
            };
            if let Some(mut rx) = existing_rx {
                self.runtime.block_on(async {
                    while !*rx.borrow() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                });
                let provider = self.locked()?;
                if provider
                    .store()
                    .is_folder_loaded(self.drive_id, folder_id)
                    .unwrap_or(true)
                {
                    return Ok(());
                }
            }
        }
    }

    /// Path, size, eTag, and optional cross-drive target of a file being downloaded.
    /// Its pieces are asked one by one: the answer is kept for the next piece, and
    /// reloaded on offset zero or after cache invalidation.
    fn file(&self, id: &str, force_reload: bool) -> (String, u64, Option<String>, Option<(String, String)>) {
        self.downloading.get_or_load_with_target(id, force_reload, || {
            let (size, etag, remote_target) = self
                .locked()
                .ok()
                .and_then(|p| p.store().remote_get(self.drive_id, id).ok().flatten())
                .map_or((0, None, None), |row| {
                    let is_file_shortcut = row.mount_id.is_none() && row.remote_drive_id.is_some();
                    (
                        row.size,
                        if is_file_shortcut { None } else { row.etag },
                        row.remote_drive_id.zip(row.remote_item_id),
                    )
                });
            (self.path_of(id), size, etag, remote_target)
        })
    }

    /// The path of an item in OneDrive, for the person to read.
    fn path_of(&self, id: &str) -> String {
        let path = self
            .locked()
            .ok()
            .and_then(|p| p.store().effective_path_of(self.drive_id, id).ok().flatten());
        path.unwrap_or_else(|| id.to_owned())
    }

    fn path_in(&self, parent: &str, name: &str) -> String {
        if parent == self.root_id {
            return name.to_owned();
        }
        format!("{}/{name}", self.path_of(parent))
    }

    /// What a change is, in the words of the activity list: kind, path,
    /// size, and the file whose bytes are sent.
    fn describe(&self, op: &Op) -> (bd_activity::Kind, String, u64, String) {
        use bd_activity::Kind;
        let size = |src: &Path| std::fs::metadata(src).map_or(0, |m| m.len());
        let key = |src: &Path| src.to_string_lossy().into_owned();
        match op {
            Op::CreateFolder { parent, name } => (Kind::CreateFolder, self.path_in(parent, name), 0, String::new()),
            Op::CreateFile { parent, name, src } => (Kind::Upload, self.path_in(parent, name), size(src), key(src)),
            Op::Replace { id, src, .. } => (Kind::Upload, self.path_of(id), size(src), key(src)),
            Op::Move { parent, name, .. } => (Kind::Move, self.path_in(parent, name), 0, String::new()),
            Op::Delete { id, .. } => (Kind::Delete, self.path_of(id), 0, String::new()),
        }
    }

    /// Checks, sends to OneDrive, records what OneDrive did.
    /// Structural mutations (`CreateFolder`, `Move`, `Delete`) are durably queued
    /// in `pending_ops` when sync is paused, when referencing a provisional ID or
    /// pending item, or when a transient Graph/network error occurs.
    fn send(&self, mut op: Op) -> Result<SendOutcome, SourceError> {
        let started = Instant::now();
        let paused = bd_ffi::prefs::sync(&self.data_dir).paused;
        let structural = op.is_structural();
        if paused && !structural {
            tracing::debug!(
                target: "bd::mount",
                drive_id = self.drive_id,
                "Drive::send deferred because sync is paused"
            );
            return Err(SourceError::new("network", "sync is paused", true));
        }
        // Resolve any already-remapped provisional IDs before guard checks or Graph calls.
        if let Ok(provider) = self.locked() {
            let _ = op.resolve_ids(provider.store(), self.drive_id);
        }
        if !structural {
            let waits_for_provisional = match &op {
                Op::CreateFile { parent, .. } => bd_store::is_provisional_id(parent),
                Op::Replace { id, .. } => bd_store::is_provisional_id(id),
                _ => false,
            };
            if waits_for_provisional {
                tracing::debug!(
                    target: "bd::mount",
                    drive_id = self.drive_id,
                    "Drive::send waiting for provisional parent/item"
                );
                return Err(SourceError::new("network", "parent folder pending sync", true));
            }
        }
        let (kind, what, total, key) = self.describe(&op);
        let reactive_perm_target = match &op {
            Op::CreateFolder { parent, .. } | Op::CreateFile { parent, .. } => {
                Some((parent.clone(), bd_model::ItemPermissions::ADD))
            }
            Op::Replace { id, .. } => Some((id.clone(), bd_model::ItemPermissions::EDIT)),
            Op::Delete { id, .. } => Some((id.clone(), bd_model::ItemPermissions::DELETE)),
            Op::Move { id, parent, .. } => {
                let same_parent = self
                    .locked()
                    .ok()
                    .and_then(|p| p.store().effective_get(self.drive_id, id).ok().flatten())
                    .is_some_and(|r| r.parent_id.as_deref() == Some(parent.as_str()));
                same_parent.then(|| (id.clone(), bd_model::ItemPermissions::EDIT))
            }
        };
        let apply_reactive_error = |e: &WriteError| {
            if matches!(e, WriteError::AccessDenied(_)) {
                if let (Some((target, bit)), Ok(provider)) = (&reactive_perm_target, self.locked()) {
                    let _ = provider.store().remote_clear_perm_bit(self.drive_id, target, *bit);
                    if let Ok(Some(row)) = provider.store().remote_get(self.drive_id, target) {
                        if let Some(mid) = row.mount_id {
                            let _ = provider.store().mark_mount_read_only(self.drive_id, mid);
                        } else if let Ok(Some(m)) = provider.store().get_mount_by_anchor(self.drive_id, target) {
                            let _ = provider.store().mark_mount_read_only(self.drive_id, m.mount_id);
                        }
                    }
                }
            }
            // Note: do NOT persist transient HTTP 423 / `resourceLocked` errors into
            // `CHECKED_OUT_OTHER` — open-file locks release on OneDrive without a delta
            // unlock event, so caching them locally permanently blocks subsequent retries.
        };
        let recorded = if structural {
            let plan = self.check(op)?;
            let must_queue = if paused {
                true
            } else {
                let provider = self.locked().map_err(|m| SourceError::new("internal", m, true))?;
                bd_ffi::outbox::must_queue_structural(provider.store(), self.drive_id, plan.op())
                    .map_err(|e| SourceError::new("internal", e.to_string(), true))?
            };
            if must_queue {
                let provider = self.locked().map_err(|m| SourceError::new("internal", m, true))?;
                let queued = bd_ffi::outbox::enqueue_structural(provider.store(), self.drive_id, &plan)
                    .map_err(|e| self.fail(e))?;
                tracing::debug!(
                    target: "bd::mount",
                    drive_id = self.drive_id,
                    kind = ?kind,
                    paused,
                    duration_ms = started.elapsed().as_millis() as u64,
                    "queued structural op in outbox"
                );
                return match queued {
                    Some(item) => {
                        let entry = provider
                            .item(&item.id)
                            .map_err(|e| SourceError::new("internal", e.to_string(), true))?
                            .map(|item| {
                                let writable = Some(self.item_writable(provider.store(), &item));
                                entry_of(item, writable)
                            })
                            .ok_or_else(|| SourceError::new("internal", "the item is not visible", true))?;
                        Ok(SendOutcome::Wrote(entry))
                    }
                    None => Ok(SendOutcome::Deleted),
                };
            }
            let fallback_op = plan.op().clone();
            let doing = bd_activity::begin(&self.account, kind, &what, total).keyed(&key);
            let done = match self.runtime.block_on(plan.run(&mut self.graph.clone())) {
                Ok(done) => {
                    doing.done();
                    done
                }
                Err(e) => {
                    if write::is_transient_write_error(&e) {
                        tracing::info!(
                            target: "bd::mount",
                            drive_id = self.drive_id,
                            kind = ?kind,
                            err = %e,
                            "transient write failed; queuing structural op in outbox"
                        );
                        let provider = self.locked().map_err(|m| SourceError::new("internal", m, true))?;
                        let guard = Guard {
                            store: provider.store(),
                            drive: self.drive_id,
                            scope: self.scope(),
                        };
                        let fb_plan = guard.check(fallback_op).map_err(|e| self.fail(e))?;
                        let queued = bd_ffi::outbox::enqueue_structural(provider.store(), self.drive_id, &fb_plan)
                            .map_err(|e| self.fail(e))?;
                        doing.done();
                        return match queued {
                            Some(item) => {
                                let entry = provider
                                    .item(&item.id)
                                    .map_err(|e| SourceError::new("internal", e.to_string(), true))?
                                    .map(|item| {
                                        let writable = Some(self.item_writable(provider.store(), &item));
                                        entry_of(item, writable)
                                    })
                                    .ok_or_else(|| SourceError::new("internal", "the item is not visible", true))?;
                                Ok(SendOutcome::Wrote(entry))
                            }
                            None => Ok(SendOutcome::Deleted),
                        };
                    }
                    apply_reactive_error(&e);
                    let err = self.fail(e);
                    tracing::warn!(
                        target: "bd::mount",
                        drive_id = self.drive_id,
                        kind = ?kind,
                        code = err.code,
                        passing = err.passing,
                        duration_ms = started.elapsed().as_millis() as u64,
                        err = %err.message,
                        "structural Drive::send failed"
                    );
                    doing.failed(&err.message);
                    return Err(err);
                }
            };
            let provider = self.locked().map_err(|m| SourceError::new("internal", m, true))?;
            let guard = Guard {
                store: provider.store(),
                drive: self.drive_id,
                scope: self.scope(),
            };
            let duration_ms = started.elapsed().as_millis() as u64;
            if duration_ms >= 500 {
                tracing::warn!(target: "bd::mount", drive_id = self.drive_id, kind = ?kind, duration_ms, "slow structural Drive::send");
            } else {
                tracing::debug!(target: "bd::mount", drive_id = self.drive_id, kind = ?kind, duration_ms, "structural Drive::send completed");
            }
            guard.record(done).map_err(|e| self.fail(e))?
        } else {
            struct DriveGuard<'a>(&'a Drive);
            impl bd_ffi::write::GuardAccess for DriveGuard<'_> {
                fn with_guard<T>(
                    &mut self,
                    f: impl FnOnce(&Guard<'_>) -> Result<T, WriteError>,
                ) -> Result<T, WriteError> {
                    let provider = self.0.locked().map_err(WriteError::NotSignedIn)?;
                    let guard = Guard {
                        store: provider.store(),
                        drive: self.0.drive_id,
                        scope: self.0.scope(),
                    };
                    f(&guard)
                }
            }
            let mut graph = self.graph.clone();
            let conflict_label = bd_model::names::computer_name();
            let mut access = DriveGuard(self);
            let mut doing = None;
            let result = self.runtime.block_on(bd_ffi::write::execute(
                &mut access,
                &mut graph,
                op,
                &conflict_label,
                || {
                    doing = Some(bd_activity::begin(&self.account, kind, &what, total).keyed(&key));
                },
            ));
            match result {
                Ok(recorded) => {
                    if let Some(t) = doing {
                        t.done();
                    }
                    let duration_ms = started.elapsed().as_millis() as u64;
                    if duration_ms >= 500 {
                        tracing::warn!(target: "bd::mount", drive_id = self.drive_id, kind = ?kind, duration_ms, "slow file Drive::send");
                    } else {
                        tracing::debug!(target: "bd::mount", drive_id = self.drive_id, kind = ?kind, duration_ms, "file Drive::send completed");
                    }
                    recorded
                }
                Err(e) => {
                    apply_reactive_error(&e);
                    let err = self.fail(e);
                    tracing::warn!(
                        target: "bd::mount",
                        drive_id = self.drive_id,
                        kind = ?kind,
                        code = err.code,
                        passing = err.passing,
                        duration_ms = started.elapsed().as_millis() as u64,
                        err = %err.message,
                        "file Drive::send failed"
                    );
                    if let Some(t) = doing {
                        t.failed(&err.message);
                    }
                    return Err(err);
                }
            }
        };
        self.clear_downloading();
        let provider = self.locked().map_err(|m| SourceError::new("internal", m, true))?;
        let make_entry = |item: bd_provider::Item| {
            let writable = Some(self.item_writable(provider.store(), &item));
            entry_of(item, writable)
        };
        match recorded {
            bd_ffi::write::Recorded::Wrote(item) => {
                let entry = provider
                    .item(&item.id)
                    .map_err(|e| SourceError::new("internal", e.to_string(), true))?
                    .map(make_entry)
                    .ok_or_else(|| SourceError::new("internal", "the item is not visible", true))?;
                Ok(SendOutcome::Wrote(entry))
            }
            bd_ffi::write::Recorded::Conflicted { server, conflict } => {
                bd_activity::log_info(
                    "sync",
                    &self.account,
                    format!("Saved conflict copy “{}” alongside “{}”", conflict.name, server.name),
                );
                let server_entry = provider
                    .item(&server.id)
                    .map_err(|e| SourceError::new("internal", e.to_string(), true))?
                    .map(make_entry)
                    .ok_or_else(|| SourceError::new("internal", "the server item is not visible", true))?;
                let conflict_entry = provider
                    .item(&conflict.id)
                    .map_err(|e| SourceError::new("internal", e.to_string(), true))?
                    .map(make_entry)
                    .ok_or_else(|| SourceError::new("internal", "the conflict copy is not visible", true))?;
                Ok(SendOutcome::Conflicted {
                    server: server_entry,
                    conflict: conflict_entry,
                })
            }
            bd_ffi::write::Recorded::Deleted => Ok(SendOutcome::Deleted),
        }
    }

    fn item_writable(&self, store: &Store, item: &bd_provider::Item) -> bool {
        match self.scope() {
            write::WriteScope::All => {
                if item.is_folder {
                    item.perms.can_add()
                } else {
                    item.perms.can_edit()
                }
            }
            write::WriteScope::ReadOnly => false,
            write::WriteScope::Folder(scope_id) => {
                if item.is_folder {
                    item.perms.can_add() && is_in_scope(store, self.drive_id, &item.id, scope_id)
                } else {
                    item.perms.can_edit()
                        && item
                            .parent_id
                            .as_deref()
                            .is_some_and(|parent| is_in_scope(store, self.drive_id, parent, scope_id))
                }
            }
        }
    }

    fn write(&self, action: &'static str, op: Op) -> Result<Entry, SourceError> {
        let SendOutcome::Wrote(entry) = self.send(op)? else {
            return Err(SourceError::new("internal", "the item is not visible", true));
        };
        (self.on_event)(Event::Sent {
            action,
            what: entry.name.clone(),
        });
        Ok(entry)
    }

    fn name_of(&self, id: &str) -> String {
        let name = self
            .locked()
            .ok()
            .and_then(|p| p.item(id).ok().flatten())
            .map(|item| item.name);
        name.unwrap_or_else(|| id.to_owned())
    }
}

impl Source for Drive {
    #[cfg(windows)]
    fn protected_root_folders(&self) -> Result<Vec<(String, String)>, String> {
        let records = bd_ffi::known_folders::read(&self.data_dir).map_err(|e| e.to_string())?;
        Ok(records
            .into_iter()
            .filter(|r| r.belongs_to(&self.data_dir))
            .filter_map(|r| Some((r.target.file_name()?.to_str()?.to_owned(), r.remote_id)))
            .collect())
    }

    fn root_entry(&self) -> Option<Entry> {
        let provider = self.locked().ok()?;
        let item = provider.root().ok()?;
        let writable = match self.scope() {
            write::WriteScope::All => item.perms.can_add(),
            write::WriteScope::ReadOnly => false,
            write::WriteScope::Folder(scope_id) => item.perms.can_add() && item.id == scope_id,
        };
        Some(entry_of(item, Some(writable)))
    }

    fn children(&self, folder_id: &str) -> Result<Vec<Entry>, String> {
        self.ensure_folder_loaded(folder_id)?;
        let provider = self.locked()?;
        let scope = self.scope();
        let parent_in_scope = match scope {
            write::WriteScope::All => true,
            write::WriteScope::ReadOnly => false,
            write::WriteScope::Folder(scope_id) => is_in_scope(provider.store(), self.drive_id, folder_id, scope_id),
        };
        let prefs = bd_ffi::prefs::current();
        if !prefs.hidden_folders.is_empty() && is_hidden_or_descendant(&provider, self.drive_id, folder_id, &prefs) {
            return Ok(Vec::new());
        }
        let mut entries = Vec::new();
        let mut cursor = None;
        loop {
            let page = provider.children(folder_id, cursor, PAGE).map_err(|e| e.to_string())?;
            entries.extend(page.items.into_iter().filter_map(|item| {
                if item.is_folder && prefs.hides(&item.id) {
                    return None;
                }
                let writable = match scope {
                    write::WriteScope::All => {
                        if item.is_folder {
                            item.perms.can_add()
                        } else {
                            item.perms.can_edit()
                        }
                    }
                    write::WriteScope::ReadOnly => false,
                    write::WriteScope::Folder(scope_id) => {
                        if item.is_folder {
                            item.perms.can_add() && (parent_in_scope || item.id == scope_id)
                        } else {
                            item.perms.can_edit() && parent_in_scope
                        }
                    }
                };
                Some(entry_of(item, Some(writable)))
            }));
            match page.next {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    fn child(&self, folder_id: &str, name: &str) -> Result<Option<Entry>, String> {
        self.ensure_folder_loaded(folder_id)?;
        let provider = self.locked()?;
        let is_root = folder_id == self.root_id;
        let prefs = is_root.then(bd_ffi::prefs::current);
        let is_hidden_root_folder =
            |item: &bd_provider::Item| prefs.as_ref().is_some_and(|p| item.is_folder && p.hides(&item.id));
        if let Some(item) = provider.child(folder_id, name).map_err(|e| e.to_string())? {
            if is_hidden_root_folder(&item) {
                return Ok(None);
            }
            let writable = self.item_writable(provider.store(), &item);
            return Ok(Some(entry_of(item, Some(writable))));
        }
        if name.is_ascii() {
            return Ok(None);
        }
        // SQLite's `COLLATE NOCASE` folds ASCII only; fall back to a full
        // Unicode case-folded scan only when a non-ASCII lookup misses.
        let wanted = name.to_lowercase();
        let mut cursor = None;
        loop {
            let page = provider.children(folder_id, cursor, PAGE).map_err(|e| e.to_string())?;
            if let Some(item) = page
                .items
                .into_iter()
                .find(|item| !is_hidden_root_folder(item) && item.name.to_lowercase() == wanted)
            {
                let writable = self.item_writable(provider.store(), &item);
                return Ok(Some(entry_of(item, Some(writable))));
            }
            match page.next {
                Some(next) => cursor = Some(next),
                None => return Ok(None),
            }
        }
    }

    fn read(&self, file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
        // Called from one of Windows'/FUSE's threads, never from the runtime's.
        if len == 0 {
            return Ok(Vec::new());
        }
        let (what, size, etag, remote_target) = self.file(file_id, offset == 0);
        let (graph, target_id) = match &remote_target {
            Some((rd, ri)) => (self.graph.clone().for_drive(rd.clone()), ri.as_str()),
            None => (self.graph.clone(), file_id),
        };
        let (size, result) = if len > bd_adapter_core::CHUNK {
            let slices: Vec<(u64, u64)> = bd_adapter_core::chunks(offset, offset.saturating_add(len)).collect();
            let join_parts = |parts: Vec<Vec<u8>>| {
                let mut out = Vec::with_capacity(parts.iter().map(Vec::len).sum());
                for part in parts {
                    out.extend_from_slice(&part);
                }
                out
            };
            let first = self
                .runtime
                .block_on(graph.download_ranges_matching(
                    target_id,
                    &slices,
                    etag.as_deref(),
                    bd_graph::DOWNLOAD_PIPELINE_CONCURRENCY,
                ))
                .map(join_parts);
            match first {
                Err(bd_graph::GraphError::PreconditionFailed) => self.downloading.recover_precondition_failed(
                    file_id,
                    offset,
                    &what,
                    size,
                    || {
                        self.runtime
                            .block_on(graph.get_item(target_id))
                            .map(|item| (item.size, item.etag))
                    },
                    |fresh_etag| {
                        self.runtime
                            .block_on(graph.download_ranges_matching(
                                target_id,
                                &slices,
                                fresh_etag,
                                bd_graph::DOWNLOAD_PIPELINE_CONCURRENCY,
                            ))
                            .map(join_parts)
                    },
                ),
                other => (size, other),
            }
        } else {
            let first = self
                .runtime
                .block_on(graph.download_range_matching(target_id, offset, len, etag.as_deref()));
            // If SharePoint bumped the eTag right after creation or an Office AutoSave
            // before our next delta poll, a fresh read starting at offset 0 refreshes
            // the live eTag (or falls back to an unconditional read if unavailable);
            // cross-version splicing protection remains active at offset > 0.
            match first {
                Err(bd_graph::GraphError::PreconditionFailed) => self.downloading.recover_precondition_failed(
                    file_id,
                    offset,
                    &what,
                    size,
                    || {
                        self.runtime
                            .block_on(graph.get_item(target_id))
                            .map(|item| (item.size, item.etag))
                    },
                    |fresh_etag| match fresh_etag {
                        Some(etag) => {
                            self.runtime
                                .block_on(graph.download_range_matching(target_id, offset, len, Some(etag)))
                        }
                        None => self.runtime.block_on(graph.download_range(target_id, offset, len)),
                    },
                ),
                other => (size, other),
            }
        };
        match result {
            Ok(bytes) => {
                bd_activity::downloaded(&self.account, file_id, &what, bytes.len() as u64, size);
                Ok(bytes)
            }
            Err(e) => {
                let reason = e.to_string();
                bd_activity::note(
                    &self.account,
                    bd_activity::Kind::Download,
                    &what,
                    bd_activity::Outcome::Failed,
                    0,
                    &reason,
                );
                Err(reason)
            }
        }
    }

    fn read_chunks(
        &self,
        file_id: &str,
        start: u64,
        end: u64,
        on_chunk: &mut dyn FnMut(u64, Vec<u8>) -> Result<(), String>,
    ) -> Result<(), String> {
        let mut iter = bd_adapter_core::chunks(start, end);
        let Some((first_offset, first_len)) = iter.next() else {
            return Ok(());
        };
        // Fast-path single-chunk reads without spawning pipeline tasks.
        let Some(second) = iter.next() else {
            let bytes = self.read(file_id, first_offset, first_len)?;
            return on_chunk(first_offset, bytes);
        };

        let (what, size, etag, remote_target) = self.file(file_id, first_offset == 0);
        let (graph, target_id) = match &remote_target {
            Some((rd, ri)) => (self.graph.clone().for_drive(rd.clone()), ri.as_str()),
            None => (self.graph.clone(), file_id),
        };
        let mut remaining = std::collections::VecDeque::new();
        remaining.push_back((first_offset, first_len));
        remaining.push_back(second);
        remaining.extend(iter);

        // Prime the cached download URL with the first chunk before pipelining
        // the rest, so all concurrent chunk fetches share the cached URL and
        // preserve offset-0 PreconditionFailed retry semantics.
        let (o0, l0) = remaining.pop_front().unwrap();
        let (size, first_bytes, active_etag) = {
            let first = self
                .runtime
                .block_on(graph.download_range_matching(target_id, o0, l0, etag.as_deref()));
            let mut refreshed_etag = etag.clone();
            let (size, res) = match first {
                Err(bd_graph::GraphError::PreconditionFailed) => self.downloading.recover_precondition_failed(
                    file_id,
                    o0,
                    &what,
                    size,
                    || {
                        self.runtime
                            .block_on(graph.get_item(target_id))
                            .map(|item| (item.size, item.etag))
                    },
                    |fresh_etag| {
                        refreshed_etag = fresh_etag.map(str::to_owned);
                        match fresh_etag {
                            Some(e) => self
                                .runtime
                                .block_on(graph.download_range_matching(target_id, o0, l0, Some(e))),
                            None => self.runtime.block_on(graph.download_range(target_id, o0, l0)),
                        }
                    },
                ),
                other => (size, other),
            };
            match res {
                Ok(bytes) => (size, bytes, refreshed_etag),
                Err(e) => {
                    let reason = e.to_string();
                    bd_activity::note(
                        &self.account,
                        bd_activity::Kind::Download,
                        &what,
                        bd_activity::Outcome::Failed,
                        0,
                        &reason,
                    );
                    return Err(reason);
                }
            }
        };
        bd_activity::downloaded(&self.account, file_id, &what, first_bytes.len() as u64, size);
        on_chunk(o0, first_bytes)?;

        let window = bd_graph::DOWNLOAD_PIPELINE_CONCURRENCY.max(1);
        let mut in_flight: std::collections::VecDeque<(u64, tokio::task::JoinHandle<bd_graph::Result<Vec<u8>>>)> =
            std::collections::VecDeque::with_capacity(window);

        let spawn_one = |offset: u64, len: u64| {
            let graph = graph.clone();
            let id = target_id.to_owned();
            let etag = active_etag.clone();
            let handle = self
                .runtime
                .spawn(async move { graph.download_range_matching(&id, offset, len, etag.as_deref()).await });
            (offset, handle)
        };

        while in_flight.len() < window {
            let Some((offset, len)) = remaining.pop_front() else {
                break;
            };
            in_flight.push_back(spawn_one(offset, len));
        }

        while let Some((offset, handle)) = in_flight.pop_front() {
            if let Some((next_offset, next_len)) = remaining.pop_front() {
                in_flight.push_back(spawn_one(next_offset, next_len));
            }
            let fetched = self.runtime.block_on(handle);
            let bytes = match fetched {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(e)) => {
                    for (_, h) in in_flight {
                        h.abort();
                    }
                    let reason = e.to_string();
                    bd_activity::note(
                        &self.account,
                        bd_activity::Kind::Download,
                        &what,
                        bd_activity::Outcome::Failed,
                        0,
                        &reason,
                    );
                    return Err(reason);
                }
                Err(e) => {
                    for (_, h) in in_flight {
                        h.abort();
                    }
                    return Err(format!("download task failed: {e}"));
                }
            };
            bd_activity::downloaded(&self.account, file_id, &what, bytes.len() as u64, size);
            if let Err(e) = on_chunk(offset, bytes) {
                for (_, h) in in_flight {
                    h.abort();
                }
                return Err(e);
            }
        }
        Ok(())
    }

    fn check_delete(&self, id: &str) -> Result<(), SourceError> {
        self.check(Op::Delete {
            id: id.to_owned(),
            base: None,
            recursive: true,
        })
        .map(|_| ())
    }

    fn delete(&self, id: &str) -> Result<(), SourceError> {
        let what = self.name_of(id);
        match self.send(Op::Delete {
            id: id.to_owned(),
            base: None,
            recursive: true,
        }) {
            Ok(_) => {
                (self.on_event)(Event::Sent { action: "delete", what });
                Ok(())
            }
            // Already deleted on OneDrive (e.g. its parent folder was just deleted recursively).
            Err(e) if e.code == "not_found" => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn check_move(&self, id: &str, parent_id: &str, name: &str) -> Result<(), SourceError> {
        self.check(Op::Move {
            id: id.to_owned(),
            parent: parent_id.to_owned(),
            name: name.to_owned(),
            base: None,
        })
        .map(|_| ())
    }

    fn move_item(&self, id: &str, parent_id: &str, name: &str) -> Result<(), SourceError> {
        self.send(Op::Move {
            id: id.to_owned(),
            parent: parent_id.to_owned(),
            name: name.to_owned(),
            base: None,
        })?;
        (self.on_event)(Event::Sent {
            action: "move",
            what: name.to_owned(),
        });
        Ok(())
    }

    fn create_folder(&self, parent_id: &str, name: &str) -> Result<Entry, SourceError> {
        self.write(
            "create_folder",
            Op::CreateFolder {
                parent: parent_id.to_owned(),
                name: name.to_owned(),
            },
        )
    }

    fn create_file(&self, parent_id: &str, name: &str, content: &Path) -> Result<Entry, SourceError> {
        let op = Op::CreateFile {
            parent: parent_id.to_owned(),
            name: name.to_owned(),
            src: content.to_owned(),
        };
        self.write("create_file", op)
    }

    fn replace(&self, id: &str, version: &str, content: &Path) -> Result<ReplaceOutcome, SourceError> {
        // Require the version the local folder was based on to still match OneDrive
        // so concurrent remote edits are never silently overwritten; conflicts are
        // resolved in the shared engine by uploading a conflict copy.
        let op = Op::Replace {
            id: id.to_owned(),
            src: content.to_owned(),
            base: (!version.is_empty()).then(|| version.to_owned()),
        };
        match self.send(op)? {
            SendOutcome::Wrote(entry) => {
                (self.on_event)(Event::Sent {
                    action: "replace",
                    what: entry.name.clone(),
                });
                Ok(ReplaceOutcome::Replaced(entry))
            }
            SendOutcome::Conflicted { server, conflict } => {
                (self.on_event)(Event::Sent {
                    action: "conflict",
                    what: conflict.name.clone(),
                });
                Ok(ReplaceOutcome::Conflicted { server, conflict })
            }
            SendOutcome::Deleted => Err(SourceError::new("internal", "the item is not visible", true)),
        }
    }

    fn check_create(&self, parent_id: &str, name: &str) -> Result<(), SourceError> {
        self.check(Op::CreateFolder {
            parent: parent_id.to_owned(),
            name: name.to_owned(),
        })
        .map(|_| ())
    }

    fn check_replace(&self, id: &str) -> Result<(), SourceError> {
        let op = Op::Replace {
            id: id.to_owned(),
            src: PathBuf::new(),
            base: None,
        };
        self.check(op).map(|_| ())
    }

    fn stays_local(&self, name: &str) -> bool {
        bd_ffi::write::stays_local(name)
    }

    fn stays_local_in(&self, parent_id: &str, name: &str) -> bool {
        if bd_ffi::write::stays_local(name) {
            return true;
        }
        if bd_ffi::prefs::current().exclude_paths.is_empty() {
            return false;
        }
        let Ok(provider) = self.locked() else {
            return false;
        };
        let parent_path = provider
            .store()
            .path_of(self.drive_id, parent_id)
            .ok()
            .flatten()
            .unwrap_or_default();
        let rel_path = if parent_path.is_empty() {
            name.to_owned()
        } else {
            format!("{parent_path}/{name}")
        };
        bd_ffi::write::stays_local_path(&rel_path)
    }

    fn refused(&self, action: &str, what: &str, err: &SourceError) {
        let code = if err.code.is_empty() { "internal" } else { err.code };
        let reason = err.message.as_str();
        // System and temporary files do not deserve an alert.
        if code != "ignored" {
            let kind = match action {
                "delete" => bd_activity::Kind::Delete,
                "move" | "rename" => bd_activity::Kind::Move,
                "create_folder" => bd_activity::Kind::CreateFolder,
                _ => bd_activity::Kind::Upload,
            };
            // Changes that only wait (no network, local file changed…) were already told as failed.
            if !is_passing_code(code) {
                bd_activity::note(&self.account, kind, what, bd_activity::Outcome::Refused, 0, reason);
            }
            bd_ffi::append_refusal(&self.data_dir.join(bd_ffi::REFUSALS_FILE), action, what, code, reason);
        }
        (self.on_event)(Event::Refused {
            action: action.to_owned(),
            what: what.to_owned(),
            reason: err.message.clone(),
        });
    }
}

/// Returns `true` if `id` equals `scope_id` or is a descendant of `scope_id`
/// with no deleted or OneNote-package ancestors along the path.
fn is_in_scope(store: &Store, drive_id: i64, id: &str, scope_id: &str) -> bool {
    let mut cur = id.to_owned();
    for _ in 0..4096 {
        let Ok(Some(row)) = store.effective_get(drive_id, &cur) else {
            return false;
        };
        if row.deleted || row.package {
            return false;
        }
        if row.id == scope_id {
            return true;
        }
        match row.parent_id {
            Some(parent) => cur = parent,
            None => return false,
        }
    }
    false
}

fn is_hidden_or_descendant(provider: &Provider, drive: i64, id: &str, prefs: &bd_ffi::prefs::Prefs) -> bool {
    let mut cur = id.to_owned();
    for _ in 0..4096 {
        if prefs.hides(&cur) {
            return true;
        }
        match provider.store().remote_get(drive, &cur) {
            Ok(Some(row)) => match row.parent_id {
                Some(parent) => cur = parent,
                None => break,
            },
            _ => break,
        }
    }
    false
}

pub(crate) fn entry_of(item: bd_provider::Item, writable: Option<bool>) -> Entry {
    Entry {
        modified: item.modified.as_deref().and_then(unix_seconds),
        id: item.id,
        name: item.name,
        is_folder: item.is_folder,
        size: item.size,
        version: item.content_version,
        hash: item.hash,
        shared: item.shared,
        read_only: item.read_only || item.perms.is_read_only(item.is_folder),
        locked: item.perms.is_locked(),
        can_add: item.perms.can_add(),
        can_edit: item.perms.can_edit(),
        can_delete: item.perms.can_delete(),
        writable,
    }
}

fn unix_seconds(iso: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(iso).ok().map(|t| t.timestamp())
}

/// What tells this folder's registration from the others of the same
/// person: the account, and for a SharePoint library the library too (it is
/// read as an account that has its own folder already).
#[cfg(windows)]
fn registration_account(data_dir: &Path, account: &str) -> String {
    match bd_ffi::library::load(data_dir) {
        Some(library) => format!("{account} {}", library.list_id),
        None => account.to_owned(),
    }
}

/// How the folder is registered: one registration per signed-in account.
#[cfg(windows)]
fn presentation(account: &str, icon: &str, name: &str) -> Presentation {
    let shared_icon = icon
        .rsplit_once(',')
        .map(|(exe, _)| format!("{exe},-2"))
        .unwrap_or_else(|| r"%SystemRoot%\system32\shell32.dll,29".into());
    let readonly_icon = icon
        .rsplit_once(',')
        .map(|(exe, _)| format!("{exe},-9"))
        .unwrap_or_else(|| r"%SystemRoot%\system32\shell32.dll,47".into());
    Presentation {
        provider: "BetterDrive".into(),
        // `!` separates the parts of a registration's identity.
        account: account.replace('!', "_"),
        // What the file manager shows: the name the person gave to the folder.
        display_name: name.to_owned(),
        icon: icon.to_owned(),
        shared_icon,
        shared_label: "Shared".into(),
        readonly_icon,
        readonly_label: "Read-only".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    }
}

/// The identifier of the folder at `path` (segments separated by `/` or `\`) in OneDrive.
fn folder_at(provider: &Provider, drive_id: i64, root_id: &str, path: &str) -> Result<String, String> {
    let mut id = root_id.to_owned();
    for segment in path.split(['/', '\\']).filter(|s| !s.is_empty()) {
        let child = provider
            .store()
            .remote_child(drive_id, &id, segment)
            .map_err(|e| e.to_string())?;
        let child = child.filter(|c| c.is_folder && !c.deleted && !c.package);
        id = child
            .ok_or_else(|| format!("the folder “{path}” does not exist in OneDrive"))?
            .id;
    }
    if id == root_id {
        return Err("the write folder cannot be the whole OneDrive".into());
    }
    Ok(id)
}

/// The signed-in drive of the database: its number and the account's name.
fn signed_in(store: &Store) -> Result<(i64, String), String> {
    let drives = store.list_drives().map_err(|e| e.to_string())?;
    let drive = drives.first().ok_or("no account is signed in")?;
    Ok((drive.drive_id, drive.username.clone()))
}

struct Prepared {
    drive: Arc<Drive>,
    mounted: Mounted,
    updates: Store,
    delta: GraphClient,
    auth: Arc<Authenticator>,
    drive_id: i64,
}

/// Everything that can fail before the folder is served.
fn prepare(config: &Config, local_nudge: Arc<Notify>) -> Result<Prepared, String> {
    let db = config.data_dir.join("state.db");
    let store = Store::open(&db).map_err(|e| e.to_string())?;
    let (drive_id, account) = signed_in(&store)?;
    #[cfg(windows)]
    if let Some(record) = bd_ffi::known_folders::binding(&config.data_dir).map_err(|e| e.to_string())? {
        let id = store.drive_remote_id(drive_id).map_err(|e| e.to_string())?;
        if id.as_ref() != Some(&record.drive_id) || record.target.parent() != Some(config.folder.as_path()) {
            return Err("The drive or location differs from the one used by your Windows folders.".into());
        }
    }
    #[cfg(not(windows))]
    let _ = account;
    let provider = Provider::new(store, drive_id);
    let root = provider
        .root()
        .map_err(|_| "the OneDrive has not been read yet".to_string())?;
    let fixed = match &config.write_folder {
        WriteFolder::Path(path) => Some(folder_at(&provider, drive_id, &root.id, path)?),
        _ => None,
    };
    let policy = bd_auth::policy::EnterprisePolicy::load().map_err(|e| e.to_string())?;
    let mut auth = Authenticator::from_policy(bd_ffi::library::token_path(&config.data_dir), &policy);
    if bd_ffi::library::needs_sharepoint_scopes(&config.data_dir) {
        auth = auth.with_required_scopes(bd_ffi::SHAREPOINT_SCOPES);
    }
    let auth = Arc::new(auth);
    let graph = GraphClient::from_policy(auth.clone(), &policy).map_err(|e| e.to_string())?;
    // A SharePoint library is another drive than the account's own.
    let graph = match bd_ffi::library::load(&config.data_dir) {
        Some(library) => graph.for_drive(library.drive_id),
        None => graph,
    };
    // On Linux, `bd_fuse::mount` recovers stale `ENOTCONN` mountpoints BEFORE
    // creating the directory (calling `create_dir_all` first fails with EEXIST).
    #[cfg(windows)]
    std::fs::create_dir_all(&config.folder).map_err(|e| format!("creating {}: {e}", config.folder.display()))?;
    let drive = Arc::new(Drive {
        provider: Mutex::new(provider),
        graph: graph.clone(),
        runtime: tokio::runtime::Handle::current(),
        drive_id,
        root_id: root.id.clone(),
        write_folder: config.write_folder.clone(),
        fixed,
        data_dir: config.data_dir.clone(),
        on_event: config.on_event.clone(),
        downloading: DownloadCache::default(),
        loading_folders: Arc::new(Mutex::new(HashMap::new())),
        account: config.data_dir.to_string_lossy().into_owned(),
    });
    let wakeup: bd_adapter_core::Wakeup = Arc::new(move || local_nudge.notify_one());
    #[cfg(windows)]
    let mounted = {
        let mounted = Arc::new(
            bd_cloudfiles::mount(
                &config.folder,
                &presentation(
                    &registration_account(&config.data_dir, &account),
                    &config.icon,
                    &config
                        .folder
                        .file_name()
                        .map_or(crate::DEFAULT_FOLDER_NAME.into(), |name| name.to_string_lossy()),
                ),
                &root.id,
                drive.clone(),
                Some(wakeup),
            )
            .map_err(|e| e.to_string())?,
        );
        // Register native Microsoft Office co-authoring & AutoSave hook.
        // If an existing profile pre-dates `webUrl` caching in `account.json`,
        // fetch `drive_info()` once in the background and register right after.
        let office_dir = config.data_dir.clone();
        let office_folder = config.folder.clone();
        match bd_ffi::office_integration::windows::register_betterdrive_root(&office_dir, &office_folder) {
            Ok(true) => {}
            Ok(false) => {
                let graph_bg = graph.clone();
                tokio::spawn(async move {
                    if let Ok(info) = graph_bg.drive_info().await {
                        bd_ffi::cache_drive_metadata(&office_dir, &info);
                        let _ =
                            bd_ffi::office_integration::windows::register_betterdrive_root(&office_dir, &office_folder);
                    }
                });
            }
            Err(e) => {
                bd_activity::log_warn(
                    "folder",
                    &config.folder.display().to_string(),
                    format!("Office co-authoring registration skipped: {e}"),
                );
            }
        }
        mounted
    };
    #[cfg(target_os = "linux")]
    let mounted = {
        let options = bd_fuse::Options {
            folder: config.folder.clone(),
            data: config.data_dir.join("folder"),
            root_id: root.id.clone(),
            settle: None,
        };
        let mounted = Arc::new(bd_fuse::mount(&options, drive.clone(), Some(wakeup))?);
        // Remembered only AFTER mounting succeeds so `is_registered` never lies.
        let _ = bd_model::private_fs::write_private_atomic(
            &config.data_dir.join(FOLDER_FILE),
            config.folder.to_string_lossy().as_bytes(),
        );
        mounted
    };
    // Dedicated SQLite WAL connection for background outbox replay and (when `config.poll`
    // is true) delta polling, so `drive.provider` is never locked across network I/O.
    let updates = Store::open(&db).map_err(|e| e.to_string())?;
    Ok(Prepared {
        drive,
        mounted,
        updates,
        delta: graph,
        auth,
        drive_id,
    })
}

/// Drives local-change dispatch on immediate wakeups, exact settle deadlines,
/// and a fallback periodic tick, completely decoupled from remote polling/refresh.
async fn run_local_loop<P, F, Fut>(
    mut stop_rx: watch::Receiver<bool>,
    local_nudge: Arc<Notify>,
    fallback_tick: Duration,
    mut is_paused: P,
    mut dispatch: F,
) where
    P: FnMut() -> bool,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bd_adapter_core::Sent>,
{
    let mut ticks = tokio::time::interval(fallback_tick);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut settle_deadline: Option<tokio::time::Instant> = None;

    loop {
        if *stop_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            _ = local_nudge.notified() => {}
            _ = async {
                if let Some(deadline) = settle_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = ticks.tick() => {}
        }
        if *stop_rx.borrow() {
            break;
        }
        if is_paused() {
            settle_deadline = None;
            continue;
        }
        let sent = dispatch().await;
        settle_deadline = sent.next_ready_in.map(|d| tokio::time::Instant::now() + d);
    }
}

/// Shallow parallel top-level warm-up for lazily-bootstrapped drives.
///
/// Opens its own SQLite WAL connection and warms up to `MAX_WARMUP_FOLDERS` unloaded
/// direct children of `root_id` (depth 1) across 6 concurrent HTTP/2 streams in a few
/// seconds so opening any top-level folder is instantaneous, then stops immediately.
/// Deeper subfolders load on demand in ~200 ms when opened and stay cached forever,
/// avoiding 20-minute full-tree crawls on 800k+ item SharePoint libraries.
async fn run_background_fill_loop(
    db_path: PathBuf,
    data_dir: PathBuf,
    folder_label: String,
    graph: GraphClient,
    drive_id: i64,
    root_id: String,
    mut stop_rx: watch::Receiver<bool>,
) {
    const FILL_BATCH_SIZE: usize = 32;
    const FILL_CONCURRENCY: usize = 6;
    const MAX_WARMUP_FOLDERS: u64 = 200;

    let mut store = match Store::open(&db_path) {
        Ok(s) => s,
        Err(e) => {
            bd_activity::log_warn(
                "sync",
                &folder_label,
                format!("Background top-level warm-up skipped (database open failed): {e}"),
            );
            return;
        }
    };
    let initial_unloaded = store.unloaded_child_folder_count(drive_id, &root_id).unwrap_or(0);
    if initial_unloaded == 0 {
        return;
    }

    let stop_flag = Arc::new(AtomicBool::new(*stop_rx.borrow()));
    let stop_flag_watch = stop_flag.clone();
    let mut stop_rx_watch = stop_rx.clone();
    let stop_watcher = tokio::spawn(async move {
        while !*stop_rx_watch.borrow() {
            if stop_rx_watch.changed().await.is_err() {
                break;
            }
        }
        stop_flag_watch.store(true, Ordering::Relaxed);
    });

    let target_folders = initial_unloaded.min(MAX_WARMUP_FOLDERS);
    let account = data_dir.to_string_lossy().into_owned();
    let doing = bd_activity::begin(&account, bd_activity::Kind::Read, "", target_folders);
    bd_activity::log_info(
        "sync",
        &folder_label,
        format!("Shallow top-level warm-up started ({target_folders} folder(s))"),
    );

    let mut warmed_folders = 0u64;
    let mut backoff = Duration::from_secs(10);
    let mut completed = false;

    loop {
        if *stop_rx.borrow() {
            break;
        }
        if bd_ffi::prefs::sync(&data_dir).paused {
            tokio::select! {
                _ = stop_rx.changed() => {}
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            continue;
        }
        let budget = (target_folders.saturating_sub(warmed_folders) as usize).min(FILL_BATCH_SIZE);
        if budget == 0 {
            completed = true;
            break;
        }
        match bd_sync::fill_unloaded_children_of_batch(
            &graph,
            &mut store,
            drive_id,
            &root_id,
            budget,
            FILL_CONCURRENCY,
            Some(&stop_flag),
        )
        .await
        {
            Ok(report) => {
                backoff = Duration::from_secs(10);
                warmed_folders = warmed_folders.saturating_add(report.folders_filled);
                doing.at(warmed_folders.min(target_folders));
                if report.remaining_unloaded_folders == 0 || warmed_folders >= target_folders {
                    completed = true;
                    break;
                }
                // Brief yield so interactive on-demand Explorer opens keep priority.
                tokio::select! {
                    _ = stop_rx.changed() => {}
                    _ = tokio::time::sleep(Duration::from_millis(40)) => {}
                }
            }
            Err(bd_sync::SyncError::Cancelled) => break,
            Err(e) => {
                bd_activity::log_warn(
                    "sync",
                    &folder_label,
                    format!(
                        "Top-level warm-up paused after error (retrying in {}s): {e}",
                        backoff.as_secs()
                    ),
                );
                tokio::select! {
                    _ = stop_rx.changed() => {}
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(Duration::from_secs(60));
            }
        }
    }

    stop_watcher.abort();
    if completed {
        doing.done();
        bd_activity::log_info(
            "sync",
            &folder_label,
            format!("Top-level warm-up complete ({warmed_folders} folder(s); deeper folders load on demand)"),
        );
    }
    store.shrink_memory();
}

async fn serve(
    config: Config,
    ready: std::sync::mpsc::Sender<Result<Started, String>>,
    stop_rx: watch::Receiver<bool>,
    nudge: Arc<Notify>,
) {
    let folder_label = config
        .folder
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| config.folder.display().to_string());
    let local_nudge = Arc::new(Notify::new());
    let Prepared {
        drive,
        mounted,
        mut updates,
        mut delta,
        auth,
        drive_id,
    } = match prepare(&config, local_nudge.clone()) {
        Ok(parts) => parts,
        Err(e) => {
            bd_activity::log_error("folder", &folder_label, format!("Could not start folder engine: {e}"));
            let _ = ready.send(Err(e));
            return;
        }
    };
    bd_activity::log_info(
        "folder",
        &folder_label,
        format!("Folder engine started ({})", config.folder.display()),
    );
    #[cfg(windows)]
    let _ = ready.send(Ok(()));
    #[cfg(target_os = "linux")]
    let _ = ready.send(Ok(mounted.clone()));

    let local_data_dir = config.data_dir.clone();
    let local_mounted = mounted.clone();
    let local_stop = stop_rx.clone();
    let local_nudge_for_task = local_nudge.clone();
    let local_task = tokio::spawn(async move {
        run_local_loop(
            local_stop,
            local_nudge_for_task,
            TICK,
            || bd_ffi::prefs::sync(&local_data_dir).paused,
            || {
                let m = local_mounted.clone();
                async move {
                    tokio::task::spawn_blocking(move || m.dispatch_local_changes())
                        .await
                        .unwrap_or_default()
                }
            },
        )
        .await;
    });

    let fill_task = tokio::spawn(run_background_fill_loop(
        config.data_dir.join("state.db"),
        config.data_dir.clone(),
        folder_label.clone(),
        delta.clone(),
        drive_id,
        drive.root_id.clone(),
        stop_rx.clone(),
    ));

    let remote_mounted = mounted.clone();
    let remote_data_dir = config.data_dir.clone();
    #[cfg(windows)]
    let remote_folder = config.folder.clone();
    let remote_label = folder_label.clone();
    let remote_poll = config.poll;
    let report = config.on_event.clone();
    let mut remote_stop = stop_rx;
    let mut prefs = bd_ffi::prefs::sync(&remote_data_dir);
    #[cfg(windows)]
    let (mut refresh, mut force_refresh, mut last_reconciled_anchor) = {
        let pending_pins_exist = !crate::load_pending_pins(&remote_data_dir).is_empty();
        let initial_anchor = updates.change_anchor(drive_id).ok();
        let saved_anchor = if !pending_pins_exist {
            crate::load_reconciled_anchor(&remote_data_dir, drive_id, &remote_folder, &prefs.hidden_folders)
                .filter(|&saved| initial_anchor.is_some_and(|cur| cur >= saved))
        } else {
            None
        };
        let force_refresh = saved_anchor.is_none();
        let refresh = force_refresh || initial_anchor != saved_anchor;
        (refresh, force_refresh, saved_anchor)
    };
    #[cfg(not(windows))]
    let mut refresh = true;
    #[cfg(windows)]
    let mut skipped_retry = SkippedRetryState::new();
    #[cfg(windows)]
    let mut remote_synced = false;
    let mut ticks = tokio::time::interval(TICK);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut ticks_since_poll = POLL_EVERY_FALLBACK;
    let mut push_due = false;
    let push_handle: Option<PushHandle> = if remote_poll {
        let data_dir = remote_data_dir.clone();
        Some(PushWatcher::spawn(
            Arc::new(delta.clone()),
            Arc::new(move || bd_ffi::prefs::sync(&data_dir).paused),
            PushConfig::default(),
        ))
    } else {
        None
    };
    loop {
        if *remote_stop.borrow() {
            break;
        }
        let push_wait = async {
            match push_handle.as_ref() {
                Some(h) => h.notified().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            res = remote_stop.changed() => {
                if res.is_err() || *remote_stop.borrow() {
                    break;
                }
            }
            _ = nudge.notified() => {
                drive.clear_downloading();
                refresh = true;
            }
            _ = push_wait => {
                push_due = true;
            }
            _ = ticks.tick() => {
                ticks_since_poll = ticks_since_poll.saturating_add(1);
            }
        }
        if *remote_stop.borrow() {
            break;
        }
        let now = bd_ffi::prefs::sync(&remote_data_dir);
        let unpaused = prefs.paused && !now.paused;
        if now.hidden_folders != prefs.hidden_folders {
            crate::clear_reconciled_anchor(&remote_data_dir);
        }
        if now.hidden_folders != prefs.hidden_folders || now.paused != prefs.paused {
            refresh = true;
            #[cfg(windows)]
            {
                force_refresh = true;
            }
        }
        prefs = now;
        if unpaused {
            local_nudge.notify_one();
        }
        if prefs.paused {
            push_due = false;
            continue;
        }
        // Drain queued offline structural mutations in causal order before polling delta,
        // so newly-created offline folders get real OneDrive IDs before child uploads run.
        if updates.has_pending_ops(drive_id).unwrap_or(false) {
            let account = remote_data_dir.to_string_lossy().into_owned();
            let replay = bd_ffi::outbox::replay_due(
                &updates,
                drive_id,
                &mut delta,
                bd_ffi::outbox::ReplayContext {
                    data_dir: Some(&remote_data_dir),
                    account: Some(&account),
                },
            )
            .await;
            if replay.changed() {
                local_nudge.notify_one();
                refresh = true;
                #[cfg(windows)]
                {
                    force_refresh = true;
                }
            }
        }
        let poll_every = if push_handle.as_ref().is_some_and(|h| h.is_connected()) {
            POLL_EVERY_PUSH
        } else {
            POLL_EVERY_FALLBACK
        };
        let should_poll = remote_poll && (std::mem::take(&mut push_due) || ticks_since_poll >= poll_every);
        if should_poll {
            ticks_since_poll = 0;
            match observe_remote(&mut delta, &mut updates, drive_id, |_| {}).await {
                Ok(scan) => {
                    #[cfg(windows)]
                    {
                        remote_synced = true;
                    }
                    if scan.upserted + scan.deleted > 0 {
                        drive.clear_downloading();
                        refresh = true;
                    }
                    match bd_sync::observe_mounts(&mut delta, &mut updates, drive_id, |_| {}).await {
                        Ok(mount_scan) => {
                            if mount_scan.upserted + mount_scan.deleted > 0 {
                                drive.clear_downloading();
                                refresh = true;
                            }
                        }
                        Err(err) => {
                            tracing::warn!(target: "bd::mount", drive_id, err = %err, "observe_mounts failed");
                        }
                    }
                    if bd_ffi::library::load(&remote_data_dir).is_some() {
                        match bd_ffi::library::sync_permissions_or_schedule(
                            &remote_data_dir,
                            &auth,
                            &updates,
                            drive_id,
                            false,
                            Some(nudge.clone()),
                        )
                        .await
                        {
                            Ok(bd_ffi::library::PermsSyncOutcome::Completed { changed }) => {
                                refresh |= changed > 0;
                            }
                            Ok(_) => {}
                            Err(err) => {
                                tracing::warn!(target: "bd::mount", drive_id, err = %err, "sync_permissions_or_schedule failed");
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(target: "bd::mount", drive_id, err = %e, "observe_remote failed");
                    bd_activity::log_error("sync", &remote_label, format!("OneDrive could not be read: {e}"));
                    report(Event::Trouble(format!("OneDrive could not be read: {e}")));
                }
            }
        }
        #[cfg(windows)]
        {
            let now_inst = Instant::now();
            let skipped_due = skipped_retry.is_due(now_inst);
            let stale = remote_mounted.is_stale();
            if !refresh && !stale && !skipped_due && !force_refresh {
                continue;
            }
            let current_anchor = updates.change_anchor(drive_id).ok();
            let anchor_changed = current_anchor.is_some() && current_anchor != last_reconciled_anchor;
            // Skip redundant full folder walks when a nudge fired with no new remote changes.
            if !force_refresh && !stale && !skipped_due && !anchor_changed && current_anchor.is_some() {
                refresh = false;
                continue;
            }
            let plan = if force_refresh || stale {
                skipped_retry.clear();
                RefreshPlan::Full
            } else if refresh && anchor_changed {
                let mut plan = match (last_reconciled_anchor, current_anchor) {
                    (Some(from_anchor), Some(cur)) if cur > from_anchor => drive
                        .locked()
                        .map(|provider| plan_incremental_refresh(&provider, drive_id, &drive.root_id, from_anchor))
                        .unwrap_or(RefreshPlan::Full),
                    _ => RefreshPlan::Full,
                };
                if let RefreshPlan::Incremental { ref mut targets, .. } = plan {
                    if let Some(due_targets) = skipped_retry.take_due(now_inst) {
                        targets.extend(due_targets);
                    }
                    skipped_retry.reset_backoff();
                } else {
                    skipped_retry.clear();
                }
                plan
            } else if let Some(targets) = skipped_retry.take_due(now_inst) {
                RefreshPlan::Incremental {
                    targets,
                    anchor: last_reconciled_anchor.or(current_anchor).unwrap_or(0),
                }
            } else {
                refresh = false;
                continue;
            };
            refresh = false;
            force_refresh = false;
            // The refresh walks the folder: keep it off the async threads.
            let is_full_refresh = matches!(plan, RefreshPlan::Full);
            let target_count = match &plan {
                RefreshPlan::Incremental { targets, .. } => targets.len(),
                RefreshPlan::Full => 0,
            };
            let refresh_started = Instant::now();
            let m = remote_mounted.clone();
            let (refresh_result, reconciled_anchor) = match plan {
                RefreshPlan::Incremental { targets, anchor } => (
                    match tokio::task::spawn_blocking(move || m.refresh_folders(&targets)).await {
                        Ok(res) => res,
                        Err(e) => Err(bd_cloudfiles::Error::System(format!("refresh task failed: {e}"))),
                    },
                    Some(anchor),
                ),
                RefreshPlan::Full => (
                    match tokio::task::spawn_blocking(move || m.refresh()).await {
                        Ok(res) => res,
                        Err(e) => Err(bd_cloudfiles::Error::System(format!("refresh task failed: {e}"))),
                    },
                    current_anchor,
                ),
            };
            let refresh_ms = refresh_started.elapsed().as_millis() as u64;
            if let Ok(provider) = drive.locked() {
                provider.store().shrink_memory();
            }
            match refresh_result {
                Ok(done) => {
                    if is_full_refresh || done != Default::default() || refresh_ms >= 200 {
                        tracing::info!(
                            target: "bd::mount",
                            drive_id,
                            mode = if is_full_refresh { "full" } else { "incremental" },
                            target_folders = target_count,
                            created = done.created,
                            updated = done.updated,
                            removed = done.removed,
                            skipped = done.skipped,
                            duration_ms = refresh_ms,
                            "folder refresh complete"
                        );
                    }
                    let pending_pins = crate::load_pending_pins(&remote_data_dir);
                    if !pending_pins.is_empty() {
                        let pin_folder = remote_folder.clone();
                        let pending_for_restore = pending_pins.clone();
                        let (restored, mut remaining) = tokio::task::spawn_blocking(move || {
                            bd_cloudfiles::takeover::restore_pin_states(&pin_folder, &pending_for_restore)
                        })
                        .await
                        .unwrap_or((0, pending_pins));
                        let mut pruned = 0usize;
                        if !remaining.is_empty()
                            && is_full_refresh
                            && (remote_synced || current_anchor.is_some_and(|a| a > 0))
                        {
                            let (kept, dropped) = prune_missing_remote_pins(&drive, remaining);
                            remaining = kept;
                            pruned = dropped;
                        }
                        crate::save_pending_pins(&remote_data_dir, &remaining);
                        bd_activity::log_info(
                            "folder",
                            &remote_label,
                            format!(
                                "Restored offline pin state on {restored} item(s) after takeover ({} remaining, {pruned} pruned)",
                                remaining.len()
                            ),
                        );
                    }
                    if let Some(anchor) = reconciled_anchor.filter(|&a| a > 0) {
                        if last_reconciled_anchor != Some(anchor) {
                            last_reconciled_anchor = Some(anchor);
                            crate::save_reconciled_anchor(
                                &remote_data_dir,
                                drive_id,
                                anchor,
                                &remote_folder,
                                &prefs.hidden_folders,
                            );
                        }
                    }
                    if done.skipped > 0 {
                        let newly_skipped = remote_mounted.take_skipped_folders();
                        if !newly_skipped.is_empty() {
                            skipped_retry.record_skipped(newly_skipped, Instant::now());
                        }
                    } else {
                        skipped_retry.clear();
                    }
                    if done != Default::default() {
                        report(Event::Refreshed(done));
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        target: "bd::mount",
                        drive_id,
                        mode = if is_full_refresh { "full" } else { "incremental" },
                        duration_ms = refresh_ms,
                        err = %e,
                        "folder refresh failed"
                    );
                    bd_activity::log_error("folder", &remote_label, format!("Folder refresh failed: {e}"));
                    report(Event::Trouble(format!("the folder could not be refreshed: {e}")));
                }
            }
        }
        #[cfg(target_os = "linux")]
        if std::mem::take(&mut refresh) {
            // Folders are listed from the database: forgetting what was listed is enough.
            remote_mounted.refresh();
            if let Ok(provider) = drive.locked() {
                provider.store().shrink_memory();
            }
        }
    }
    if let Some(handle) = push_handle {
        handle.stop();
    }
    let _ = local_task.await;
    let _ = fill_task.await;
    bd_activity::log_info("folder", &folder_label, "Folder engine stopped");
    drop(remote_mounted);
    drop(mounted);
}

/// Is a folder registered with Windows for the signed-in account?
#[cfg(windows)]
pub fn is_registered(data_dir: &Path) -> bool {
    let Ok(store) = Store::open(&data_dir.join("state.db")) else {
        return false;
    };
    let Ok((_, account)) = signed_in(&store) else {
        return false;
    };
    let account = registration_account(data_dir, &account);
    bd_cloudfiles::is_registered(&presentation(&account, "", crate::DEFAULT_FOLDER_NAME)).unwrap_or(false)
}

/// Removes the folder's registration with Windows. Files already downloaded
/// become ordinary files, the others leave the folder. Nothing changes on OneDrive.
#[cfg(windows)]
pub fn unregister(data_dir: &Path) -> Result<(), String> {
    let journal = bd_ffi::known_folders::Journal::open(data_dir).map_err(|e| e.to_string())?;
    unregister_with_journal(data_dir, &journal)
}

/// Keep the same lock from before stopping the worker through unregistering
/// the sync root. The CLI and the desktop client must both honor it.
#[cfg(windows)]
pub fn unregister_with_journal(data_dir: &Path, journal: &bd_ffi::known_folders::Journal) -> Result<(), String> {
    if journal.protects(data_dir) {
        return Err("Restore your Windows folders in BetterDrive before disconnecting this account.".into());
    }
    crate::clear_reconciled_anchor(data_dir);
    let _ = bd_ffi::office_integration::windows::unregister_betterdrive_root(data_dir);
    let store = Store::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let (_, account) = signed_in(&store)?;
    let account = registration_account(data_dir, &account);
    bd_cloudfiles::unregister(&presentation(&account, "", crate::DEFAULT_FOLDER_NAME)).map_err(|e| e.to_string())
}

/// Holds the path of the folder last served.
#[cfg(target_os = "linux")]
const FOLDER_FILE: &str = "folder-path";

/// Was a folder served from this data folder?
#[cfg(target_os = "linux")]
pub fn is_registered(data_dir: &Path) -> bool {
    data_dir.join(FOLDER_FILE).exists()
}

/// Takes the folder away if a stopped program left it mounted, and forgets
/// it. What was read and what waits to be sent stay in the data folder.
/// Nothing changes on OneDrive.
#[cfg(target_os = "linux")]
pub fn unregister(data_dir: &Path) -> Result<(), String> {
    let note = data_dir.join(FOLDER_FILE);
    let folder = std::fs::read_to_string(&note).map_err(|_| "no folder is served from here".to_string())?;
    bd_fuse::release(Path::new(folder.trim()));
    std::fs::remove_file(note).map_err(|e| e.to_string())
}

#[cfg(any(windows, test))]
fn remote_pin_path_exists(drive: &Drive, rel: &Path) -> Result<bool, String> {
    let mut segments = Vec::new();
    for component in rel.components() {
        match component {
            std::path::Component::Normal(seg) => {
                let Some(name) = seg.to_str() else {
                    return Ok(false);
                };
                if name.is_empty() {
                    return Ok(false);
                }
                segments.push(name);
            }
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir | std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return Ok(false)
            }
        }
    }
    if segments.is_empty() {
        return Ok(false);
    }
    let mut current_id = drive.root_id.clone();
    let last_idx = segments.len() - 1;
    for (idx, name) in segments.iter().enumerate() {
        let Some(entry) = drive.child(&current_id, name)? else {
            return Ok(false);
        };
        if idx < last_idx {
            if !entry.is_folder {
                return Ok(false);
            }
            current_id = entry.id;
        }
    }
    Ok(true)
}

#[cfg(any(windows, test))]
fn prune_missing_remote_pins(drive: &Drive, pending: Vec<PathBuf>) -> (Vec<PathBuf>, usize) {
    let mut kept = Vec::with_capacity(pending.len());
    let mut pruned = 0usize;
    for rel in pending {
        match remote_pin_path_exists(drive, &rel) {
            Ok(true) | Err(_) => kept.push(rel),
            Ok(false) => pruned += 1,
        }
    }
    (kept, pruned)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use bd_adapter_core::Sent;
    use bd_ffi::write::WriteError;
    use bd_graph::GraphError;
    use bd_model::{AccountKind, ItemPermissions, RemoteChange, RemoteItem};
    use tokio::sync::{watch, Notify};

    use super::*;

    fn remote_item_pkg(id: &str, parent: Option<&str>, name: &str, folder: bool, package: bool) -> RemoteChange {
        RemoteChange::Upsert(RemoteItem {
            id: id.into(),
            parent_id: parent.map(Into::into),
            name: name.into(),
            is_folder: folder,
            size: if folder { 0 } else { 42 },
            etag: Some(format!("e-{id}")),
            ctag: None,
            quick_xor_hash: (!folder).then(|| format!("h-{id}")),
            modified: Some("2026-12-05T10:00:00Z".into()),
            package,
            shared: false,
            checked_out_by: None,
            remote_drive_id: None,
            remote_item_id: None,
        })
    }

    fn folder_item(id: &str, parent_id: Option<&str>, name: &str) -> RemoteChange {
        remote_item_pkg(id, parent_id, name, true, false)
    }

    fn item(id: &str, parent_id: Option<&str>, name: &str, is_folder: bool) -> RemoteChange {
        remote_item_pkg(id, parent_id, name, is_folder, false)
    }

    fn test_drive(changes: &[RemoteChange]) -> (tempfile::TempDir, tokio::runtime::Runtime, Drive) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("state.db")).unwrap();
        let acc = store
            .upsert_account(AccountKind::Personal, None, "test@example.invalid")
            .unwrap();
        let drive_id = store.upsert_drive(acc, "d").unwrap();
        store.apply_delta_page(drive_id, changes, None, Some("fin")).unwrap();
        let provider = Provider::new(store, drive_id);
        let root_id = provider.root().unwrap().id;
        let rt = tokio::runtime::Runtime::new().unwrap();
        let auth = Arc::new(Authenticator::new(dir.path().join("token.json")));
        let graph = GraphClient::new(auth).unwrap();
        let drive = Drive {
            provider: Mutex::new(provider),
            graph,
            runtime: rt.handle().clone(),
            drive_id,
            root_id,
            write_folder: WriteFolder::All,
            fixed: None,
            data_dir: dir.path().to_path_buf(),
            on_event: Arc::new(|_| {}),
            downloading: DownloadCache::default(),
            loading_folders: Arc::new(Mutex::new(HashMap::new())),
            account: "test".into(),
        };
        (dir, rt, drive)
    }

    fn make_test_drive(dir: &Path) -> (Drive, i64) {
        let mut store = Store::open(&dir.join("state.db")).unwrap();
        let account_id = store
            .upsert_account(bd_model::AccountKind::Personal, None, "user@example.com")
            .unwrap();
        let drive_id = store.upsert_drive(account_id, "drive-1").unwrap();
        let changes = vec![
            folder_item("root", None, "root"),
            folder_item("d_work", Some("root"), "Work"),
            folder_item("d_proj", Some("d_work"), "Projects"),
            folder_item("d_arch", Some("d_work"), "Archive"),
            folder_item("d_deep", Some("d_arch"), "Deep"),
            RemoteChange::Upsert(RemoteItem {
                id: "f_deep".into(),
                parent_id: Some("d_deep".into()),
                name: "secret.txt".into(),
                is_folder: false,
                size: 5,
                etag: Some("e1".into()),
                ctag: None,
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: None,
                remote_drive_id: None,
                remote_item_id: None,
            }),
            folder_item("d_build", Some("d_proj"), "Build"),
        ];
        store.apply_delta_page(drive_id, &changes, None, None).unwrap();
        let provider = Provider::new(store, drive_id);
        let auth = Arc::new(Authenticator::new(dir.join("token.json")));
        let graph = GraphClient::new(auth).unwrap();
        let drive = Drive {
            provider: Mutex::new(provider),
            graph,
            runtime: tokio::runtime::Handle::try_current()
                .unwrap_or_else(|_| bd_ffi::shared_runtime().unwrap().handle().clone()),
            drive_id,
            root_id: "root".into(),
            write_folder: WriteFolder::All,
            fixed: None,
            data_dir: dir.to_owned(),
            on_event: Arc::new(|_| {}),
            downloading: DownloadCache::default(),
            loading_folders: Arc::new(Mutex::new(HashMap::new())),
            account: "user@example.com".into(),
        };
        (drive, drive_id)
    }

    #[test]
    fn graph_dates_become_unix_seconds() {
        assert_eq!(super::unix_seconds("2023-11-14T22:13:20Z"), Some(1_700_000_000));
        assert_eq!(super::unix_seconds("2023-11-14T22:13:20.123Z"), Some(1_700_000_000));
        assert_eq!(super::unix_seconds("yesterday"), None);
    }

    #[test]
    fn classify_write_error_separates_passing_and_refused_concurrently() {
        let handles: Vec<_> = (0..8)
            .map(|i| {
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        if i % 2 == 0 {
                            let err = super::classify_write_error(WriteError::NotSignedIn("expired".into()));
                            assert_eq!(err.code, "not_signed_in");
                            assert!(err.passing);
                        } else {
                            let err = super::classify_write_error(WriteError::AccessDenied("forbidden".into()));
                            assert_eq!(err.code, "access_denied");
                            assert!(!err.passing);
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let not_found = super::classify_write_error(WriteError::NotFound("item-1".into()));
        assert_eq!(not_found.code, "not_found");
        assert!(!not_found.passing);
        let changed = super::classify_write_error(WriteError::Changed);
        assert_eq!(changed.code, "changed");
        assert!(!changed.passing);
    }

    #[test]
    fn local_loop_wakes_on_nudge_and_exact_settle_deadline() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (stop_tx, stop_rx) = watch::channel(false);
            let local_nudge = Arc::new(Notify::new());
            let calls = Arc::new(AtomicUsize::new(0));
            let done = Arc::new(Notify::new());

            let calls_in = calls.clone();
            let done_in = done.clone();
            let nudge_in = local_nudge.clone();

            let task = tokio::spawn(async move {
                super::run_local_loop(
                    stop_rx,
                    nudge_in,
                    // Long fallback tick ensures wakeups come from nudge + exact settle deadline.
                    Duration::from_secs(60),
                    || false,
                    move || {
                        let calls = calls_in.clone();
                        let done = done_in.clone();
                        async move {
                            let n = calls.fetch_add(1, Ordering::SeqCst);
                            match n {
                                // Initial immediate tick from interval(60s): nothing pending yet.
                                0 => Sent::default(),
                                // Woken by local_nudge: file still settling for 80 ms.
                                1 => Sent {
                                    waiting: 1,
                                    next_ready_in: Some(Duration::from_millis(80)),
                                    ..Sent::default()
                                },
                                // Woken by exact settle deadline: upload dispatched & completed.
                                _ => {
                                    done.notify_one();
                                    Sent {
                                        created: 1,
                                        ..Sent::default()
                                    }
                                }
                            }
                        }
                    },
                )
                .await;
            });

            // Wait briefly for the initial tick (call 0) to complete.
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            let started = Instant::now();
            local_nudge.notify_one();
            tokio::time::timeout(Duration::from_secs(2), done.notified())
                .await
                .expect("settle deadline should wake local loop without waiting for 60s tick");
            let elapsed = started.elapsed();
            assert!(
                elapsed >= Duration::from_millis(60) && elapsed < Duration::from_millis(1500),
                "expected wakeup near 80ms settle deadline, got {elapsed:?}"
            );
            assert!(calls.load(Ordering::SeqCst) >= 3);

            let _ = stop_tx.send(true);
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("local loop should exit cleanly on stop")
                .unwrap();
        });
    }

    #[test]
    fn slow_local_dispatch_does_not_block_independent_remote_wakeup() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (stop_tx, stop_rx) = watch::channel(false);
            let local_nudge = Arc::new(Notify::new());
            let remote_nudge = Arc::new(Notify::new());
            let release_local = Arc::new(Notify::new());
            let local_entered = Arc::new(Notify::new());
            let remote_ran = Arc::new(AtomicUsize::new(0));

            let release_in = release_local.clone();
            let entered_in = local_entered.clone();
            let local_nudge_in = local_nudge.clone();
            let local_stop = stop_rx.clone();
            let local_task = tokio::spawn(async move {
                let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
                super::run_local_loop(
                    local_stop,
                    local_nudge_in,
                    Duration::from_secs(60),
                    || false,
                    move || {
                        let first = first.clone();
                        let release = release_in.clone();
                        let entered = entered_in.clone();
                        async move {
                            if first.swap(false, Ordering::SeqCst) {
                                entered.notify_one();
                                release.notified().await;
                            }
                            Sent::default()
                        }
                    },
                )
                .await;
            });

            // Wait until local loop is blocked inside its dispatch.
            tokio::time::timeout(Duration::from_secs(2), local_entered.notified())
                .await
                .unwrap();

            // Independent remote wakeup must proceed immediately without waiting on local_task.
            let mut remote_stop = stop_rx;
            let remote_ran_in = remote_ran.clone();
            let remote_done = Arc::new(Notify::new());
            let remote_done_in = remote_done.clone();
            let remote_nudge_in = remote_nudge.clone();
            let remote_task = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        res = remote_stop.changed() => {
                            if res.is_err() || *remote_stop.borrow() {
                                break;
                            }
                        }
                        _ = remote_nudge_in.notified() => {
                            remote_ran_in.fetch_add(1, Ordering::SeqCst);
                            remote_done_in.notify_one();
                        }
                    }
                }
            });

            remote_nudge.notify_one();
            tokio::time::timeout(Duration::from_millis(500), remote_done.notified())
                .await
                .expect("remote loop should not be blocked by local dispatch");
            assert_eq!(remote_ran.load(Ordering::SeqCst), 1);

            let _ = stop_tx.send(true);
            release_local.notify_one();
            tokio::time::timeout(Duration::from_secs(2), async {
                let _ = tokio::join!(local_task, remote_task);
            })
            .await
            .expect("both loops should stop cleanly");
        });
    }

    #[test]
    fn offset_zero_reloads_and_later_chunks_reuse_cache() {
        let cache = DownloadCache::default();
        let loads = Cell::new(0usize);

        // Initial chunk 0 loads v1 metadata.
        let (path, size, etag) = cache.get_or_load("file-1", true, || {
            loads.set(loads.get() + 1);
            ("docs/a.bin".into(), 2_000_000, Some("etag-v1".into()))
        });
        assert_eq!(
            (path.as_str(), size, etag.as_deref()),
            ("docs/a.bin", 2_000_000, Some("etag-v1"))
        );
        assert_eq!(loads.get(), 1);

        // Chunk 1 (force_reload == false) reuses cached v1 metadata without reloading.
        let (path, size, etag) = cache.get_or_load("file-1", false, || {
            loads.set(loads.get() + 1);
            ("docs/a.bin".into(), 3_000_000, Some("etag-v2".into()))
        });
        assert_eq!(
            (path.as_str(), size, etag.as_deref()),
            ("docs/a.bin", 2_000_000, Some("etag-v1"))
        );
        assert_eq!(loads.get(), 1);

        // Fresh read at offset 0 (force_reload == true) reloads v2 metadata from state.db.
        let (path, size, etag) = cache.get_or_load("file-1", true, || {
            loads.set(loads.get() + 1);
            ("docs/a.bin".into(), 3_000_000, Some("etag-v2".into()))
        });
        assert_eq!(
            (path.as_str(), size, etag.as_deref()),
            ("docs/a.bin", 3_000_000, Some("etag-v2"))
        );
        assert_eq!(loads.get(), 2);

        // Subsequent chunk 1 now reuses v2 without reloading.
        let (_, size, etag) = cache.get_or_load("file-1", false, || {
            loads.set(loads.get() + 1);
            ("docs/a.bin".into(), 9_999_999, Some("etag-v3".into()))
        });
        assert_eq!((size, etag.as_deref()), (3_000_000, Some("etag-v2")));
        assert_eq!(loads.get(), 2);
    }

    #[test]
    fn clear_invalidates_cache_for_sync_and_write() {
        let cache = DownloadCache::default();
        let loads = Cell::new(0usize);

        let _ = cache.get_or_load("file-1", true, || {
            loads.set(loads.get() + 1);
            ("docs/a.bin".into(), 1_048_576, Some("etag-v1".into()))
        });
        assert_eq!(loads.get(), 1);

        // Simulate write completion or remote sync invalidation.
        cache.clear();

        // Even a non-zero offset lookup (force_reload == false) reloads after invalidation.
        let (path, size, etag) = cache.get_or_load("file-1", false, || {
            loads.set(loads.get() + 1);
            ("docs/a.bin".into(), 2_097_152, Some("etag-v2".into()))
        });
        assert_eq!(
            (path.as_str(), size, etag.as_deref()),
            ("docs/a.bin", 2_097_152, Some("etag-v2"))
        );
        assert_eq!(loads.get(), 2);
    }

    #[test]
    fn precondition_failed_at_offset_zero_refreshes_etag_and_size() {
        let cache = DownloadCache::default();
        let (path, size, etag) = cache.get_or_load("file-1", true, || {
            ("docs/a.bin".into(), 2_000_000, Some("etag-stale".into()))
        });
        assert_eq!(etag.as_deref(), Some("etag-stale"));

        let mut retried_with = None;
        let (updated_size, res) = cache.recover_precondition_failed(
            "file-1",
            0,
            &path,
            size,
            || Ok((2_500_000, Some("etag-live".into()))),
            |fresh_etag| {
                retried_with = fresh_etag.map(str::to_owned);
                Ok(vec![1, 2, 3])
            },
        );
        assert_eq!(updated_size, 2_500_000);
        assert_eq!(retried_with.as_deref(), Some("etag-live"));
        assert_eq!(res.unwrap(), vec![1, 2, 3]);

        // Chunk 1 (force_reload == false) must reuse the refreshed live eTag and size
        // rather than reloading stale metadata from state.db.
        let loads = Cell::new(0usize);
        let (chunk1_path, chunk1_size, chunk1_etag) = cache.get_or_load("file-1", false, || {
            loads.set(loads.get() + 1);
            ("docs/a.bin".into(), 2_000_000, Some("etag-stale".into()))
        });
        assert_eq!(loads.get(), 0);
        assert_eq!(
            (chunk1_path.as_str(), chunk1_size, chunk1_etag.as_deref()),
            ("docs/a.bin", 2_500_000, Some("etag-live"))
        );
    }

    #[test]
    fn precondition_failed_at_offset_zero_falls_back_to_none_when_get_item_fails_or_omits_etag() {
        for case in [
            Err(GraphError::Status {
                status: 500,
                body: "boom".into(),
            }),
            Ok((2_500_000, None)),
            Ok((2_500_000, Some(String::new()))),
        ] {
            let cache = DownloadCache::default();
            let (path, size, _) = cache.get_or_load("file-1", true, || {
                ("docs/a.bin".into(), 2_000_000, Some("etag-stale".into()))
            });

            let mut retried_with = Some("unexpected".to_owned());
            let (updated_size, res) = cache.recover_precondition_failed(
                "file-1",
                0,
                &path,
                size,
                || case,
                |fresh_etag| {
                    retried_with = fresh_etag.map(str::to_owned);
                    Ok(vec![4, 5, 6])
                },
            );
            assert_eq!(updated_size, 2_000_000);
            assert_eq!(retried_with, None);
            assert_eq!(res.unwrap(), vec![4, 5, 6]);

            // Chunk 1 must keep last.0 == "file-1" with etag == None so it does NOT
            // reload the stale eTag from state.db.
            let loads = Cell::new(0usize);
            let (_, chunk1_size, chunk1_etag) = cache.get_or_load("file-1", false, || {
                loads.set(loads.get() + 1);
                ("docs/a.bin".into(), 2_000_000, Some("etag-stale".into()))
            });
            assert_eq!(loads.get(), 0);
            assert_eq!((chunk1_size, chunk1_etag), (2_000_000, None));
        }
    }

    #[test]
    fn precondition_failed_at_nonzero_offset_clears_cache_and_preserves_error() {
        let cache = DownloadCache::default();
        let (path, size, _) = cache.get_or_load("file-1", true, || {
            ("docs/a.bin".into(), 2_000_000, Some("etag-v1".into()))
        });

        let fetch_called = Cell::new(false);
        let retry_called = Cell::new(false);
        let (_, res) = cache.recover_precondition_failed(
            "file-1",
            1_048_576,
            &path,
            size,
            || {
                fetch_called.set(true);
                Ok((2_000_000, Some("etag-v2".into())))
            },
            |_| {
                retry_called.set(true);
                Ok(Vec::new())
            },
        );
        assert!(!fetch_called.get());
        assert!(!retry_called.get());
        assert!(matches!(res, Err(GraphError::PreconditionFailed)));

        // Cache was cleared, so a subsequent lookup reloads from state.db.
        let loads = Cell::new(0usize);
        let (_, reloaded_size, reloaded_etag) = cache.get_or_load("file-1", false, || {
            loads.set(loads.get() + 1);
            ("docs/a.bin".into(), 3_000_000, Some("etag-v2".into()))
        });
        assert_eq!(loads.get(), 1);
        assert_eq!((reloaded_size, reloaded_etag.as_deref()), (3_000_000, Some("etag-v2")));
    }

    #[test]
    fn drive_child_handles_indexed_lookup_hidden_root_folders_and_non_ascii_fallback() {
        let (dir, _rt, drive) = test_drive(&[
            remote_item_pkg("R", None, "root", true, false),
            remote_item_pkg("D", Some("R"), "Documents", true, false),
            remote_item_pkg("H", Some("R"), "HiddenRoot", true, false),
            remote_item_pkg("HC", Some("R"), "Café", true, false),
            remote_item_pkg("A", Some("D"), "Report.docx", false, false),
            remote_item_pkg("U", Some("D"), "résumé.txt", false, false),
            remote_item_pkg("N", Some("D"), "Notebook", true, true),
            remote_item_pkg("S", Some("N"), "Section.one", false, false),
        ]);

        // Configure hidden root folders and ensure we restore default prefs at the end.
        bd_ffi::prefs::store(
            dir.path(),
            bd_ffi::prefs::Prefs {
                hidden_folders: vec!["H".into(), "HC".into()],
                ..Default::default()
            },
        )
        .unwrap();

        // Direct indexed ASCII case-insensitive lookup
        assert_eq!(drive.child("D", "report.DOCX").unwrap().unwrap().id, "A");
        assert_eq!(drive.child("R", "documents").unwrap().unwrap().id, "D");
        assert!(drive.child("D", "missing.txt").unwrap().is_none());

        // Hidden root folders are filtered out (both direct ASCII and non-ASCII fallback)
        assert!(drive.child("R", "HiddenRoot").unwrap().is_none());
        assert!(drive.child("R", "hiddenroot").unwrap().is_none());
        assert!(drive.child("R", "Café").unwrap().is_none());
        assert!(drive.child("R", "CAFÉ").unwrap().is_none());

        // Non-ASCII exact match and case-folded fallback
        assert_eq!(drive.child("D", "résumé.txt").unwrap().unwrap().id, "U");
        assert_eq!(drive.child("D", "RÉSUMÉ.TXT").unwrap().unwrap().id, "U");
        assert!(drive.child("D", "NOËL.TXT").unwrap().is_none());

        // OneNote packages and their children stay hidden
        assert!(drive.child("D", "Notebook").unwrap().is_none());
        assert!(drive.child("N", "Section.one").unwrap().is_none());

        // Restore default prefs so global process state is clean for other tests.
        bd_ffi::prefs::store(dir.path(), bd_ffi::prefs::Prefs::default()).unwrap();
    }

    fn build_drive(
        store: Store,
        drive_id: i64,
        write_folder: WriteFolder,
        fixed: Option<String>,
    ) -> (Drive, tokio::runtime::Runtime, tempfile::TempDir) {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let auth = Arc::new(Authenticator::new(dir.path().join("token.json")));
        let graph = GraphClient::new(auth).unwrap();
        let drive = Drive {
            provider: Mutex::new(Provider::new(store, drive_id)),
            graph,
            runtime: rt.handle().clone(),
            drive_id,
            root_id: "root".into(),
            write_folder,
            fixed,
            data_dir: dir.path().to_path_buf(),
            on_event: Arc::new(|_| {}),
            downloading: DownloadCache::default(),
            loading_folders: Arc::new(Mutex::new(HashMap::new())),
            account: "test".into(),
        };
        (drive, rt, dir)
    }

    fn seed_permission_tree() -> (Store, i64) {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store
            .upsert_account(AccountKind::Business, None, "user@example.com")
            .unwrap();
        let drive_id = store.upsert_drive(acc, "drive-1").unwrap();
        let changes = vec![
            item("root", None, "root", true),
            item("root_file", Some("root"), "root.txt", false),
            item("outside_dir", Some("root"), "Outside", true),
            item("outside_file", Some("outside_dir"), "out.txt", false),
            item("scope_dir", Some("root"), "Scope", true),
            item("scope_file", Some("scope_dir"), "in_scope.txt", false),
            item("inside_dir", Some("scope_dir"), "Inside", true),
            item("inside_file", Some("inside_dir"), "editable.txt", false),
            item("inside_ro_file", Some("inside_dir"), "readonly.txt", false),
            item("inside_locked_other", Some("inside_dir"), "checked_out.txt", false),
            item("inside_locked_req", Some("inside_dir"), "force_checkout.txt", false),
            item("inside_add_only_dir", Some("inside_dir"), "AddOnly", true),
            item("inside_edit_only_dir", Some("inside_dir"), "EditOnly", true),
            item("inside_locked_dir", Some("inside_dir"), "LockedDir", true),
            item("inside_ro_dir", Some("inside_dir"), "ReadOnlyDir", true),
        ];
        store.apply_delta_page(drive_id, &changes, None, Some("delta")).unwrap();

        store
            .remote_set_perms(drive_id, "inside_ro_file", ItemPermissions::READ_ONLY)
            .unwrap();
        store
            .remote_set_perms(
                drive_id,
                "inside_locked_other",
                ItemPermissions::FULL.with(ItemPermissions::CHECKED_OUT_OTHER),
            )
            .unwrap();
        store
            .remote_set_perms(
                drive_id,
                "inside_locked_req",
                ItemPermissions::FULL.with(ItemPermissions::REQUIRE_CHECKOUT),
            )
            .unwrap();
        store
            .remote_set_perms(
                drive_id,
                "inside_add_only_dir",
                ItemPermissions::from_bits(ItemPermissions::ADD),
            )
            .unwrap();
        store
            .remote_set_perms(
                drive_id,
                "inside_edit_only_dir",
                ItemPermissions::from_bits(ItemPermissions::EDIT),
            )
            .unwrap();
        store
            .remote_set_perms(
                drive_id,
                "inside_locked_dir",
                ItemPermissions::FULL.with(ItemPermissions::REQUIRE_CHECKOUT),
            )
            .unwrap();
        store
            .remote_set_perms(drive_id, "inside_ro_dir", ItemPermissions::READ_ONLY)
            .unwrap();

        (store, drive_id)
    }

    fn assert_writable_matches_guard(drive: &Drive) {
        // Verify root_entry matches Guard::check
        let root = drive.root_entry().expect("root_entry should exist");
        let root_guard = drive.check_create(&root.id, "betterdrive-write-probe").is_ok();
        assert_eq!(root.writable, Some(root_guard), "root_entry writable mismatch");

        for folder_id in ["root", "outside_dir", "scope_dir", "inside_dir"] {
            let children = drive.children(folder_id).unwrap();
            for entry in children {
                let expected = if entry.is_folder {
                    drive.check_create(&entry.id, "betterdrive-write-probe").is_ok()
                } else {
                    drive.check_replace(&entry.id).is_ok()
                };
                assert_eq!(
                    entry.writable,
                    Some(expected),
                    "writable mismatch for {} (is_folder={}, parent={folder_id})",
                    entry.id,
                    entry.is_folder
                );
                // Also verify Drive::item_writable matches
                let provider = drive.locked().unwrap();
                let item = provider.item(&entry.id).unwrap().unwrap();
                assert_eq!(
                    drive.item_writable(provider.store(), &item),
                    expected,
                    "item_writable mismatch for {}",
                    entry.id
                );
            }
        }
    }

    #[test]
    fn entry_writable_matches_guard_under_all_scopes_and_permissions() {
        // 1. WriteScope::All
        let (store, drive_id) = seed_permission_tree();
        let (drive, _rt, _dir) = build_drive(store, drive_id, WriteFolder::All, None);
        assert_writable_matches_guard(&drive);

        // Spot-check locked & read-only items explicitly under WriteScope::All
        let inside = drive.children("inside_dir").unwrap();
        let by_id = |id: &str| inside.iter().find(|e| e.id == id).unwrap().writable;
        assert_eq!(by_id("inside_file"), Some(true));
        assert_eq!(by_id("inside_ro_file"), Some(false));
        assert_eq!(by_id("inside_locked_other"), Some(false));
        assert_eq!(by_id("inside_locked_req"), Some(false));
        assert_eq!(by_id("inside_add_only_dir"), Some(true));
        assert_eq!(by_id("inside_edit_only_dir"), Some(false));
        assert_eq!(by_id("inside_locked_dir"), Some(false));
        assert_eq!(by_id("inside_ro_dir"), Some(false));

        // 2. WriteScope::ReadOnly
        let (store, drive_id) = seed_permission_tree();
        let (drive, _rt, _dir) = build_drive(store, drive_id, WriteFolder::None, None);
        assert_writable_matches_guard(&drive);
        assert_eq!(drive.root_entry().unwrap().writable, Some(false));
        for entry in drive.children("inside_dir").unwrap() {
            assert_eq!(entry.writable, Some(false));
        }

        // 3. WriteScope::Folder("scope_dir")
        let (store, drive_id) = seed_permission_tree();
        let (drive, _rt, _dir) = build_drive(
            store,
            drive_id,
            WriteFolder::Path("Scope".into()),
            Some("scope_dir".into()),
        );
        assert_writable_matches_guard(&drive);

        // Spot-check scope boundary: root children have scope_dir writable, outside_dir & root_file not writable
        let root_children = drive.children("root").unwrap();
        assert_eq!(
            root_children.iter().find(|e| e.id == "scope_dir").unwrap().writable,
            Some(true)
        );
        assert_eq!(
            root_children.iter().find(|e| e.id == "outside_dir").unwrap().writable,
            Some(false)
        );
        assert_eq!(
            root_children.iter().find(|e| e.id == "root_file").unwrap().writable,
            Some(false)
        );
    }

    #[test]
    fn depth5_listing_precomputed_writability_benchmark() {
        let build_depth5 = |write_folder: WriteFolder, fixed: Option<String>| {
            let mut store = Store::open_in_memory().unwrap();
            let acc = store
                .upsert_account(AccountKind::Business, None, "bench@example.com")
                .unwrap();
            let drive_id = store.upsert_drive(acc, "drive-bench").unwrap();
            let mut changes = Vec::with_capacity(506);
            changes.push(item("root", None, "root", true));
            let mut parent = "root".to_string();
            for depth in 1..=5 {
                let id = format!("lvl-{depth}");
                changes.push(item(&id, Some(&parent), &format!("Level{depth}"), true));
                parent = id;
            }
            for i in 0..200 {
                changes.push(item(&format!("sub-{i}"), Some(&parent), &format!("Sub{i}"), true));
            }
            for i in 0..300 {
                changes.push(item(
                    &format!("file-{i}"),
                    Some(&parent),
                    &format!("file-{i}.txt"),
                    false,
                ));
            }
            store.apply_delta_page(drive_id, &changes, None, Some("delta")).unwrap();
            build_drive(store, drive_id, write_folder, fixed)
        };

        // Measure WriteScope::All: before (probing every entry via check_create/check_replace) vs after (children only)
        let (drive_all, _rt1, _d1) = build_depth5(WriteFolder::All, None);
        let t0 = std::time::Instant::now();
        let entries_all = drive_all.children("lvl-5").unwrap();
        let after_all = t0.elapsed();
        assert_eq!(entries_all.len(), 500);
        assert!(entries_all.iter().all(|e| e.writable == Some(true)));

        let t1 = std::time::Instant::now();
        for e in &entries_all {
            if e.is_folder {
                assert!(drive_all.check_create(&e.id, "betterdrive-write-probe").is_ok());
            } else {
                assert!(drive_all.check_replace(&e.id).is_ok());
            }
        }
        let before_probes_all = t1.elapsed();

        // Measure WriteScope::Folder("lvl-2")
        let (drive_scoped, _rt2, _d2) = build_depth5(WriteFolder::Path("Level1/Level2".into()), Some("lvl-2".into()));
        let t2 = std::time::Instant::now();
        let entries_scoped = drive_scoped.children("lvl-5").unwrap();
        let after_scoped = t2.elapsed();
        assert_eq!(entries_scoped.len(), 500);
        assert!(entries_scoped.iter().all(|e| e.writable == Some(true)));

        let t3 = std::time::Instant::now();
        for e in &entries_scoped {
            if e.is_folder {
                assert!(drive_scoped.check_create(&e.id, "betterdrive-write-probe").is_ok());
            } else {
                assert!(drive_scoped.check_replace(&e.id).is_ok());
            }
        }
        let before_probes_scoped = t3.elapsed();

        eprintln!(
            "depth-5 listing (200 folders + 300 files): WriteScope::All children={:?} vs probes={:?}; WriteScope::Folder children={:?} vs probes={:?}",
            after_all, before_probes_all, after_scoped, before_probes_scoped
        );
    }

    #[test]
    fn plan_incremental_refresh_resolves_updates_deletes_and_cross_parent_moves() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store
            .upsert_account(AccountKind::Personal, None, "a@example.com")
            .unwrap();
        let drive = store.upsert_drive(acc, "drive1").unwrap();
        store
            .apply_delta_page(
                drive,
                &[
                    item("root", None, "root", true),
                    item("dir_a", Some("root"), "DirA", true),
                    item("dir_b", Some("root"), "DirB", true),
                    item("f1", Some("dir_a"), "doc.txt", false),
                    item("f2", Some("root"), "top.txt", false),
                ],
                None,
                Some("d1"),
            )
            .unwrap();
        let anchor1 = store.change_anchor(drive).unwrap();

        // Cross-parent move f1 from dir_a -> dir_b, plus delete f2 from root.
        store
            .apply_delta_page(
                drive,
                &[
                    item("f1", Some("dir_b"), "doc.txt", false),
                    RemoteChange::Deleted { id: "f2".into() },
                ],
                None,
                Some("d2"),
            )
            .unwrap();
        let anchor2 = store.change_anchor(drive).unwrap();
        let provider = Provider::new(store, drive);

        match plan_incremental_refresh(&provider, drive, "root", anchor1) {
            RefreshPlan::Incremental { targets, anchor } => {
                assert_eq!(anchor, anchor2);
                assert!(targets.contains(&(PathBuf::from("DirB"), "dir_b".into())));
                assert!(targets.contains(&(PathBuf::from("DirA"), "dir_a".into())));
                assert!(targets.contains(&(PathBuf::new(), "root".into())));
            }
            RefreshPlan::Full => panic!("expected incremental plan"),
        }
    }

    #[test]
    fn plan_incremental_refresh_falls_back_to_full_when_batch_exceeds_threshold() {
        let mut store = Store::open_in_memory().unwrap();
        let acc = store
            .upsert_account(AccountKind::Personal, None, "a@example.com")
            .unwrap();
        let drive = store.upsert_drive(acc, "drive1").unwrap();
        store
            .apply_delta_page(drive, &[item("root", None, "root", true)], None, Some("d1"))
            .unwrap();
        let anchor1 = store.change_anchor(drive).unwrap();

        let burst: Vec<RemoteChange> = (0..=MAX_INCREMENTAL_CHANGES)
            .map(|i| item(&format!("f{i}"), Some("root"), &format!("file-{i}.txt"), false))
            .collect();
        store.apply_delta_page(drive, &burst, None, Some("d2")).unwrap();
        let provider = Provider::new(store, drive);

        assert_eq!(
            plan_incremental_refresh(&provider, drive, "root", anchor1),
            RefreshPlan::Full
        );
    }

    #[test]
    fn nested_hidden_folders_and_relative_path_exclusions_are_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let (drive, _) = make_test_drive(dir.path());
        let prefs = bd_ffi::prefs::Prefs {
            hidden_folders: vec!["d_arch".into()],
            exclude_paths: vec!["Work/Projects/Build".into(), "node_modules".into()],
            ..Default::default()
        };
        bd_ffi::prefs::store(dir.path(), prefs).unwrap();

        // Nested hidden folder `d_arch` under `d_work` is filtered out at non-root depth.
        let work_children: Vec<String> = drive.children("d_work").unwrap().into_iter().map(|e| e.name).collect();
        assert_eq!(work_children, vec!["Projects"]);

        // Hidden folder itself and its descendants return empty listings.
        assert!(drive.children("d_arch").unwrap().is_empty());
        assert!(drive.children("d_deep").unwrap().is_empty());

        // Relative-path exclusions match via `stays_local_in`.
        assert!(drive.stays_local_in("d_proj", "Build"));
        assert!(drive.stays_local_in("d_build", "output.o"));
        assert!(drive.stays_local_in("d_work", "node_modules"));
        assert!(!drive.stays_local_in("d_proj", "src.rs"));

        // Reset global prefs so other tests in the same process are unaffected.
        bd_ffi::prefs::store(dir.path(), bd_ffi::prefs::Prefs::default()).unwrap();
    }

    #[test]
    fn prune_missing_remote_pins_keeps_present_and_drops_deleted_paths() {
        let (_dir, _rt, drive) = test_drive(&[
            remote_item_pkg("R", None, "root", true, false),
            remote_item_pkg("D", Some("R"), "Documents", true, false),
            remote_item_pkg("S", Some("D"), "Sub", true, false),
            remote_item_pkg("F1", Some("D"), "Report.docx", false, false),
            remote_item_pkg("F2", Some("S"), "Nested.pdf", false, false),
        ]);

        let candidates = vec![
            PathBuf::from("Documents/Report.docx"),
            PathBuf::from("documents/sub/nested.pdf"),
            PathBuf::from("Documents/Deleted.docx"),
            PathBuf::from("MissingFolder/item.txt"),
            PathBuf::from("Documents/Report.docx/not_a_folder.txt"),
            PathBuf::from("../escape.txt"),
        ];

        let (kept, pruned) = prune_missing_remote_pins(&drive, candidates);
        assert_eq!(
            kept,
            vec![
                PathBuf::from("Documents/Report.docx"),
                PathBuf::from("documents/sub/nested.pdf"),
            ]
        );
        assert_eq!(pruned, 4);
    }

    #[test]
    fn skipped_retry_state_targets_only_skipped_folders_with_exponential_backoff() {
        let mut retry = SkippedRetryState::new();
        let t0 = Instant::now();
        assert!(!retry.is_due(t0));
        assert!(retry.take_due(t0).is_none());

        retry.record_skipped(
            vec![
                (PathBuf::from("Docs"), "dir-1".into()),
                (PathBuf::from("Docs"), "dir-1".into()),
                (PathBuf::from("Finance"), "dir-2".into()),
            ],
            t0,
        );
        // Deduplicated and scheduled 30s out.
        assert!(!retry.is_due(t0 + Duration::from_secs(29)));
        assert!(retry.is_due(t0 + Duration::from_secs(30)));
        let due1 = retry.take_due(t0 + Duration::from_secs(30)).unwrap();
        assert_eq!(due1.len(), 2);
        assert!(!retry.is_due(t0 + Duration::from_secs(30)));

        // Second consecutive skip doubles backoff to 60s, capped at 600s.
        let t1 = t0 + Duration::from_secs(30);
        retry.record_skipped(vec![(PathBuf::from("Docs"), "dir-1".into())], t1);
        assert!(!retry.is_due(t1 + Duration::from_secs(59)));
        assert!(retry.is_due(t1 + Duration::from_secs(60)));

        retry.reset_backoff();
        retry.clear();
        assert!(!retry.is_due(t1 + Duration::from_secs(1_000)));
    }
}
