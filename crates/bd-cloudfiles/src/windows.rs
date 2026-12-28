//! The Cloud Files side: registration, placeholders, downloads.

use std::collections::{HashMap, HashSet};
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::os::windows::io::AsRawHandle as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use bd_model::names::{has_office_lock_file, is_atomic_swap_backup, is_ooxml_filename as is_office_ooxml};
use cloud_filter::error::{CResult, CloudErrorKind};
use cloud_filter::ext::FileExt as _;
use cloud_filter::filter::{info, ticket, Request, StateWatchEvent, SyncFilter};
use cloud_filter::metadata::Metadata;
use cloud_filter::placeholder::{ConvertOptions, PinOptions, PinState, Placeholder, PlaceholderInfo, UpdateOptions};
use cloud_filter::placeholder_create_info::PlaceholderCreateInfo;
use cloud_filter::root::{
    Connection, HydrationPolicy, HydrationType, PopulationType, SecurityId, Session, SyncRootId, SyncRootIdBuilder,
    SyncRootInfo,
};
use cloud_filter::utility::{FileTime, WriteAt as _};

use crate::acl_win::{
    clear_all_readonly_state, is_file_readonly, set_dir_readonly_acl, set_file_readonly, WritableDirGuard,
    WritableFileGuard,
};
use crate::move_queue::{spawn_move_worker, MoveQueue, QueuedMove};
use crate::pool::{DedupPool, EnqueueResult};
use crate::swap_bases::{SwapBase, SwapBaseStore};
use crate::unmarked::{matches_content, resolve_existing, UnmarkedResult};
use crate::{
    chunks, mark, profile_conflict, read_mark, read_mark_locked, read_mark_read_only, read_mark_shared,
    safe_entry_path, Entry, Presentation, Refreshed, ReplaceOutcome, Sent, Source, SourceError, Wakeup, CHUNK, SETTLE,
};

/// Custom state property ID registered on the Cloud Files sync root for the
/// Explorer Status-column Shared (`👤`) badge.
const SHARED_PROP_ID: i32 = 1;
/// Custom state property ID registered on the Cloud Files sync root for the
/// Explorer Status-column Read-only padlock badge.
const READONLY_PROP_ID: i32 = 2;

/// Two refusals of the same change closer than this are one attempt.
const REPEAT: Duration = Duration::from_secs(2);
/// Quiet window before flushing queued deletes so bottom-up folder deletes collapse into one.
const DELETE_SETTLE: Duration = Duration::from_millis(250);
/// Maximum wait before starting to flush a continuous burst of deletes.
const DELETE_MAX_WAIT: Duration = Duration::from_millis(1500);
/// Maximum capped backoff for transient delete retries before the source persists them.
const MAX_DELETE_BACKOFF_SECS: u64 = 60;
/// Maximum retries for transient pin/dehydrate failures (e.g. Explorer preview handle).
const MAX_PIN_RETRIES: u8 = 6;
/// Cooldown after exhausting pin retries before a new event may try again.
const PIN_COOLDOWN: Duration = Duration::from_secs(30);
/// Maximum concurrent local file uploads on Windows.
const MAX_UPLOAD_WORKERS: usize = 3;
/// Upper bound on queued upload jobs to keep memory bounded under burst writes.
const MAX_QUEUED_UPLOADS: usize = 256;
/// Maximum concurrent background placeholder hydrations ("Always keep on this device").
const MAX_HYDRATION_WORKERS: usize = 2;
/// Upper bound on queued hydration jobs.
const MAX_QUEUED_HYDRATIONS: usize = 256;
/// Win32 desired access / flags for metadata-only opens that never hydrate data.
const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
const WRITE_DAC: u32 = 0x0004_0000;
pub(crate) const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_ATTRIBUTE_READONLY: u32 = 0x0000_0001;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
pub(crate) const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
pub(crate) const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
/// Set on a folder whose content Windows has not asked for yet.
pub(crate) const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
/// Set on a file the user marked "Always keep on this device".
pub(crate) const FILE_ATTRIBUTE_PINNED: u32 = 0x0008_0000;
/// Set on a file or folder the user marked "Free up space".
const FILE_ATTRIBUTE_UNPINNED: u32 = 0x0010_0000;
/// Set on a file whose bytes are currently cloud-only (dehydrated).
pub(crate) const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
/// `ERROR_FILE_EXISTS` and `ERROR_ALREADY_EXISTS`, as HRESULTs.
const ALREADY_THERE: [u32; 2] = [0x8007_0050, 0x8007_00B7];

#[derive(Debug)]
pub enum Error {
    /// Windows refused a step; the text says which one.
    System(String),
    /// The source could not answer.
    Source(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::System(text) | Error::Source(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for Error {}

fn system<E: std::fmt::Display>(step: &'static str) -> impl FnOnce(E) -> Error {
    move |e| Error::System(format!("{step}: {e}"))
}

/// A folder served by this process. Dropping it stops serving: the folder
/// and its placeholders stay, and files not yet downloaded cannot be opened
/// until the next [`mount`].
pub struct Mount {
    watcher: Option<RootWatcher>,
    connection: Option<Connection<Filter>>,
    uploads: Arc<DedupPool<UploadJob>>,
    hydrations: Arc<DedupPool<PathBuf>>,
    deletes: Arc<DeleteQueue>,
    delete_worker: Option<std::thread::JoinHandle<()>>,
    moves: Arc<MoveQueue>,
    move_worker: Option<std::thread::JoinHandle<()>>,
    path: PathBuf,
}

impl Drop for Mount {
    fn drop(&mut self) {
        let started = Instant::now();
        // Stop watching first, close background worker queues, then disconnect CFAPI
        // (cancelling any in-flight placeholder hydrations), and finally close the
        // delete/move mutation queues and join all workers.
        self.watcher.take();
        self.uploads.close();
        self.hydrations.close();
        self.connection.take();
        self.uploads.shutdown();
        self.hydrations.shutdown();
        self.deletes.close();
        self.moves.close();
        if let Some(worker) = self.delete_worker.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self.move_worker.take() {
            let _ = worker.join();
        }
        tracing::info!(
            target: "bd::cloudfiles",
            duration_ms = started.elapsed().as_millis() as u64,
            "CloudFiles mount stopped"
        );
    }
}

impl Mount {
    fn filter(&self) -> &Filter {
        self.connection
            .as_ref()
            .expect("Mount connection stays live until Drop")
            .filter()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Brings the folders Windows already listed in line with the source:
    /// new items appear, gone items disappear, renamed items are renamed and
    /// changed files will be downloaded again. Folders never opened are not
    /// touched: Windows asks for them when they are opened.
    pub fn refresh(&self) -> Result<Refreshed, Error> {
        let started = Instant::now();
        let filter = self.filter();
        filter.ctx.stale.store(false, Ordering::SeqCst);
        filter.refused_dirs.lock().unwrap_or_else(|p| p.into_inner()).clear();
        filter.skipped_folders.lock().unwrap_or_else(|p| p.into_inner()).clear();
        let mut done = Refreshed::default();
        if let Some(root_entry) = filter.source.root_entry() {
            let _ = set_dir_readonly_acl(&self.path, root_entry.read_only);
        }
        reconcile(&self.path, true, &filter.root_id, filter, &mut done)?;
        filter.prune_missing_swap_bases();
        log_refresh_summary(filter, done);
        let duration_ms = started.elapsed().as_millis() as u64;
        if done != Refreshed::default() || duration_ms >= 200 {
            tracing::info!(
                target: "bd::cloudfiles",
                mode = "full",
                created = done.created,
                updated = done.updated,
                renamed = done.renamed,
                removed = done.removed,
                skipped = done.skipped,
                duration_ms,
                "CloudFiles refresh complete"
            );
        } else {
            tracing::debug!(target: "bd::cloudfiles", mode = "full", duration_ms, "CloudFiles refresh complete (no-op)");
        }
        Ok(done)
    }

    /// Reconciles only the listed directories in `folders` (each `(rel_path, folder_id)`)
    /// without walking unchanged subtrees. Unlisted or missing directories are skipped.
    pub fn refresh_folders(&self, folders: &[(PathBuf, String)]) -> Result<Refreshed, Error> {
        let started = Instant::now();
        let filter = self.filter();
        filter.skipped_folders.lock().unwrap_or_else(|p| p.into_inner()).clear();
        let targets = deduplicate_refresh_folders(&self.path, folders);
        let target_count = targets.len();
        let mut done = Refreshed::default();
        if targets.iter().any(|(dir, _)| same_path(dir, &self.path)) {
            if let Some(root_entry) = filter.source.root_entry() {
                let _ = set_dir_readonly_acl(&self.path, root_entry.read_only);
            }
        }
        for (dir, folder_id) in targets {
            let _ = reconcile_dir(&dir, true, &folder_id, filter, &mut done)?;
        }
        log_refresh_summary(filter, done);
        let duration_ms = started.elapsed().as_millis() as u64;
        if done != Refreshed::default() || duration_ms >= 200 {
            tracing::info!(
                target: "bd::cloudfiles",
                mode = "incremental",
                targets = target_count,
                created = done.created,
                updated = done.updated,
                renamed = done.renamed,
                removed = done.removed,
                skipped = done.skipped,
                duration_ms,
                "CloudFiles targeted refresh complete"
            );
        } else {
            tracing::debug!(
                target: "bd::cloudfiles",
                mode = "incremental",
                targets = target_count,
                duration_ms,
                "CloudFiles targeted refresh complete (no-op)"
            );
        }
        Ok(done)
    }

    /// Returns any relative `(rel_path, folder_id)` directories that reported
    /// skipped items during the most recent `refresh()` or `refresh_folders()`.
    pub fn take_skipped_folders(&self) -> Vec<(PathBuf, String)> {
        std::mem::take(&mut *self.filter().skipped_folders.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Dispatches settled local creations and modifications into the bounded
    /// upload worker pool without blocking on active transfers, creating new
    /// local folders first to preserve parent-before-child ordering.
    pub fn dispatch_local_changes(&self) -> Sent {
        let started = Instant::now();
        let filter = self.filter();
        let dirty_scan = filter.scan_dirty.swap(false, Ordering::SeqCst);
        if dirty_scan {
            filter.enqueue_dirty_under(&self.path);
        }
        let mut touched: Vec<PathBuf> = {
            let mut set = filter.ctx.touched.lock().unwrap_or_else(|p| p.into_inner());
            let items: Vec<PathBuf> = set.drain().collect();
            if set.capacity() > 512 {
                set.shrink_to(128);
            }
            items
        };
        let touched_count = touched.len();
        // A folder before what it contains.
        touched.sort_by_key(|path| path.components().count());
        let mut sent = filter.ctx.take_completed();
        let mut queue: std::collections::VecDeque<PathBuf> = touched.into();
        let mut seen: HashSet<String> = HashSet::new();
        while let Some(path) = queue.pop_front() {
            if !seen.insert(path_key(&path)) {
                continue;
            }
            match filter.send_one(&path, &mut queue) {
                Outcome::Nothing | Outcome::Dispatched => {}
                Outcome::InFlight => {
                    sent.waiting += 1;
                }
                Outcome::Created => sent.created += 1,
                Outcome::Refused => sent.refused += 1,
                Outcome::Wait(delay) => {
                    match delay {
                        Some(remaining) => sent.wait_until(remaining),
                        None => sent.waiting += 1,
                    }
                    filter
                        .ctx
                        .touched
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(path);
                }
            }
        }
        let duration_ms = started.elapsed().as_millis() as u64;
        if duration_ms >= 250 {
            tracing::warn!(
                target: "bd::cloudfiles",
                dirty_scan,
                touched_count,
                created = sent.created,
                waiting = sent.waiting,
                refused = sent.refused,
                duration_ms,
                "slow dispatch_local_changes"
            );
        }
        sent
    }

    /// Sends to the source what was created or modified in the folder since
    /// the last call, dispatching into the bounded upload worker pool and
    /// waiting for active uploads to finish.
    pub fn send_local_changes(&self) -> Sent {
        let mut total = self.dispatch_local_changes();
        self.uploads.wait_idle();
        total.merge(self.filter().ctx.take_completed());
        total
    }

    /// True when a change applied locally failed in the source: the folder
    /// no longer matches it and a [`Mount::refresh`] is due.
    /// What could not be done since the last call, in words, for a journal.
    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut *self.filter().ctx.notes.lock().unwrap_or_else(|p| p.into_inner()))
    }

    pub fn is_stale(&self) -> bool {
        self.filter().ctx.stale.load(Ordering::SeqCst)
    }
}

fn identity(presentation: &Presentation) -> Result<SyncRootId, Error> {
    Ok(SyncRootIdBuilder::new(&presentation.provider)
        .user_security_id(SecurityId::current_user().map_err(system("current user"))?)
        .account_name(&presentation.account)
        .build())
}

/// Registers `path` (an existing folder on an NTFS volume, empty the first
/// time) as an on-demand folder and starts answering Windows for it.
/// `root_id` is the identifier of the source's root folder.
pub fn mount(
    path: &Path,
    presentation: &Presentation,
    root_id: &str,
    source: Arc<dyn Source>,
    on_local_change: Option<Wakeup>,
) -> Result<Mount, Error> {
    let mount_started = Instant::now();
    let id = identity(presentation)?;
    let registered = id.is_registered().map_err(system("reading the registration"))?;
    let wants_shared_prop = !presentation.shared_icon.is_empty();
    let wants_readonly_prop = !presentation.readonly_icon.is_empty();
    let needs_register = !registered
        || id.info().map_or(true, |existing| {
            let props = existing.item_property_definitions();
            !same_path(&existing.path(), path)
                || !existing.allow_pinning()
                || existing.hydration_type() != HydrationType::Partial
                || !existing
                    .hydration_policy()
                    .contains(HydrationPolicy::AutoDehydrationAllowed)
                || (wants_shared_prop && !props.iter().any(|(pid, _)| *pid == SHARED_PROP_ID))
                || (wants_readonly_prop && !props.iter().any(|(pid, _)| *pid == READONLY_PROP_ID))
        });
    if needs_register {
        let mut info = SyncRootInfo::default()
            .with_display_name(&presentation.display_name)
            .with_icon(&presentation.icon)
            .with_version(&presentation.version)
            .with_allow_pinning(true)
            // Hydrate only the byte ranges Windows actually requests.
            .with_hydration_type(HydrationType::Partial)
            .with_hydration_policy(HydrationPolicy::AutoDehydrationAllowed)
            // A folder is listed the first time it is opened.
            .with_population_type(PopulationType::Full)
            .with_path(path)
            .map_err(system("folder path"))?;
        if wants_shared_prop {
            let label = if presentation.shared_label.is_empty() {
                "Shared"
            } else {
                &presentation.shared_label
            };
            let _ = info.add_item_property_definition(SHARED_PROP_ID, label);
        }
        if wants_readonly_prop {
            let label = if presentation.readonly_label.is_empty() {
                "Read-only"
            } else {
                &presentation.readonly_label
            };
            let _ = info.add_item_property_definition(READONLY_PROP_ID, label);
        }
        id.register(info).map_err(|e| {
            tracing::warn!(target: "bd::cloudfiles", err = %e, "CloudFiles SyncRoot register failed");
            system("registering the folder")(e)
        })?;
    }
    if let Some(root_entry) = source.root_entry() {
        let _ = set_dir_readonly_acl(path, root_entry.read_only);
    }
    let stale = Arc::new(AtomicBool::new(false));
    let scan_dirty = Arc::new(AtomicBool::new(true));
    let touched = Arc::new(Mutex::new(HashSet::new()));
    let deletes = Arc::new(DeleteQueue::new());
    let moves = Arc::new(MoveQueue::new());
    let swap_bases = Arc::new(Mutex::new(SwapBaseStore::default()));
    let ctx = Arc::new(WorkerContext {
        source: source.clone(),
        root: path.to_owned(),
        own: Arc::new(Mutex::new(HashSet::new())),
        stale: stale.clone(),
        notes: Arc::new(Mutex::new(Vec::new())),
        touched: touched.clone(),
        pin_retries: Arc::new(Mutex::new(HashMap::new())),
        swap_bases: swap_bases.clone(),
        on_local_change: on_local_change.clone(),
        completed: Arc::new(Mutex::new(Sent::default())),
    });
    let upload_ctx_run = ctx.clone();
    let upload_ctx_done = ctx.clone();
    let uploads = Arc::new(DedupPool::new(
        "betterdrive-upload",
        MAX_UPLOAD_WORKERS,
        MAX_QUEUED_UPLOADS,
        move |job| upload_ctx_run.run_file_upload(job),
        move |outcome, dirty_again, backpressured| {
            upload_ctx_done.record_completed(outcome.sent);
            if outcome.requeue || dirty_again {
                upload_ctx_done.requeue_touched(outcome.path);
            } else if backpressured {
                upload_ctx_done.wake_local();
            }
        },
    ));
    let hydrate_ctx_run = ctx.clone();
    let hydrate_ctx_done = ctx.clone();
    let hydrations = Arc::new(DedupPool::new(
        "betterdrive-hydrate",
        MAX_HYDRATION_WORKERS,
        MAX_QUEUED_HYDRATIONS,
        move |job_path| hydrate_ctx_run.run_hydration(job_path),
        move |outcome, dirty_again, backpressured| {
            if outcome.requeue || dirty_again {
                hydrate_ctx_done.requeue_touched(outcome.path);
            } else if backpressured {
                hydrate_ctx_done.wake_local();
            }
        },
    ));
    let filter = Filter {
        source: source.clone(),
        root_id: root_id.to_owned(),
        root: path.to_owned(),
        ctx,
        uploads: uploads.clone(),
        hydrations: hydrations.clone(),
        pending: Mutex::new(HashMap::new()),
        swap_backups: Mutex::new(HashMap::new()),
        swap_bases,
        scan_dirty: scan_dirty.clone(),
        last_refusal: Mutex::new(None),
        refused_dirs: Mutex::new(HashSet::new()),
        skipped_folders: Mutex::new(Vec::new()),
        deletes: deletes.clone(),
        moves: moves.clone(),
        shared_icon: presentation.shared_icon.clone(),
        shared_label: if presentation.shared_label.is_empty() {
            "Shared".to_owned()
        } else {
            presentation.shared_label.clone()
        },
        readonly_icon: presentation.readonly_icon.clone(),
        readonly_label: if presentation.readonly_label.is_empty() {
            "Read-only".to_owned()
        } else {
            presentation.readonly_label.clone()
        },
    };
    let connection = match Session::new().block_implicit_hydration().connect(path, filter) {
        Ok(connection) => connection,
        Err(e) => {
            uploads.shutdown();
            hydrations.shutdown();
            return Err(system("connecting to the folder")(e));
        }
    };
    let watcher = match spawn_root_watcher(
        path.to_owned(),
        touched,
        scan_dirty,
        on_local_change,
        presentation.display_name.clone(),
    ) {
        Ok(watcher) => watcher,
        Err(e) => {
            uploads.close();
            hydrations.close();
            drop(connection);
            uploads.shutdown();
            hydrations.shutdown();
            return Err(system("watching the folder")(e));
        }
    };
    if root_has_unmarked_entries(path, source.as_ref()) {
        stale.store(true, Ordering::SeqCst);
    }
    let delete_worker = spawn_delete_worker(
        deletes.clone(),
        source.clone(),
        stale.clone(),
        presentation.display_name.clone(),
    );
    let move_worker = spawn_move_worker(moves.clone(), source, stale, Duration::from_secs(2), |item| {
        // Windows marks a renamed item as changed; its content is not.
        if !item.path.is_dir()
            && unmodified(&item.path)
            && with_mark(&item.path, |p| p.mark_in_sync(true, None).map(|_| ())).is_ok()
        {
            tell_shell_item(item.path.clone());
        }
    });
    bd_activity::log_info(
        "folder",
        &presentation.display_name,
        if needs_register {
            format!(
                "Mounted folder {} (registration updated for pinning & dehydration)",
                path.display()
            )
        } else {
            format!("Mounted folder {}", path.display())
        },
    );
    tracing::info!(
        target: "bd::cloudfiles",
        needs_register,
        duration_ms = mount_started.elapsed().as_millis() as u64,
        "CloudFiles mount ready"
    );
    Ok(Mount {
        watcher: Some(watcher),
        connection: Some(connection),
        uploads,
        hydrations,
        deletes,
        delete_worker,
        moves,
        move_worker,
        path: path.to_owned(),
    })
}

/// Normalizes a Win32 path into a NUL-terminated UTF-16 buffer for
/// `SHChangeNotify(..., SHCNF_PATHW, ...)`. Strips `\\?\` and `\\?\UNC\`
/// extended-length prefixes, which the Windows Shell ignores or mishandles.
fn shell_path_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    const EXT_PREFIX: [u16; 4] = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    if wide.starts_with(&EXT_PREFIX) {
        let rest = &wide[4..];
        if rest.len() >= 4
            && (rest[0] == b'U' as u16 || rest[0] == b'u' as u16)
            && (rest[1] == b'N' as u16 || rest[1] == b'n' as u16)
            && (rest[2] == b'C' as u16 || rest[2] == b'c' as u16)
            && rest[3] == b'\\' as u16
        {
            let mut unc = Vec::with_capacity(wide.len() - 6 + 1);
            unc.push(b'\\' as u16);
            unc.push(b'\\' as u16);
            unc.extend_from_slice(&rest[4..]);
            wide = unc;
        } else {
            wide.drain(..4);
        }
    }
    wide.push(0);
    wide
}

#[derive(Hash, PartialEq, Eq, Clone)]
enum ShellNotice {
    /// Directory contents changed structurally (items created/removed/renamed or initially listed).
    Dir(PathBuf),
    /// Existing item's status icon, size, timestamp, or custom badge changed in place.
    Item(PathBuf),
}

fn send_shell_notice(notice: ShellNotice) {
    use std::sync::{mpsc, OnceLock};
    use std::time::{Duration, Instant};
    use windows_sys::Win32::UI::Shell::{
        SHChangeNotify, SHCNE_UPDATEDIR, SHCNE_UPDATEITEM, SHCNF_FLUSHNOWAIT, SHCNF_PATHW,
    };

    static TX: OnceLock<mpsc::Sender<ShellNotice>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ShellNotice>();
        let _ = std::thread::Builder::new()
            .name("betterdrive-shell-notify".into())
            .spawn(move || {
                // Pending notifications: notice -> (fire_at, second_pass_remaining)
                let mut due: HashMap<ShellNotice, (Instant, bool)> = HashMap::new();
                loop {
                    let wait = due
                        .values()
                        .map(|(at, _)| at.saturating_duration_since(Instant::now()))
                        .min();
                    let incoming = match wait {
                        Some(d) => rx.recv_timeout(d).ok(),
                        None => match rx.recv() {
                            Ok(n) => Some(n),
                            Err(_) => break,
                        },
                    };
                    if let Some(n) = incoming {
                        let now = Instant::now();
                        let (delay, second_pass) = match &n {
                            ShellNotice::Dir(_) => (Duration::from_millis(150), true),
                            ShellNotice::Item(_) => (Duration::from_millis(200), false),
                        };
                        match due.get_mut(&n) {
                            // Keep an already-armed first pass so continuous bursts don't starve updates.
                            Some((_, again)) if *again => {}
                            Some((at, again)) => {
                                *at = now + delay;
                                *again = second_pass;
                            }
                            None => {
                                due.insert(n, (now + delay, second_pass));
                            }
                        }
                    }
                    let now = Instant::now();
                    let ready: Vec<(ShellNotice, bool)> = due
                        .iter()
                        .filter(|(_, (at, _))| *at <= now)
                        .map(|(n, (_, again))| (n.clone(), *again))
                        .collect();
                    for (notice, again) in ready {
                        let (event, path) = match &notice {
                            ShellNotice::Dir(p) => (SHCNE_UPDATEDIR, p),
                            ShellNotice::Item(p) => (SHCNE_UPDATEITEM, p),
                        };
                        let wide = shell_path_wide(path);
                        // SAFETY: `wide` is a NUL-terminated UTF-16 path living through the call.
                        unsafe {
                            SHChangeNotify(
                                event as _,
                                SHCNF_PATHW | SHCNF_FLUSHNOWAIT,
                                wide.as_ptr().cast(),
                                std::ptr::null(),
                            )
                        };
                        if again {
                            due.insert(notice, (Instant::now() + Duration::from_millis(1200), false));
                        } else {
                            due.remove(&notice);
                        }
                    }
                    if due.is_empty() && due.capacity() > 256 {
                        due.shrink_to(64);
                    }
                }
            });
        tx
    });
    let _ = tx.send(notice);
}

/// Asks File Explorer to refresh a folder's contents (`SHCNE_UPDATEDIR`).
/// Uses a single coalescing worker thread so traversing many folders never
/// spawns unbounded OS threads.
fn tell_shell(folder: PathBuf) {
    send_shell_notice(ShellNotice::Dir(folder));
}

/// Asks File Explorer to refresh a single item's icon, Status column, size,
/// or timestamp in place (`SHCNE_UPDATEITEM`) without reloading the whole view.
fn tell_shell_item(item: PathBuf) {
    send_shell_notice(ShellNotice::Item(item));
}

/// Applies or clears the Explorer Status-column Shared (`👤`) and Read-only padlock
/// badges together on a dedicated background worker thread so `fetch_placeholders`
/// and `reconcile` never block on WinRT and one badge never clobbers the other.
fn queue_item_badges(
    path: PathBuf,
    shared: bool,
    read_only: bool,
    shared_icon: &str,
    shared_label: &str,
    readonly_icon: &str,
    readonly_label: &str,
) {
    if shared_icon.is_empty() && readonly_icon.is_empty() {
        return;
    }
    use std::sync::{mpsc, OnceLock};
    struct BadgeJob {
        path: PathBuf,
        shared: bool,
        read_only: bool,
        shared_icon: String,
        shared_label: String,
        readonly_icon: String,
        readonly_label: String,
    }
    static TX: OnceLock<mpsc::Sender<BadgeJob>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<BadgeJob>();
        let _ = std::thread::Builder::new()
            .name("betterdrive-shared-badges".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let mut props = Vec::with_capacity(2);
                    if job.shared && !job.shared_icon.is_empty() {
                        props.push(cloud_filter::properties::ItemProperty {
                            id: SHARED_PROP_ID,
                            value: job.shared_label,
                            icon: job.shared_icon,
                        });
                    }
                    if job.read_only && !job.readonly_icon.is_empty() {
                        props.push(cloud_filter::properties::ItemProperty {
                            id: READONLY_PROP_ID,
                            value: job.readonly_label,
                            icon: job.readonly_icon,
                        });
                    }
                    if cloud_filter::properties::set_item_properties(&job.path, &props).is_ok() {
                        ensure_unmodified_in_sync(&job.path);
                        tell_shell_item(job.path);
                    }
                }
            });
        tx
    });
    let _ = tx.send(BadgeJob {
        path,
        shared,
        read_only,
        shared_icon: shared_icon.to_owned(),
        shared_label: shared_label.to_owned(),
        readonly_icon: readonly_icon.to_owned(),
        readonly_label: readonly_label.to_owned(),
    });
}

