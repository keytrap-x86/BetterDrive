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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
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

/// Appends one human-readable line to the live in-memory log stream.
pub fn log(level: LogLevel, area: &str, account: &str, message: impl Into<String>) {
    let message = message.into();
    let time_ms = now_ms();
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
    let area = if past.kind == Kind::Throttled { "network" } else { "sync" };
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
struct State {
    next: u64,
    tasks: Vec<Task>,
    waiting: Option<(Wait, Instant)>,
    recent: VecDeque<Past>,
    journal: Option<PathBuf>,
    /// Size of the journal when it was last read: another process may add to it.
    seen: u64,
    /// Lines appended since the last compaction or reload, so single-process
    /// runs also compact the journal instead of growing unboundedly.
    appended_since_compact: usize,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn write_atomic(path: &Path, content: &[u8]) -> std::io::Result<()> {
    bd_model::private_fs::write_private_atomic(path, content)
}

fn lock_journal(path: &Path) -> Option<std::fs::File> {
    if let Some(parent) = path.parent() {
        let _ = bd_model::private_fs::create_private_dir_all(parent);
    }
    let lock_path = path.with_extension("jsonl.lock");
    let file = bd_model::private_fs::open_private(&lock_path).ok()?;
    file.lock().ok()?;
    Some(file)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl State {
    fn record(&mut self, past: Past) {
        // A change that keeps failing is tried again every few seconds: one line is enough.
        let repeated = past.outcome != Outcome::Done
            && self.recent.iter().take(20).any(|earlier| {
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
        mirror_past_to_log(&past);
        if let Some(path) = self.journal.clone() {
            if let Some(parent) = path.parent() {
                let _ = bd_model::private_fs::create_private_dir_all(parent);
            }
            let _lock = lock_journal(&path);
            if let Ok(line) = serde_json::to_string(&past) {
                if let Ok(mut file) = bd_model::private_fs::open_private_append(&path) {
                    let _ = writeln!(file, "{line}");
                    // Our own line is not read back.
                    self.seen = file.metadata().map_or(self.seen, |m| m.len());
                    self.appended_since_compact += 1;
                }
            }
            self.recent.push_front(past);
            self.recent.truncate(RECENT);
            if self.appended_since_compact >= JOURNAL_MAX {
                self.compact_locked(&path);
            }
            return;
        }
        self.recent.push_front(past);
        self.recent.truncate(RECENT);
    }

    /// Re-reads the on-disk journal under `_lock` before compacting so events
    /// written by other processes are never lost during compaction.
    fn compact_locked(&mut self, path: &Path) {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let lines: Vec<&str> = text.lines().collect();
        let kept = &lines[lines.len().saturating_sub(RECENT)..];
        let mut cut = kept.join("\n");
        if !cut.is_empty() {
            cut.push('\n');
        }
        if write_atomic(path, cut.as_bytes()).is_ok() {
            self.recent = kept
                .iter()
                .rev()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect();
            self.seen = std::fs::metadata(path).map_or(0, |m| m.len());
            self.appended_since_compact = 0;
        }
    }

    /// Reads the journal again when another process added to it.
    fn reload(&mut self) {
        let Some(path) = self.journal.clone() else { return };
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if self.seen != 0 {
                    self.recent.clear();
                    self.seen = 0;
                    self.appended_since_compact = 0;
                }
                return;
            }
            Err(_) => return,
        };
        let len = meta.len();
        if len == self.seen {
            return;
        }
        let _lock = lock_journal(&path);
        // Keep existing `recent` intact on transient read error (e.g. concurrent atomic rename).
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        self.seen = std::fs::metadata(&path).map_or(len, |m| m.len());
        let lines: Vec<&str> = text.lines().collect();
        let kept = &lines[lines.len().saturating_sub(RECENT)..];
        self.recent = kept
            .iter()
            .rev()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        self.appended_since_compact = lines.len().saturating_sub(RECENT);
        if lines.len() > JOURNAL_MAX {
            self.compact_locked(&path);
        }
    }

    /// Downloads nobody reads any more are over.
    fn settle(&mut self) {
        let mut over = Vec::new();
        self.tasks.retain(|task| {
            let idle = task.kind == Kind::Download && task.touched.elapsed() >= DOWNLOAD_IDLE;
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
            self.record(past);
        }
        if self.waiting.is_some_and(|(_, until)| until <= Instant::now()) {
            self.waiting = None;
        }
    }
}

/// Keeps the journal in `data_dir` from now on, and reads what it holds.
pub fn open(data_dir: &Path) {
    let mut state = state();
    let path = data_dir.join(JOURNAL_FILE);
    if state.journal.as_ref() != Some(&path) {
        state.journal = Some(path);
        state.seen = u64::MAX;
        state.reload();
    }
}

/// Something in progress, until [`Doing::done`], [`Doing::failed`] or drop
/// (dropped without a word: it leaves no trace).
pub struct Doing {
    id: u64,
}

/// Starts showing something in progress. `total` is 0 when unknown.
pub fn begin(account: &str, kind: Kind, what: &str, total: u64) -> Doing {
    let mut state = state();
    if state.tasks.len() > 32 {
        state.settle();
    }
    state.next += 1;
    let id = state.next;
    let now = Instant::now();
    state.tasks.push(Task {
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
    Doing { id }
}

/// How far the thing begun under `key` is. For the code that moves the
/// bytes without knowing what they are shown as.
pub fn progress(key: &str, done: u64) {
    let mut state = state();
    if let Some(task) = state.tasks.iter_mut().find(|t| !t.key.is_empty() && t.key == key) {
        if matches!(task.kind, Kind::Download | Kind::Upload) && done > task.done {
            TRANSFER_BYTES.fetch_add(done - task.done, Ordering::Relaxed);
        }
        task.done = done;
        task.touched = Instant::now();
    }
}

impl Doing {
    /// The name under which [`progress`] is reported for this.
    pub fn keyed(self, key: &str) -> Self {
        let mut state = state();
        if let Some(task) = state.tasks.iter_mut().find(|t| t.id == self.id) {
            task.key = key.to_owned();
        }
        drop(state);
        self
    }

    /// How far it is, in bytes or items.
    pub fn at(&self, done: u64) {
        let mut state = state();
        if let Some(task) = state.tasks.iter_mut().find(|t| t.id == self.id) {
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
        let mut state = state();
        if let Some(task) = state.tasks.iter_mut().find(|t| t.id == self.id) {
            task.total = total;
            task.touched = Instant::now();
        }
    }

    fn end(mut self, outcome: Outcome, reason: &str) {
        let id = std::mem::replace(&mut self.id, 0);
        if id == 0 {
            return;
        }
        let mut state = state();
        if let Some(at) = state.tasks.iter().position(|t| t.id == id) {
            let task = state.tasks.remove(at);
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
            state.record(Past {
                time: now(),
                account: task.account,
                kind: task.kind,
                what: task.what,
                outcome,
                amount: final_amount,
                reason: reason.to_owned(),
            });
        }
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
        let mut state = state();
        state.tasks.retain(|t| t.id != self.id);
    }
}

/// A piece of a file was read from OneDrive. Pieces come one request at a
/// time: the download shows from the first, and is over when the whole file
/// has been read or when nothing asks for more.
pub fn downloaded(account: &str, key: &str, what: &str, bytes: u64, total: u64) {
    let mut state = state();
    if state.tasks.len() > 32 {
        state.settle();
    }
    let now_inst = Instant::now();
    let at = match state
        .tasks
        .iter()
        .position(|t| t.kind == Kind::Download && t.account == account && t.key == key)
    {
        Some(at) => at,
        None => {
            state.next += 1;
            let id = state.next;
            state.tasks.push(Task {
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
            state.tasks.len() - 1
        }
    };
    let task = &mut state.tasks[at];
    if bytes > 0 {
        TRANSFER_BYTES.fetch_add(bytes, Ordering::Relaxed);
    }
    let next = task.done.saturating_add(bytes);
    task.done = if total > 0 { next.min(total) } else { next };
    task.touched = now_inst;
    if total > 0 && task.done >= total {
        let task = state.tasks.remove(at);
        state.record(Past {
            time: now(),
            account: task.account,
            kind: Kind::Download,
            what: task.what,
            outcome: Outcome::Done,
            amount: total,
            reason: String::new(),
        });
    }
}

/// Something that is over, said in one go.
pub fn note(account: &str, kind: Kind, what: &str, outcome: Outcome, amount: u64, reason: &str) {
    let mut state = state();
    state.record(Past {
        time: now(),
        account: account.to_owned(),
        kind,
        what: what.to_owned(),
        outcome,
        amount,
        reason: reason.to_owned(),
    });
}

/// A change seen on OneDrive. One that only echoes what this computer just
/// sent is not told a second time.
pub fn remote(account: &str, what: &str, deleted: bool) {
    let mut state = state();
    let time = now();
    let echo = state.recent.iter().take(100).any(|earlier| {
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
        state.record(Past {
            time,
            account: account.to_owned(),
            kind: if deleted { Kind::RemoteDeleted } else { Kind::Remote },
            what: what.to_owned(),
            outcome: Outcome::Done,
            amount: 0,
            reason: String::new(),
        });
    }
}

/// Requests are held back for `wait`. A wait Microsoft asked for is also
/// kept in the journal.
pub fn waiting(why: Wait, wait: Duration) {
    let Some(until) = Instant::now().checked_add(wait) else {
        return;
    };
    let mut state = state();
    // Several requests wait at once: the longest is the one shown.
    if state.waiting.is_none_or(|(_, current)| current < until) {
        state.waiting = Some((why, until));
    }
    if why == Wait::Network {
        log_warn("network", "", format!("OneDrive unreachable — retrying in {}s", wait.as_secs().max(1)));
    }
    if why == Wait::Throttled {
        let repeated = state
            .recent
            .front()
            .is_some_and(|last| last.kind == Kind::Throttled && now().saturating_sub(last.time) < 60);
        if !repeated {
            state.record(Past {
                time: now(),
                account: String::new(),
                kind: Kind::Throttled,
                what: String::new(),
                outcome: Outcome::Done,
                amount: wait.as_secs(),
                reason: String::new(),
            });
        }
    }
}

/// What is going on now and what happened lately.
pub fn snapshot() -> Snapshot {
    let mut state = state();
    state.settle();
    state.reload();
    let now_inst = Instant::now();
    Snapshot {
        running: state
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
        waiting: state
            .waiting
            .map(|(why, until)| (why, until.saturating_duration_since(now_inst).as_secs().max(1))),
        recent: state.recent.iter().cloned().collect(),
    }
}

/// Lightweight snapshot of only currently running tasks and active waits — skips
/// reloading the on-disk journal and avoids cloning up to `RECENT` history items.
/// Used while the main window is closed in the system tray / menu bar.
pub fn live_snapshot() -> Snapshot {
    let mut state = state();
    state.settle();
    let now_inst = Instant::now();
    Snapshot {
        running: state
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
        waiting: state
            .waiting
            .map(|(why, until)| (why, until.saturating_duration_since(now_inst).as_secs().max(1))),
        recent: Vec::new(),
    }
}

/// Empties the journal.
pub fn clear() {
    let mut state = state();
    state.recent.clear();
    state.appended_since_compact = 0;
    if let Some(path) = &state.journal {
        let _lock = lock_journal(path);
        let _ = write_atomic(path, b"");
        state.seen = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // One test: the state is shared by the whole process.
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

        // Another process adds a line: it is seen. A restart reads the journal.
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
        let now = snapshot();
        assert_eq!(now.recent.len(), 7);
        assert_eq!(now.recent[0].what, "Elsewhere.txt");

        clear();
        assert!(snapshot().recent.is_empty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");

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

    #[cfg(unix)]
    #[test]
    fn journal_files_and_dir_are_private_without_touching_parent() {
        use std::os::unix::fs::PermissionsExt as _;

        let parent = tempfile::tempdir().unwrap();
        std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let data_dir = parent.path().join("BetterDrive");
        let journal = data_dir.join(JOURNAL_FILE);

        let mut local = State {
            journal: Some(journal.clone()),
            ..State::default()
        };
        local.record(Past {
            time: 1,
            account: "alice@example.com".into(),
            kind: Kind::Remote,
            what: "Private.docx".into(),
            outcome: Outcome::Done,
            amount: 128,
            reason: String::new(),
        });
        local.compact_locked(&journal);

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(parent.path()), 0o755, "parent dir above data_dir must not be modified");
        assert_eq!(mode(&data_dir) & 0o077, 0);
        assert_eq!(mode(&journal) & 0o077, 0);
        assert_eq!(mode(&journal.with_extension("jsonl.lock")) & 0o077, 0);
    }
}
