//! What BetterDrive is doing and has done, in words the app can show.
//!
//! Every part that talks to OneDrive reports here: a transfer while it runs
//! (which file, how far), a wait Microsoft asked for, and each thing once it
//! is over. What is over goes to a journal in the data folder
//! (`activity.jsonl`, one JSON object per line), so that it is still there
//! after a restart and can be read by another process. What is running is
//! known to the process doing it.

use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Journal file, in the data folder.
pub const JOURNAL_FILE: &str = "activity.jsonl";
/// Entries kept in memory and given to the app.
const RECENT: usize = 300;
/// The journal is cut back to `RECENT` entries past this many lines.
const JOURNAL_MAX: usize = 3000;
/// Live human-readable log lines kept in memory for the Logs panel.
const LOG_MAX: usize = 500;
/// A download with no read for this long is over: the program that opened
/// the file has what it wanted.
const DOWNLOAD_IDLE: Duration = Duration::from_secs(3);
/// Bounded capacity for commands queued to the background journal worker.
const JOURNAL_CHANNEL_CAP: usize = 4096;
/// Bounded retries for acquiring the cross-process journal lock without hanging indefinitely.
const LOCK_RETRY_ATTEMPTS: usize = 5;
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(5);

/// Severity of a live log line shown in the Logs panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

/// One human-readable event in the live log stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    pub id: u64,
    /// Unix timestamp in milliseconds.
    pub time_ms: u64,
    pub level: LogLevel,
    /// Subsystem tag ("folder", "sync", "network", "app").
    pub area: String,
    /// Optional folder or account label.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account: String,
    pub message: String,
}

#[derive(Default)]
struct LogState {
    next: u64,
    entries: VecDeque<LogEntry>,
}

static LOG_STATE: LazyLock<Mutex<LogState>> = LazyLock::new(|| Mutex::new(LogState::default()));
static LOG_SEQ: AtomicU64 = AtomicU64::new(0);
static TRANSFER_BYTES: AtomicU64 = AtomicU64::new(0);