/// Re-asserts `CF_IN_SYNC_STATE_IN_SYNC` on a BetterDrive placeholder when no
/// local bytes were modified (`modified_data_size() == 0`). Setting `FILE_ATTRIBUTE_READONLY`
/// or WinRT Explorer Status badges (`StorageProviderItemProperties::SetAsync`) can cause
/// `cldflt.sys` to clear the in-sync flag, leaving untouched cloud-only files stuck on `🔄`.
fn ensure_unmodified_in_sync(path: &Path) {
    if let Some(info) = placeholder_info(path) {
        if !info.blob().is_empty() && !info.is_in_sync() && info.modified_data_size() == 0 {
            let _ = with_mark(path, |p| p.mark_in_sync(true, None).map(|_| ()));
        }
    }
}

/// Applies `FILE_ATTRIBUTE_READONLY` on a file and re-asserts `IN_SYNC` if changing
/// the attribute caused Windows Cloud Files to clear the placeholder's in-sync bit.
fn set_file_readonly_keep_sync(path: &Path, read_only: bool) {
    if is_file_readonly(path) != read_only && set_file_readonly(path, read_only) {
        ensure_unmodified_in_sync(path);
    }
}

/// Applies local OS read-only enforcement (`FILE_ATTRIBUTE_READONLY` on files,
/// managed non-inheriting NTFS Deny-Create ACE on folders) and Explorer Status badges.
fn apply_item_permissions(path: &Path, entry: &Entry, filter: &Filter) {
    let ro_badge = entry.read_only || entry.locked;
    if entry.is_folder {
        let _ = set_dir_readonly_acl(path, entry.read_only);
    } else {
        set_file_readonly_keep_sync(path, ro_badge);
    }
    if entry.shared || ro_badge {
        queue_item_badges(
            path.to_owned(),
            entry.shared,
            ro_badge,
            &filter.shared_icon,
            &filter.shared_label,
            &filter.readonly_icon,
            &filter.readonly_label,
        );
    }
}

/// Is the folder of this presentation registered with Windows?
pub fn is_registered(presentation: &Presentation) -> Result<bool, Error> {
    identity(presentation)?
        .is_registered()
        .map_err(system("reading the registration"))
}

/// Removes the registration. Files already downloaded become ordinary
/// files; the others disappear from the folder. Managed NTFS read-only ACLs and
/// `FILE_ATTRIBUTE_READONLY` flags are cleared before unregistering so no locked
/// items remain on disk. Nothing changes in the source.
pub fn unregister(presentation: &Presentation) -> Result<(), Error> {
    let id = identity(presentation)?;
    if id.is_registered().map_err(system("reading the registration"))? {
        if let Ok(info) = id.info() {
            let root_path = info.path();
            crate::takeover::redirect_explorer_away_from_paths(&[root_path.as_path()]);
            clear_all_readonly_state(&root_path);
        }
        id.unregister().map_err(system("removing the registration"))?;
    }
    Ok(())
}

pub(crate) fn is_dir_listed(path: &Path) -> bool {
    listed(path)
}

/// Has Windows already populated this folder's children?
///
/// Checks `CF_PLACEHOLDER_STATE_PARTIAL` via `CfGetPlaceholderStateFromFileInfo`
/// (with `PHCM_EXPOSE_PLACEHOLDERS`) in addition to `FILE_ATTRIBUTE_RECALL_ON_OPEN`,
/// because Windows marks unpopulated directory placeholders as partial and can hide
/// placeholder attributes from `symlink_metadata()` under default compatibility mode.
fn listed(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0 {
        return false;
    }
    let Ok(placeholder) = open_attr_placeholder(path, false) else {
        return false;
    };
    match placeholder.state() {
        Ok(Some(state)) => !state.partial(),
        // Plain local directory (not a placeholder): already locally populated.
        Ok(None) => true,
        Err(_) => false,
    }
}

/// Opens a file or directory for placeholder metadata/attribute operations
/// without hydrating file contents or contesting Explorer's read handles.
pub(crate) fn open_attr_placeholder(path: &Path, write_attrs: bool) -> std::io::Result<Placeholder> {
    let access = if write_attrs {
        FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES
    } else {
        0
    };
    std::fs::OpenOptions::new()
        .access_mode(access)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map(Placeholder::from)
}

/// Opens a placeholder with `WRITE_DAC` + attribute access (no `WRITE_DATA`), which
/// succeeds on `FILE_ATTRIBUTE_READONLY` files owned by the user and satisfies
/// `CfSetInSyncState`'s documented `WRITE_DATA || WRITE_DAC` requirement without
/// clearing `FILE_ATTRIBUTE_READONLY` or hydrating the file.
fn open_dac_placeholder(path: &Path) -> std::io::Result<Placeholder> {
    std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | WRITE_DAC)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map(Placeholder::from)
}

/// Checks via `CfGetPlaceholderStateFromAttributeTag` (pure in-memory bit test, zero
/// file handles) whether a `WIN32_FIND_DATAW` entry is a cloud placeholder marked in-sync.
fn placeholder_is_cloud_in_sync(attrs: u32, reparse_tag: u32) -> bool {
    use windows_sys::Win32::Storage::CloudFilters::{
        CfGetPlaceholderStateFromAttributeTag, CF_PLACEHOLDER_STATE_INVALID, CF_PLACEHOLDER_STATE_IN_SYNC,
        CF_PLACEHOLDER_STATE_PLACEHOLDER,
    };
    // SAFETY: inspects only the caller-supplied attribute and reparse tag integers.
    let state = unsafe { CfGetPlaceholderStateFromAttributeTag(attrs, reparse_tag) };
    state != CF_PLACEHOLDER_STATE_INVALID
        && state & CF_PLACEHOLDER_STATE_PLACEHOLDER != 0
        && state & CF_PLACEHOLDER_STATE_IN_SYNC != 0
}

/// Checks via attributes and reparse tag (zero file handles) whether a directory
/// is already populated (`Some(true)`), unpopulated (`Some(false)`), or needs an
/// explicit `listed()` check (`None`).
pub(crate) fn dir_is_populated_from_attr_tag(attrs: u32, reparse_tag: u32) -> Option<bool> {
    if attrs & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0 {
        return Some(false);
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return Some(true);
    }
    use windows_sys::Win32::Storage::CloudFilters::{
        CfGetPlaceholderStateFromAttributeTag, CF_PLACEHOLDER_STATE_INVALID, CF_PLACEHOLDER_STATE_PARTIAL,
    };
    // SAFETY: inspects only the caller-supplied attribute and reparse tag integers.
    let state = unsafe { CfGetPlaceholderStateFromAttributeTag(attrs, reparse_tag) };
    if state == CF_PLACEHOLDER_STATE_INVALID {
        None
    } else {
        Some(state & CF_PLACEHOLDER_STATE_PARTIAL == 0)
    }
}

/// Lists direct children of `dir` using `FindFirstFileW`/`FindNextFileW`, returning
/// `(name, dwFileAttributes, dwReserved0)` with zero per-child metadata syscalls.
fn find_dir_entries(dir: &Path) -> Option<Vec<(String, u32, u32)>> {
    find_dir_entries_with_size(dir)
        .ok()
        .map(|entries| entries.into_iter().map(|(n, a, r, _)| (n, a, r)).collect())
}

/// Builds a NUL-terminated UTF-16 `\\?\` extended-length search pattern (`<dir>\*`)
/// so `FindFirstFileW` handles paths exceeding `MAX_PATH` (260 UTF-16 code units)
/// as well as trailing dots/spaces in SharePoint/OneDrive folder names.
fn extended_find_pattern(dir: &Path) -> std::io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;

    let abs = std::path::absolute(dir)?;
    let raw: Vec<u16> = abs.as_os_str().encode_wide().collect();
    let verbatim_disk = [b'\\' as u16, b'\\' as u16, b'?' as u16, b'\\' as u16];
    let verbatim_dev = [b'\\' as u16, b'\\' as u16, b'.' as u16, b'\\' as u16];
    let unc = [b'\\' as u16, b'\\' as u16];

    let mut pattern = Vec::with_capacity(raw.len() + 10);
    if raw.starts_with(&verbatim_disk) || raw.starts_with(&verbatim_dev) {
        pattern.extend_from_slice(&raw);
    } else if raw.starts_with(&unc) {
        pattern.extend_from_slice(&[
            b'\\' as u16,
            b'\\' as u16,
            b'?' as u16,
            b'\\' as u16,
            b'U' as u16,
            b'N' as u16,
            b'C' as u16,
            b'\\' as u16,
        ]);
        pattern.extend(
            raw[2..]
                .iter()
                .map(|&c| if c == b'/' as u16 { b'\\' as u16 } else { c }),
        );
    } else {
        pattern.extend_from_slice(&verbatim_disk);
        pattern.extend(raw.iter().map(|&c| if c == b'/' as u16 { b'\\' as u16 } else { c }));
    }
    if !matches!(pattern.last().copied(), Some(b) if b == b'\\' as u16) {
        pattern.push(b'\\' as u16);
    }
    pattern.push(b'*' as u16);
    pattern.push(0);
    Ok(pattern)
}

/// Lists direct children of `dir` using `FindFirstFileW`/`FindNextFileW`, returning
/// `(name, dwFileAttributes, dwReserved0, file_size)` with zero per-child metadata syscalls.
pub(crate) fn find_dir_entries_with_size(dir: &Path) -> std::io::Result<Vec<(String, u32, u32, u64)>> {
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, FindNextFileW, WIN32_FIND_DATAW};

    let pattern = extended_find_pattern(dir)?;

    let mut data = WIN32_FIND_DATAW::default();
    // SAFETY: `pattern` is NUL-terminated UTF-16 and `data` is a valid `WIN32_FIND_DATAW`.
    let handle = unsafe { FindFirstFileW(pattern.as_ptr(), &mut data) };
    if handle == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32)
            || err.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32)
        {
            return Ok(Vec::new());
        }
        return Err(err);
    }
    let mut entries = Vec::new();
    loop {
        let len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        let name = String::from_utf16_lossy(&data.cFileName[..len]);
        if name != "." && name != ".." {
            let file_size = ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
            entries.push((name, data.dwFileAttributes, data.dwReserved0, file_size));
        }
        // SAFETY: `handle` is valid and `data` is writable.
        if unsafe { FindNextFileW(handle, &mut data) } == 0 {
            break;
        }
    }
    // SAFETY: closes the valid search handle returned by `FindFirstFileW`.
    unsafe {
        FindClose(handle);
    }
    Ok(entries)
}

/// Reads a placeholder's metadata without hydrating it or acquiring an oplock.
/// Uses a compact 512-byte identity buffer first (covering normal `id\0version` marks)
/// and falls back to the full 4 KiB buffer only if needed.
pub(crate) fn placeholder_info(path: &Path) -> Option<PlaceholderInfo> {
    let placeholder = open_attr_placeholder(path, false)
        .ok()
        .or_else(|| Placeholder::open(path).ok())?;
    match placeholder.fixed_size_info(512) {
        Ok(info) => info,
        Err(_) => placeholder.info().ok().flatten(),
    }
}

/// Inspects a directory using a single Win32 handle to determine both whether it carries
/// Cloud Files placeholder metadata and whether it is unpopulated (`FILE_ATTRIBUTE_RECALL_ON_OPEN`
/// or `CF_PLACEHOLDER_STATE_PARTIAL`).
pub(crate) fn inspect_dir_placeholder(path: &Path, attrs: u32) -> (bool, bool) {
    let recall_on_open = attrs & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0;
    let Some(placeholder) = open_attr_placeholder(path, false)
        .ok()
        .or_else(|| Placeholder::open(path).ok())
    else {
        return (false, recall_on_open);
    };
    let is_placeholder = match placeholder.fixed_size_info(512) {
        Ok(info) => info.is_some(),
        Err(_) => placeholder.info().ok().flatten().is_some(),
    };
    let is_unpopulated = if recall_on_open {
        true
    } else {
        matches!(placeholder.state(), Ok(Some(st)) if st.partial())
    };
    (is_placeholder, is_unpopulated)
}

/// The mark of a placeholder, or `None` for anything that is not one of ours.
fn mark_at(path: &Path) -> Option<Vec<u8>> {
    let info = placeholder_info(path)?;
    (!info.blob().is_empty()).then(|| info.blob().to_vec())
}