/// Monotonic total of upload + download bytes moved in this process (for live throughput telemetry).
pub fn transfer_bytes() -> u64 {
    TRANSFER_BYTES.load(Ordering::Relaxed)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn format_bytes_short(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 || v >= 100.0 {
        format!("{v:.0} {}", UNITS[u])
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Appends one human-readable line to the live in-memory log stream and mirrors
/// it one-way into `tracing` (`bd::activity`) so diagnostic logs never miss user-visible events.
pub fn log(level: LogLevel, area: &str, account: &str, message: impl Into<String>) {
    let message = message.into();
    let time_ms = now_ms();
    match level {
        LogLevel::Info => {
            tracing::info!(target: "bd::activity", area = area, account = account, "{message}");
        }
        LogLevel::Warn => {
            tracing::warn!(target: "bd::activity", area = area, account = account, "{message}");
        }
        LogLevel::Error => {
            tracing::error!(target: "bd::activity", area = area, account = account, "{message}");
        }
    }
    let mut state = LOG_STATE.lock().unwrap_or_else(|p| p.into_inner());
    state.next += 1;
    let id = state.next;
    state.entries.push_front(LogEntry {
        id,
        time_ms,
        level,
        area: area.to_owned(),
        account: account.to_owned(),
        message,
    });
    state.entries.truncate(LOG_MAX);
    LOG_SEQ.fetch_add(1, Ordering::Relaxed);
}

pub fn log_info(area: &str, account: &str, message: impl Into<String>) {
    log(LogLevel::Info, area, account, message);
}

pub fn log_warn(area: &str, account: &str, message: impl Into<String>) {
    log(LogLevel::Warn, area, account, message);
}

pub fn log_error(area: &str, account: &str, message: impl Into<String>) {
    log(LogLevel::Error, area, account, message);
}

/// Monotonic counter incremented on every log append or clear (O(1) change check).
pub fn log_seq() -> u64 {
    LOG_SEQ.load(Ordering::Relaxed)
}

/// Snapshot of recent live log entries, newest first.
pub fn logs() -> Vec<LogEntry> {
    let state = LOG_STATE.lock().unwrap_or_else(|p| p.into_inner());
    state.entries.iter().cloned().collect()
}

/// Clears the live in-memory log buffer.
pub fn clear_logs() {
    let mut state = LOG_STATE.lock().unwrap_or_else(|p| p.into_inner());
    state.entries.clear();
    LOG_SEQ.fetch_add(1, Ordering::Relaxed);
}

fn mirror_past_to_log(past: &Past) {
    let level = match past.outcome {
        Outcome::Done if past.kind == Kind::Throttled => LogLevel::Warn,
        Outcome::Done => LogLevel::Info,
        Outcome::Refused => LogLevel::Warn,
        Outcome::Failed => LogLevel::Error,
    };
    let area = if past.kind == Kind::Throttled {
        "network"
    } else {
        "sync"
    };
    let msg = match (past.kind, past.outcome) {
        (Kind::Download, Outcome::Done) => format!("Downloaded {} ({})", past.what, format_bytes_short(past.amount)),
        (Kind::Upload, Outcome::Done) => format!("Uploaded {} ({})", past.what, format_bytes_short(past.amount)),
        (Kind::CreateFolder, Outcome::Done) => format!("Created folder {}", past.what),
        (Kind::Move, Outcome::Done) => format!("Moved/renamed {}", past.what),
        (Kind::Delete, Outcome::Done) => format!("Deleted {}", past.what),
        (Kind::Read, Outcome::Done) => format!("Refreshed file list ({} items)", past.amount),
        (Kind::Remote, Outcome::Done) => format!("Remote change: {}", past.what),
        (Kind::RemoteDeleted, Outcome::Done) => format!("Removed remotely: {}", past.what),
        (Kind::Throttled, _) => format!("Microsoft throttled requests — waiting {}s", past.amount),
        (kind, Outcome::Refused) => {
            let verb = match kind {
                Kind::Upload => "Upload",
                Kind::CreateFolder => "Create folder",
                Kind::Move => "Move/rename",
                Kind::Delete => "Delete",
                Kind::Download => "Download",
                _ => "Sync",
            };
            if past.reason.is_empty() {
                format!("{verb} refused: {}", past.what)
            } else {
                format!("{verb} refused: {} — {}", past.what, past.reason)
            }
        }
        (kind, Outcome::Failed) => {
            let verb = match kind {
                Kind::Download => "Download",
                Kind::Upload => "Upload",
                Kind::CreateFolder => "Create folder",
                Kind::Move => "Move/rename",
                Kind::Delete => "Delete",
                Kind::Read => "Read",
                _ => "Sync",
            };
            if past.reason.is_empty() {
                format!("{verb} failed: {}", past.what)
            } else {
                format!("{verb} failed: {} — {}", past.what, past.reason)
            }
        }
    };
    log(level, area, &past.account, msg);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A file's content comes from OneDrive.
    Download,
    /// A new file or a new content goes to OneDrive.
    Upload,
    CreateFolder,
    /// Renamed or moved.
    Move,
    Delete,
    /// The list of files is read from OneDrive.
    Read,
    /// Something was added or changed on OneDrive, from elsewhere.
    Remote,
    /// Something was deleted on OneDrive, from elsewhere.
    RemoteDeleted,
    /// Microsoft asked to wait.
    Throttled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Done,
    /// Tried and did not work (network, OneDrive's answer).
    Failed,
    /// Never sent: outside the write folder, name OneDrive refuses…
    Refused,
}

/// Something in progress.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Running {
    pub id: u64,
    /// The data folder of the account it belongs to.
    pub account: String,
    pub kind: Kind,
    /// The file or folder, as a path in OneDrive when it is known.
    pub what: String,
    /// Bytes for transfers, items for a read; `total` is 0 when unknown.
    pub done: u64,
    pub total: u64,
    /// Seconds since it began.
    pub seconds: u64,
}

/// Something that is over.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Past {
    /// Unix seconds.
    pub time: u64,
    /// The data folder of the account it belongs to; empty for the app.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub account: String,
    pub kind: Kind,
    pub what: String,
    pub outcome: Outcome,
    /// Bytes or items, 0 when it does not apply.
    #[serde(default)]
    pub amount: u64,
    /// Why it failed or was refused.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// A pause before the next request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Wait {
    /// Microsoft answered "too many requests" or "unavailable".
    Throttled,
    /// The network did not answer.
    Network,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Snapshot {
    pub running: Vec<Running>,
    /// Why requests are held back, and for how many more seconds.
    pub waiting: Option<(Wait, u64)>,
    /// Most recent first.
    pub recent: Vec<Past>,
}

struct Task {
    id: u64,
    account: String,
    key: String,
    kind: Kind,
    what: String,
    done: u64,
    total: u64,
    began: Instant,
    touched: Instant,
}

#[derive(Default)]
struct MemoryState {
    next: u64,
    tasks: Vec<Task>,
    waiting: Option<(Wait, Instant)>,
    recent: VecDeque<Past>,
    journal_path: Option<PathBuf>,
    mutation_seq: u64,
}

enum JournalCmd {
    Open(PathBuf),
    Append { past: Past, seq: u64 },
    Clear { seq: u64 },
    Reload,
    Flush(mpsc::SyncSender<()>),
}

struct TrackerCore {
    mem: Mutex<MemoryState>,
    tx: mpsc::SyncSender<JournalCmd>,
    reload_queued: AtomicBool,
    download_idle: Duration,
}

#[derive(Default)]
struct PendingSideEffects {
    mirror: Vec<Past>,
    warnings: Vec<String>,
}

impl PendingSideEffects {
    fn emit(self) {
        for past in &self.mirror {
            mirror_past_to_log(past);
        }
        for msg in self.warnings {
            log_warn("activity", "", msg);
        }
    }
}

/// Self-contained activity tracker backed by a short-lived in-memory mutex and
/// a dedicated background worker thread for `activity.jsonl` disk I/O.
pub struct ActivityTracker {
    core: Arc<TrackerCore>,
}

static DEFAULT: LazyLock<ActivityTracker> = LazyLock::new(ActivityTracker::new);

fn write_atomic(path: &Path, content: &[u8]) -> std::io::Result<()> {
    bd_model::private_fs::write_private_atomic(path, content)
}

fn lock_journal(path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        bd_model::private_fs::create_private_dir_all(parent)?;
    }
    let lock_path = path.with_extension("jsonl.lock");
    let file = bd_model::private_fs::open_private(&lock_path)?;
    for attempt in 0..LOCK_RETRY_ATTEMPTS {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                if attempt + 1 < LOCK_RETRY_ATTEMPTS {
                    std::thread::sleep(LOCK_RETRY_DELAY);
                }
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::WouldBlock,
        "activity journal lock is held by another process",
    ))
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[derive(Default)]
struct JournalWorker {
    journal: Option<PathBuf>,
    /// Size of the journal when it was last read: another process may add to it.
    seen: u64,
    /// Lines appended since the last compaction or reload, so single-process
    /// runs also compact the journal instead of growing unboundedly.
    appended_since_compact: usize,
    last_applied_seq: u64,
    deferred_reload: bool,
}

impl JournalWorker {
    fn run(mut self, core: Arc<TrackerCore>, rx: mpsc::Receiver<JournalCmd>) {
        while let Ok(cmd) = rx.recv() {
            match cmd {
                JournalCmd::Open(path) => {
                    self.journal = Some(path);
                    self.seen = u64::MAX;
                    self.appended_since_compact = 0;
                    self.deferred_reload = false;
                    self.reload(&core);
                }
                JournalCmd::Append { past, seq } => {
                    self.append(&past, &core);
                    self.last_applied_seq = seq;
                    self.maybe_run_deferred_reload(&core);
                }
                JournalCmd::Clear { seq } => {
                    self.clear();
                    self.last_applied_seq = seq;
                    self.deferred_reload = false;
                }
                JournalCmd::Reload => {
                    core.reload_queued.store(false, Ordering::Release);
                    self.reload(&core);
                }
                JournalCmd::Flush(ack) => {
                    let _ = ack.send(());
                }
            }
        }
    }

    fn maybe_run_deferred_reload(&mut self, core: &TrackerCore) {
        if !self.deferred_reload {
            return;
        }
        let caught_up = {
            let mem = core.lock_mem();
            mem.mutation_seq == self.last_applied_seq
        };
        if caught_up {
            self.deferred_reload = false;
            self.reload(core);
        }
    }

    fn apply_recent(&mut self, core: &TrackerCore, recent: VecDeque<Past>) {
        let mut mem = core.lock_mem();
        if mem.mutation_seq == self.last_applied_seq {
            mem.recent = recent;
        } else {
            self.seen = u64::MAX;
            self.deferred_reload = true;
        }
    }

    fn append(&mut self, past: &Past, core: &TrackerCore) {
        let Some(path) = self.journal.clone() else { return };
        let lock = match lock_journal(&path) {
            Ok(lock) => lock,
            Err(e) => {
                log_warn("activity", "", format!("Could not lock activity journal: {e}"));
                return;
            }
        };
        let line = match serde_json::to_string(past) {
            Ok(line) => line,
            Err(e) => {
                log_warn("activity", "", format!("Could not serialize activity event: {e}"));
                return;
            }
        };
        let mut file = match bd_model::private_fs::open_private_append(&path) {
            Ok(file) => file,
            Err(e) => {
                log_warn("activity", "", format!("Could not open activity journal: {e}"));
                return;
            }
        };
        if let Err(e) = writeln!(file, "{line}") {
            log_warn("activity", "", format!("Could not write activity journal: {e}"));
            return;
        }
        // Only advance `seen` and `appended_since_compact` after a successful write.
        self.seen = file.metadata().map_or(self.seen, |m| m.len());
        self.appended_since_compact += 1;
        if self.appended_since_compact >= JOURNAL_MAX {
            self.compact_locked(&path, &lock, core);
        }
    }

    /// Re-reads the on-disk journal while `_lock` is held before compacting so
    /// events written by other processes are never lost during compaction.
    fn compact_locked(&mut self, path: &Path, _lock: &std::fs::File, core: &TrackerCore) {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) => {
                log_warn(
                    "activity",
                    "",
                    format!("Could not read activity journal for compaction: {e}"),
                );
                return;
            }
        };
        let lines: Vec<&str> = text.lines().collect();
        let kept = &lines[lines.len().saturating_sub(RECENT)..];
        let mut cut = kept.join("\n");
        if !cut.is_empty() {
            cut.push('\n');
        }
        if let Err(e) = write_atomic(path, cut.as_bytes()) {
            log_warn("activity", "", format!("Could not compact activity journal: {e}"));
            return;
        }
        self.seen = std::fs::metadata(path).map_or(0, |m| m.len());
        self.appended_since_compact = 0;
        let recent = kept
            .iter()
            .rev()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        self.apply_recent(core, recent);
    }

    /// Reads the journal again when another process added to it.
    fn reload(&mut self, core: &TrackerCore) {
        let Some(path) = self.journal.clone() else { return };
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.seen != 0 {
                    self.seen = 0;
                    self.appended_since_compact = 0;
                    self.apply_recent(core, VecDeque::new());
                }
                return;
            }
            Err(e) => {
                log_warn("activity", "", format!("Could not stat activity journal: {e}"));
                return;
            }
        };
        let len = meta.len();
        if len == self.seen {
            return;
        }
        let lock = match lock_journal(&path) {
            Ok(lock) => lock,
            Err(e) => {
                log_warn(
                    "activity",
                    "",
                    format!("Could not lock activity journal for reload: {e}"),
                );
                return;
            }
        };
        // Keep existing `recent` intact on read error.
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) => {
                log_warn("activity", "", format!("Could not read activity journal: {e}"));
                return;
            }
        };
        self.seen = std::fs::metadata(&path).map_or(len, |m| m.len());
        let lines: Vec<&str> = text.lines().collect();
        let kept = &lines[lines.len().saturating_sub(RECENT)..];
        let recent = kept
            .iter()
            .rev()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        self.apply_recent(core, recent);
        self.appended_since_compact = lines.len().saturating_sub(RECENT);
        if lines.len() > JOURNAL_MAX {
            self.compact_locked(&path, &lock, core);
        }
    }

    fn clear(&mut self) {
        let Some(path) = self.journal.clone() else { return };
        let _lock = match lock_journal(&path) {
            Ok(lock) => lock,
            Err(e) => {
                log_warn("activity", "", format!("Could not lock activity journal to clear: {e}"));
                return;
            }
        };
        if let Err(e) = write_atomic(&path, b"") {
            log_warn("activity", "", format!("Could not clear activity journal: {e}"));
            return;
        }
        self.seen = 0;
        self.appended_since_compact = 0;
    }
}