/// Sets a placeholder's pin state on a file or directory without hydrating it.
pub(crate) fn set_pin_state(path: &Path, state: PinState) -> Result<(), String> {
    let first = match open_attr_placeholder(path, true)
        .map_err(|e| e.to_string())
        .and_then(|mut p| {
            p.mark_pin(state, PinOptions::default())
                .map(|_| ())
                .map_err(|e| e.to_string())
        }) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    Placeholder::options()
        .write_access()
        .open(path)
        .map_err(|e| e.to_string())
        .and_then(|mut p| {
            p.mark_pin(state, PinOptions::default())
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
        .map_err(|second| format!("{first}; then {second}"))
}

/// Turns an ordinary file into one of ours, known as sent: it carries the
/// mark and counts as in sync when `in_sync` is true.
fn mark_file_state(path: &Path, blob: Vec<u8>, in_sync: bool) -> Result<(), String> {
    let _ro = WritableFileGuard::acquire(path);
    let options = || {
        let base = ConvertOptions::default().blob(blob.clone());
        if in_sync {
            base.mark_in_sync()
        } else {
            base
        }
    };
    type PlaceholderOpener<'a> = (&'static str, Box<dyn Fn() -> Result<Placeholder, String> + 'a>);
    let mut said = Vec::new();
    let ways: [PlaceholderOpener<'_>; 3] = [
        (
            "write",
            Box::new(|| {
                Placeholder::options()
                    .write_access()
                    .open(path)
                    .map_err(|e| e.to_string())
            }),
        ),
        (
            "exclusive",
            Box::new(|| {
                Placeholder::options()
                    .exclusive()
                    .write_access()
                    .open(path)
                    .map_err(|e| e.to_string())
            }),
        ),
        (
            "file",
            Box::new(|| {
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                    .map(Placeholder::from)
                    .map_err(|e| e.to_string())
            }),
        ),
    ];
    for (way, open) in ways {
        let converted = open().and_then(|mut placeholder| {
            placeholder
                .convert_to_placeholder(options(), None)
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
        match converted {
            Ok(()) => return Ok(()),
            Err(e) => said.push(format!("{way}: {e}")),
        }
    }
    Err(said.join("; "))
}

/// Converts an existing plain NTFS directory into a BetterDrive Cloud Files placeholder.
///
/// Empty directories are marked with `CF_CONVERT_FLAG_ENABLE_ON_DEMAND_POPULATION` so
/// Windows asks [`Filter::fetch_placeholders`] when opened; non-empty directories fall back
/// to a populated placeholder so existing resident children remain accessible.
/// Returns `Ok(true)` when on-demand population was enabled.
fn adopt_existing_dir_placeholder(path: &Path, entry: &Entry) -> Result<bool, String> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::CloudFilters::{
        CfConvertToPlaceholder, CF_CONVERT_FLAG_ENABLE_ON_DEMAND_POPULATION, CF_CONVERT_FLAG_MARK_IN_SYNC,
    };

    let is_empty = std::fs::read_dir(path)
        .map(|mut rd| rd.next().is_none())
        .unwrap_or(false);
    let handle = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES | WRITE_DAC)
        .share_mode(0x7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|e| e.to_string())?;
    let blob = mark(entry);
    if is_empty {
        // SAFETY: `handle` is an open directory handle with attribute/DAC write access
        // and `blob` points to `blob.len()` valid bytes for the duration of the call.
        let hr = unsafe {
            CfConvertToPlaceholder(
                handle.as_raw_handle() as HANDLE,
                blob.as_ptr().cast(),
                blob.len() as u32,
                CF_CONVERT_FLAG_MARK_IN_SYNC | CF_CONVERT_FLAG_ENABLE_ON_DEMAND_POPULATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if hr >= 0 {
            return Ok(true);
        }
    }
    // SAFETY: `handle` is an open directory handle with attribute/DAC write access
    // and `blob` points to `blob.len()` valid bytes for the duration of the call.
    let hr = unsafe {
        CfConvertToPlaceholder(
            handle.as_raw_handle() as HANDLE,
            blob.as_ptr().cast(),
            blob.len() as u32,
            CF_CONVERT_FLAG_MARK_IN_SYNC,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if hr >= 0 {
        Ok(false)
    } else {
        Err(std::io::Error::from_raw_os_error(hr).to_string())
    }
}

fn root_has_unmarked_entries(root: &Path, source: &dyn Source) -> bool {
    if !listed(root) {
        return false;
    }
    let Ok(entries) = find_dir_entries_with_size(root) else {
        return false;
    };
    entries.into_iter().any(|(name, attrs, reparse_tag, _)| {
        let is_symlink = attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
            && (reparse_tag == IO_REPARSE_TAG_SYMLINK || reparse_tag == IO_REPARSE_TAG_MOUNT_POINT);
        !is_symlink && attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 && !source.stays_local(&name)
    })
}

fn mark_file(path: &Path, blob: Vec<u8>) -> Result<(), String> {
    mark_file_state(path, blob, true)
}

/// Runs a change of mark on a file of ours. The handle Windows lends for this
/// stops being valid as soon as another program opens the file, so an
/// ordinary handle is tried when it does.
fn with_mark<F, E>(path: &Path, change: F) -> Result<(), String>
where
    F: Fn(&mut Placeholder) -> Result<(), E>,
    E: std::fmt::Display,
{
    let lent = Placeholder::options()
        .write_access()
        .open(path)
        .map_err(|e| e.to_string())
        .and_then(|mut placeholder| change(&mut placeholder).map_err(|e| e.to_string()));
    let first = match lent {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    let dac = open_dac_placeholder(path)
        .map_err(|e| e.to_string())
        .and_then(|mut placeholder| change(&mut placeholder).map_err(|e| e.to_string()));
    if dac.is_ok() {
        return Ok(());
    }
    let attr = open_attr_placeholder(path, true)
        .map_err(|e| e.to_string())
        .and_then(|mut placeholder| change(&mut placeholder).map_err(|e| e.to_string()));
    let second = match attr {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    let plain = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map(Placeholder::from)
        .map_err(|e| e.to_string())
        .and_then(|mut placeholder| change(&mut placeholder).map_err(|e| e.to_string()));
    plain.map_err(|third| format!("{first}; then {second}; then {third}"))
}

/// Names are compared as Windows does: without regard to case.
fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// True when no byte of the file was written since it was downloaded.
fn unmodified(path: &Path) -> bool {
    placeholder_info(path).is_some_and(|i| i.modified_data_size() == 0)
}

/// True for a placeholder of ours that holds no unsent local change.
fn in_sync(path: &Path) -> bool {
    placeholder_info(path).is_some_and(|i| !i.blob().is_empty() && i.is_in_sync())
}

/// True when `path` is a BetterDrive Cloud Files placeholder marked in-sync
/// with zero locally modified bytes (`InSync && ModifiedDataSize == 0`).
pub fn is_placeholder_in_sync(path: &Path) -> bool {
    placeholder_info(path).is_some_and(|i| !i.blob().is_empty() && i.is_in_sync() && i.modified_data_size() == 0)
}

/// Read the identity and synchronization state from the same Cloud Files
/// snapshot. A path, an empty queue, or an unmarked local file is insufficient.
pub fn synced_identity(path: &Path) -> Option<(String, String)> {
    let info = placeholder_info(path)?;
    if !info.is_in_sync() || info.modified_data_size() != 0 {
        return None;
    }
    let (id, version) = read_mark(info.blob())?;
    (!id.is_empty()).then(|| (id.to_owned(), version.to_owned()))
}

/// Hydrates a dehydrated Cloud Files file placeholder on demand so its full bytes
/// are cached locally and Explorer updates its icon from cloud to local in-sync.
///
/// Safe to invoke from a short-lived helper process: skips files that are already
/// hydrated locally (`Ok(false)`), runs `Placeholder::hydrate(..)`, and notifies the
/// Windows Shell synchronously (`Ok(true)`).
pub fn hydrate_placeholder(path: &Path) -> Result<bool, String> {
    use windows_sys::Win32::UI::Shell::{
        SHChangeNotify, SHCNE_UPDATEDIR, SHCNE_UPDATEITEM, SHCNF_FLUSHNOWAIT, SHCNF_PATHW,
    };

    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return Ok(false);
    };
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS == 0 {
        return Ok(false);
    }
    let placeholder = open_attr_placeholder(path, false)
        .or_else(|_| std::fs::File::open(path).map(Placeholder::from))
        .map_err(|e| e.to_string())?;
    let mut placeholder = placeholder;
    placeholder.hydrate(..).map_err(|e| e.to_string())?;
    let wide = shell_path_wide(path);
    // SAFETY: `wide` is a NUL-terminated UTF-16 path living through the synchronous call.
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEITEM as _,
            SHCNF_PATHW | SHCNF_FLUSHNOWAIT,
            wide.as_ptr().cast(),
            std::ptr::null(),
        );
    }
    if let Some(parent) = path.parent() {
        let parent_wide = shell_path_wide(parent);
        // SAFETY: `parent_wide` is a NUL-terminated UTF-16 path living through the synchronous call.
        unsafe {
            SHChangeNotify(
                SHCNE_UPDATEDIR as _,
                SHCNF_PATHW | SHCNF_FLUSHNOWAIT,
                parent_wide.as_ptr().cast(),
                std::ptr::null(),
            );
        }
    }
    Ok(true)
}

/// Frees the disk space of every file under `root` that is safely at the
/// source: its content is removed here and downloaded again when opened.
/// Files changed here and not sent, and files in use, are left alone.
/// Returns how many files were freed and their bytes.
pub fn free_space(root: &Path) -> (u64, u64) {
    free_space_with_progress(root, |_, _| {})
}

/// Like [`free_space`], invoking `on_progress(files_freed, bytes_freed)` as each file is freed.
pub fn free_space_with_progress(root: &Path, mut on_progress: impl FnMut(u64, u64)) -> (u64, u64) {
    // One file, from its menu.
    if std::fs::symlink_metadata(root).is_ok_and(|m| m.is_file()) {
        let res = free_file(root).map_or((0, 0), |bytes| (1, bytes));
        if res.0 > 0 {
            on_progress(res.0, res.1);
        }
        return res;
    }
    let mut freed = (0, 0);
    let mut folders = vec![root.to_owned()];
    while let Some(dir) = folders.pop() {
        // A folder never opened holds nothing on disk.
        if !listed(&dir) {
            continue;
        }
        let Ok(children) = std::fs::read_dir(&dir) else {
            continue;
        };
        for child in children.flatten() {
            let Ok(ft) = child.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = child.path();
            if ft.is_dir() {
                folders.push(path);
            } else if let Some(bytes) = free_file(&path) {
                freed.0 += 1;
                freed.1 += bytes;
                on_progress(freed.0, freed.1);
            }
        }
    }
    if freed.0 > 0 {
        let label = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| root.display().to_string());
        bd_activity::log_info(
            "folder",
            &label,
            format!("Free up space finished: {} file(s), {} bytes freed", freed.0, freed.1),
        );
    }
    freed
}

/// Measures the actual on-disk bytes of hydrated and local files under `root`
/// without triggering Cloud Files hydration or populating unpopulated folders.
/// Returns `(files_on_disk, bytes_on_disk)`.
pub fn disk_usage(root: &Path) -> (u64, u64) {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        FileFullDirectoryInfo, GetFileInformationByHandleEx, FILE_FULL_DIR_INFO, FILE_LIST_DIRECTORY,
    };

    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
    let started = Instant::now();
    if !listed(root) {
        return (0, 0);
    }

    let mut files = 0u64;
    let mut bytes = 0u64;
    // 64 KiB 8-byte-aligned buffer reused across every directory to avoid heap churn.
    let mut buf = vec![0u64; 8192];
    let buf_bytes = (buf.len() * std::mem::size_of::<u64>()) as u32;
    let mut folders: Vec<(PathBuf, bool)> = vec![(root.to_owned(), false)];

    while let Some((dir, check_listed)) = folders.pop() {
        // An unpopulated folder holds nothing on disk; never force-list it.
        if check_listed && !listed(&dir) {
            continue;
        }
        let Ok(dir_handle) = std::fs::OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(&dir)
        else {
            continue;
        };
        let handle = dir_handle.as_raw_handle() as HANDLE;

        loop {
            // SAFETY: `handle` is an open directory handle and `buf` is 8-byte aligned with size `buf_bytes`.
            let ok = unsafe {
                GetFileInformationByHandleEx(handle, FileFullDirectoryInfo, buf.as_mut_ptr().cast(), buf_bytes)
            };
            if ok == 0 {
                break;
            }
            let base = buf.as_ptr().cast::<u8>();
            let mut offset = 0usize;
            loop {
                if offset + std::mem::size_of::<FILE_FULL_DIR_INFO>() > buf_bytes as usize {
                    break;
                }
                // SAFETY: `offset` points to an 8-byte-aligned `FILE_FULL_DIR_INFO` inside `buf`.
                let info = unsafe { &*(base.add(offset).cast::<FILE_FULL_DIR_INFO>()) };
                let name_len = (info.FileNameLength / 2) as usize;
                // SAFETY: `FileName` holds `name_len` UTF-16 code units inside `buf`.
                let name_u16 = unsafe { std::slice::from_raw_parts(info.FileName.as_ptr(), name_len) };
                let is_dot = name_u16 == [b'.' as u16] || name_u16 == [b'.' as u16, b'.' as u16];
                if !is_dot {
                    let attrs = info.FileAttributes;
                    let reparse_tag = if attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                        info.EaSize
                    } else {
                        0
                    };
                    let is_known_symlink = attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
                        && (reparse_tag == IO_REPARSE_TAG_SYMLINK || reparse_tag == IO_REPARSE_TAG_MOUNT_POINT);
                    if !is_known_symlink {
                        let sub_path = dir.join(OsString::from_wide(name_u16));
                        let symlink_fallback = attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
                            && reparse_tag == 0
                            && std::fs::symlink_metadata(&sub_path).is_ok_and(|m| m.file_type().is_symlink());
                        if !symlink_fallback {
                            if attrs & FILE_ATTRIBUTE_DIRECTORY != 0 {
                                match dir_is_populated_from_attr_tag(attrs, reparse_tag) {
                                    Some(true) => folders.push((sub_path, false)),
                                    Some(false) => {}
                                    None => folders.push((sub_path, true)),
                                }
                            } else {
                                let on_disk =
                                    if attrs & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_OFFLINE) == 0 {
                                        info.EndOfFile.max(0) as u64
                                    } else if info.AllocationSize <= 0 {
                                        0
                                    } else {
                                        placeholder_info(&sub_path)
                                            .map(|pi| pi.on_disk_data_size().max(0) as u64)
                                            .unwrap_or(0)
                                    };
                                if on_disk > 0 {
                                    files += 1;
                                    bytes = bytes.saturating_add(on_disk);
                                }
                            }
                        }
                    }
                }
                if info.NextEntryOffset == 0 {
                    break;
                }
                offset += info.NextEntryOffset as usize;
            }
        }
    }
    let duration_ms = started.elapsed().as_millis() as u64;
    if duration_ms >= 250 {
        tracing::warn!(target: "bd::cloudfiles", files, bytes, duration_ms, "slow disk_usage walk");
    } else {
        tracing::debug!(target: "bd::cloudfiles", files, bytes, duration_ms, "disk_usage complete");
    }
    (files, bytes)
}

/// Dehydrates an in-sync placeholder file and clears `PinState::Unpinned`.
/// Tries `CfUpdatePlaceholder(..., DEHYDRATE)` with an oplock handle first,
/// then falls back to `CfDehydratePlaceholder` (`FileExt::dehydrate`) on an
/// exclusive metadata-only handle.
fn dehydrate_file(path: &Path, blob: &[u8]) -> Result<(), String> {
    let _ro_guard = WritableFileGuard::acquire(path);
    let first = Placeholder::options()
        .exclusive()
        .write_access()
        .open(path)
        .map_err(|e| e.to_string())
        .and_then(|mut placeholder| {
            let options = UpdateOptions::default()
                .blob(blob)
                .dehydrate()
                .mark_in_sync()
                .update_if_in_sync();
            placeholder.update(options, None).map_err(|e| e.to_string())?;
            let pin_cleared = placeholder
                .mark_pin(PinState::Unspecified, PinOptions::default())
                .is_ok();
            drop(placeholder);
            if !pin_cleared {
                let _ = set_pin_state(path, PinState::Unspecified);
            }
            Ok(())
        });
    let first_err = match first {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .share_mode(0)
        .open(path)
        .map_err(|e| format!("{first_err}; then {e}"))?;
    file.dehydrate(..).map_err(|e| format!("{first_err}; then {e}"))?;
    let mut placeholder = Placeholder::from(file);
    let _ = placeholder.mark_in_sync(true, None);
    let pin_cleared = placeholder
        .mark_pin(PinState::Unspecified, PinOptions::default())
        .is_ok();
    drop(placeholder);
    if !pin_cleared {
        let _ = set_pin_state(path, PinState::Unspecified);
    }
    Ok(())
}

/// Removes the content of one file that is safely in the source. Returns the
/// bytes freed, `None` when the file was left as it is.
fn free_file(path: &Path) -> Option<u64> {
    let info = placeholder_info(path)?;
    let on_disk = info.on_disk_data_size().max(0) as u64;
    if info.blob().is_empty() || !info.is_in_sync() || info.pin_state() == PinState::Pinned || on_disk == 0 {
        return None;
    }
    let blob = info.blob().to_vec();
    dehydrate_file(path, &blob).ok()?;
    tell_shell_item(path.to_owned());
    if let Some(parent) = path.parent() {
        tell_shell(parent.to_owned());
    }
    Some(on_disk)
}

/// Removes an item that is gone from the source, keeping anything that only
/// exists here: new files, and files modified since they were downloaded.
/// True when nothing is left.
fn remove_synced(path: &Path) -> bool {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return true;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    if !meta.is_dir() {
        let mut _ro = WritableFileGuard::acquire(path);
        let removed = in_sync(path) && std::fs::remove_file(path).is_ok();
        if removed {
            _ro.disarm();
        }
        return removed;
    }
    let mut _dir_guard = WritableDirGuard::acquire(path);
    // An unpopulated partial directory is normally empty: remove it directly
    // without `read_dir`. If an older build left placeholders inside it, fall
    // through only on `DirectoryNotEmpty` to clean up already-present entries.
    if !listed(path) {
        match std::fs::remove_dir(path) {
            Ok(()) => {
                _dir_guard.disarm();
                return true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {}
            Err(_) => return false,
        }
    }
    let mut empty = true;
    if let Ok(children) = std::fs::read_dir(path) {
        for child in children.flatten() {
            empty &= remove_synced(&child.path());
        }
    }
    if empty && std::fs::remove_dir(path).is_ok() {
        _dir_guard.disarm();
        true
    } else {
        false
    }
}

/// Downloads the new remote content of a pinned ("Always keep on this device")
/// file into a temp file and updates the pinned placeholder without dehydrating it.
fn update_pinned(path: &Path, entry: &Entry, new_mark: &[u8], ctx: &WorkerContext) -> Result<(), String> {
    use std::io::Write as _;
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if !in_sync(path) {
        return Err("local edits not yet synced".into());
    }
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("betterdrive-pin-{}-{serial}.tmp", std::process::id()));
    let fetch_res: Result<(), String> = (|| {
        let mut out = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
        let mut hasher = bd_hash::QuickXor::new();
        let mut written = 0u64;
        for (offset, len) in chunks(0, entry.size) {
            let bytes = ctx.source.read(&entry.id, offset, len)?;
            out.write_all(&bytes).map_err(|e| e.to_string())?;
            hasher.update(&bytes);
            written += bytes.len() as u64;
        }
        out.sync_all().map_err(|e| e.to_string())?;
        if written != entry.size {
            return Err("remote file size changed during download".into());
        }
        if let Some(expected) = entry.hash.as_deref().filter(|h| !h.is_empty()) {
            let actual = hasher.finalize_base64();
            if actual != expected {
                return Err(format!("quickXorHash mismatch: expected {expected}, got {actual}"));
            }
        }
        Ok(())
    })();
    if let Err(e) = fetch_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    let replace_res = ctx.as_own(&entry.id, || -> Result<(), String> {
        let mut ro_guard = WritableFileGuard::acquire(path);
        if !in_sync(path) {
            return Err("local edits appeared during download".into());
        }
        let mut src = std::fs::File::open(&tmp).map_err(|e| e.to_string())?;
        let mut dst = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .share_mode(0)
            .open(path)
            .map_err(|e| e.to_string())?;
        std::io::copy(&mut src, &mut dst).map_err(|e| e.to_string())?;
        dst.sync_all().map_err(|e| e.to_string())?;
        drop(dst);
        let res = with_mark(path, |placeholder| {
            let options = UpdateOptions::default()
                .metadata(metadata(entry))
                .blob(new_mark)
                .mark_in_sync();
            placeholder.update(options, None).map(|_| ())
        });
        if res.is_ok() {
            ro_guard.disarm();
            set_file_readonly_keep_sync(path, entry.read_only || entry.locked);
        }
        res
    });
    let _ = std::fs::remove_file(&tmp);
    replace_res
}

fn log_refresh_summary(filter: &Filter, done: Refreshed) {
    if done == Refreshed::default() {
        return;
    }
    let mut parts = Vec::new();
    if done.created > 0 {
        parts.push(format!("+{} created", done.created));
    }
    if done.updated > 0 {
        parts.push(format!("~{} updated", done.updated));
    }
    if done.renamed > 0 {
        parts.push(format!("{} renamed", done.renamed));
    }
    if done.removed > 0 {
        parts.push(format!("-{} removed", done.removed));
    }
    if done.skipped > 0 {
        parts.push(format!("{} skipped", done.skipped));
    }
    bd_activity::log_info(
        "folder",
        &filter.folder_label(),
        format!("Refreshed folder: {}", parts.join(", ")),
    );
}

/// Normalizes `(rel_path, folder_id)` refresh targets against `root`, deduplicating
/// case-insensitively and sorting shallowest-first so parent directories are reconciled
/// before any child directories.
fn deduplicate_refresh_folders(root: &Path, targets: &[(PathBuf, String)]) -> Vec<(PathBuf, String)> {
    let mut seen: HashSet<String> = HashSet::with_capacity(targets.len());
    let mut deduped: Vec<(PathBuf, String)> = Vec::with_capacity(targets.len());
    for (rel, folder_id) in targets {
        let mut full = root.to_path_buf();
        for comp in rel.components() {
            if let std::path::Component::Normal(part) = comp {
                full.push(part);
            }
        }
        let key = path_key(&full).replace('/', "\\");
        if seen.insert(key) {
            deduped.push((full, folder_id.clone()));
        }
    }
    deduped.sort_by(|(a, _), (b, _)| {
        a.components()
            .count()
            .cmp(&b.components().count())
            .then_with(|| path_key(a).cmp(&path_key(b)))
    });
    deduped
}

fn reconcile(
    dir: &Path,
    check_listed: bool,
    folder_id: &str,
    filter: &Filter,
    done: &mut Refreshed,
) -> Result<(), Error> {
    let subdirs = reconcile_dir(dir, check_listed, folder_id, filter, done)?;
    // Drop `wanted`, `by_id` and `present` before recursing so peak RAM stays O(single dir).
    for (sub_path, sub_id, sub_check_listed) in subdirs {
        reconcile(&sub_path, sub_check_listed, &sub_id, filter, done)?;
    }
    Ok(())
}

fn reconcile_dir(
    dir: &Path,
    check_listed: bool,
    folder_id: &str,
    filter: &Filter,
    done: &mut Refreshed,
) -> Result<Vec<(PathBuf, String, bool)>, Error> {
    if check_listed && !listed(dir) {
        return Ok(Vec::new());
    }
    let dir_started = Instant::now();
    let before = *done;
    let skipped_before = done.skipped;
    let mut subdirs: Vec<(PathBuf, String, bool)> = Vec::new();
    {
        let mut dir_changed = false;
        let mut updated_items: Vec<PathBuf> = Vec::new();
        let source = filter.source.as_ref();
        let wanted = source.children(folder_id).map_err(Error::Source)?;
        let protected = if same_path(dir, &filter.root) {
            source.protected_root_folders().map_err(Error::Source)?
        } else {
            Vec::new()
        };
        let by_id: HashMap<&str, &Entry> = wanted.iter().map(|e| (e.id.as_str(), e)).collect();
        let mut present = HashSet::new();
        let _dir_guard = WritableDirGuard::acquire(dir);
        let dir_entries = match find_dir_entries_with_size(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound && dir != filter.root.as_path() => {
                return Ok(Vec::new());
            }
            Err(err) => return Err(system("reading the folder")(err)),
        };
        for (item_name, attrs, reparse_tag, file_size) in dir_entries {
            let is_symlink = attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
                && (reparse_tag == IO_REPARSE_TAG_SYMLINK || reparse_tag == IO_REPARSE_TAG_MOUNT_POINT);
            if is_symlink {
                continue;
            }
            let mut path = dir.join(&item_name);
            let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
            let is_hydrated = attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS == 0;
            let is_pinned = attrs & FILE_ATTRIBUTE_PINNED != 0;
            // Anything without a mark was put there by someone else: leave it.
            let Some(info) = placeholder_info(&path) else { continue };
            if info.blob().is_empty() {
                continue;
            }
            let found = info.blob();
            let Some((id, version)) = read_mark(found) else {
                continue;
            };
            // Never touch a placeholder temporarily renamed to a backup name during an
            // atomic safe-save (`ReplaceFileW` / Office): keep `id` in `present` so we
            // neither rename the backup back over the replacement nor create a duplicate.
            if filter.is_swap_backup(id) || filter.source.stays_local(&item_name) {
                present.insert(id.to_owned());
                continue;
            }
            // Removing or renaming a redirected Desktop would strand the
            // shell. Keep it available for explicit recovery by the user.
            if profile_conflict(&protected, &item_name, Some(id), by_id.get(id).copied()) {
                present.insert(id.to_owned());
                filter.note(format!("kept Windows folder {} after a remote change", path.display()));
                done.skipped += 1;
                continue;
            }
            let Some(entry) = by_id.get(id).copied() else {
                // Provisional offline folder (`local:<seq>`) that was replayed and remapped to
                // a real OneDrive ID: update its placeholder mark in-place instead of removing it.
                if id.starts_with("local:") && is_dir {
                    if let Some(real) = wanted
                        .iter()
                        .find(|e| e.is_folder && !present.contains(&e.id) && same_name(&item_name, &e.name))
                    {
                        let new_mark = mark(real);
                        if with_mark(&path, |p| {
                            p.update(UpdateOptions::default().blob(&new_mark).mark_in_sync(), None)
                                .map(|_| ())
                        })
                        .is_ok()
                        {
                            present.insert(real.id.clone());
                            apply_item_permissions(&path, real, filter);
                            updated_items.push(path.clone());
                            match dir_is_populated_from_attr_tag(attrs, reparse_tag) {
                                Some(true) => subdirs.push((path, real.id.clone(), false)),
                                Some(false) => {}
                                None => subdirs.push((path, real.id.clone(), true)),
                            }
                            continue;
                        }
                    }
                }
                // Gone from the source. What was changed here and not sent stays.
                if filter.as_own(id, || remove_synced(&path)) {
                    filter.clear_swap_base(&path_key(&path));
                    done.removed += 1;
                    dir_changed = true;
                } else {
                    filter.note(format!("kept {}: changed here and gone from OneDrive", path.display()));
                    done.skipped += 1;
                }
                continue;
            };
            present.insert(id.to_owned());
            if item_name != entry.name.as_str() && !filter.is_moving(id) {
                let Some(target) = safe_entry_path(dir, entry) else {
                    filter.note(format!(
                        "skipped renaming {} to unsafe remote name {:?}",
                        path.display(),
                        entry.name
                    ));
                    done.skipped += 1;
                    continue;
                };
                // `std::fs::rename` uses MOVEFILE_REPLACE_EXISTING on Windows: never clobber
                // another existing file (which may hold unsent local edits). Case-only renames
                // share the same path on Windows and are safe.
                if !same_path(&path, &target) && target.symlink_metadata().is_ok() {
                    filter.note(format!(
                        "skipped renaming {} to {}: destination already exists locally",
                        path.display(),
                        entry.name
                    ));
                    done.skipped += 1;
                    continue;
                }
                if let Err(e) = filter.as_own(id, || {
                    let mut ro = WritableFileGuard::acquire(&path);
                    let res = std::fs::rename(&path, &target);
                    if res.is_ok() {
                        ro.disarm();
                    }
                    res
                }) {
                    filter.note(format!("renaming {}: {e}", path.display()));
                    done.skipped += 1;
                    continue;
                }
                if entry.is_folder {
                    let _ = filter.relocate_dir_swap_bases(&path, &target);
                } else {
                    set_file_readonly_keep_sync(&target, entry.read_only || entry.locked);
                    let _ = filter.move_swap_base(id, &path, &target, version, None);
                }
                done.renamed += 1;
                dir_changed = true;
                path = target;
            }
            let flags_changed = read_mark_shared(found) != entry.shared
                || read_mark_read_only(found) != entry.read_only
                || read_mark_locked(found) != entry.locked;
            if entry.is_folder {
                if flags_changed {
                    let new_mark = mark(entry);
                    let _ = with_mark(&path, |p| {
                        p.update(UpdateOptions::default().blob(&new_mark).mark_in_sync(), None)
                            .map(|_| ())
                    });
                    let _ = set_dir_readonly_acl(&path, entry.read_only);
                    queue_item_badges(
                        path.clone(),
                        entry.shared,
                        entry.read_only || entry.locked,
                        &filter.shared_icon,
                        &filter.shared_label,
                        &filter.readonly_icon,
                        &filter.readonly_label,
                    );
                    updated_items.push(path.clone());
                }
                match dir_is_populated_from_attr_tag(attrs, reparse_tag) {
                    Some(true) => subdirs.push((path, entry.id.clone(), false)),
                    Some(false) => {}
                    None => subdirs.push((path, entry.id.clone(), true)),
                }
            } else if version != entry.version || (info.is_in_sync() && !is_dir && file_size != entry.size) {
                // Never dehydrate or take an exclusive placeholder lock on an Office
                // document while Word/Excel/PowerPoint holds a `~$` companion lock file:
                // doing so disrupts active AutoSave / Co-Authoring saves. The next sync
                // after Office closes will cleanly adopt or update the file.
                if has_office_lock_file(&path) {
                    done.skipped += 1;
                    continue;
                }
                let new_mark = mark(entry);
                // Cohabitation with Office direct uploads (AutoSave / Co-Authoring):
                // if Office uploaded the new version to OneDrive AND wrote the identical
                // bytes locally, adopt the new mark in-sync without dehydrating or conflicting.
                let office_cohabit_match = (entry.size == 0 && !is_dir && file_size == 0)
                    || (!info.is_in_sync()
                        && !entry.version.is_empty()
                        && !is_dir
                        && file_size == entry.size
                        && bd_hash::hash_file(&path).ok().is_some_and(|h| h == entry.version));
                let changed: Result<(), String> = if office_cohabit_match {
                    let _ro = WritableFileGuard::acquire(&path);
                    with_mark(&path, |placeholder| {
                        let options = UpdateOptions::default()
                            .metadata(metadata(entry))
                            .blob(&new_mark)
                            .mark_in_sync();
                        placeholder.update(options, None).map(|_| ())
                    })
                } else if is_pinned {
                    update_pinned(&path, entry, &new_mark, &filter.ctx)
                } else {
                    let _ro = WritableFileGuard::acquire(&path);
                    // Dropping the local copy needs the file for ourselves alone.
                    Placeholder::options()
                        .write_access()
                        .exclusive()
                        .open(&path)
                        .and_then(|mut placeholder| {
                            let options =
                            // Never over a local change that was not sent.
                            UpdateOptions::default()
                                .metadata(metadata(entry))
                                .blob(&new_mark)
                                .dehydrate()
                                .mark_in_sync()
                                .update_if_in_sync();
                            placeholder.update(options, None).map(|_| ())
                        })
                        .map_err(|e| e.to_string())
                };
                match changed {
                    Ok(()) => {
                        if office_cohabit_match || is_pinned {
                            filter.record_swap_base(&path, &entry.id, &entry.version);
                        } else {
                            filter.clear_swap_base(&path_key(&path));
                        }
                        let ro_badge = entry.read_only || entry.locked;
                        set_file_readonly_keep_sync(&path, ro_badge);
                        if flags_changed {
                            queue_item_badges(
                                path.clone(),
                                entry.shared,
                                ro_badge,
                                &filter.shared_icon,
                                &filter.shared_label,
                                &filter.readonly_icon,
                                &filter.readonly_label,
                            );
                        }
                        done.updated += 1;
                        updated_items.push(path);
                    }
                    Err(e) => {
                        filter.note(format!("updating {}: {e}", path.display()));
                        done.skipped += 1
                    }
                }
            } else if flags_changed {
                let new_mark = mark(entry);
                let ro_badge = entry.read_only || entry.locked;
                let mut ro_guard = WritableFileGuard::acquire(&path);
                let _ = with_mark(&path, |p| {
                    p.update(UpdateOptions::default().blob(&new_mark).mark_in_sync(), None)
                        .map(|_| ())
                });
                ro_guard.disarm();
                set_file_readonly_keep_sync(&path, ro_badge);
                queue_item_badges(
                    path.clone(),
                    entry.shared,
                    ro_badge,
                    &filter.shared_icon,
                    &filter.shared_label,
                    &filter.readonly_icon,
                    &filter.readonly_label,
                );
                if is_hydrated && info.is_in_sync() {
                    filter.record_swap_base(&path, &entry.id, &entry.version);
                }
                updated_items.push(path);
            } else if info.is_in_sync() {
                if is_hydrated {
                    filter.record_swap_base(&path, &entry.id, &entry.version);
                }
            } else if !is_hydrated && info.modified_data_size() == 0 {
                // Heal cloud-only placeholders whose in-sync bit was cleared by attribute/badge writes.
                if with_mark(&path, |p| p.mark_in_sync(true, None).map(|_| ())).is_ok() {
                    updated_items.push(path);
                }
            }
        }
        for entry in wanted.iter().filter(|e| !present.contains(&e.id)) {
            // A different remote object can acquire the same name after a
            // delete/recreate. Never adopt the local profile into that object.
            if profile_conflict(&protected, &entry.name, None, Some(entry)) {
                done.skipped += 1;
                continue;
            }
            // Never resurrect an item whose local deletion is still being sent to OneDrive.
            if filter.is_deleting(&entry.id) {
                continue;
            }
            let Some(local) = safe_entry_path(dir, entry) else {
                filter.note(format!(
                    "skipped creating unsafe remote name {:?} in {}",
                    entry.name,
                    dir.display()
                ));
                done.skipped += 1;
                continue;
            };
            // Adopt an existing unmarked local directory that matches a remote folder
            // instead of failing placeholder creation with ERROR_ALREADY_EXISTS.
            let existing = std::fs::symlink_metadata(&local).ok();
            if entry.is_folder && existing.as_ref().is_some_and(|m| m.is_dir()) {
                match adopt_existing_dir_placeholder(&local, entry) {
                    Ok(on_demand) => {
                        apply_item_permissions(&local, entry, filter);
                        updated_items.push(local.clone());
                        done.updated += 1;
                        if !on_demand {
                            // A whole tree may have arrived in one rename. A
                            // refresh can adopt it before the watcher sees it.
                            if protected.iter().any(|(_, id)| id == &entry.id) {
                                filter.enqueue_dirty_under(&local);
                                filter.ctx.wake_local();
                            }
                            subdirs.push((local, entry.id.clone(), false));
                        }
                        continue;
                    }
                    Err(e) => {
                        filter.note(format!("marking folder {}: {e}", local.display()));
                        done.skipped += 1;
                        continue;
                    }
                }
            }
            // An existing unmarked local file (e.g. just written by Office's `ReplaceFileW`
            // atomic safe-save, or a file whose mark could not be written): never call
            // `placeholder.create` over it. Adopt empty pairs or files whose size
            // and QuickXorHash match. Let the upload worker resolve the rest.
            if let Some(meta) = existing.filter(|_| !entry.is_folder) {
                let hash_matches = meta.is_file() && matches_content(&local, meta.len(), entry).unwrap_or(false);
                if hash_matches
                    && meta
                        .modified()
                        .is_ok_and(|at| file_snapshot(&local) == Some((meta.len(), at)))
                {
                    match mark_file(&local, mark(entry)) {
                        Ok(()) => {
                            filter.record_swap_base(&local, &entry.id, &entry.version);
                            apply_item_permissions(&local, entry, filter);
                            updated_items.push(local);
                            continue;
                        }
                        Err(e) => {
                            filter.note(format!("marking {}: {e}", local.display()));
                            done.skipped += 1;
                            continue;
                        }
                    }
                }
                if !has_office_lock_file(&local) {
                    filter.note(format!("kept {}: local file differs from OneDrive", local.display()));
                }
                done.skipped += 1;
                continue;
            }
            match placeholder(entry).create(dir) {
                Ok(_) => {
                    filter.clear_swap_base(&path_key(&local));
                    apply_item_permissions(&local, entry, filter);
                    done.created += 1;
                    dir_changed = true;
                }
                Err(e) => {
                    filter.note(format!("creating {} in {}: {e}", entry.name, dir.display()));
                    done.skipped += 1
                }
            }
        }
        if dir_changed || updated_items.len() > 8 {
            tell_shell(dir.to_owned());
        } else {
            for item_path in updated_items {
                tell_shell_item(item_path);
            }
        }
    }
    if done.skipped > skipped_before {
        let rel = dir.strip_prefix(&filter.root).unwrap_or(Path::new("")).to_path_buf();
        let mut skipped = filter.skipped_folders.lock().unwrap_or_else(|p| p.into_inner());
        if skipped.len() < 256 && !skipped.iter().any(|(_, existing)| existing == folder_id) {
            skipped.push((rel, folder_id.to_owned()));
        }
    }
    let dir_ms = dir_started.elapsed().as_millis() as u64;
    if dir_ms >= 50 {
        tracing::warn!(
            target: "bd::cloudfiles",
            folder_id,
            subdirs = subdirs.len(),
            created = done.created.saturating_sub(before.created),
            updated = done.updated.saturating_sub(before.updated),
            removed = done.removed.saturating_sub(before.removed),
            skipped = done.skipped.saturating_sub(before.skipped),
            duration_ms = dir_ms,
            "slow reconcile_dir"
        );
    }
    Ok(subdirs)
}

/// Windows does not tell paths apart by case.
fn path_key(path: &Path) -> String {
    path.as_os_str().to_string_lossy().to_lowercase()
}

fn same_path(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

/// True when `ancestor` is a parent directory of `descendant` (case-insensitive on Windows).
fn is_ancestor_path(ancestor: &Path, descendant: &Path) -> bool {
    let anc = path_key(ancestor);
    let desc = path_key(descendant);
    let anc = anc.trim_end_matches(['\\', '/']);
    if anc.is_empty() || desc.len() <= anc.len() || !desc.starts_with(anc) {
        return false;
    }
    matches!(desc.as_bytes().get(anc.len()), Some(b'\\' | b'/'))
}

struct QueuedDelete {
    id: String,
    path: PathBuf,
    name: String,
    attempts: u8,
}

#[derive(Default)]
struct DeleteState {
    queue: Vec<QueuedDelete>,
    in_flight: HashSet<String>,
    settle_until: Option<Instant>,
    first_queued: Option<Instant>,
    closed: bool,
}

struct DeleteQueue {
    state: Mutex<DeleteState>,
    wake: Condvar,
}

impl DeleteQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(DeleteState::default()),
            wake: Condvar::new(),
        }
    }

    fn push(&self, item: QueuedDelete) {
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.closed {
            return;
        }
        if st.queue.iter().any(|q| q.id == item.id) || st.in_flight.contains(&item.id) {
            return;
        }
        if st.first_queued.is_none() {
            st.first_queued = Some(now);
        }
        st.settle_until = Some(now + DELETE_SETTLE);
        st.queue.push(item);
        self.wake.notify_one();
    }

    fn contains(&self, id: &str) -> bool {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.in_flight.contains(id) || st.queue.iter().any(|q| q.id == id)
    }

    fn close(&self) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.closed = true;
        self.wake.notify_all();
    }
}

/// Collapses bottom-up child deletes whenever an ancestor folder is also in the batch.
fn collapse_deletes(mut items: Vec<QueuedDelete>) -> (Vec<QueuedDelete>, usize) {
    items.sort_by_key(|item| item.path.components().count());
    let mut kept: Vec<QueuedDelete> = Vec::with_capacity(items.len());
    let mut dropped = 0usize;
    for item in items {
        if kept.iter().any(|parent| is_ancestor_path(&parent.path, &item.path)) {
            dropped += 1;
        } else {
            kept.push(item);
        }
    }
    (kept, dropped)
}

fn spawn_delete_worker(
    deletes: Arc<DeleteQueue>,
    source: Arc<dyn Source>,
    stale: Arc<AtomicBool>,
    folder_label: String,
) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("betterdrive-deletes".into())
        .spawn(move || loop {
            let batch = {
                let mut st = deletes.state.lock().unwrap_or_else(|p| p.into_inner());
                loop {
                    if st.queue.is_empty() {
                        if st.closed {
                            return;
                        }
                        st = deletes.wake.wait(st).unwrap_or_else(|p| p.into_inner());
                        continue;
                    }
                    // When closing, flush any remaining settled/pending deletes immediately
                    // so `source.delete` persists them into `pending_ops` before exit.
                    if !st.closed {
                        let now = Instant::now();
                        let settle = st.settle_until.unwrap_or(now);
                        let max_deadline = st.first_queued.map_or(settle, |f| f + DELETE_MAX_WAIT);
                        let deadline = settle.min(max_deadline);
                        if now < deadline {
                            let (guard, _) = deletes
                                .wake
                                .wait_timeout(st, deadline.saturating_duration_since(now))
                                .unwrap_or_else(|p| p.into_inner());
                            st = guard;
                            continue;
                        }
                    }
                    st.settle_until = None;
                    st.first_queued = None;
                    let drained = std::mem::take(&mut st.queue);
                    let (kept, dropped) = collapse_deletes(drained);
                    for item in &kept {
                        st.in_flight.insert(item.id.clone());
                    }
                    break (kept, dropped);
                }
            };
            let (kept, dropped) = batch;
            if dropped > 0 {
                bd_activity::log_info(
                    "folder",
                    &folder_label,
                    format!(
                        "Collapsed {dropped} child delete(s) into {} parent delete(s)",
                        kept.len()
                    ),
                );
            }
            for mut item in kept {
                let skip = {
                    let st = deletes.state.lock().unwrap_or_else(|p| p.into_inner());
                    st.queue.iter().any(|q| is_ancestor_path(&q.path, &item.path))
                };
                if skip {
                    deletes
                        .state
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .in_flight
                        .remove(&item.id);
                    continue;
                }
                let result = source.delete(&item.id);
                let retry_after = match result {
                    Ok(()) => None,
                    Err(err) => {
                        if err.passing {
                            item.attempts = item.attempts.saturating_add(1);
                            let wait_secs = 2_u64
                                .saturating_pow(u32::from(item.attempts.min(6)))
                                .min(MAX_DELETE_BACKOFF_SECS);
                            let wait = Duration::from_secs(wait_secs);
                            bd_activity::log_warn(
                                "folder",
                                &folder_label,
                                format!(
                                    "Transient failure deleting {} (attempt {}), retrying in {}s: {err}",
                                    item.name,
                                    item.attempts,
                                    wait.as_secs()
                                ),
                            );
                            Some(wait)
                        } else {
                            stale.store(true, Ordering::SeqCst);
                            source.refused("delete", &item.name, &err);
                            None
                        }
                    }
                };
                {
                    let mut st = deletes.state.lock().unwrap_or_else(|p| p.into_inner());
                    st.in_flight.remove(&item.id);
                    if let Some(wait) = retry_after {
                        if !st.closed {
                            let wake_at = Instant::now() + wait;
                            st.queue.push(item);
                            st.first_queued = Some(wake_at);
                            st.settle_until = Some(wake_at);
                        }
                    }
                }
            }
        })
        .ok()
}

/// Retry state for a path whose dehydration/hydration failed transiently.
struct PinRetry {
    attempts: u8,
    next_at: Instant,
    last_at: Instant,
}

enum PinGate {
    Ready,
    Defer(Duration),
    Exhausted,
}

/// A change Windows was allowed to make, to repeat in the source once done.
enum Pending {
    Delete,
    Move { parent_id: String, name: String },
}

/// Maximum pending paths buffered before switching to a `listed(&dir)`-safe dirty rescan.
const MAX_TOUCHED_PATHS: usize = 4096;

/// RAII wrapper around a Win32 event `HANDLE` that closes it on drop.
struct OwnedEvent(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: Win32 event handles are kernel objects safe to wait on, signal, and close from any thread.
unsafe impl Send for OwnedEvent {}
// SAFETY: Win32 event handles are kernel objects safe to wait on and signal concurrently across threads.
unsafe impl Sync for OwnedEvent {}

impl OwnedEvent {
    fn new_manual_reset() -> std::io::Result<Self> {
        use windows_sys::Win32::System::Threading::CreateEventW;
        // SAFETY: Creating an unnamed, initially non-signaled manual-reset Win32 event.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    fn raw(&self) -> windows_sys::Win32::Foundation::HANDLE {
        self.0
    }

    fn set(&self) {
        use windows_sys::Win32::System::Threading::SetEvent;
        // SAFETY: `self.0` is a valid Win32 event handle owned by `self`.
        unsafe {
            SetEvent(self.0);
        }
    }

    fn reset(&self) {
        use windows_sys::Win32::System::Threading::ResetEvent;
        // SAFETY: `self.0` is a valid Win32 event handle owned by `self`.
        unsafe {
            ResetEvent(self.0);
        }
    }
}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        // SAFETY: `self.0` is a valid owned Win32 event handle and is closed exactly once on drop.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Drop guard that cancels in-flight overlapped `ReadDirectoryChangesW` I/O and waits
/// for the kernel to release its references before the I/O buffers are freed.
///
/// Must be declared *after* `directory`, `buffer`, and `overlapped` so Rust drops it first.
struct OverlappedCancelGuard {
    dir_h: windows_sys::Win32::Foundation::HANDLE,
    pending_overlapped: Option<*const windows_sys::Win32::System::IO::OVERLAPPED>,
}

impl OverlappedCancelGuard {
    fn new(dir_h: windows_sys::Win32::Foundation::HANDLE) -> Self {
        Self {
            dir_h,
            pending_overlapped: None,
        }
    }

    fn arm(&mut self, overlapped: *const windows_sys::Win32::System::IO::OVERLAPPED) {
        self.pending_overlapped = Some(overlapped);
    }

    fn disarm(&mut self) {
        self.pending_overlapped = None;
    }

    fn cancel_and_drain(&mut self) {
        use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult};
        if let Some(overlapped) = self.pending_overlapped.take() {
            let mut drained = 0u32;
            // SAFETY: `dir_h` is owned by `directory` and `overlapped` points to the pinned
            // `Box<OVERLAPPED>`, both of which are declared before this guard and therefore
            // remain live until `CancelIoEx` and synchronous `GetOverlappedResult` complete.
            unsafe {
                CancelIoEx(self.dir_h, overlapped);
                GetOverlappedResult(self.dir_h, overlapped, &mut drained, 1);
            }
        }
    }
}

impl Drop for OverlappedCancelGuard {
    fn drop(&mut self) {
        self.cancel_and_drain();
    }
}

/// Event-driven `ReadDirectoryChangesW` watcher that replaces `cloud-filter`'s
/// built-in watcher (which uses a 16 KiB buffer and runs an unbounded recursive
/// `fs::read_dir` scan on overflow, hydrating unpopulated Cloud Files folders).
struct RootWatcher {
    stop_event: Arc<OwnedEvent>,
    folder_label: String,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for RootWatcher {
    fn drop(&mut self) {
        self.stop_event.set();
        if let Some(thread) = self.thread.take() {
            if let Err(err) = thread.join() {
                bd_activity::log_warn(
                    "folder",
                    &self.folder_label,
                    format!("Folder watcher thread panicked: {err:?}"),
                );
            }
        }
    }
}

fn parse_notify_changes(root: &Path, mut bytes: &[u8]) -> Option<Vec<PathBuf>> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt as _;
    let mut paths = Vec::new();
    loop {
        if bytes.len() < 12 {
            return None;
        }
        let next = u32::from_le_bytes(bytes[0..4].try_into().ok()?) as usize;
        let length = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
        if length == 0 || !length.is_multiple_of(2) || length > bytes.len() - 12 {
            return None;
        }
        let wide: Vec<u16> = bytes[12..12 + length]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        paths.push(root.join(OsString::from_wide(&wide)));
        if next == 0 {
            return Some(paths);
        }
        if !next.is_multiple_of(4) || next < 12 + length || next >= bytes.len() {
            return None;
        }
        bytes = &bytes[next..];
    }
}

/// Initial retry delay when `RootWatcher` encounters an unexpected Win32 error.
const WATCHER_BACKOFF_INITIAL_MS: u32 = 500;
/// Maximum retry delay when `RootWatcher` repeatedly encounters unexpected Win32 errors.
const WATCHER_BACKOFF_MAX_MS: u32 = 30_000;

fn next_watcher_backoff_ms(current_ms: u32) -> u32 {
    current_ms.saturating_mul(2).min(WATCHER_BACKOFF_MAX_MS)
}

fn wait_for_stop(stop_h: windows_sys::Win32::Foundation::HANDLE, timeout_ms: u32) -> bool {
    use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
    use windows_sys::Win32::System::Threading::WaitForSingleObject;
    // SAFETY: `stop_h` is a valid manual-reset event handle owned by `RootWatcher`.
    unsafe { WaitForSingleObject(stop_h, timeout_ms) == WAIT_OBJECT_0 }
}

fn spawn_root_watcher(
    root: PathBuf,
    touched: Arc<Mutex<HashSet<PathBuf>>>,
    scan_dirty: Arc<AtomicBool>,
    on_local_change: Option<Wakeup>,
    folder_label: String,
) -> std::io::Result<RootWatcher> {
    use std::os::windows::io::AsRawHandle as _;
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_IO_PENDING, ERROR_NOTIFY_ENUM_DIR, ERROR_OPERATION_ABORTED, HANDLE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        ReadDirectoryChangesW, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE,
    };
    use windows_sys::Win32::System::Threading::{WaitForMultipleObjects, INFINITE};
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};

    let stop_event = Arc::new(OwnedEvent::new_manual_reset()?);
    let io_event = OwnedEvent::new_manual_reset()?;
    let stop_for_thread = Arc::clone(&stop_event);
    let label_for_thread = folder_label.clone();
    let thread = std::thread::Builder::new()
        .name("betterdrive-root-watch".into())
        .spawn(move || {
            let stop_h = stop_for_thread.raw();
            let io_h = io_event.raw();
            // 64 KiB DWORD-aligned heap buffer so address stays pinned across overlapped I/O.
            let mut buffer = vec![0u32; 16 * 1024].into_boxed_slice();
            // SAFETY: `OVERLAPPED` is a plain Win32 C struct where all-zero is a valid initial state.
            let mut overlapped = Box::new(OVERLAPPED {
                hEvent: io_h,
                ..unsafe { std::mem::zeroed() }
            });
            let notify_filter = FILE_NOTIFY_CHANGE_ATTRIBUTES
                | FILE_NOTIFY_CHANGE_FILE_NAME
                | FILE_NOTIFY_CHANGE_DIR_NAME
                | FILE_NOTIFY_CHANGE_SIZE
                | FILE_NOTIFY_CHANGE_LAST_WRITE;
            let mut backoff_ms = WATCHER_BACKOFF_INITIAL_MS;
            'watch: loop {
                if wait_for_stop(stop_h, 0) {
                    break;
                }
                let directory = match std::fs::OpenOptions::new()
                    .access_mode(FILE_LIST_DIRECTORY)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED)
                    .open(&root)
                {
                    Ok(dir) => dir,
                    Err(e) => {
                        scan_dirty.store(true, Ordering::SeqCst);
                        bd_activity::log_warn(
                            "folder",
                            &label_for_thread,
                            format!(
                                "Folder watcher could not open {} ({e}) — retrying in {}ms",
                                root.display(),
                                backoff_ms
                            ),
                        );
                        if wait_for_stop(stop_h, backoff_ms) {
                            break 'watch;
                        }
                        backoff_ms = next_watcher_backoff_ms(backoff_ms);
                        continue 'watch;
                    }
                };
                let dir_h = directory.as_raw_handle() as HANDLE;
                // Declared after `directory` (and `buffer`/`overlapped`) so Rust drops `cancel_guard`
                // first and cancels pending kernel I/O on exit, retry, or panic unwind.
                let mut cancel_guard = OverlappedCancelGuard::new(dir_h);
                loop {
                    // SAFETY: `OVERLAPPED` is a plain Win32 C struct where all-zero is a valid initial state.
                    *overlapped = OVERLAPPED {
                        hEvent: io_h,
                        ..unsafe { std::mem::zeroed() }
                    };
                    io_event.reset();
                    // SAFETY: `dir_h` is a valid overlapped directory handle, `buffer` is a pinned 64 KiB
                    // DWORD-aligned slice, and `overlapped` is a pinned `Box<OVERLAPPED>`; `cancel_guard`
                    // ensures any pending kernel I/O is cancelled and drained before either buffer is freed.
                    let ok = unsafe {
                        ReadDirectoryChangesW(
                            dir_h,
                            buffer.as_mut_ptr().cast(),
                            std::mem::size_of_val(&*buffer) as u32,
                            1,
                            notify_filter,
                            std::ptr::null_mut(),
                            &mut *overlapped,
                            None,
                        )
                    };
                    if ok == 0 {
                        // SAFETY: `GetLastError` reads the calling thread's last Win32 error code and has no preconditions.
                        let err = unsafe { GetLastError() };
                        if err != ERROR_IO_PENDING {
                            scan_dirty.store(true, Ordering::SeqCst);
                            if err == ERROR_NOTIFY_ENUM_DIR {
                                if wait_for_stop(stop_h, 200) {
                                    break 'watch;
                                }
                                continue;
                            }
                            bd_activity::log_warn(
                                "folder",
                                &label_for_thread,
                                format!(
                                    "Folder watcher failed to start (win32={err}) — rescanning and retrying in {}ms",
                                    backoff_ms
                                ),
                            );
                            if wait_for_stop(stop_h, backoff_ms) {
                                break 'watch;
                            }
                            backoff_ms = next_watcher_backoff_ms(backoff_ms);
                            continue 'watch;
                        }
                    }
                    cancel_guard.arm(&*overlapped);
                    let handles = [stop_h, io_h];
                    // SAFETY: `handles` contains two valid event handles owned by `stop_for_thread` and `io_event`.
                    let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                    if wait == WAIT_OBJECT_0 {
                        cancel_guard.cancel_and_drain();
                        break 'watch;
                    }
                    if wait != WAIT_OBJECT_0 + 1 {
                        cancel_guard.cancel_and_drain();
                        scan_dirty.store(true, Ordering::SeqCst);
                        tracing::warn!(
                            target: "bd::cloudfiles",
                            wait,
                            backoff_ms,
                            "RootWatcher wait failed; scheduling rescan"
                        );
                        bd_activity::log_warn(
                            "folder",
                            &label_for_thread,
                            format!(
                                "Folder watcher wait failed (wait={wait:#x}) — rescanning and retrying in {}ms",
                                backoff_ms
                            ),
                        );
                        if wait_for_stop(stop_h, backoff_ms) {
                            break 'watch;
                        }
                        backoff_ms = next_watcher_backoff_ms(backoff_ms);
                        continue 'watch;
                    }
                    let mut bytes = 0u32;
                    // SAFETY: `io_event` has been signaled, and `dir_h` and `overlapped` remain live and valid.
                    let completed = unsafe { GetOverlappedResult(dir_h, &*overlapped, &mut bytes, 0) };
                    cancel_guard.disarm();
                    if completed == 0 {
                        // SAFETY: `GetLastError` reads the calling thread's last Win32 error code and has no preconditions.
                        let err = unsafe { GetLastError() };
                        if err == ERROR_OPERATION_ABORTED && wait_for_stop(stop_h, 0) {
                            break 'watch;
                        }
                        scan_dirty.store(true, Ordering::SeqCst);
                        if let Some(wake) = &on_local_change {
                            wake();
                        }
                        if err == ERROR_NOTIFY_ENUM_DIR {
                            tracing::warn!(
                                target: "bd::cloudfiles",
                                reason = "ERROR_NOTIFY_ENUM_DIR",
                                "RootWatcher buffer overflow; falling back to dirty scan"
                            );
                            continue;
                        }
                        tracing::warn!(
                            target: "bd::cloudfiles",
                            win32 = err,
                            backoff_ms,
                            "RootWatcher GetOverlappedResult failed; scheduling rescan"
                        );
                        bd_activity::log_warn(
                            "folder",
                            &label_for_thread,
                            format!(
                                "Folder watcher stopped (win32={err}) — rescanning and retrying in {}ms",
                                backoff_ms
                            ),
                        );
                        if wait_for_stop(stop_h, backoff_ms) {
                            break 'watch;
                        }
                        backoff_ms = next_watcher_backoff_ms(backoff_ms);
                        continue 'watch;
                    }
                    // Successful completion: reset retry backoff.
                    backoff_ms = WATCHER_BACKOFF_INITIAL_MS;
                    if bytes == 0 || bytes as usize > std::mem::size_of_val(&*buffer) {
                        // Kernel buffer overflow: let `enqueue_dirty_under` walk only `listed` dirs.
                        tracing::warn!(
                            target: "bd::cloudfiles",
                            bytes,
                            reason = "buffer_overflow",
                            "RootWatcher notification overflow; falling back to dirty scan"
                        );
                        scan_dirty.store(true, Ordering::SeqCst);
                        if let Some(wake) = &on_local_change {
                            wake();
                        }
                        continue;
                    }
                    // SAFETY: `bytes` was bounds-checked against `size_of_val(&*buffer)` above, and
                    // `ReadDirectoryChangesW` initialized the first `bytes` bytes of `buffer`.
                    let slice = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), bytes as usize) };
                    let Some(paths) = parse_notify_changes(&root, slice) else {
                        tracing::warn!(
                            target: "bd::cloudfiles",
                            bytes,
                            reason = "parse_notify_changes_failed",
                            "RootWatcher parse failed; falling back to dirty scan"
                        );
                        scan_dirty.store(true, Ordering::SeqCst);
                        if let Some(wake) = &on_local_change {
                            wake();
                        }
                        continue;
                    };
                    if paths.is_empty() {
                        continue;
                    }
                    {
                        let mut set = touched.lock().unwrap_or_else(|p| p.into_inner());
                        if set.len().saturating_add(paths.len()) > MAX_TOUCHED_PATHS {
                            tracing::warn!(
                                target: "bd::cloudfiles",
                                pending = set.len(),
                                incoming = paths.len(),
                                max = MAX_TOUCHED_PATHS,
                                "RootWatcher touched set saturated; falling back to dirty scan"
                            );
                            set.clear();
                            set.shrink_to(128);
                            scan_dirty.store(true, Ordering::SeqCst);
                        } else {
                            set.extend(paths);
                        }
                    }
                    if let Some(wake) = &on_local_change {
                        wake();
                    }
                }
            }
        })?;
    Ok(RootWatcher {
        stop_event,
        folder_label,
        thread: Some(thread),
    })
}

/// Metadata preserved for a placeholder temporarily renamed to a swap backup name
/// during an app's atomic safe-save (`ReplaceFileW` / Office).
#[derive(Clone, Debug, PartialEq, Eq)]
struct SwapBackup {
    original_name: String,
    original_path_key: String,
    base_version: String,
}

/// Captures previous `swap_backups` and `swap_bases` state so a failed `ticket.pass()`
/// in `Filter::rename` can restore both maps cleanly.
#[derive(Default)]
struct SwapUndo {
    backup: Option<Option<SwapBackup>>,
    bases: Vec<(String, Option<(SwapBase, bool)>)>,
}

enum UploadJob {
    Unmarked {
        path: PathBuf,
        parent_id: String,
        name: String,
        what: String,
    },
    Modified {
        path: PathBuf,
        id: String,
        version: String,
        name: String,
        what: String,
    },
}

struct UploadOutcome {
    path: PathBuf,
    sent: Sent,
    requeue: bool,
}

fn file_snapshot(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = std::fs::symlink_metadata(path).ok().filter(|m| m.is_file())?;
    Some((meta.len(), meta.modified().ok()?))
}

struct HydrationOutcome {
    path: PathBuf,
    requeue: bool,
}

/// Shared state accessed by `Filter`, the bounded upload worker pool, and the
/// bounded hydration worker pool without holding a reference cycle to `Mount`.
struct WorkerContext {
    source: Arc<dyn Source>,
    root: PathBuf,
    /// Items a refresh or server-rewrite alignment is changing right now: those
    /// changes come from the source and must never be sent back to it.
    own: Arc<Mutex<HashSet<String>>>,
    stale: Arc<AtomicBool>,
    notes: Arc<Mutex<Vec<String>>>,
    /// Paths where something changed locally, to look at.
    touched: Arc<Mutex<HashSet<PathBuf>>>,
    /// Per-path backoff for transient pin/dehydrate/hydrate failures.
    pin_retries: Arc<Mutex<HashMap<String, PinRetry>>>,
    /// Shared bounded last-known synced file placeholder `(id, base_version)` cache.
    swap_bases: Arc<Mutex<SwapBaseStore>>,
    on_local_change: Option<Wakeup>,
    /// Completed upload counts accumulated by upload workers between calls.
    completed: Arc<Mutex<Sent>>,
}