impl TrackerCore {
    fn lock_mem(&self) -> MutexGuard<'_, MemoryState> {
        self.mem.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn record_locked(&self, mem: &mut MemoryState, past: Past, effects: &mut PendingSideEffects) {
        // A change that keeps failing is tried again every few seconds: one line is enough.
        let repeated = past.outcome != Outcome::Done
            && mem.recent.iter().take(20).any(|earlier| {
                past.time.saturating_sub(earlier.time) < 300
                    && (
                        earlier.kind,
                        &earlier.what,
                        earlier.outcome,
                        &earlier.reason,
                        &earlier.account,
                    ) == (past.kind, &past.what, past.outcome, &past.reason, &past.account)
            });
        if repeated {
            return;
        }
        effects.mirror.push(past.clone());
        if mem.journal_path.is_some() {
            let next_seq = mem.mutation_seq.wrapping_add(1);
            match self.tx.try_send(JournalCmd::Append {
                past: past.clone(),
                seq: next_seq,
            }) {
                Ok(()) => mem.mutation_seq = next_seq,
                Err(mpsc::TrySendError::Full(_)) => {
                    effects
                        .warnings
                        .push("Activity journal queue is full; skipping disk append".into());
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    effects
                        .warnings
                        .push("Activity journal worker stopped; skipping disk append".into());
                }
            }
        }
        mem.recent.push_front(past);
        mem.recent.truncate(RECENT);
    }