impl WorkerContext {
    fn folder_label(&self) -> String {
        self.root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.root.display().to_string())
    }

    fn rel_what(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
    }

    fn note(&self, text: String) {
        bd_activity::log_warn("folder", &self.folder_label(), text.clone());
        let mut notes = self.notes.lock().unwrap_or_else(|p| p.into_inner());
        // A journal, not a log: the oldest lines go first.
        if notes.len() >= 200 {
            notes.remove(0);
        }
        notes.push(text);
    }

    fn wake_local(&self) {
        if let Some(wake) = &self.on_local_change {
            wake();
        }
    }

    fn requeue_touched(&self, path: PathBuf) {
        self.touched.lock().unwrap_or_else(|p| p.into_inner()).insert(path);
        self.wake_local();
    }

    fn record_completed(&self, sent: Sent) {
        self.completed.lock().unwrap_or_else(|p| p.into_inner()).merge(sent);
    }

    fn take_completed(&self) -> Sent {
        std::mem::take(&mut *self.completed.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Runs a local change that mirrors the source, with a Drop guard so
    /// even a panic cannot leave `id` stuck in `self.own`.
    fn as_own<T>(&self, id: &str, change: impl FnOnce() -> T) -> T {
        struct OwnGuard<'a>(&'a Mutex<HashSet<String>>, String);
        impl Drop for OwnGuard<'_> {
            fn drop(&mut self) {
                self.0.lock().unwrap_or_else(|p| p.into_inner()).remove(&self.1);
            }
        }
        self.own.lock().unwrap_or_else(|p| p.into_inner()).insert(id.to_owned());
        let _guard = OwnGuard(&self.own, id.to_owned());
        change()
    }

    fn check_pin_retry(&self, key: &str) -> PinGate {
        let mut retries = self.pin_retries.lock().unwrap_or_else(|p| p.into_inner());
        let Some(entry) = retries.get(key) else {
            return PinGate::Ready;
        };
        let now = Instant::now();
        if entry.attempts >= MAX_PIN_RETRIES {
            if now < entry.last_at + PIN_COOLDOWN {
                return PinGate::Exhausted;
            }
            retries.remove(key);
            return PinGate::Ready;
        }
        if now < entry.next_at {
            PinGate::Defer(entry.next_at.saturating_duration_since(now))
        } else {
            PinGate::Ready
        }
    }

    fn record_pin_failure(&self, key: String, path: &Path, action: &str, err: &str) -> Outcome {
        let now = Instant::now();
        let mut retries = self.pin_retries.lock().unwrap_or_else(|p| p.into_inner());
        let attempts = retries.get(&key).map_or(0, |r| r.attempts).saturating_add(1);
        let backoff = Duration::from_secs(u64::from(attempts).saturating_mul(2).min(10));
        retries.insert(
            key,
            PinRetry {
                attempts,
                next_at: now + backoff,
                last_at: now,
            },
        );
        drop(retries);
        if attempts < MAX_PIN_RETRIES {
            bd_activity::log_warn(
                "folder",
                &self.folder_label(),
                format!(
                    "Retry {attempts}/{MAX_PIN_RETRIES} in {}s — {action} {}: {err}",
                    backoff.as_secs(),
                    self.rel_what(path)
                ),
            );
            Outcome::Wait(Some(backoff))
        } else {
            self.note(format!("{action} {}: {err}", path.display()));
            Outcome::Nothing
        }
    }

    fn clear_pin_retry(&self, key: &str) {
        self.pin_retries.lock().unwrap_or_else(|p| p.into_inner()).remove(key);
    }

    fn record_swap_base(&self, path: &Path, id: &str, base_version: &str) {
        if id.is_empty() || base_version.is_empty() {
            return;
        }
        self.swap_bases.lock().unwrap_or_else(|p| p.into_inner()).insert(
            path_key(path),
            SwapBase {
                id: id.to_owned(),
                base_version: base_version.to_owned(),
            },
        );
    }

    fn get_swap_base(&self, key: &str) -> Option<SwapBase> {
        self.swap_bases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
            .cloned()
    }

    fn clear_swap_base(&self, key: &str) {
        self.swap_bases.lock().unwrap_or_else(|p| p.into_inner()).remove(key);
    }

    /// Aligns a freshly uploaded placeholder when the server transformed the file
    /// bytes on commit (most notably SharePoint Document Libraries injecting library
    /// metadata XML into `.docx` / `.xlsx` / `.pptx` via OOXML property promotion).
    fn reconcile_server_rewrite(
        &self,
        path: &Path,
        name: &str,
        local_len: u64,
        entry: &Entry,
        new_mark: &[u8],
        is_pinned: bool,
    ) {
        let server_rewrote = entry.size != local_len
            || (is_office_ooxml(name)
                && !entry.version.is_empty()
                && bd_hash::hash_file(path).ok().is_some_and(|h| h != entry.version));
        if !server_rewrote {
            return;
        }
        // Never disrupt Office if the user reopened the file right after upload.
        if has_office_lock_file(path) {
            self.stale.store(true, Ordering::SeqCst);
            return;
        }
        let res: Result<(), String> = if is_pinned {
            update_pinned(path, entry, new_mark, self)
        } else {
            Placeholder::options()
                .write_access()
                .exclusive()
                .open(path)
                .and_then(|mut placeholder| {
                    let opts = UpdateOptions::default()
                        .metadata(metadata(entry))
                        .blob(new_mark)
                        .dehydrate()
                        .mark_in_sync()
                        .update_if_in_sync();
                    placeholder.update(opts, None).map(|_| ())
                })
                .map_err(|e| e.to_string())
        };
        match res {
            Ok(()) => {
                if let Some(parent) = path.parent() {
                    tell_shell(parent.to_owned());
                }
            }
            Err(_) => {
                // Another reader (Explorer thumbnailer, AV, etc.) briefly held the file;
                // `reconcile()` will align size/metadata on the next pass.
                self.stale.store(true, Ordering::SeqCst);
            }
        }
    }

    fn run_file_upload(&self, job: UploadJob) -> UploadOutcome {
        match job {
            UploadJob::Unmarked {
                path,
                parent_id,
                name,
                what,
            } => self.upload_unmarked(path, &parent_id, &name, &what),
            UploadJob::Modified {
                path,
                id,
                version,
                name,
                what,
            } => self.upload_modified(path, &id, &version, &name, &what),
        }
    }

    fn upload_unmarked(&self, path: PathBuf, parent_id: &str, name: &str, what: &str) -> UploadOutcome {
        let mut sent = Sent::default();
        if self.source.stays_local_in(parent_id, name) {
            return UploadOutcome {
                path,
                sent,
                requeue: false,
            };
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            return UploadOutcome {
                path,
                sent,
                requeue: false,
            };
        };
        if !meta.is_file() || has_office_lock_file(&path) {
            if meta.is_file() {
                sent.wait_until(SETTLE);
                return UploadOutcome {
                    path,
                    sent,
                    requeue: true,
                };
            }
            return UploadOutcome {
                path,
                sent,
                requeue: false,
            };
        }
        if let Some(remaining) = busy_remaining(&path) {
            sent.wait_until(remaining);
            return UploadOutcome {
                path,
                sent,
                requeue: true,
            };
        }
        // Brand-new 0-byte Office files created via Explorer "Right-click → New"
        // are not valid OOXML archives yet: seed `.docx`/`.xlsx`/`.pptx` with a
        // minimal valid blank OOXML ZIP archive so BetterDrive uploads it right
        // away and Office opens it with AutoSave & co-authoring ON on first open.
        if meta.len() == 0 && is_office_ooxml(name) {
            let Some(blank) = bd_model::ooxml::blank_ooxml_for_name(name) else {
                return UploadOutcome {
                    path,
                    sent,
                    requeue: false,
                };
            };
            if self.source.check_create(parent_id, name).is_err() || std::fs::write(&path, &blank).is_err() {
                return UploadOutcome {
                    path,
                    sent,
                    requeue: false,
                };
            }
        }
        let Some(before_stat) = file_snapshot(&path) else {
            sent.wait_until(SETTLE);
            return UploadOutcome {
                path,
                sent,
                requeue: true,
            };
        };
        let local_len = before_stat.0;
        let key = path_key(&path);
        // An atomic save can drop Windows' mark. A matching name alone
        // doesn't tell us whether this file was based on that item.
        let same = match self.source.child(parent_id, name) {
            Ok(opt) => opt.filter(|e| !e.is_folder),
            Err(_) => {
                sent.waiting += 1;
                return UploadOutcome {
                    path,
                    sent,
                    requeue: true,
                };
            }
        };
        let (action, upload_res) = match same {
            Some(old) => (
                "replace",
                resolve_existing(
                    self.source.as_ref(),
                    parent_id,
                    &path,
                    local_len,
                    old,
                    self.get_swap_base(&key),
                ),
            ),
            None => (
                "create_file",
                self.source
                    .create_file(parent_id, name, &path)
                    .map(UnmarkedResult::Uploaded),
            ),
        };
        match upload_res {
            Ok(UnmarkedResult::Adopt(old)) => {
                if file_snapshot(&path) != Some(before_stat) {
                    sent.wait_until(SETTLE);
                    return UploadOutcome {
                        path,
                        sent,
                        requeue: true,
                    };
                }
                match mark_file(&path, mark(&old)) {
                    Ok(()) => {
                        self.record_swap_base(&path, &old.id, &old.version);
                        tell_shell_item(path.clone());
                    }
                    Err(e) => {
                        self.note(format!("marking {}: {e}", path.display()));
                        self.stale.store(true, Ordering::SeqCst);
                    }
                }
                UploadOutcome {
                    path,
                    sent,
                    requeue: false,
                }
            }
            Ok(UnmarkedResult::Uploaded(entry)) => {
                if !entry.version.is_empty() {
                    self.record_swap_base(&path, &entry.id, &entry.version);
                } else {
                    self.clear_swap_base(&key);
                }
                // Guard against edits written while the upload was in flight:
                // never mark in-sync if the file changed during upload.
                let unchanged = file_snapshot(&path) == Some(before_stat);
                let new_mark = mark(&entry);
                let converted = mark_file_state(&path, new_mark.clone(), unchanged);
                if let Err(e) = converted {
                    self.note(format!("marking {}: {e}", path.display()));
                    self.stale.store(true, Ordering::SeqCst);
                } else if unchanged {
                    tell_shell_item(path.clone());
                    let is_pinned = std::fs::symlink_metadata(&path)
                        .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_PINNED != 0);
                    self.reconcile_server_rewrite(&path, name, local_len, &entry, &new_mark, is_pinned);
                }
                if !unchanged {
                    sent.wait_until(SETTLE);
                    return UploadOutcome {
                        path,
                        sent,
                        requeue: true,
                    };
                }
                if action == "replace" {
                    sent.replaced += 1;
                } else {
                    sent.created += 1;
                }
                UploadOutcome {
                    path,
                    sent,
                    requeue: false,
                }
            }
            Ok(UnmarkedResult::Conflicted { server, conflict }) => {
                self.reconcile_conflict_placeholder(path, &server, &conflict, true, Some(before_stat))
            }
            Err(err) => {
                if err.passing {
                    sent.waiting += 1;
                    return UploadOutcome {
                        path,
                        sent,
                        requeue: true,
                    };
                }
                self.source.refused(action, what, &err);
                sent.refused += 1;
                UploadOutcome {
                    path,
                    sent,
                    requeue: false,
                }
            }
        }
    }

    fn upload_modified(&self, path: PathBuf, id: &str, version: &str, name: &str, what: &str) -> UploadOutcome {
        let mut sent = Sent::default();
        if has_office_lock_file(&path) {
            sent.wait_until(SETTLE);
            return UploadOutcome {
                path,
                sent,
                requeue: true,
            };
        }
        if let Some(remaining) = busy_remaining(&path) {
            sent.wait_until(remaining);
            return UploadOutcome {
                path,
                sent,
                requeue: true,
            };
        }
        // Cohabitation with Office saves: if the bytes on disk already match
        // the known remote QuickXorHash, mark in-sync without a redundant upload.
        if !version.is_empty() && bd_hash::hash_file(&path).ok().is_some_and(|h| h == version) {
            if with_mark(&path, |p| p.mark_in_sync(true, None).map(|_| ())).is_ok() {
                self.record_swap_base(&path, id, version);
                tell_shell_item(path.clone());
            }
            return UploadOutcome {
                path,
                sent,
                requeue: false,
            };
        }
        let before_stat = file_snapshot(&path);
        match self.source.replace(id, version, &path) {
            Ok(ReplaceOutcome::Replaced(entry)) => {
                if !entry.version.is_empty() {
                    self.record_swap_base(&path, &entry.id, &entry.version);
                } else {
                    self.clear_swap_base(&path_key(&path));
                }
                let unchanged = before_stat.is_some() && file_snapshot(&path) == before_stat;
                let new_mark = mark(&entry);
                let updated = with_mark(&path, |placeholder| {
                    let opts = if unchanged {
                        UpdateOptions::default().blob(&new_mark).mark_in_sync()
                    } else {
                        UpdateOptions::default().blob(&new_mark)
                    };
                    placeholder.update(opts, None).map(|_| ())
                });
                if let Err(e) = updated {
                    self.note(format!("marking {} as sent: {e}", path.display()));
                    self.stale.store(true, Ordering::SeqCst);
                } else if unchanged {
                    tell_shell_item(path.clone());
                    let local_len = before_stat.map_or(0, |(len, _)| len);
                    let is_pinned = std::fs::symlink_metadata(&path)
                        .is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_PINNED != 0);
                    self.reconcile_server_rewrite(&path, name, local_len, &entry, &new_mark, is_pinned);
                }
                if !unchanged {
                    sent.wait_until(SETTLE);
                    return UploadOutcome {
                        path,
                        sent,
                        requeue: true,
                    };
                }
                sent.replaced += 1;
                UploadOutcome {
                    path,
                    sent,
                    requeue: false,
                }
            }
            Ok(ReplaceOutcome::Conflicted { server, conflict }) => {
                self.reconcile_conflict_placeholder(path, &server, &conflict, false, before_stat)
            }
            Err(err) => {
                if err.passing {
                    sent.waiting += 1;
                    return UploadOutcome {
                        path,
                        sent,
                        requeue: true,
                    };
                }
                self.source.refused("replace", what, &err);
                sent.refused += 1;
                UploadOutcome {
                    path,
                    sent,
                    requeue: false,
                }
            }
        }
    }

    /// Aligns a conflicted placeholder back to the server's latest version after
    /// the local bytes have been safely uploaded as `conflict`, and creates the
    /// conflict-copy placeholder immediately so File Explorer shows both files.
    fn reconcile_conflict_placeholder(
        &self,
        path: PathBuf,
        server: &Entry,
        conflict: &Entry,
        was_unmarked: bool,
        before_stat: Option<(u64, std::time::SystemTime)>,
    ) -> UploadOutcome {
        let mut sent = Sent::default();
        // Create the conflict-copy placeholder immediately in the same folder.
        if let Some(parent) = path.parent() {
            if let Some(conflict_path) = safe_entry_path(parent, conflict) {
                if std::fs::symlink_metadata(&conflict_path).is_err() {
                    let _dir_guard = WritableDirGuard::acquire(parent);
                    match placeholder(conflict).create(parent) {
                        Ok(_) => {
                            set_file_readonly_keep_sync(&conflict_path, conflict.read_only || conflict.locked);
                            if !conflict.version.is_empty() {
                                self.record_swap_base(&conflict_path, &conflict.id, &conflict.version);
                            }
                        }
                        Err(e) => {
                            self.note(format!("creating conflict copy {}: {e}", conflict_path.display()));
                            self.stale.store(true, Ordering::SeqCst);
                        }
                    }
                }
            }
        }
        // If newer edits landed while the conflict copy was uploading, keep the file
        // dirty so the next pass preserves them instead of discarding them.
        if before_stat.is_none() || file_snapshot(&path) != before_stat || has_office_lock_file(&path) {
            if let Some(parent) = path.parent() {
                tell_shell(parent.to_owned());
            }
            sent.wait_until(SETTLE);
            return UploadOutcome {
                path,
                sent,
                requeue: true,
            };
        }
        let server_mark = mark(server);
        let is_pinned =
            std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_PINNED != 0);
        let aligned: Result<(), String> = if is_pinned {
            let prepared = if was_unmarked {
                mark_file_state(&path, server_mark.clone(), true)
            } else {
                with_mark(&path, |placeholder| {
                    placeholder
                        .update(UpdateOptions::default().blob(&server_mark).mark_in_sync(), None)
                        .map(|_| ())
                })
            };
            prepared.and_then(|()| update_pinned(&path, server, &server_mark, self))
        } else {
            let _ro = WritableFileGuard::acquire(&path);
            Placeholder::options()
                .write_access()
                .exclusive()
                .open(&path)
                .and_then(|mut placeholder| {
                    let opts = UpdateOptions::default()
                        .metadata(metadata(server))
                        .blob(&server_mark)
                        .mark_in_sync();
                    let opts = if was_unmarked {
                        // Never stamp resident local bytes with the server version
                        // and then try to reacquire the file to discard them.
                        let convert = ConvertOptions::default()
                            .blob(server_mark.clone())
                            .mark_in_sync()
                            .dehydrate();
                        placeholder.convert_to_placeholder(convert, None)?;
                        opts.update_if_in_sync()
                    } else {
                        opts.dehydrate()
                    };
                    placeholder.update(opts, None).map(|_| ())
                })
                .map_err(|e| e.to_string())
        };
        match aligned {
            Ok(()) => {
                if was_unmarked {
                    bd_activity::log_info(
                        "sync",
                        &self.folder_label(),
                        format!(
                            "Kept the OneDrive version of “{}” and saved local changes as “{}”",
                            self.rel_what(&path),
                            conflict.name
                        ),
                    );
                }
                if !server.version.is_empty() {
                    self.record_swap_base(&path, &server.id, &server.version);
                } else {
                    self.clear_swap_base(&path_key(&path));
                }
                set_file_readonly_keep_sync(&path, server.read_only || server.locked);
                tell_shell_item(path.clone());
                if let Some(parent) = path.parent() {
                    tell_shell(parent.to_owned());
                }
                sent.replaced += 1;
                UploadOutcome {
                    path,
                    sent,
                    requeue: false,
                }
            }
            Err(e) => {
                self.note(format!("aligning conflicted {}: {e}", path.display()));
                self.stale.store(true, Ordering::SeqCst);
                sent.wait_until(SETTLE);
                UploadOutcome {
                    path,
                    sent,
                    requeue: true,
                }
            }
        }
    }

    fn run_hydration(&self, path: PathBuf) -> HydrationOutcome {
        let key = path_key(&path);
        match self.check_pin_retry(&key) {
            PinGate::Ready => {}
            PinGate::Defer(_) => return HydrationOutcome { path, requeue: true },
            PinGate::Exhausted => {
                return HydrationOutcome { path, requeue: false };
            }
        }
        let rel = self.rel_what(&path);
        let hydrated = open_attr_placeholder(&path, false)
            .or_else(|_| std::fs::File::open(&path).map(Placeholder::from))
            .map_err(|e| e.to_string())
            .and_then(|mut placeholder| placeholder.hydrate(..).map_err(|e| e.to_string()));
        match hydrated {
            Ok(()) => {
                self.clear_pin_retry(&key);
                bd_activity::log_info(
                    "folder",
                    &self.folder_label(),
                    format!("Downloaded for offline use (Always keep): {rel}"),
                );
                tell_shell_item(path.clone());
                if let Some(parent) = path.parent() {
                    tell_shell(parent.to_owned());
                }
                HydrationOutcome { path, requeue: false }
            }
            Err(e) => {
                let requeue = matches!(self.record_pin_failure(key, &path, "hydrating", &e), Outcome::Wait(_));
                HydrationOutcome { path, requeue }
            }
        }
    }
}

struct Filter {
    source: Arc<dyn Source>,
    root_id: String,
    root: PathBuf,
    ctx: Arc<WorkerContext>,
    uploads: Arc<DedupPool<UploadJob>>,
    hydrations: Arc<DedupPool<PathBuf>>,
    /// Changes allowed and not yet reported as done, by item.
    pending: Mutex<HashMap<String, Pending>>,
    /// Placeholders temporarily renamed to a swap backup name by an app's atomic
    /// safe-save (`ReplaceFileW` / Office), mapped from remote `id` to its original
    /// name, normalized path key, and base version while the backup file exists.
    /// Allows the rename and subsequent local deletion of the temp backup without
    /// renaming or deleting the remote item on OneDrive.
    ///
    /// Lock ordering: always acquire `swap_backups` before `swap_bases`.
    swap_backups: Mutex<HashMap<String, SwapBackup>>,
    /// Last-known synced file placeholder `(id, base_version)` keyed by normalized
    /// path (`path_key`), populated only for hydrated/uploaded/swapped files.
    swap_bases: Arc<Mutex<SwapBaseStore>>,
    /// Set on startup and on watcher overflow so unsent local edits are rescanned safely.
    scan_dirty: Arc<AtomicBool>,
    last_refusal: Mutex<Option<(String, Instant)>>,
    /// Local directories whose creation was permanently refused (avoids 2s spin loops on children).
    refused_dirs: Mutex<HashSet<PathBuf>>,
    /// Folders that reported skipped items during the latest reconcile pass.
    skipped_folders: Mutex<Vec<(PathBuf, String)>>,
    /// Coalesced delete queue that collapses bottom-up child deletes into their parent folder.
    deletes: Arc<DeleteQueue>,
    /// Ordered background queue for remote renames and moves.
    moves: Arc<MoveQueue>,
    /// Icon resource & tooltip for the Status-column Shared (`👤`) badge.
    shared_icon: String,
    shared_label: String,
    /// Icon resource & tooltip for the Status-column Read-only padlock badge.
    readonly_icon: String,
    readonly_label: String,
}

/// What became of one local path.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Nothing,
    Dispatched,
    InFlight,
    Created,
    Refused,
    Wait(Option<Duration>),
}

/// Is someone still writing this file? Opening it for ourselves alone fails
/// while another program holds it.
fn busy_remaining(path: &Path) -> Option<Duration> {
    if let Some(age) = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
    {
        if let Some(remaining) = SETTLE.checked_sub(age) {
            return Some(remaining);
        }
    }
    if std::fs::OpenOptions::new().read(true).share_mode(0).open(path).is_err() {
        return Some(SETTLE);
    }
    None
}

impl Filter {
    fn folder_label(&self) -> String {
        self.ctx.folder_label()
    }

    fn note(&self, text: String) {
        self.ctx.note(text);
    }

    fn check_pin_retry(&self, key: &str) -> PinGate {
        self.ctx.check_pin_retry(key)
    }

    fn record_pin_failure(&self, key: String, path: &Path, action: &str, err: &str) -> Outcome {
        self.ctx.record_pin_failure(key, path, action, err)
    }

    fn clear_pin_retry(&self, key: &str) {
        self.ctx.clear_pin_retry(key);
    }

    /// Walks already-listed directories under `root` to pick up unsent local
    /// creations or edits left behind across a restart or watcher overflow.
    fn enqueue_dirty_under(&self, root: &Path) {
        if !listed(root) {
            return;
        }
        let mut stack: Vec<(PathBuf, bool)> = vec![(root.to_owned(), false)];
        let mut found = Vec::new();
        while let Some((dir, check_listed)) = stack.pop() {
            if check_listed && !listed(&dir) {
                continue;
            }
            let Some(children) = find_dir_entries(&dir) else {
                continue;
            };
            for (name, attrs, reparse_tag) in children {
                let is_symlink = attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
                    && (reparse_tag == IO_REPARSE_TAG_SYMLINK || reparse_tag == IO_REPARSE_TAG_MOUNT_POINT);
                if is_symlink {
                    continue;
                }
                if self.source.stays_local(&name)
                    || (same_path(&dir, root) && crate::takeover::is_personal_vault_name(&name))
                {
                    continue;
                }
                let is_dir = attrs & FILE_ATTRIBUTE_DIRECTORY != 0;
                // Fast-path untouched cloud-only files, unpopulated directories, and synced
                // cloud directory placeholders without opening any Win32 metadata handle.
                if is_dir {
                    if attrs & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0
                        && attrs & (FILE_ATTRIBUTE_PINNED | FILE_ATTRIBUTE_UNPINNED) == 0
                    {
                        continue;
                    }
                    if attrs & (FILE_ATTRIBUTE_PINNED | FILE_ATTRIBUTE_UNPINNED) == 0
                        && placeholder_is_cloud_in_sync(attrs, reparse_tag)
                    {
                        let path = dir.join(&name);
                        match dir_is_populated_from_attr_tag(attrs, reparse_tag) {
                            Some(true) => stack.push((path, false)),
                            Some(false) => {}
                            None => stack.push((path, true)),
                        }
                        continue;
                    }
                } else if attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0
                    && attrs & (FILE_ATTRIBUTE_PINNED | FILE_ATTRIBUTE_UNPINNED) == 0
                    && placeholder_is_cloud_in_sync(attrs, reparse_tag)
                {
                    continue;
                }
                let path = dir.join(&name);
                let info = placeholder_info(&path);
                let has_mark = info.as_ref().is_some_and(|i| !i.blob().is_empty());
                if is_dir {
                    if !has_mark || attrs & FILE_ATTRIBUTE_UNPINNED != 0 {
                        found.push(path.clone());
                    }
                    if has_mark {
                        match dir_is_populated_from_attr_tag(attrs, reparse_tag) {
                            Some(true) => stack.push((path, false)),
                            Some(false) => {}
                            None => stack.push((path, true)),
                        }
                    }
                } else if !has_mark
                    || info.as_ref().is_some_and(|i| !i.is_in_sync())
                    || attrs & FILE_ATTRIBUTE_UNPINNED != 0
                    || (attrs & FILE_ATTRIBUTE_PINNED != 0 && attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0)
                {
                    found.push(path);
                }
            }
        }
        if !found.is_empty() {
            self.ctx.touched.lock().unwrap_or_else(|p| p.into_inner()).extend(found);
        }
    }

    fn has_refused_ancestor(&self, path: &Path) -> bool {
        let refused = self.refused_dirs.lock().unwrap_or_else(|p| p.into_inner());
        if refused.is_empty() {
            return false;
        }
        let mut cur = path.parent();
        while let Some(dir) = cur {
            if same_path(dir, &self.root) {
                break;
            }
            if refused.iter().any(|r| same_path(r, dir)) {
                return true;
            }
            cur = dir.parent();
        }
        false
    }

    fn rel_what(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .ok()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
    }

    /// Looks at one local path and sends what is new or modified there.
    fn send_one(&self, path: &Path, queue: &mut std::collections::VecDeque<PathBuf>) -> Outcome {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            self.clear_swap_base(&path_key(path));
            return Outcome::Nothing;
        };
        if same_path(path, &self.root) || meta.file_type().is_symlink() {
            return Outcome::Nothing;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if self.source.stays_local(&name)
            || (path.parent().is_some_and(|p| same_path(p, &self.root))
                && crate::takeover::is_personal_vault_name(&name))
        {
            return Outcome::Nothing;
        }
        // Defer all uploads & placeholder updates while Word/Excel/PowerPoint has this
        // Office document open (`~$` lock file present), so BetterDrive never races
        // with Office AutoSave or locks the file during atomic temp-file swaps.
        if meta.is_file() && has_office_lock_file(path) {
            return Outcome::Wait(Some(SETTLE));
        }
        if self.has_refused_ancestor(path) {
            return Outcome::Refused;
        }
        let attrs = meta.file_attributes();
        // Fast-path unpopulated folders before opening any Win32 handle (`placeholder_info`).
        // Dehydrated cloud-only files are NOT skipped here because `send_one` only runs on
        // watcher-touched or dirty-queued paths, and must reach the `modified_data_size() == 0`
        // recovery branch below to clear `NOT_IN_SYNC` (`🔄`) after metadata/badge writes.
        if meta.is_dir()
            && attrs & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0
            && attrs & (FILE_ATTRIBUTE_PINNED | FILE_ATTRIBUTE_UNPINNED) == 0
        {
            self.clear_pin_retry(&path_key(path));
            return Outcome::Nothing;
        }
        let what = self.rel_what(path);
        let info = placeholder_info(path);
        let known = info
            .as_ref()
            .map(|i| i.blob())
            .filter(|b| !b.is_empty())
            .and_then(read_mark);
        if meta.is_dir() {
            if known.is_some() {
                if attrs & (FILE_ATTRIBUTE_UNPINNED | FILE_ATTRIBUTE_PINNED) == 0 {
                    self.clear_pin_retry(&path_key(path));
                    return Outcome::Nothing;
                }
                if let Some(info) = info.as_ref() {
                    match info.pin_state() {
                        PinState::Unpinned => {
                            let key = path_key(path);
                            match self.check_pin_retry(&key) {
                                PinGate::Ready => {}
                                PinGate::Defer(rem) => return Outcome::Wait(Some(rem)),
                                PinGate::Exhausted => return Outcome::Nothing,
                            }
                            match set_pin_state(path, PinState::Unspecified) {
                                Ok(()) => {
                                    self.clear_pin_retry(&key);
                                    tell_shell(path.to_owned());
                                    if let Some(parent) = path.parent() {
                                        tell_shell(parent.to_owned());
                                    }
                                }
                                Err(e) => return self.record_pin_failure(key, path, "unpinning folder", &e),
                            }
                            let mut queued = 0usize;
                            if listed(path) {
                                if let Ok(children) = std::fs::read_dir(path) {
                                    for child in children.flatten() {
                                        let child_path = child.path();
                                        let needs_visit = std::fs::symlink_metadata(&child_path).is_ok_and(|m| {
                                            m.is_dir()
                                                || m.file_attributes() & FILE_ATTRIBUTE_UNPINNED != 0
                                                || m.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS == 0
                                        });
                                        if needs_visit {
                                            queue.push_back(child_path);
                                            queued += 1;
                                        }
                                    }
                                }
                            }
                            bd_activity::log_info(
                                "folder",
                                &self.folder_label(),
                                format!("Free up space requested on folder {what} ({queued} item(s) to check)"),
                            );
                        }
                        PinState::Pinned if listed(path) => {
                            let mut queued = 0usize;
                            if let Ok(children) = std::fs::read_dir(path) {
                                for child in children.flatten() {
                                    let child_path = child.path();
                                    let needs_visit = std::fs::symlink_metadata(&child_path).is_ok_and(|m| {
                                        m.is_dir() || m.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0
                                    });
                                    if needs_visit {
                                        queue.push_back(child_path);
                                        queued += 1;
                                    }
                                }
                            }
                            if queued > 0 {
                                bd_activity::log_info(
                                    "folder",
                                    &self.folder_label(),
                                    format!("Always keep on device on folder {what} ({queued} item(s) to check)"),
                                );
                            }
                        }
                        _ => {}
                    }
                }
                return Outcome::Nothing;
            }
            let Some(parent_id) = path.parent().and_then(|p| self.folder_id(p)) else {
                return Outcome::Wait(Some(SETTLE));
            };
            // If a folder with this name already exists on OneDrive (e.g. created locally
            // before placeholders were listed, or during migration), adopt it in-place
            // instead of failing with name_taken.
            let existing = self
                .source
                .child(&parent_id, &name)
                .ok()
                .flatten()
                .filter(|e| e.is_folder);
            if path.parent().is_some_and(|p| same_path(p, &self.root)) {
                let Ok(bindings) = self.source.protected_root_folders() else {
                    return Outcome::Wait(None);
                };
                if profile_conflict(&bindings, &name, None, existing.as_ref()) {
                    self.note(format!("Windows folder {} no longer matches OneDrive", path.display()));
                    return Outcome::Refused;
                }
            }
            if let Some(entry) = existing {
                match adopt_existing_dir_placeholder(path, &entry) {
                    Ok(on_demand) => {
                        tell_shell_item(path.to_owned());
                        if !on_demand {
                            self.ctx.stale.store(true, Ordering::SeqCst);
                            if let Ok(children) = std::fs::read_dir(path) {
                                queue.extend(children.flatten().map(|child| child.path()));
                            }
                        }
                    }
                    Err(e) => {
                        self.note(format!("marking folder {}: {e}", path.display()));
                        self.ctx.stale.store(true, Ordering::SeqCst);
                    }
                }
                return Outcome::Nothing;
            }
            return match self.source.create_folder(&parent_id, &name) {
                Ok(entry) => {
                    let converted = Placeholder::options()
                        .write_access()
                        .open(path)
                        .and_then(|mut placeholder| {
                            placeholder
                                .convert_to_placeholder(
                                    ConvertOptions::default().blob(mark(&entry)).mark_in_sync(),
                                    None,
                                )
                                .map(|_| ())
                        });
                    match converted {
                        Ok(()) => tell_shell_item(path.to_owned()),
                        Err(e) => {
                            self.note(format!("marking folder {}: {e}", path.display()));
                            self.ctx.stale.store(true, Ordering::SeqCst);
                        }
                    }
                    // What was put in it meanwhile is next.
                    if let Ok(children) = std::fs::read_dir(path) {
                        queue.extend(children.flatten().map(|child| child.path()));
                    }
                    Outcome::Created
                }
                Err(err) => {
                    if err.passing {
                        return Outcome::Wait(None);
                    }
                    self.refused_dirs
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(path.to_owned());
                    self.source.refused("create_folder", &what, &err);
                    Outcome::Refused
                }
            };
        }
        let key = path_key(path);
        match known {
            None => {
                // Never hydrate or upload another provider's cloud-only placeholder.
                if attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0 {
                    self.clear_pin_retry(&key);
                    return Outcome::Nothing;
                }
                if self.uploads.mark_dirty_if_active(&key) {
                    return Outcome::InFlight;
                }
                if let Some(remaining) = busy_remaining(path) {
                    return Outcome::Wait(Some(remaining));
                }
                let Some(parent_id) = path.parent().and_then(|p| self.folder_id(p)) else {
                    return Outcome::Wait(Some(SETTLE));
                };
                match self.uploads.enqueue(
                    key,
                    UploadJob::Unmarked {
                        path: path.to_owned(),
                        parent_id,
                        name,
                        what,
                    },
                ) {
                    EnqueueResult::Queued => Outcome::Dispatched,
                    EnqueueResult::Deduplicated => Outcome::InFlight,
                    EnqueueResult::Full => Outcome::Wait(Some(Duration::from_millis(50))),
                    EnqueueResult::Closed => Outcome::Nothing,
                }
            }
            Some((id, version)) => {
                let Some(info) = info.as_ref() else {
                    return Outcome::Nothing;
                };
                if info.is_in_sync() {
                    let key = path_key(path);
                    if attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS == 0 {
                        self.record_swap_base(path, id, version);
                    }
                    if attrs & (FILE_ATTRIBUTE_UNPINNED | FILE_ATTRIBUTE_PINNED) == 0 {
                        self.clear_pin_retry(&key);
                        return Outcome::Nothing;
                    }
                    return self.apply_pin_intent(path, &meta, info);
                }
                if info.modified_data_size() == 0 {
                    // Marked as changed by a rename or an attribute (including pin/unpin): no byte differs.
                    match self.check_pin_retry(&key) {
                        PinGate::Ready => {}
                        PinGate::Defer(rem) => return Outcome::Wait(Some(rem)),
                        PinGate::Exhausted => return Outcome::Nothing,
                    }
                    if let Err(e) = with_mark(path, |p| p.mark_in_sync(true, None).map(|_| ())) {
                        return self.record_pin_failure(key, path, "marking in sync", &e);
                    }
                    if attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS == 0 {
                        self.record_swap_base(path, id, version);
                    }
                    tell_shell_item(path.to_owned());
                    return self.apply_pin_intent(path, &meta, info);
                }
                if self.uploads.mark_dirty_if_active(&key) {
                    return Outcome::InFlight;
                }
                if let Some(remaining) = busy_remaining(path) {
                    return Outcome::Wait(Some(remaining));
                }
                match self.uploads.enqueue(
                    key,
                    UploadJob::Modified {
                        path: path.to_owned(),
                        id: id.to_owned(),
                        version: version.to_owned(),
                        name,
                        what,
                    },
                ) {
                    EnqueueResult::Queued => Outcome::Dispatched,
                    EnqueueResult::Deduplicated => Outcome::InFlight,
                    EnqueueResult::Full => Outcome::Wait(Some(Duration::from_millis(50))),
                    EnqueueResult::Closed => Outcome::Nothing,
                }
            }
        }
    }

    /// Honors Explorer's "Free up space" (`PinState::Unpinned`) and "Always keep
    /// on this device" (`PinState::Pinned`) requests on an in-sync file placeholder.
    fn apply_pin_intent(&self, path: &Path, meta: &std::fs::Metadata, info: &PlaceholderInfo) -> Outcome {
        let key = path_key(path);
        let attrs = meta.file_attributes();
        match info.pin_state() {
            PinState::Unpinned => {
                match self.check_pin_retry(&key) {
                    PinGate::Ready => {}
                    PinGate::Defer(rem) => return Outcome::Wait(Some(rem)),
                    PinGate::Exhausted => return Outcome::Nothing,
                }
                let on_disk = info.on_disk_data_size().max(0) as u64;
                let already_cloud_only = on_disk == 0 && (attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0);
                let rel = self.rel_what(path);
                if !already_cloud_only {
                    match dehydrate_file(path, info.blob()) {
                        Ok(()) => {
                            self.clear_pin_retry(&key);
                            let _ = self
                                .ctx
                                .swap_bases
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .clear_if_unprotected(&key);
                            bd_activity::log_info(
                                "folder",
                                &self.folder_label(),
                                format!("Freed space: {rel} ({on_disk} B)"),
                            );
                            tell_shell_item(path.to_owned());
                            if let Some(parent) = path.parent() {
                                tell_shell(parent.to_owned());
                            }
                            return Outcome::Nothing;
                        }
                        Err(e) if meta.len() == 0 && on_disk == 0 => {
                            // Some Windows builds refuse dehydrating a 0-byte placeholder;
                            // clearing Unpinned still removes Explorer's "Sync pending" badge.
                            self.note(format!("dehydrating empty {}: {e}", path.display()));
                        }
                        Err(e) => {
                            return self.record_pin_failure(key, path, "dehydrating", &e);
                        }
                    }
                }
                match set_pin_state(path, PinState::Unspecified) {
                    Ok(()) => {
                        self.clear_pin_retry(&key);
                        bd_activity::log_info(
                            "folder",
                            &self.folder_label(),
                            format!("Cleared unpinned flag (already online-only): {rel}"),
                        );
                        tell_shell_item(path.to_owned());
                        if let Some(parent) = path.parent() {
                            tell_shell(parent.to_owned());
                        }
                        Outcome::Nothing
                    }
                    Err(e) => self.record_pin_failure(key, path, "clearing unpinned state", &e),
                }
            }
            PinState::Pinned => {
                let on_disk = info.on_disk_data_size().max(0) as u64;
                if meta.len() > 0 && on_disk < meta.len() {
                    match self.check_pin_retry(&key) {
                        PinGate::Ready => {}
                        PinGate::Defer(rem) => return Outcome::Wait(Some(rem)),
                        PinGate::Exhausted => return Outcome::Nothing,
                    }
                    match self.hydrations.enqueue(key, path.to_owned()) {
                        EnqueueResult::Queued | EnqueueResult::Deduplicated | EnqueueResult::Closed => Outcome::Nothing,
                        EnqueueResult::Full => Outcome::Wait(Some(Duration::from_millis(100))),
                    }
                } else {
                    self.clear_pin_retry(&key);
                    Outcome::Nothing
                }
            }
            _ => {
                self.clear_pin_retry(&key);
                Outcome::Nothing
            }
        }
    }

    /// Runs a local change that mirrors the source, with a Drop guard so
    /// even a panic cannot leave `id` stuck in `self.ctx.own`.
    fn as_own<T>(&self, id: &str, change: impl FnOnce() -> T) -> T {
        self.ctx.as_own(id, change)
    }

    fn is_own(&self, request: &Request, id: &str) -> bool {
        Self::ours(request) || self.ctx.own.lock().unwrap_or_else(|p| p.into_inner()).contains(id)
    }

    fn name_of(request: &Request) -> String {
        request
            .path()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Asks the source, remembers the answer for the completion callback.
    fn allow(
        &self,
        request: &Request,
        id: String,
        action: &str,
        asked: Result<(), SourceError>,
        then: Pending,
    ) -> CResult<()> {
        match asked {
            Ok(()) => {
                self.pending.lock().unwrap_or_else(|p| p.into_inner()).insert(id, then);
                Ok(())
            }
            Err(err) => {
                // Windows often asks twice for one attempt: tell the source once.
                let what = Self::name_of(request);
                let key = format!("{action} {what}");
                let mut last = self.last_refusal.lock().unwrap_or_else(|p| p.into_inner());
                let repeated = last.as_ref().is_some_and(|(k, at)| *k == key && at.elapsed() < REPEAT);
                *last = Some((key, std::time::Instant::now()));
                drop(last);
                if !repeated {
                    self.source.refused(action, &what, &err);
                }
                Err(match err.code {
                    "locked" => CloudErrorKind::InUse,
                    "access_denied" | "read_only" | "profile_in_use" => CloudErrorKind::AccessDenied,
                    "network" | "not_signed_in" => CloudErrorKind::NetworkUnavailable,
                    _ => CloudErrorKind::NotSupported,
                })
            }
        }
    }

    fn is_deleting(&self, id: &str) -> bool {
        self.deletes.contains(id)
            || matches!(
                self.pending.lock().unwrap_or_else(|p| p.into_inner()).get(id),
                Some(Pending::Delete)
            )
    }

    fn is_moving(&self, id: &str) -> bool {
        self.moves.contains(id)
            || matches!(
                self.pending.lock().unwrap_or_else(|p| p.into_inner()).get(id),
                Some(Pending::Move { .. })
            )
    }

    fn is_swap_backup(&self, id: &str) -> bool {
        self.swap_backups
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(id)
    }

    /// Records the last-known synced `(id, base_version)` for a file placeholder at `path`.
    fn record_swap_base(&self, path: &Path, id: &str, base_version: &str) {
        if id.is_empty() || base_version.is_empty() {
            return;
        }
        self.swap_bases.lock().unwrap_or_else(|p| p.into_inner()).insert(
            path_key(path),
            SwapBase {
                id: id.to_owned(),
                base_version: base_version.to_owned(),
            },
        );
    }

    /// Records the start of an atomic safe-save swap for `id`, storing backup metadata
    /// and handing off `(id, base_version)` into `swap_bases` while preserving the
    /// earliest `base_version` across repeated swaps before upload completes.
    fn begin_swap_backup(
        &self,
        id: &str,
        original_path: &Path,
        original_name: String,
        base_version: String,
    ) -> SwapUndo {
        let orig_key = path_key(original_path);
        let mut swaps = self.swap_backups.lock().unwrap_or_else(|p| p.into_inner());
        if swaps.contains_key(id) {
            return SwapUndo::default();
        }
        swaps.insert(
            id.to_owned(),
            SwapBackup {
                original_name,
                original_path_key: orig_key.clone(),
                base_version: base_version.clone(),
            },
        );
        let mut bases = self.swap_bases.lock().unwrap_or_else(|p| p.into_inner());
        let prev_entry = bases.get_entry(&orig_key);
        let preserve_existing = prev_entry
            .as_ref()
            .is_some_and(|(existing, _)| existing.id == id && !existing.base_version.is_empty());
        let mut undo_bases = Vec::new();
        if preserve_existing {
            if prev_entry.as_ref().is_some_and(|(_, prot)| !prot) {
                undo_bases.push((orig_key.clone(), prev_entry));
                bases.set_protected(&orig_key, true);
            }
        } else if !base_version.is_empty() {
            bases.insert_protected(
                orig_key.clone(),
                SwapBase {
                    id: id.to_owned(),
                    base_version,
                },
                true,
            );
            undo_bases.push((orig_key, prev_entry));
        }
        SwapUndo {
            backup: Some(None),
            bases: undo_bases,
        }
    }

    fn take_swap_backup(&self, id: &str) -> Option<SwapBackup> {
        let removed = self.swap_backups.lock().unwrap_or_else(|p| p.into_inner()).remove(id);
        if let Some(ref orig) = removed {
            self.swap_bases
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .set_protected(&orig.original_path_key, false);
        }
        removed
    }

    fn restore_swap_backup(&self, id: String, backup: SwapBackup) {
        let orig_key = backup.original_path_key.clone();
        self.swap_backups
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, backup);
        self.swap_bases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .set_protected(&orig_key, true);
    }

    /// Completes a swap rollback (restoring a backup placeholder to its original path),
    /// removing `swap_backups` while keeping `(id, base_version)` in `swap_bases` at the
    /// restored path, and returning a `SwapUndo` in case `ticket.pass()` fails.
    fn rollback_swap_backup(&self, id: &str, backup: SwapBackup, base_version: &str) -> SwapUndo {
        let orig_key = backup.original_path_key.clone();
        let version = if !base_version.is_empty() {
            base_version
        } else {
            backup.base_version.as_str()
        };
        let mut undo_bases = Vec::new();
        let mut bases = self.swap_bases.lock().unwrap_or_else(|p| p.into_inner());
        let prev_entry = bases.get_entry(&orig_key);
        let already_tracked = prev_entry
            .as_ref()
            .is_some_and(|(existing, _)| existing.id == id && !existing.base_version.is_empty());
        if already_tracked {
            if prev_entry.as_ref().is_some_and(|(_, prot)| *prot) {
                undo_bases.push((orig_key.clone(), prev_entry));
                bases.set_protected(&orig_key, false);
            }
        } else if !version.is_empty() {
            bases.insert_protected(
                orig_key.clone(),
                SwapBase {
                    id: id.to_owned(),
                    base_version: version.to_owned(),
                },
                false,
            );
            undo_bases.push((orig_key, prev_entry));
        }
        SwapUndo {
            backup: Some(Some(backup)),
            bases: undo_bases,
        }
    }

    /// Transfers/records `(id, base_version)` when a file placeholder is moved or renamed
    /// to a new in-scope path, returning a `SwapUndo` in case `ticket.pass()` fails.
    fn move_swap_base(
        &self,
        id: &str,
        source_path: &Path,
        target_path: &Path,
        base_version: &str,
        prev_swap: Option<SwapBackup>,
    ) -> SwapUndo {
        let source_key = path_key(source_path);
        let target_key = path_key(target_path);
        let mut undo_bases = Vec::new();
        let mut bases = self.swap_bases.lock().unwrap_or_else(|p| p.into_inner());
        let mut fallback_version = String::new();
        if let Some(orig) = prev_swap.as_ref() {
            if orig.original_path_key != target_key && bases.get(&orig.original_path_key).is_some_and(|b| b.id == id) {
                let prev_entry = bases.get_entry(&orig.original_path_key);
                if let Some(removed) = bases.remove(&orig.original_path_key) {
                    if fallback_version.is_empty() {
                        fallback_version = removed.base_version;
                    }
                    undo_bases.push((orig.original_path_key.clone(), prev_entry));
                }
            }
            if fallback_version.is_empty() {
                fallback_version = orig.base_version.clone();
            }
        }
        if source_key != target_key && bases.get(&source_key).is_some_and(|b| b.id == id) {
            let prev_entry = bases.get_entry(&source_key);
            if let Some(removed) = bases.remove(&source_key) {
                if fallback_version.is_empty() {
                    fallback_version = removed.base_version;
                }
                undo_bases.push((source_key, prev_entry));
            }
        }
        let version = if !base_version.is_empty() {
            base_version.to_owned()
        } else {
            fallback_version
        };
        if !version.is_empty() {
            let prev_target = bases.get_entry(&target_key);
            bases.insert_protected(
                target_key.clone(),
                SwapBase {
                    id: id.to_owned(),
                    base_version: version,
                },
                false,
            );
            undo_bases.push((target_key, prev_target));
        }
        SwapUndo {
            backup: prev_swap.map(Some),
            bases: undo_bases,
        }
    }

    /// Relocates tracked child file `swap_bases` keys when a directory is renamed or moved.
    fn relocate_dir_swap_bases(&self, source_dir: &Path, target_dir: &Path) -> SwapUndo {
        let source_key = path_key(source_dir);
        let target_key = path_key(target_dir);
        if source_key == target_key {
            return SwapUndo::default();
        }
        let source_prefix = format!("{}\\", source_key.trim_end_matches(['\\', '/']));
        let target_prefix = format!("{}\\", target_key.trim_end_matches(['\\', '/']));
        let mut bases = self.swap_bases.lock().unwrap_or_else(|p| p.into_inner());
        let moving = bases.keys_with_prefix(&source_prefix);
        let mut undo_bases = Vec::with_capacity(moving.len() * 2);
        let mut relocated = Vec::with_capacity(moving.len());
        for old_key in moving {
            if let Some((base, prot)) = bases.get_entry(&old_key) {
                bases.remove(&old_key);
                let new_key = format!("{target_prefix}{}", &old_key[source_prefix.len()..]);
                undo_bases.push((old_key, Some((base.clone(), prot))));
                relocated.push((new_key, base, prot));
            }
        }
        for (new_key, base, prot) in relocated {
            let prev = bases.get_entry(&new_key);
            bases.insert_protected(new_key.clone(), base, prot);
            undo_bases.push((new_key, prev));
        }
        SwapUndo {
            backup: None,
            bases: undo_bases,
        }
    }

    /// Removes `swap_bases` for `path` (if matching `id`) and returns a `SwapUndo`.
    fn remove_swap_base_for_id(&self, path: &Path, id: &str) -> SwapUndo {
        let key = path_key(path);
        let mut bases = self.swap_bases.lock().unwrap_or_else(|p| p.into_inner());
        let mut undo_bases = Vec::new();
        if bases.get(&key).is_some_and(|b| b.id == id) {
            let prev = bases.get_entry(&key);
            bases.remove(&key);
            undo_bases.push((key, prev));
        }
        SwapUndo {
            backup: None,
            bases: undo_bases,
        }
    }

    /// Removes all `swap_bases` entries under `dir` and returns a `SwapUndo`.
    fn remove_dir_swap_bases(&self, dir: &Path) -> SwapUndo {
        let dir_key = path_key(dir);
        let prefix = format!("{}\\", dir_key.trim_end_matches(['\\', '/']));
        let mut bases = self.swap_bases.lock().unwrap_or_else(|p| p.into_inner());
        let removing = bases.keys_with_prefix(&prefix);
        let mut undo_bases = Vec::with_capacity(removing.len());
        for key in removing {
            let prev = bases.get_entry(&key);
            if bases.remove(&key).is_some() {
                undo_bases.push((key, prev));
            }
        }
        SwapUndo {
            backup: None,
            bases: undo_bases,
        }
    }

    fn restore_swap_undo(&self, id: &str, undo: SwapUndo) {
        if !undo.bases.is_empty() {
            let mut bases = self.swap_bases.lock().unwrap_or_else(|p| p.into_inner());
            for (key, prev_entry) in undo.bases.into_iter().rev() {
                bases.restore_entry(key, prev_entry);
            }
        }
        if let Some(prev_backup) = undo.backup {
            let mut protected_key = None;
            {
                let mut swaps = self.swap_backups.lock().unwrap_or_else(|p| p.into_inner());
                match prev_backup {
                    Some(orig) => {
                        protected_key = Some(orig.original_path_key.clone());
                        swaps.insert(id.to_owned(), orig);
                    }
                    None => {
                        swaps.remove(id);
                    }
                }
            }
            if let Some(key) = protected_key {
                self.swap_bases
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .set_protected(&key, true);
            }
        }
    }