    /// Downloads nobody reads any more are over.
    fn settle_locked(&self, mem: &mut MemoryState, effects: &mut PendingSideEffects) {
        let mut over = Vec::new();
        let download_idle = self.download_idle;
        mem.tasks.retain(|task| {
            let idle = task.kind == Kind::Download && task.touched.elapsed() >= download_idle;
            if idle {
                over.push(Past {
                    time: now(),
                    account: task.account.clone(),
                    kind: task.kind,
                    what: task.what.clone(),
                    outcome: Outcome::Done,
                    amount: task.done,
                    reason: String::new(),
                });
            }
            !idle
        });
        for past in over {
            self.record_locked(mem, past, effects);
        }
        if mem.waiting.is_some_and(|(_, until)| until <= Instant::now()) {
            mem.waiting = None;
        }
    }
}

impl Default for ActivityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivityTracker {
    /// Creates an isolated tracker with its own in-memory state and background journal worker.
    pub fn new() -> Self {
        Self::with_options(JOURNAL_CHANNEL_CAP, DOWNLOAD_IDLE)
    }

    fn with_options(channel_cap: usize, download_idle: Duration) -> Self {
        let (tx, rx) = mpsc::sync_channel(channel_cap);
        let core = Arc::new(TrackerCore {
            mem: Mutex::new(MemoryState::default()),
            tx,
            reload_queued: AtomicBool::new(false),
            download_idle,
        });
        let worker_core = Arc::clone(&core);
        if let Err(e) = std::thread::Builder::new()
            .name("bd-activity-journal".into())
            .spawn(move || JournalWorker::default().run(worker_core, rx))
        {
            log_warn("activity", "", format!("Could not start activity journal worker: {e}"));
        }
        Self { core }
    }

    /// Keeps the journal in `data_dir` from now on, and schedules a reload of what it holds.
    pub fn open(&self, data_dir: &Path) {
        let path = data_dir.join(JOURNAL_FILE);
        let mut warn = None;
        {
            let mut mem = self.core.lock_mem();
            if mem.journal_path.as_ref() != Some(&path) {
                mem.journal_path = Some(path.clone());
                match self.core.tx.try_send(JournalCmd::Open(path)) {
                    Ok(()) => {}
                    Err(mpsc::TrySendError::Full(_)) => {
                        warn = Some("Activity journal queue is full; skipping open");
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        warn = Some("Activity journal worker stopped; skipping open");
                    }
                }
            }
        }
        if let Some(msg) = warn {
            log_warn("activity", "", msg);
        }
    }

    /// Starts showing something in progress. `total` is 0 when unknown.
    pub fn begin(&self, account: &str, kind: Kind, what: &str, total: u64) -> Doing {
        let mut effects = PendingSideEffects::default();
        let id = {
            let mut mem = self.core.lock_mem();
            if mem.tasks.len() > 32 {
                self.core.settle_locked(&mut mem, &mut effects);
            }
            mem.next += 1;
            let id = mem.next;
            let now = Instant::now();
            mem.tasks.push(Task {
                id,
                account: account.to_owned(),
                key: String::new(),
                kind,
                what: what.to_owned(),
                done: 0,
                total,
                began: now,
                touched: now,
            });
            id
        };
        effects.emit();
        Doing {
            id,
            core: Arc::clone(&self.core),
        }
    }

    /// How far the thing begun under `key` is.
    pub fn progress(&self, key: &str, done: u64) {
        let mut mem = self.core.lock_mem();
        if let Some(task) = mem.tasks.iter_mut().find(|t| !t.key.is_empty() && t.key == key) {
            if matches!(task.kind, Kind::Download | Kind::Upload) && done > task.done {
                TRANSFER_BYTES.fetch_add(done - task.done, Ordering::Relaxed);
            }
            task.done = done;
            task.touched = Instant::now();
        }
    }

    /// A piece of a file was read from OneDrive.
    pub fn downloaded(&self, account: &str, key: &str, what: &str, bytes: u64, total: u64) {
        let mut effects = PendingSideEffects::default();
        {
            let mut mem = self.core.lock_mem();
            if mem.tasks.len() > 32 {
                self.core.settle_locked(&mut mem, &mut effects);
            }
            let now_inst = Instant::now();
            let at = match mem
                .tasks
                .iter()
                .position(|t| t.kind == Kind::Download && t.account == account && t.key == key)
            {
                Some(at) => at,
                None => {
                    mem.next += 1;
                    let id = mem.next;
                    mem.tasks.push(Task {
                        id,
                        account: account.to_owned(),
                        key: key.to_owned(),
                        kind: Kind::Download,
                        what: what.to_owned(),
                        done: 0,
                        total,
                        began: now_inst,
                        touched: now_inst,
                    });
                    mem.tasks.len() - 1
                }
            };
            let task = &mut mem.tasks[at];
            if bytes > 0 {
                TRANSFER_BYTES.fetch_add(bytes, Ordering::Relaxed);
            }
            let next = task.done.saturating_add(bytes);
            task.done = if total > 0 { next.min(total) } else { next };
            task.touched = now_inst;
            if total > 0 && task.done >= total {
                let task = mem.tasks.remove(at);
                self.core.record_locked(
                    &mut mem,
                    Past {
                        time: now(),
                        account: task.account,
                        kind: Kind::Download,
                        what: task.what,
                        outcome: Outcome::Done,
                        amount: total,
                        reason: String::new(),
                    },
                    &mut effects,
                );
            }
        }
        effects.emit();
    }

    /// Something that is over, said in one go.
    pub fn note(&self, account: &str, kind: Kind, what: &str, outcome: Outcome, amount: u64, reason: &str) {
        let mut effects = PendingSideEffects::default();
        {
            let mut mem = self.core.lock_mem();
            self.core.record_locked(
                &mut mem,
                Past {
                    time: now(),
                    account: account.to_owned(),
                    kind,
                    what: what.to_owned(),
                    outcome,
                    amount,
                    reason: reason.to_owned(),
                },
                &mut effects,
            );
        }
        effects.emit();
    }

    /// A change seen on OneDrive.
    pub fn remote(&self, account: &str, what: &str, deleted: bool) {
        let mut effects = PendingSideEffects::default();
        {
            let mut mem = self.core.lock_mem();
            let time = now();
            let echo = mem.recent.iter().take(100).any(|earlier| {
                earlier.outcome == Outcome::Done
                    && earlier.what == what
                    && earlier.account == account
                    && time.saturating_sub(earlier.time) < 120
                    && matches!(
                        earlier.kind,
                        Kind::Upload | Kind::CreateFolder | Kind::Move | Kind::Delete
                    )
            });
            if !echo {
                self.core.record_locked(
                    &mut mem,
                    Past {
                        time,
                        account: account.to_owned(),
                        kind: if deleted { Kind::RemoteDeleted } else { Kind::Remote },
                        what: what.to_owned(),
                        outcome: Outcome::Done,
                        amount: 0,
                        reason: String::new(),
                    },
                    &mut effects,
                );
            }
        }
        effects.emit();
    }

    /// Requests are held back for `wait`.
    pub fn waiting(&self, why: Wait, wait: Duration) {
        let Some(until) = Instant::now().checked_add(wait) else {
            return;
        };
        let mut effects = PendingSideEffects::default();
        let network_warn = if why == Wait::Network {
            Some(format!("OneDrive unreachable — retrying in {}s", wait.as_secs().max(1)))
        } else {
            None
        };
        {
            let mut mem = self.core.lock_mem();
            // Several requests wait at once: the longest is the one shown.
            if mem.waiting.is_none_or(|(_, current)| current < until) {
                mem.waiting = Some((why, until));
            }
            if why == Wait::Throttled {
                let repeated = mem
                    .recent
                    .front()
                    .is_some_and(|last| last.kind == Kind::Throttled && now().saturating_sub(last.time) < 60);
                if !repeated {
                    self.core.record_locked(
                        &mut mem,
                        Past {
                            time: now(),
                            account: String::new(),
                            kind: Kind::Throttled,
                            what: String::new(),
                            outcome: Outcome::Done,
                            amount: wait.as_secs(),
                            reason: String::new(),
                        },
                        &mut effects,
                    );
                }
            }
        }
        if let Some(msg) = network_warn {
            log_warn("network", "", msg);
        }
        effects.emit();
    }

    /// What is going on now and what happened lately (purely in memory; never blocks on disk I/O).
    pub fn snapshot(&self) -> Snapshot {
        let mut effects = PendingSideEffects::default();
        let snap = {
            let mut mem = self.core.lock_mem();
            self.core.settle_locked(&mut mem, &mut effects);
            let now_inst = Instant::now();
            Snapshot {
                running: mem
                    .tasks
                    .iter()
                    .map(|task| Running {
                        id: task.id,
                        account: task.account.clone(),
                        kind: task.kind,
                        what: task.what.clone(),
                        done: task.done,
                        total: task.total,
                        seconds: now_inst.saturating_duration_since(task.began).as_secs(),
                    })
                    .collect(),
                waiting: mem
                    .waiting
                    .map(|(why, until)| (why, until.saturating_duration_since(now_inst).as_secs().max(1))),
                recent: mem.recent.iter().cloned().collect(),
            }
        };
        effects.emit();
        snap
    }

    /// Lightweight snapshot of only currently running tasks and active waits (purely in memory).
    pub fn live_snapshot(&self) -> Snapshot {
        let mut effects = PendingSideEffects::default();
        let snap = {
            let mut mem = self.core.lock_mem();
            self.core.settle_locked(&mut mem, &mut effects);
            let now_inst = Instant::now();
            Snapshot {
                running: mem
                    .tasks
                    .iter()
                    .map(|task| Running {
                        id: task.id,
                        account: task.account.clone(),
                        kind: task.kind,
                        what: task.what.clone(),
                        done: task.done,
                        total: task.total,
                        seconds: now_inst.saturating_duration_since(task.began).as_secs(),
                    })
                    .collect(),
                waiting: mem
                    .waiting
                    .map(|(why, until)| (why, until.saturating_duration_since(now_inst).as_secs().max(1))),
                recent: Vec::new(),
            }
        };
        effects.emit();
        snap
    }

    /// Triggers a non-blocking reload of the on-disk journal on the background worker.
    pub fn reload(&self) {
        if self.core.reload_queued.swap(true, Ordering::AcqRel) {
            return;
        }
        match self.core.tx.try_send(JournalCmd::Reload) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                self.core.reload_queued.store(false, Ordering::Release);
                log_warn("activity", "", "Activity journal queue is full; skipping reload");
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.core.reload_queued.store(false, Ordering::Release);
            }
        }
    }

    /// Empties the journal in memory immediately and queues disk truncation on the worker.
    pub fn clear(&self) {
        let mut warn = None;
        {
            let mut mem = self.core.lock_mem();
            mem.recent.clear();
            if mem.journal_path.is_some() {
                let next_seq = mem.mutation_seq.wrapping_add(1);
                match self.core.tx.try_send(JournalCmd::Clear { seq: next_seq }) {
                    Ok(()) => mem.mutation_seq = next_seq,
                    Err(mpsc::TrySendError::Full(_)) => {
                        warn = Some("Activity journal queue is full; skipping disk clear");
                    }
                    Err(mpsc::TrySendError::Disconnected(_)) => {
                        warn = Some("Activity journal worker stopped; skipping disk clear");
                    }
                }
            }
        }
        if let Some(msg) = warn {
            log_warn("activity", "", msg);
        }
    }

    /// Waits until all journal commands queued so far have been processed by the worker.
    pub fn flush(&self) {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if self.core.tx.send(JournalCmd::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }
}