    #[cfg(test)]
    fn get_swap_base(&self, key: &str) -> Option<SwapBase> {
        self.swap_bases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key)
            .cloned()
    }

    fn clear_swap_base(&self, key: &str) {
        self.swap_bases.lock().unwrap_or_else(|p| p.into_inner()).remove(key);
    }

    /// Prunes orphaned `swap_bases` entries whose paths no longer exist on disk
    /// and are not backed by an in-progress `swap_backups` entry. Stats run outside locks.
    fn prune_missing_swap_bases(&self) {
        let candidates: Vec<String> = {
            let swaps = self.swap_backups.lock().unwrap_or_else(|p| p.into_inner());
            let active_keys: HashSet<&str> = swaps.values().map(|b| b.original_path_key.as_str()).collect();
            let bases = self.swap_bases.lock().unwrap_or_else(|p| p.into_inner());
            bases.candidate_prune_keys(&active_keys)
        };
        if candidates.is_empty() {
            return;
        }
        let missing: Vec<String> = candidates
            .into_iter()
            .filter(|key| std::fs::symlink_metadata(Path::new(key)).is_err())
            .collect();
        if missing.is_empty() {
            return;
        }
        let swaps = self.swap_backups.lock().unwrap_or_else(|p| p.into_inner());
        let active_keys: HashSet<&str> = swaps.values().map(|b| b.original_path_key.as_str()).collect();
        let mut bases = self.swap_bases.lock().unwrap_or_else(|p| p.into_inner());
        bases.remove_keys_if_not_active(&missing, &active_keys);
    }

    /// Windows did what was allowed: repeat it in the source.
    fn finish(&self, request: &Request) {
        let Ok(id) = self.id_of(request) else { return };
        if self.is_own(request, &id) {
            return;
        }
        let Some(pending) = self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id) else {
            return;
        };
        match pending {
            Pending::Delete => {
                let path = request.path();
                let _ = self.remove_swap_base_for_id(&path, &id);
                let _ = self.remove_dir_swap_bases(&path);
                // Coalesce deletes off Windows' callback threadpool so deleting a folder
                // with hundreds of files collapses into a single recursive folder DELETE.
                self.deletes.push(QueuedDelete {
                    id,
                    path,
                    name: Self::name_of(request),
                    attempts: 0,
                });
            }
            Pending::Move { parent_id, name } => {
                // Execute remote moves/renames off Windows' callback threadpool in strict
                // FIFO causal order so File Explorer never freezes during folder edits.
                self.moves.push(QueuedMove {
                    id,
                    parent_id,
                    name,
                    path: request.path(),
                    attempts: 0,
                });
            }
        }
    }

    /// The source's identifier of the folder at `path`.
    fn folder_id(&self, path: &Path) -> Option<String> {
        if same_path(path, &self.root) {
            return Some(self.root_id.clone());
        }
        let found = mark_at(path)?;
        read_mark(&found).map(|(id, _)| id.to_owned())
    }

    /// The source's identifier for the item a request is about.
    fn id_of(&self, request: &Request) -> CResult<String> {
        self.id_and_version_of(request).map(|(id, _)| id)
    }

    /// The source's identifier and base version for the item a request is about.
    fn id_and_version_of(&self, request: &Request) -> CResult<(String, String)> {
        let blob = request.file_blob();
        if blob.is_empty() {
            // Only the root has no identifier of its own.
            return if same_path(&request.path(), &self.root) {
                Ok((self.root_id.clone(), String::new()))
            } else {
                Err(CloudErrorKind::InvalidRequest)
            };
        }
        read_mark(blob)
            .map(|(id, version)| (id.to_owned(), version.to_owned()))
            .ok_or(CloudErrorKind::MetadataCorrupt)
    }

    /// A change made by this process (a refresh) is always allowed.
    fn ours(request: &Request) -> bool {
        request
            .process()
            .is_some_and(|process| process.id() == std::process::id())
    }
}

fn metadata(entry: &Entry) -> Metadata {
    let mut metadata = if entry.is_folder {
        Metadata::directory()
    } else {
        let m = Metadata::file().size(entry.size);
        if entry.read_only || entry.locked {
            m.attributes(FILE_ATTRIBUTE_READONLY)
        } else {
            m
        }
    };
    if let Some(time) = entry.modified.and_then(|secs| FileTime::from_unix_time_secs(secs).ok()) {
        metadata = metadata.written(time).changed(time).created(time);
    }
    metadata
}

fn placeholder(entry: &Entry) -> PlaceholderCreateInfo {
    PlaceholderCreateInfo::new(&entry.name)
        .metadata(metadata(entry))
        .blob(mark(entry))
        .mark_in_sync()
}

/// Publish only metadata for a server-confirmed profile import. A concurrent
/// folder refresh may have won the race. Never overwrite, adopt a plain file,
/// or turn an existing dirty placeholder into an in-sync one.
pub fn publish_profile_placeholder(parent: &Path, entry: &Entry) -> Result<(), String> {
    let path = crate::safe_entry_path(parent, entry).ok_or("unsafe profile name")?;
    if bd_model::names::check_name(&entry.name).is_some()
        || entry.id.is_empty()
        || entry.id.starts_with("local:")
        || entry.id.contains(['\n', '\r'])
        || entry.version.contains(['\n', '\r'])
        || mark(entry).len() > 4096
    {
        return Err("invalid profile item".into());
    }
    let matches = || {
        synced_identity(&path)
            .is_some_and(|(id, version)| id == entry.id && (entry.is_folder || version == entry.version))
    };
    match std::fs::symlink_metadata(&path) {
        Ok(_) if matches() => return Ok(()),
        Ok(_) => return Err("a different item is present".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.to_string()),
    }
    let info = placeholder(entry);
    // Every child in the import will be materialized explicitly.
    let info = if entry.is_folder { info.has_no_children() } else { info };
    if let Err(e) = info.create(parent) {
        if !matches() {
            return Err(e.to_string());
        }
    }
    tell_shell_item(path);
    Ok(())
}

impl SyncFilter for Filter {
    fn fetch_placeholders(
        &self,
        request: Request,
        ticket: ticket::FetchPlaceholders,
        _info: info::FetchPlaceholders,
    ) -> CResult<()> {
        let started = Instant::now();
        // Never let our own process (in particular `cloud-filter`'s internal overflow `Scan`)
        // populate unpopulated Cloud Files directory placeholders via `fs::read_dir`.
        if Self::ours(&request) {
            return Err(CloudErrorKind::NotSupported);
        }
        let id = self.id_of(&request)?;
        let entries = self.source.children(&id).map_err(|err| {
            tracing::warn!(
                target: "bd::cloudfiles",
                op = "fetch_placeholders",
                folder_id = %id,
                err = %err,
                "CFAPI fetch_placeholders source lookup failed"
            );
            CloudErrorKind::NetworkUnavailable
        })?;
        let protected = if id == self.root_id {
            self.source
                .protected_root_folders()
                .map_err(|_| CloudErrorKind::NetworkUnavailable)?
        } else {
            Vec::new()
        };
        let mut safe_entries = Vec::with_capacity(entries.len());
        for entry in entries {
            if profile_conflict(&protected, &entry.name, None, Some(&entry)) {
                self.note(format!("kept Windows folder after a remote change to {}", entry.name));
                continue;
            }
            if bd_model::names::is_safe_filename(&entry.name) {
                safe_entries.push(entry);
            } else {
                self.note(format!(
                    "skipped unsafe remote name {:?} while listing folder",
                    entry.name
                ));
            }
        }
        let mut placeholders: Vec<_> = safe_entries.iter().map(placeholder).collect();
        if ticket.pass_with_placeholders(&mut placeholders).is_err() {
            // A refresh may have created some of them just before: that is fine.
            let real_failure = placeholders
                .iter()
                .any(|p| p.result().is_err_and(|e| !ALREADY_THERE.contains(&(e.code().0 as u32))));
            if real_failure {
                tracing::warn!(
                    target: "bd::cloudfiles",
                    op = "fetch_placeholders",
                    folder_id = %id,
                    items = safe_entries.len(),
                    duration_ms = started.elapsed().as_millis() as u64,
                    "CFAPI fetch_placeholders pass_with_placeholders failed"
                );
                return Err(CloudErrorKind::Unsuccessful);
            }
        }
        let dir_path = request.path();
        for (entry, p) in safe_entries.iter().zip(placeholders.iter()) {
            if p.result().is_err_and(|e| ALREADY_THERE.contains(&(e.code().0 as u32))) {
                if let Some(child_path) = safe_entry_path(&dir_path, entry) {
                    if placeholder_info(&child_path).is_none() {
                        if entry.is_folder && std::fs::symlink_metadata(&child_path).is_ok_and(|m| m.is_dir()) {
                            match adopt_existing_dir_placeholder(&child_path, entry) {
                                Ok(on_demand) => {
                                    apply_item_permissions(&child_path, entry, self);
                                    if !on_demand {
                                        if protected.iter().any(|(_, id)| id == &entry.id) {
                                            self.enqueue_dirty_under(&child_path);
                                            self.ctx.wake_local();
                                        }
                                        self.ctx.stale.store(true, Ordering::SeqCst);
                                    }
                                    tell_shell_item(child_path);
                                }
                                Err(e) => self.note(format!("marking folder {}: {e}", child_path.display())),
                            }
                        } else if !entry.is_folder && std::fs::symlink_metadata(&child_path).is_ok_and(|m| m.is_file())
                        {
                            self.ctx.stale.store(true, Ordering::SeqCst);
                        }
                    }
                }
                continue;
            }
            if let Some(child_path) = safe_entry_path(&dir_path, entry) {
                apply_item_permissions(&child_path, entry, self);
            }
        }
        // Explorer listed the folder before its content had its cloud
        // state: without this it shows no status until the folder is
        // opened again.
        let rel = self.rel_what(&dir_path);
        bd_activity::log_info(
            "folder",
            &self.folder_label(),
            format!(
                "Explorer listed folder {} ({} item(s))",
                if rel.is_empty() { "/" } else { &rel },
                safe_entries.len()
            ),
        );
        let duration_ms = started.elapsed().as_millis() as u64;
        if duration_ms >= 200 {
            tracing::warn!(
                target: "bd::cloudfiles",
                op = "fetch_placeholders",
                folder_id = %id,
                items = safe_entries.len(),
                duration_ms,
                "slow CFAPI fetch_placeholders"
            );
        } else {
            tracing::debug!(
                target: "bd::cloudfiles",
                op = "fetch_placeholders",
                folder_id = %id,
                items = safe_entries.len(),
                duration_ms,
                "CFAPI fetch_placeholders complete"
            );
        }
        tell_shell(dir_path);
        Ok(())
    }

    fn fetch_data(&self, request: Request, ticket: ticket::FetchData, info: info::FetchData) -> CResult<()> {
        let started = Instant::now();
        let id = self.id_of(&request)?;
        let range = info.required_file_range();
        let total = range.end.saturating_sub(range.start);
        if range.start == 0 {
            bd_activity::log_info(
                "folder",
                &self.folder_label(),
                format!("Downloading on demand: {} ({total} B)", self.rel_what(&request.path())),
            );
        }
        let mut cloud_err: Option<CloudErrorKind> = None;
        let stream_res = self
            .source
            .read_chunks(&id, range.start, range.end, &mut |offset, bytes| {
                let expected = CHUNK.min(range.end.saturating_sub(offset));
                if bytes.len() as u64 != expected {
                    // The file is not the size Windows was told: trigger a refresh.
                    self.ctx.stale.store(true, Ordering::SeqCst);
                    cloud_err = Some(CloudErrorKind::NotInSync);
                    return Err("size mismatch".into());
                }
                if ticket.write_at(&bytes, offset).is_err() {
                    cloud_err = Some(CloudErrorKind::Unsuccessful);
                    return Err("ticket write failed".into());
                }
                let _ = ticket.report_progress(total, (offset + expected).saturating_sub(range.start));
                Ok(())
            });
        let duration_ms = started.elapsed().as_millis() as u64;
        if let Err(err) = stream_res {
            tracing::warn!(
                target: "bd::cloudfiles",
                op = "fetch_data",
                id = %id,
                offset = range.start,
                bytes = total,
                duration_ms,
                err = %err,
                "CFAPI fetch_data failed"
            );
            return Err(cloud_err.unwrap_or(CloudErrorKind::NetworkUnavailable));
        }
        if range.start == 0 || duration_ms >= 200 {
            tracing::info!(
                target: "bd::cloudfiles",
                op = "fetch_data",
                id = %id,
                offset = range.start,
                bytes = total,
                duration_ms,
                "CFAPI fetch_data complete"
            );
        } else {
            tracing::debug!(
                target: "bd::cloudfiles",
                op = "fetch_data",
                id = %id,
                offset = range.start,
                bytes = total,
                duration_ms,
                "CFAPI fetch_data complete"
            );
        }
        let path = request.path();
        let blob = request.file_blob();
        if !blob.is_empty() {
            if let Some((file_id, version)) = read_mark(blob) {
                self.record_swap_base(&path, file_id, version);
            }
        }
        // Let Explorer refresh the Status icon once hydration finishes.
        tell_shell_item(path);
        Ok(())
    }

    fn dehydrate(&self, request: Request, ticket: ticket::Dehydrate, _info: info::Dehydrate) -> CResult<()> {
        // Windows holds an exclusive lock during this callback and only invokes it
        // on in-sync placeholders: never open the path here or we will deadlock/fail.
        let _ = self.id_of(&request)?;
        bd_activity::log_info(
            "folder",
            &self.folder_label(),
            format!(
                "Windows requested dehydration (allowed): {}",
                self.rel_what(&request.path())
            ),
        );
        ticket.pass().map_err(|_| CloudErrorKind::Unsuccessful)
    }

    fn dehydrated(&self, request: Request, _info: info::Dehydrated) {
        let path = request.path();
        let _ = self
            .ctx
            .swap_bases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear_if_unprotected(&path_key(&path));
        bd_activity::log_info(
            "folder",
            &self.folder_label(),
            format!("Dehydration completed: {}", self.rel_what(&path)),
        );
        if let Some(parent) = path.parent() {
            tell_shell(parent.to_owned());
        }
        tell_shell_item(path);
    }

    fn delete(&self, request: Request, ticket: ticket::Delete, info: info::Delete) -> CResult<()> {
        let id = self.id_of(&request)?;
        let mut recorded = false;
        let mut removed_swap: Option<SwapBackup> = None;
        if info.is_undelete() {
            // The deletion is called off: nothing to send any more.
            self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
        } else if !self.is_own(&request, &id) {
            let current_name = Self::name_of(&request);
            let swap_orig = self.take_swap_backup(&id);
            if swap_orig.is_some() || self.source.stays_local(&current_name) {
                // Deleting a temporary backup from an atomic safe-save (`ReplaceFileW` / Office):
                // allow the local delete WITHOUT deleting the remote item on OneDrive.
                // Keep `swap_bases` intact so `send_one` uploads the replacement with the
                // original placeholder's base version.
                removed_swap = swap_orig;
            } else {
                let asked = self.source.check_delete(&id);
                self.allow(&request, id.clone(), "delete", asked, Pending::Delete)?;
                recorded = true;
            }
        }
        if ticket.pass().is_err() {
            tracing::warn!(
                target: "bd::cloudfiles",
                op = "delete",
                id = %id,
                undelete = info.is_undelete(),
                "CFAPI delete ticket.pass() failed"
            );
            if recorded {
                self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
            }
            if let Some(orig) = removed_swap {
                self.restore_swap_backup(id, orig);
            }
            return Err(CloudErrorKind::Unsuccessful);
        }
        tracing::debug!(
            target: "bd::cloudfiles",
            op = "delete",
            id = %id,
            undelete = info.is_undelete(),
            recorded,
            "CFAPI delete passed"
        );
        Ok(())
    }

    fn deleted(&self, request: Request, _info: info::Deleted) {
        self.finish(&request);
    }

    fn rename(&self, request: Request, ticket: ticket::Rename, info: info::Rename) -> CResult<()> {
        let (id, base_version) = self.id_and_version_of(&request)?;
        let mut recorded = false;
        let mut swap_undo: Option<SwapUndo> = None;
        if !self.is_own(&request, &id) {
            if info.target_in_scope() {
                let target = info.target_path();
                let name = target
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let source_name = Self::name_of(&request);
                if !info.is_directory()
                    && (self.source.stays_local(&name) || is_atomic_swap_backup(&source_name, &name))
                {
                    // Atomic safe-save (`ReplaceFileW` / Office) renames the existing
                    // placeholder to a temporary backup name before putting the new file
                    // in place and deleting the backup. Allow locally without renaming on
                    // OneDrive; `send_one` will upload the replacement via `replace()`
                    // with the original placeholder's base version.
                    swap_undo = Some(self.begin_swap_backup(&id, &request.path(), source_name, base_version));
                } else {
                    let prev_swap = self.take_swap_backup(&id);
                    let target_key = path_key(&target);
                    let is_rollback = prev_swap.as_ref().is_some_and(|orig| {
                        same_name(&orig.original_name, &name) && orig.original_path_key == target_key
                    });
                    if is_rollback {
                        // App aborted its atomic save and restored the backup to its original name.
                        if let Some(orig) = prev_swap {
                            swap_undo = Some(self.rollback_swap_backup(&id, orig, &base_version));
                        }
                    } else {
                        let parent_id = match target.parent().and_then(|p| self.folder_id(p)) {
                            Some(pid) => pid,
                            None => {
                                if let Some(orig) = prev_swap {
                                    self.restore_swap_backup(id, orig);
                                }
                                return Err(CloudErrorKind::InvalidRequest);
                            }
                        };
                        let asked = self.source.check_move(&id, &parent_id, &name);
                        if let Err(err) =
                            self.allow(&request, id.clone(), "move", asked, Pending::Move { parent_id, name })
                        {
                            if let Some(orig) = prev_swap {
                                self.restore_swap_backup(id, orig);
                            }
                            return Err(err);
                        }
                        recorded = true;
                        swap_undo = Some(if info.is_directory() {
                            self.relocate_dir_swap_bases(&request.path(), &target)
                        } else {
                            self.move_swap_base(&id, &request.path(), &target, &base_version, prev_swap)
                        });
                    }
                }
            } else {
                // Out of the folder (the recycle bin, for one): a deletion for the source.
                let asked = self.source.check_delete(&id);
                self.allow(&request, id.clone(), "delete", asked, Pending::Delete)?;
                recorded = true;
                swap_undo = Some(if info.is_directory() {
                    self.remove_dir_swap_bases(&request.path())
                } else {
                    self.remove_swap_base_for_id(&request.path(), &id)
                });
            }
        }
        if ticket.pass().is_err() {
            tracing::warn!(
                target: "bd::cloudfiles",
                op = "rename",
                id = %id,
                in_scope = info.target_in_scope(),
                "CFAPI rename ticket.pass() failed"
            );
            if recorded {
                self.pending.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
            }
            if let Some(undo) = swap_undo {
                self.restore_swap_undo(&id, undo);
            }
            return Err(CloudErrorKind::Unsuccessful);
        }
        tracing::debug!(
            target: "bd::cloudfiles",
            op = "rename",
            id = %id,
            in_scope = info.target_in_scope(),
            is_dir = info.is_directory(),
            recorded,
            "CFAPI rename passed"
        );
        Ok(())
    }

    fn renamed(&self, request: Request, _info: info::Renamed) {
        self.finish(&request);
    }

    fn state_changed(&self, _event: StateWatchEvent) {
        // Handled by our own `RootWatcher` (64 KiB buffer, event-driven `WaitForMultipleObjects`,
        // bounded `touched`, and `listed(&dir)`-safe overflow rescan).
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapse_deletes_drops_descendants_but_keeps_siblings() {
        let item = |id: &str, path: &str| QueuedDelete {
            id: id.into(),
            path: PathBuf::from(path),
            name: id.into(),
            attempts: 0,
        };
        let (kept, dropped) = collapse_deletes(vec![
            item("c1", r"D:\Docs\Cache\sub\a.class"),
            item("c2", r"D:\Docs\Cache\sub\b.class"),
            item("sub", r"D:\Docs\Cache\sub"),
            item("root", r"D:\Docs\Cache"),
            item("sibling", r"D:\Docs\Cache2\keep.txt"),
        ]);
        assert_eq!(dropped, 3);
        let ids: Vec<&str> = kept.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["root", "sibling"]);
    }

    #[test]
    fn parse_notify_changes_decodes_records_and_rejects_malformed_buffers() {
        let root = Path::new(r"C:\Sync");
        assert!(parse_notify_changes(root, &[0; 11]).is_none());
        let mut bytes = vec![0u8; 16];
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        bytes[12..14].copy_from_slice(&(b'a' as u16).to_le_bytes());
        assert_eq!(parse_notify_changes(root, &bytes), Some(vec![root.join("a")]));
        bytes[8..12].copy_from_slice(&100u32.to_le_bytes());
        assert!(parse_notify_changes(root, &bytes).is_none());
    }

    #[test]
    fn atomic_swap_backup_recognizes_office_and_excel_temp_names() {
        assert!(is_office_ooxml("Rapport.docx"));
        assert!(is_office_ooxml("Slides.PPTX"));
        assert!(is_office_ooxml("Budget.xlsx"));
        assert!(!is_office_ooxml("notes.txt"));
        assert!(!is_office_ooxml("README"));

        assert!(is_atomic_swap_backup("Budget.xlsx", "8F3A12B0"));
        assert!(is_atomic_swap_backup("Budget.xlsx", "a1b2c3d4"));
        assert!(is_atomic_swap_backup("Doc.docx", "~WRL0002.tmp"));
        assert!(is_atomic_swap_backup("Doc.docx", "~WRD0001"));
        assert!(!is_atomic_swap_backup("Budget.xlsx", "Budget2.xlsx"));
        assert!(!is_atomic_swap_backup("Budget.xlsx", "1234567"));
        assert!(!is_atomic_swap_backup("README", "8F3A12B0"));
        assert!(!is_atomic_swap_backup("notes.txt", "~notes.txt"));
    }

    #[test]
    fn shell_path_wide_strips_extended_prefixes_and_terminates() {
        let decode = |w: Vec<u16>| {
            assert_eq!(w.last(), Some(&0));
            String::from_utf16(&w[..w.len() - 1]).unwrap()
        };
        assert_eq!(
            decode(shell_path_wide(Path::new(r"C:\Users\Alice\Docs"))),
            r"C:\Users\Alice\Docs"
        );
        assert_eq!(
            decode(shell_path_wide(Path::new(r"\\?\C:\Users\Alice\Docs"))),
            r"C:\Users\Alice\Docs"
        );
        assert_eq!(
            decode(shell_path_wide(Path::new(r"\\?\UNC\server\share\Docs"))),
            r"\\server\share\Docs"
        );
    }