/// Keeps the journal in `data_dir` from now on, and schedules a reload of what it holds.
pub fn open(data_dir: &Path) {
    DEFAULT.open(data_dir);
}

/// Something in progress, until [`Doing::done`], [`Doing::failed`] or drop
/// (dropped without a word: it leaves no trace).
pub struct Doing {
    id: u64,
    core: Arc<TrackerCore>,
}

/// Starts showing something in progress. `total` is 0 when unknown.
pub fn begin(account: &str, kind: Kind, what: &str, total: u64) -> Doing {
    DEFAULT.begin(account, kind, what, total)
}

/// How far the thing begun under `key` is. For the code that moves the
/// bytes without knowing what they are shown as.
pub fn progress(key: &str, done: u64) {
    DEFAULT.progress(key, done);
}

impl Doing {
    /// The name under which [`progress`] is reported for this.
    pub fn keyed(self, key: &str) -> Self {
        {
            let mut mem = self.core.lock_mem();
            if let Some(task) = mem.tasks.iter_mut().find(|t| t.id == self.id) {
                task.key = key.to_owned();
            }
        }
        self
    }

    /// How far it is, in bytes or items.
    pub fn at(&self, done: u64) {
        let mut mem = self.core.lock_mem();
        if let Some(task) = mem.tasks.iter_mut().find(|t| t.id == self.id) {
            if matches!(task.kind, Kind::Download | Kind::Upload) && done > task.done {
                TRANSFER_BYTES.fetch_add(done - task.done, Ordering::Relaxed);
            }
            task.done = done;
            task.touched = Instant::now();
        }
    }

    /// Updates the known total for this in-progress task (e.g. when a 410 Gone
    /// forces a full re-enumeration mid-refresh).
    pub fn set_total(&self, total: u64) {
        let mut mem = self.core.lock_mem();
        if let Some(task) = mem.tasks.iter_mut().find(|t| t.id == self.id) {
            task.total = total;
            task.touched = Instant::now();
        }
    }

    fn end(mut self, outcome: Outcome, reason: &str) {
        let id = std::mem::replace(&mut self.id, 0);
        if id == 0 {
            return;
        }
        let mut effects = PendingSideEffects::default();
        {
            let mut mem = self.core.lock_mem();
            if let Some(at) = mem.tasks.iter().position(|t| t.id == id) {
                let task = mem.tasks.remove(at);
                let final_amount = if outcome == Outcome::Done {
                    task.total.max(task.done)
                } else {
                    0
                };
                if outcome == Outcome::Done
                    && matches!(task.kind, Kind::Download | Kind::Upload)
                    && final_amount > task.done
                {
                    TRANSFER_BYTES.fetch_add(final_amount - task.done, Ordering::Relaxed);
                }
                self.core.record_locked(
                    &mut mem,
                    Past {
                        time: now(),
                        account: task.account,
                        kind: task.kind,
                        what: task.what,
                        outcome,
                        amount: final_amount,
                        reason: reason.to_owned(),
                    },
                    &mut effects,
                );
            }
        }
        effects.emit();
    }

    pub fn done(self) {
        self.end(Outcome::Done, "");
    }

    pub fn failed(self, reason: &str) {
        self.end(Outcome::Failed, reason);
    }
}

impl Drop for Doing {
    fn drop(&mut self) {
        if self.id == 0 {
            return;
        }
        let mut mem = self.core.lock_mem();
        mem.tasks.retain(|t| t.id != self.id);
    }
}

/// A piece of a file was read from OneDrive. Pieces come one request at a
/// time: the download shows from the first, and is over when the whole file
/// has been read or when nothing asks for more.
pub fn downloaded(account: &str, key: &str, what: &str, bytes: u64, total: u64) {
    DEFAULT.downloaded(account, key, what, bytes, total);
}

/// Something that is over, said in one go.
pub fn note(account: &str, kind: Kind, what: &str, outcome: Outcome, amount: u64, reason: &str) {
    DEFAULT.note(account, kind, what, outcome, amount, reason);
}

/// A change seen on OneDrive. One that only echoes what this computer just
/// sent is not told a second time.
pub fn remote(account: &str, what: &str, deleted: bool) {
    DEFAULT.remote(account, what, deleted);
}

/// Requests are held back for `wait`. A wait Microsoft asked for is also
/// kept in the journal.
pub fn waiting(why: Wait, wait: Duration) {
    DEFAULT.waiting(why, wait);
}

/// What is going on now and what happened lately (purely in memory).
pub fn snapshot() -> Snapshot {
    DEFAULT.snapshot()
}

/// Lightweight snapshot of only currently running tasks and active waits — skips
/// cloning up to `RECENT` history items and never blocks on disk I/O.
/// Used while the main window is closed in the system tray / menu bar.
pub fn live_snapshot() -> Snapshot {
    DEFAULT.live_snapshot()
}

/// Triggers a non-blocking reload of the on-disk journal on the background worker.
pub fn reload() {
    DEFAULT.reload();
}

/// Empties the journal.
pub fn clear() {
    DEFAULT.clear();
}