    #[test]
    fn owned_event_signals_resets_and_drops_on_exit_and_unwind() {
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        // Normal exit: event starts non-signaled, responds to set/reset, and closes cleanly on drop.
        {
            let ev = OwnedEvent::new_manual_reset().expect("create manual-reset event");
            // SAFETY: `ev` owns a valid Win32 event handle for the duration of this scope.
            assert_eq!(unsafe { WaitForSingleObject(ev.raw(), 0) }, WAIT_TIMEOUT);
            ev.set();
            // SAFETY: `ev` owns a valid Win32 event handle for the duration of this scope.
            assert_eq!(unsafe { WaitForSingleObject(ev.raw(), 0) }, WAIT_OBJECT_0);
            ev.reset();
            // SAFETY: `ev` owns a valid Win32 event handle for the duration of this scope.
            assert_eq!(unsafe { WaitForSingleObject(ev.raw(), 0) }, WAIT_TIMEOUT);
        }

        // Panic unwind: Arc<OwnedEvent> drops its reference cleanly when a worker unwinds.
        let shared = Arc::new(OwnedEvent::new_manual_reset().expect("create shared event"));
        let worker_ref = Arc::clone(&shared);
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _local_io = OwnedEvent::new_manual_reset().expect("create io event");
            worker_ref.set();
            panic!("simulated watcher panic");
        }));
        assert!(res.is_err());
        assert_eq!(Arc::strong_count(&shared), 1);
        // SAFETY: `shared` still owns the valid Win32 event handle until it drops.
        assert_eq!(unsafe { WaitForSingleObject(shared.raw(), 0) }, WAIT_OBJECT_0);
    }

    #[test]
    fn overlapped_cancel_guard_cancels_on_normal_exit_and_panic_unwind() {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::Storage::FileSystem::{
            ReadDirectoryChangesW, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_FILE_NAME,
        };
        use windows_sys::Win32::System::IO::OVERLAPPED;

        let dir_path = std::env::temp_dir().join(format!("bd-watch-guard-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir_path);

        for should_panic in [false, true] {
            let path = dir_path.clone();
            let res = std::panic::catch_unwind(move || {
                let directory = std::fs::OpenOptions::new()
                    .access_mode(FILE_LIST_DIRECTORY)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED)
                    .open(&path)
                    .expect("open temp dir for overlapped I/O");
                let io_event = OwnedEvent::new_manual_reset().expect("create io event");
                let dir_h = directory.as_raw_handle() as HANDLE;
                let mut buffer = vec![0u32; 1024].into_boxed_slice();
                // SAFETY: `OVERLAPPED` is a plain Win32 C struct where all-zero is a valid initial state.
                let mut overlapped = Box::new(OVERLAPPED {
                    hEvent: io_event.raw(),
                    ..unsafe { std::mem::zeroed() }
                });
                let mut cancel_guard = OverlappedCancelGuard::new(dir_h);
                // SAFETY: `dir_h`, `buffer`, and `overlapped` outlive `cancel_guard`.
                let _ = unsafe {
                    ReadDirectoryChangesW(
                        dir_h,
                        buffer.as_mut_ptr().cast(),
                        std::mem::size_of_val(&*buffer) as u32,
                        0,
                        FILE_NOTIFY_CHANGE_FILE_NAME,
                        std::ptr::null_mut(),
                        &mut *overlapped,
                        None,
                    )
                };
                cancel_guard.arm(&*overlapped);
                if should_panic {
                    panic!("simulated panic during pending overlapped I/O");
                }
            });
            assert_eq!(res.is_err(), should_panic);
        }

        let _ = std::fs::remove_dir_all(&dir_path);
    }

    #[test]
    fn mount_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Mount>();
    }

    struct TestSource {
        children_result: Mutex<Result<Vec<Entry>, String>>,
        enforce_base_match: AtomicBool,
        replace_calls: Mutex<Vec<(String, String)>>,
        create_calls: Mutex<Vec<String>>,
        refused_calls: Mutex<Vec<(String, String, String)>>,
    }

    impl TestSource {
        fn with_children(entries: Vec<Entry>) -> Arc<Self> {
            Arc::new(Self {
                children_result: Mutex::new(Ok(entries)),
                enforce_base_match: AtomicBool::new(false),
                replace_calls: Mutex::new(Vec::new()),
                create_calls: Mutex::new(Vec::new()),
                refused_calls: Mutex::new(Vec::new()),
            })
        }

        fn with_children_err(err: &str) -> Arc<Self> {
            Arc::new(Self {
                children_result: Mutex::new(Err(err.to_owned())),
                enforce_base_match: AtomicBool::new(false),
                replace_calls: Mutex::new(Vec::new()),
                create_calls: Mutex::new(Vec::new()),
                refused_calls: Mutex::new(Vec::new()),
            })
        }
    }

    impl Source for TestSource {
        fn children(&self, _folder_id: &str) -> Result<Vec<Entry>, String> {
            self.children_result.lock().unwrap().clone()
        }

        fn read(&self, _file_id: &str, _offset: u64, _len: u64) -> Result<Vec<u8>, String> {
            Err("unused".into())
        }

        fn create_file(&self, _parent_id: &str, name: &str, _content: &Path) -> Result<Entry, SourceError> {
            self.create_calls.lock().unwrap().push(name.to_owned());
            Ok(test_entry("created-id", name, 1, "v-created"))
        }

        fn replace(&self, id: &str, version: &str, content: &Path) -> Result<ReplaceOutcome, SourceError> {
            self.replace_calls
                .lock()
                .unwrap()
                .push((id.to_owned(), version.to_owned()));
            if self.enforce_base_match.load(Ordering::SeqCst) {
                let live_version = self
                    .children_result
                    .lock()
                    .unwrap()
                    .as_ref()
                    .ok()
                    .and_then(|list| list.iter().find(|e| e.id == id).map(|e| e.version.clone()));
                if live_version.as_deref() != Some(version) {
                    return Err(SourceError::refused("changed on OneDrive"));
                }
            }
            let size = std::fs::metadata(content).map(|m| m.len()).unwrap_or(0);
            let name = content
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            Ok(ReplaceOutcome::Replaced(test_entry(id, &name, size, "v-uploaded")))
        }

        fn refused(&self, action: &str, what: &str, err: &SourceError) {
            self.refused_calls
                .lock()
                .unwrap()
                .push((action.to_owned(), what.to_owned(), err.message.clone()));
        }
    }

    fn test_entry(id: &str, name: &str, size: u64, version: &str) -> Entry {
        Entry {
            id: id.into(),
            name: name.into(),
            is_folder: false,
            size,
            modified: None,
            version: version.into(),
            hash: None,
            shared: false,
            read_only: false,
            locked: false,
            writable: Some(true),
            can_add: true,
            can_edit: true,
            can_delete: true,
        }
    }

    fn test_filter(root: PathBuf, source: Arc<dyn Source>) -> Filter {
        let swap_bases = Arc::new(Mutex::new(SwapBaseStore::default()));
        let ctx = Arc::new(WorkerContext {
            source: source.clone(),
            root: root.clone(),
            own: Arc::new(Mutex::new(HashSet::new())),
            stale: Arc::new(AtomicBool::new(false)),
            notes: Arc::new(Mutex::new(Vec::new())),
            touched: Arc::new(Mutex::new(HashSet::new())),
            pin_retries: Arc::new(Mutex::new(HashMap::new())),
            swap_bases: swap_bases.clone(),
            on_local_change: None,
            completed: Arc::new(Mutex::new(Sent::default())),
        });
        let upload_ctx_run = ctx.clone();
        let upload_ctx_done = ctx.clone();
        let uploads = Arc::new(DedupPool::new(
            "test-upload",
            1,
            64,
            move |job| upload_ctx_run.run_file_upload(job),
            move |outcome, dirty_again, _| {
                upload_ctx_done.record_completed(outcome.sent);
                if outcome.requeue || dirty_again {
                    upload_ctx_done.requeue_touched(outcome.path);
                }
            },
        ));
        let hydrate_ctx_run = ctx.clone();
        let hydrations = Arc::new(DedupPool::new(
            "test-hydrate",
            1,
            64,
            move |job_path| hydrate_ctx_run.run_hydration(job_path),
            |_, _, _| {},
        ));
        Filter {
            source,
            root_id: "root".into(),
            root,
            ctx,
            uploads,
            hydrations,
            pending: Mutex::new(HashMap::new()),
            swap_backups: Mutex::new(HashMap::new()),
            swap_bases,
            scan_dirty: Arc::new(AtomicBool::new(false)),
            last_refusal: Mutex::new(None),
            refused_dirs: Mutex::new(HashSet::new()),
            skipped_folders: Mutex::new(Vec::new()),
            deletes: Arc::new(DeleteQueue::new()),
            moves: Arc::new(MoveQueue::new()),
            shared_icon: String::new(),
            shared_label: String::new(),
            readonly_icon: String::new(),
            readonly_label: String::new(),
        }
    }

    fn send_and_wait(filter: &Filter, path: &Path) -> Sent {
        let mut queue = std::collections::VecDeque::new();
        let mut sent = Sent::default();
        match filter.send_one(path, &mut queue) {
            Outcome::Nothing | Outcome::Dispatched => {}
            Outcome::InFlight => sent.waiting += 1,
            Outcome::Created => sent.created += 1,
            Outcome::Refused => sent.refused += 1,
            Outcome::Wait(Some(delay)) => sent.wait_until(delay),
            Outcome::Wait(None) => sent.waiting += 1,
        }
        filter.uploads.wait_idle();
        sent.merge(filter.ctx.take_completed());
        sent
    }

    fn make_settled_temp_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        let old_time = std::time::SystemTime::now() - (SETTLE + Duration::from_secs(5));
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_modified(old_time).unwrap();
        path
    }

    fn temp_test_dir(tag: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "bd-cloudfiles-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn swap_handoff_retains_earliest_base_across_delete_and_repeated_swaps() {
        let root = PathBuf::from(r"C:\Sync");
        let filter = test_filter(root.clone(), TestSource::with_children(vec![]));
        let doc_path = root.join("Report.docx");
        let doc_path_diff_case = root.join("REPORT.DOCX");
        let key = path_key(&doc_path);

        // First safe-save swap records both swap_backups and swap_bases.
        let undo1 = filter.begin_swap_backup("item-1", &doc_path, "Report.docx".into(), "v1".into());
        assert!(filter.is_swap_backup("item-1"));
        assert_eq!(
            filter.get_swap_base(&key),
            Some(SwapBase {
                id: "item-1".into(),
                base_version: "v1".into(),
            })
        );

        // Failed ticket.pass() on swap start restores both maps to empty.
        filter.restore_swap_undo("item-1", undo1);
        assert!(!filter.is_swap_backup("item-1"));
        assert_eq!(filter.get_swap_base(&key), None);

        // Successful swap #1 followed by local backup delete preserves swap_bases.
        let _ = filter.begin_swap_backup("item-1", &doc_path, "Report.docx".into(), "v1".into());
        let removed_backup = filter.take_swap_backup("item-1").expect("backup tracked");
        assert_eq!(removed_backup.original_name, "Report.docx");
        assert_eq!(removed_backup.original_path_key, key);
        assert_eq!(removed_backup.base_version, "v1");
        assert!(!filter.is_swap_backup("item-1"));
        assert_eq!(
            filter.get_swap_base(&key),
            Some(SwapBase {
                id: "item-1".into(),
                base_version: "v1".into(),
            })
        );

        // Failed ticket.pass() on delete restores swap_backups without losing swap_bases.
        filter.restore_swap_backup("item-1".into(), removed_backup);
        assert!(filter.is_swap_backup("item-1"));
        let _ = filter.take_swap_backup("item-1");

        // Second safe-save swap before upload completes preserves earliest base_version ("v1").
        let undo2 = filter.begin_swap_backup("item-1", &doc_path_diff_case, "REPORT.DOCX".into(), "v2".into());
        assert_eq!(
            filter.get_swap_base(&key),
            Some(SwapBase {
                id: "item-1".into(),
                base_version: "v1".into(),
            })
        );

        // Failed ticket.pass() on swap #2 removes swap_backups but keeps swap #1's "v1" in swap_bases.
        filter.restore_swap_undo("item-1", undo2);
        assert!(!filter.is_swap_backup("item-1"));
        assert_eq!(
            filter.get_swap_base(&key),
            Some(SwapBase {
                id: "item-1".into(),
                base_version: "v1".into(),
            })
        );
    }

    #[test]
    fn swap_rollback_clears_backup_keeps_base_and_failed_ticket_restores_both_maps() {
        let root = PathBuf::from(r"C:\Sync");
        let filter = test_filter(root.clone(), TestSource::with_children(vec![]));
        let doc_path = root.join("Notes.txt");
        let key = path_key(&doc_path);

        let _ = filter.begin_swap_backup("item-2", &doc_path, "Notes.txt".into(), "v1".into());
        let backup = filter.take_swap_backup("item-2").unwrap();
        let rollback_undo = filter.rollback_swap_backup("item-2", backup, "v1");
        assert!(!filter.is_swap_backup("item-2"));
        assert_eq!(
            filter.get_swap_base(&key),
            Some(SwapBase {
                id: "item-2".into(),
                base_version: "v1".into(),
            })
        );

        // Failed ticket.pass() during rollback restores both swap_backups and swap_bases.
        filter.restore_swap_undo("item-2", rollback_undo);
        assert!(filter.is_swap_backup("item-2"));
        assert_eq!(
            filter.get_swap_base(&key),
            Some(SwapBase {
                id: "item-2".into(),
                base_version: "v1".into(),
            })
        );
    }

    #[test]
    fn prune_missing_swap_bases_drops_orphans_and_keeps_active_backups() {
        let dir = temp_test_dir("prune-swap-bases");
        let filter = test_filter(dir.clone(), TestSource::with_children(vec![]));
        let present = make_settled_temp_file(&dir, "present.txt", b"here");
        let gone = dir.join("gone.txt");
        let swapping = dir.join("swapping.txt");

        let _ = filter.begin_swap_backup("id-present", &present, "present.txt".into(), "v1".into());
        let _ = filter.take_swap_backup("id-present");
        let _ = filter.begin_swap_backup("id-gone", &gone, "gone.txt".into(), "v1".into());
        let _ = filter.take_swap_backup("id-gone");
        let _ = filter.begin_swap_backup("id-swapping", &swapping, "swapping.txt".into(), "v1".into());

        filter.prune_missing_swap_bases();
        assert!(filter.get_swap_base(&path_key(&present)).is_some());
        assert!(filter.get_swap_base(&path_key(&gone)).is_none());
        assert!(filter.get_swap_base(&path_key(&swapping)).is_some());

        // send_one on a disappeared path also prunes swap_bases.
        let _ = filter.take_swap_backup("id-swapping");
        let mut queue = std::collections::VecDeque::new();
        assert_eq!(filter.send_one(&swapping, &mut queue), Outcome::Nothing);
        assert!(filter.get_swap_base(&path_key(&swapping)).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_one_uses_tracked_swap_base_version_instead_of_live_remote_version() {
        let dir = temp_test_dir("send-one-swap-base");
        let file = make_settled_temp_file(&dir, "doc.txt", b"updated local bytes");
        let source = TestSource::with_children(vec![test_entry("item-1", "doc.txt", 10, "v2-live")]);
        let filter = test_filter(dir.clone(), source.clone());

        let _ = filter.begin_swap_backup("item-1", &file, "doc.txt".into(), "v1-orig".into());
        let _ = filter.take_swap_backup("item-1");

        let sent = send_and_wait(&filter, &file);
        assert_eq!(sent.replaced, 1);
        assert_eq!(
            *source.replace_calls.lock().unwrap(),
            vec![("item-1".into(), "v1-orig".into())]
        );
        assert!(source.create_calls.lock().unwrap().is_empty());
        assert_eq!(
            filter.get_swap_base(&path_key(&file)),
            Some(SwapBase {
                id: "item-1".into(),
                base_version: "v-uploaded".into(),
            })
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_always_overwrite_after_placeholder_creation_and_rename_succeeds() {
        let dir = temp_test_dir("create-always-rename");
        let orig_path = dir.join("deep.txt");
        let renamed_path = make_settled_temp_file(&dir, "deep2.txt", b"changed here");
        let source = TestSource::with_children(vec![test_entry("f-deep", "deep2.txt", 4, "v1")]);
        source.enforce_base_match.store(true, Ordering::SeqCst);
        let filter = test_filter(dir.clone(), source.clone());

        // Placeholder originally created at deep.txt with (f-deep, v1).
        filter.record_swap_base(&orig_path, "f-deep", "v1");

        // Rename deep.txt -> deep2.txt transfers base tracking; failed ticket.pass() restores it.
        let undo = filter.move_swap_base("f-deep", &orig_path, &renamed_path, "v1", None);
        assert_eq!(filter.get_swap_base(&path_key(&orig_path)), None);
        assert_eq!(
            filter.get_swap_base(&path_key(&renamed_path)),
            Some(SwapBase {
                id: "f-deep".into(),
                base_version: "v1".into(),
            })
        );
        filter.restore_swap_undo("f-deep", undo);
        assert_eq!(
            filter.get_swap_base(&path_key(&orig_path)),
            Some(SwapBase {
                id: "f-deep".into(),
                base_version: "v1".into(),
            })
        );
        assert_eq!(filter.get_swap_base(&path_key(&renamed_path)), None);

        // Successful rename deep.txt -> deep2.txt followed by CREATE_ALWAYS overwrite (no swap backup).
        let _ = filter.move_swap_base("f-deep", &orig_path, &renamed_path, "v1", None);
        assert_eq!(send_and_wait(&filter, &renamed_path).replaced, 1);
        assert_eq!(
            *source.replace_calls.lock().unwrap(),
            vec![("f-deep".into(), "v1".into())]
        );
        assert_eq!(
            filter.get_swap_base(&path_key(&renamed_path)),
            Some(SwapBase {
                id: "f-deep".into(),
                base_version: "v-uploaded".into(),
            })
        );

        // Subsequent CREATE_ALWAYS overwrite uses the updated base version ("v-uploaded").
        *source.children_result.lock().unwrap() = Ok(vec![test_entry("f-deep", "deep2.txt", 12, "v-uploaded")]);
        let _ = make_settled_temp_file(&dir, "deep2.txt", b"changed again");
        assert_eq!(send_and_wait(&filter, &renamed_path).replaced, 1);
        assert_eq!(
            *source.replace_calls.lock().unwrap(),
            vec![("f-deep".into(), "v1".into()), ("f-deep".into(), "v-uploaded".into()),]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_always_overwrite_after_rename_fails_closed_on_concurrent_remote_edit() {
        let dir = temp_test_dir("create-always-conflict");
        let orig_path = dir.join("deep.txt");
        let local_bytes = b"local create_always edit";
        let renamed_path = make_settled_temp_file(&dir, "deep2.txt", local_bytes);
        // Remote concurrently advanced from v1 to v2-remote.
        let source = TestSource::with_children(vec![test_entry("f-deep", "deep2.txt", 4, "v2-remote")]);
        source.enforce_base_match.store(true, Ordering::SeqCst);
        let filter = test_filter(dir.clone(), source.clone());

        filter.record_swap_base(&orig_path, "f-deep", "v1");
        let _ = filter.move_swap_base("f-deep", &orig_path, &renamed_path, "v1", None);

        assert_eq!(send_and_wait(&filter, &renamed_path).refused, 1);
        assert_eq!(
            *source.replace_calls.lock().unwrap(),
            vec![("f-deep".into(), "v1".into())]
        );
        assert_eq!(source.refused_calls.lock().unwrap().len(), 1);
        assert_eq!(std::fs::read(&renamed_path).unwrap(), local_bytes);
        assert_eq!(
            filter.get_swap_base(&path_key(&renamed_path)),
            Some(SwapBase {
                id: "f-deep".into(),
                base_version: "v1".into(),
            })
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_file_records_swap_base_for_subsequent_create_always_overwrite() {
        let dir = temp_test_dir("create-file-swap-base");
        let file = make_settled_temp_file(&dir, "new.txt", b"initial");
        let source = TestSource::with_children(vec![]);
        source.enforce_base_match.store(true, Ordering::SeqCst);
        let filter = test_filter(dir.clone(), source.clone());

        assert_eq!(send_and_wait(&filter, &file).created, 1);
        assert_eq!(*source.create_calls.lock().unwrap(), vec!["new.txt".to_owned()]);
        assert_eq!(
            filter.get_swap_base(&path_key(&file)),
            Some(SwapBase {
                id: "created-id".into(),
                base_version: "v-created".into(),
            })
        );

        // Remote now has created-id at v-created; a subsequent CREATE_ALWAYS overwrite succeeds.
        *source.children_result.lock().unwrap() = Ok(vec![test_entry("created-id", "new.txt", 7, "v-created")]);
        let _ = make_settled_temp_file(&dir, "new.txt", b"overwritten");
        assert_eq!(send_and_wait(&filter, &file).replaced, 1);
        assert_eq!(
            *source.replace_calls.lock().unwrap(),
            vec![("created-id".into(), "v-created".into())]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dir_rename_relocates_child_swap_bases_and_undo_restores() {
        let root = PathBuf::from(r"C:\Sync");
        let filter = test_filter(root.clone(), TestSource::with_children(vec![]));
        let old_dir = root.join("Later");
        let new_dir = root.join("Archive");
        let old_file = old_dir.join("deep.txt");
        let new_file = new_dir.join("deep.txt");

        filter.record_swap_base(&old_file, "f-deep", "v1");
        let undo = filter.relocate_dir_swap_bases(&old_dir, &new_dir);
        assert_eq!(filter.get_swap_base(&path_key(&old_file)), None);
        assert_eq!(
            filter.get_swap_base(&path_key(&new_file)),
            Some(SwapBase {
                id: "f-deep".into(),
                base_version: "v1".into(),
            })
        );

        filter.restore_swap_undo("d-later", undo);
        assert_eq!(
            filter.get_swap_base(&path_key(&old_file)),
            Some(SwapBase {
                id: "f-deep".into(),
                base_version: "v1".into(),
            })
        );
        assert_eq!(filter.get_swap_base(&path_key(&new_file)), None);
    }

    #[test]
    fn send_one_rejects_stale_swap_base_on_remote_edit_and_preserves_local_file() {
        let dir = temp_test_dir("send-one-conflict");
        let local_bytes = b"local safe-save content";
        let file = make_settled_temp_file(&dir, "doc.txt", local_bytes);
        let source = TestSource::with_children(vec![test_entry("item-1", "doc.txt", 10, "v2-remote")]);
        source.enforce_base_match.store(true, Ordering::SeqCst);
        let filter = test_filter(dir.clone(), source.clone());

        let _ = filter.begin_swap_backup("item-1", &file, "doc.txt".into(), "v1-orig".into());
        let _ = filter.take_swap_backup("item-1");

        assert_eq!(send_and_wait(&filter, &file).refused, 1);
        assert_eq!(
            *source.replace_calls.lock().unwrap(),
            vec![("item-1".into(), "v1-orig".into())]
        );
        assert_eq!(source.refused_calls.lock().unwrap().len(), 1);
        assert_eq!(std::fs::read(&file).unwrap(), local_bytes);
        assert_eq!(
            filter.get_swap_base(&path_key(&file)),
            Some(SwapBase {
                id: "item-1".into(),
                base_version: "v1-orig".into(),
            })
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_one_keeps_untracked_collision_local_when_source_denies_replacement() {
        let dir = temp_test_dir("send-one-untracked-collision");
        let local_bytes = b"untracked local content";
        let file = make_settled_temp_file(&dir, "doc.txt", local_bytes);
        let source = TestSource::with_children(vec![test_entry("item-1", "doc.txt", 10, "v2-remote")]);
        let filter = test_filter(dir.clone(), source.clone());

        assert_eq!(send_and_wait(&filter, &file).refused, 1);
        assert!(source.replace_calls.lock().unwrap().is_empty());
        assert!(source.create_calls.lock().unwrap().is_empty());
        assert_eq!(
            *source.refused_calls.lock().unwrap(),
            [("replace".into(), "doc.txt".into(), "read-only".into())]
        );
        assert_eq!(std::fs::read(&file).unwrap(), local_bytes);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn send_one_children_errors_never_fall_back_to_create_file() {
        let dir = temp_test_dir("send-one-children-err");
        let file = make_settled_temp_file(&dir, "doc.txt", b"local bytes");

        // Catalog lookup error -> waits and retries, never falls back to create_file.
        let transient = TestSource::with_children_err("catalog busy");
        let filter_transient = test_filter(dir.clone(), transient.clone());
        let sent = send_and_wait(&filter_transient, &file);
        assert_eq!(sent.waiting, 1);
        assert!(transient.create_calls.lock().unwrap().is_empty());
        assert!(transient.refused_calls.lock().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn watcher_backoff_doubles_and_caps_at_30_seconds() {
        let mut delay = WATCHER_BACKOFF_INITIAL_MS;
        let mut seq = vec![delay];
        for _ in 0..8 {
            delay = next_watcher_backoff_ms(delay);
            seq.push(delay);
        }
        assert_eq!(
            seq,
            vec![500, 1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000, 30_000]
        );
    }

    #[test]
    fn watcher_exits_promptly_on_stop_event_during_backoff() {
        let missing = std::env::temp_dir().join(format!(
            "bd-watcher-missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let touched = Arc::new(Mutex::new(HashSet::new()));
        let scan_dirty = Arc::new(AtomicBool::new(false));
        let watcher = spawn_root_watcher(missing, touched, scan_dirty.clone(), None, "test".into()).unwrap();
        // Give the worker thread a moment to fail opening the missing dir and enter backoff sleep.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !scan_dirty.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(scan_dirty.load(Ordering::SeqCst));
        let start = Instant::now();
        drop(watcher);
        assert!(start.elapsed() < Duration::from_millis(400));
    }

    #[test]
    fn deduplicate_refresh_folders_dedups_case_insensitively_and_sorts_shallowest_first() {
        let root = Path::new(r"C:\Sync");
        let targets = vec![
            (PathBuf::from("Docs/Sub/Deep"), "deep".into()),
            (PathBuf::from(r"docs\sub"), "sub1".into()),
            (PathBuf::from("DOCS/SUB"), "sub2".into()),
            (PathBuf::new(), "root".into()),
            (PathBuf::from("Docs"), "docs".into()),
            (PathBuf::from(""), "root_dup".into()),
        ];
        let deduped = deduplicate_refresh_folders(root, &targets);
        let ids: Vec<&str> = deduped.iter().map(|(_, id)| id.as_str()).collect();
        assert_eq!(ids, vec!["root", "docs", "sub1", "deep"]);
    }

    #[test]
    fn find_dir_entries_with_size_handles_long_paths_beyond_max_path() {
        let dir = temp_test_dir("long-find");
        let seg = "long_segment_1234567890_abcdefghijklmnopqrstuvwxyz_0123456789_pad";
        let deep_dir = dir.join(seg).join(seg).join(seg).join(seg);
        assert!(
            deep_dir.as_os_str().len() > 270,
            "expected >270 char test path, got {}",
            deep_dir.as_os_str().len()
        );
        let abs_deep = std::path::absolute(&deep_dir).unwrap();
        let raw = abs_deep.to_string_lossy();
        let verbatim_deep = if raw.starts_with(r"\\?\") {
            abs_deep.clone()
        } else if let Some(unc) = raw.strip_prefix(r"\\") {
            PathBuf::from(format!(r"\\?\UNC\{unc}"))
        } else {
            PathBuf::from(format!(r"\\?\{raw}"))
        };
        std::fs::create_dir_all(&verbatim_deep).unwrap();
        std::fs::write(verbatim_deep.join("deep.txt"), b"hello").unwrap();

        let entries = find_dir_entries_with_size(&deep_dir).expect("long path FindFirstFileW should succeed");
        let found = entries
            .iter()
            .find(|(name, _, _, _)| name == "deep.txt")
            .expect("deep.txt should be listed");
        assert_eq!(found.3, 5);

        let _ = std::fs::remove_dir_all(verbatim_deep.join("..").join("..").join("..").join(".."));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