/// Waits until all pending journal writes and reloads have completed on the background worker.
pub fn flush() {
    DEFAULT.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::RwLock;

    // Guards the process-global LOG_STATE against races when tests assert exact log counts.
    static LOG_TEST_LOCK: RwLock<()> = RwLock::new(());

    #[test]
    fn what_runs_is_shown_and_what_is_over_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        open(dir.path());
        assert!(snapshot().recent.is_empty());

        let upload = begin("a", Kind::Upload, "Docs/report.docx", 2000).keyed("/tmp/source");
        progress("/tmp/source", 500);
        downloaded("a", "id1", "Photos/a.jpg", 100, 300);
        let now = snapshot();
        assert_eq!(now.running.len(), 2);
        assert_eq!(
            (now.running[0].what.as_str(), now.running[0].done, now.running[0].total),
            ("Docs/report.docx", 500, 2000)
        );
        assert_eq!(now.running[1].done, 100);

        upload.done();
        downloaded("a", "id1", "Photos/a.jpg", 200, 300);
        let failed = begin("a", Kind::Delete, "old.txt", 0);
        failed.failed("no network");
        drop(begin("a", Kind::Move, "silent", 0));
        note("a", Kind::Upload, "CON.txt", Outcome::Refused, 0, "name not allowed");
        remote("a", "Docs/report.docx", false);
        // The same path on another account is another file.
        remote("b", "Docs/report.docx", false);
        waiting(Wait::Throttled, Duration::from_secs(30));
        waiting(Wait::Throttled, Duration::from_secs(5));

        let now = snapshot();
        assert!(now.running.is_empty());
        assert_eq!(now.waiting.map(|(why, _)| why), Some(Wait::Throttled));
        assert!(now.waiting.unwrap().1 > 20);
        let told: Vec<_> = now
            .recent
            .iter()
            .map(|p| (p.kind, p.what.as_str(), p.outcome, p.amount))
            .collect();
        assert_eq!(
            told,
            vec![
                (Kind::Throttled, "", Outcome::Done, 30),
                (Kind::Remote, "Docs/report.docx", Outcome::Done, 0),
                (Kind::Upload, "CON.txt", Outcome::Refused, 0),
                (Kind::Delete, "old.txt", Outcome::Failed, 0),
                (Kind::Download, "Photos/a.jpg", Outcome::Done, 300),
                (Kind::Upload, "Docs/report.docx", Outcome::Done, 2000),
            ]
        );
        assert_eq!(now.recent[3].reason, "no network");
        assert_eq!(
            (now.recent[1].account.as_str(), now.recent[2].account.as_str()),
            ("b", "a")
        );

        // Flush queued writes before reading the journal on disk.
        flush();

        // Another process adds a line: it is seen after reload + flush.
        let line = serde_json::to_string(&Past {
            time: 1,
            account: String::new(),
            kind: Kind::Remote,
            what: "Elsewhere.txt".into(),
            outcome: Outcome::Done,
            amount: 0,
            reason: String::new(),
        })
        .unwrap();
        let path = dir.path().join(JOURNAL_FILE);
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(&line);
        text.push('\n');
        std::fs::write(&path, text).unwrap();
        reload();
        flush();
        let now = snapshot();
        assert_eq!(now.recent.len(), 7);
        assert_eq!(now.recent[0].what, "Elsewhere.txt");

        clear();
        assert!(snapshot().recent.is_empty());
        flush();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");

        let _exclusive = LOG_TEST_LOCK.write().unwrap();
        clear_logs();
        let seq0 = log_seq();
        log_info("folder", "Docs", "Freed space: image.png");
        log_error("sync", "Docs", "Upload failed");
        assert!(log_seq() > seq0);
        let entries = logs();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].level, LogLevel::Error);
        assert_eq!(entries[0].message, "Upload failed");
        assert_eq!(entries[1].level, LogLevel::Info);
        assert_eq!(entries[1].message, "Freed space: image.png");
        clear_logs();
        assert!(logs().is_empty());
    }

    #[test]
    fn compaction_trims_journal_past_journal_max() {
        let _shared = LOG_TEST_LOCK.read().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let tracker = ActivityTracker::new();
        tracker.open(dir.path());
        tracker.flush();

        let total = JOURNAL_MAX + 50;
        for i in 0..total {
            tracker.note("a", Kind::Upload, &format!("file-{i}.txt"), Outcome::Done, i as u64, "");
            if i % 500 == 499 {
                tracker.flush();
            }
        }
        tracker.flush();

        let path = dir.path().join(JOURNAL_FILE);
        let content = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        // Compacted to RECENT at JOURNAL_MAX, then 50 more appended.
        assert_eq!(lines.len(), RECENT + 50);

        let snap = tracker.snapshot();
        assert_eq!(snap.recent.len(), RECENT);
        assert_eq!(snap.recent[0].what, format!("file-{}.txt", total - 1));
        assert_eq!(snap.recent[RECENT - 1].what, format!("file-{}.txt", total - RECENT));

        // Re-opening in a fresh tracker reads the compacted journal cleanly.
        let reader = ActivityTracker::new();
        reader.open(dir.path());
        reader.flush();
        let loaded = reader.snapshot();
        assert_eq!(loaded.recent.len(), RECENT);
        assert_eq!(loaded.recent[0].what, format!("file-{}.txt", total - 1));
    }

    #[test]
    fn lock_contention_aborts_without_unlocked_write_or_blocking() {
        let _shared = LOG_TEST_LOCK.read().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let tracker = ActivityTracker::new();
        tracker.open(dir.path());
        tracker.note("a", Kind::Upload, "before-lock.txt", Outcome::Done, 10, "");
        tracker.flush();

        let journal_path = dir.path().join(JOURNAL_FILE);
        let before_disk = std::fs::read_to_string(&journal_path).unwrap();
        assert_eq!(before_disk.lines().count(), 1);

        // Hold an exclusive OS lock on activity.jsonl.lock.
        let lock_path = journal_path.with_extension("jsonl.lock");
        let held_lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .unwrap();
        held_lock.lock().unwrap();

        // In-memory calls must return immediately without blocking on the lock.
        let start = Instant::now();
        tracker.note("a", Kind::Upload, "while-locked.txt", Outcome::Done, 20, "");
        let snap = tracker.snapshot();
        assert!(start.elapsed() < Duration::from_millis(200));
        assert_eq!(snap.recent.len(), 2);
        assert_eq!(snap.recent[0].what, "while-locked.txt");

        // Flush waits for the worker to attempt and abort the locked append.
        tracker.flush();
        assert_eq!(std::fs::read_to_string(&journal_path).unwrap(), before_disk);
        assert!(logs().iter().any(|e| {
            e.level == LogLevel::Warn && e.area == "activity" && e.message.contains("Could not lock activity journal")
        }));

        // Reload while locked aborts safely and preserves in-memory recent entries.
        tracker.reload();
        tracker.flush();
        assert_eq!(tracker.snapshot().recent.len(), 2);

        // Clear while locked clears memory immediately, but does NOT truncate disk unlocked.
        tracker.clear();
        assert!(tracker.snapshot().recent.is_empty());
        tracker.flush();
        assert_eq!(std::fs::read_to_string(&journal_path).unwrap(), before_disk);

        // Releasing the lock allows subsequent writes to succeed.
        drop(held_lock);
        tracker.note("a", Kind::Upload, "after-lock.txt", Outcome::Done, 30, "");
        tracker.flush();
        let after_disk = std::fs::read_to_string(&journal_path).unwrap();
        assert_eq!(after_disk.lines().count(), 2);
        assert!(after_disk.contains("after-lock.txt"));
        assert!(!after_disk.contains("while-locked.txt"));
    }

    #[test]
    fn write_error_logs_warning_and_keeps_memory_state() {
        let _shared = LOG_TEST_LOCK.read().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let journal_path = dir.path().join(JOURNAL_FILE);
        // Make activity.jsonl a non-empty directory so append and atomic rename fail.
        std::fs::create_dir_all(journal_path.join("blocker")).unwrap();

        let tracker = ActivityTracker::new();
        tracker.open(dir.path());
        tracker.flush();

        tracker.note("a", Kind::Upload, "cannot-write.txt", Outcome::Done, 42, "");
        tracker.flush();

        // In-memory state still contains the recorded event despite disk write failure.
        let snap = tracker.snapshot();
        assert_eq!(snap.recent.len(), 1);
        assert_eq!(snap.recent[0].what, "cannot-write.txt");
        assert!(logs().iter().any(|e| {
            e.level == LogLevel::Warn && e.area == "activity" && e.message.contains("Could not open activity journal")
        }));

        // Clear also handles write_atomic errors without panicking and logs a warning.
        tracker.clear();
        tracker.flush();
        assert!(tracker.snapshot().recent.is_empty());
        assert!(journal_path.is_dir());
        assert!(logs().iter().any(|e| {
            e.level == LogLevel::Warn && e.area == "activity" && e.message.contains("Could not clear activity journal")
        }));

        // Remove the directory obstacle and verify recovery works cleanly.
        std::fs::remove_dir_all(&journal_path).unwrap();
        tracker.note("a", Kind::Upload, "recovered.txt", Outcome::Done, 99, "");
        tracker.flush();
        let disk = std::fs::read_to_string(&journal_path).unwrap();
        assert_eq!(disk.lines().count(), 1);
        assert!(disk.contains("recovered.txt"));
    }

    #[test]
    fn cross_process_reload_merges_external_entries() {
        let _shared = LOG_TEST_LOCK.read().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let tracker = ActivityTracker::new();
        tracker.open(dir.path());
        tracker.note("a", Kind::Upload, "local.txt", Outcome::Done, 100, "");
        tracker.flush();

        // Simulate another process appending a line to activity.jsonl.
        let external = serde_json::to_string(&Past {
            time: 123,
            account: "b".into(),
            kind: Kind::Remote,
            what: "from-other-process.txt".into(),
            outcome: Outcome::Done,
            amount: 0,
            reason: String::new(),
        })
        .unwrap();
        let path = dir.path().join(JOURNAL_FILE);
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(file, "{external}").unwrap();
        drop(file);

        // snapshot() alone is purely in-memory and does not block to read disk.
        assert_eq!(tracker.snapshot().recent.len(), 1);

        // Explicit non-blocking reload + flush picks up the external entry.
        tracker.reload();
        tracker.flush();
        let snap = tracker.snapshot();
        assert_eq!(snap.recent.len(), 2);
        assert_eq!(snap.recent[0].what, "from-other-process.txt");
        assert_eq!(snap.recent[1].what, "local.txt");
    }

    #[test]
    fn idle_download_settles_and_persists_without_blocking() {
        let _shared = LOG_TEST_LOCK.read().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let tracker = ActivityTracker::with_options(JOURNAL_CHANNEL_CAP, Duration::from_millis(30));
        tracker.open(dir.path());
        tracker.flush();

        tracker.downloaded("a", "file-1", "Videos/clip.mp4", 4096, 10_000);
        let live = tracker.live_snapshot();
        assert_eq!(live.running.len(), 1);
        assert_eq!(live.running[0].what, "Videos/clip.mp4");
        assert_eq!(live.running[0].done, 4096);
        assert!(tracker.snapshot().recent.is_empty());

        std::thread::sleep(Duration::from_millis(50));

        // live_snapshot settles the idle download in memory and enqueues disk append.
        let live_after = tracker.live_snapshot();
        assert!(live_after.running.is_empty());

        let snap = tracker.snapshot();
        assert_eq!(snap.recent.len(), 1);
        assert_eq!(snap.recent[0].kind, Kind::Download);
        assert_eq!(snap.recent[0].what, "Videos/clip.mp4");
        assert_eq!(snap.recent[0].outcome, Outcome::Done);
        assert_eq!(snap.recent[0].amount, 4096);

        tracker.flush();
        let disk = std::fs::read_to_string(dir.path().join(JOURNAL_FILE)).unwrap();
        assert_eq!(disk.lines().count(), 1);
        assert!(disk.contains("Videos/clip.mp4"));
    }

    #[cfg(unix)]
    #[test]
    fn journal_files_and_dir_are_private_without_touching_parent() {
        use std::os::unix::fs::PermissionsExt as _;

        let parent = tempfile::tempdir().unwrap();
        std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let data_dir = parent.path().join("BetterDrive");
        let journal = data_dir.join(JOURNAL_FILE);

        let tracker = ActivityTracker::new();
        tracker.open(&data_dir);
        tracker.note(
            "alice@example.com",
            Kind::Remote,
            "Private.docx",
            Outcome::Done,
            128,
            "",
        );
        tracker.flush();

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode(parent.path()),
            0o755,
            "parent dir above data_dir must not be modified"
        );
        assert_eq!(mode(&data_dir) & 0o077, 0);
        assert_eq!(mode(&journal) & 0o077, 0);
        assert_eq!(mode(&journal.with_extension("jsonl.lock")) & 0o077, 0);
    }
}
