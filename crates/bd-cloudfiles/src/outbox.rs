//! Persistent outbox replay engine and reconcile shield for Windows Cloud Files
//! deletes, renames, and moves.
//!
//! Kept platform-independent (no Win32 or SQLite imports) so the replay state
//! machine, backoff logic, and reconcile suppression rules are unit-tested on
//! both Linux and Windows.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::Source;

/// Quiet window before flushing queued deletes so bottom-up folder deletes collapse into one.
pub const DELETE_SETTLE: Duration = Duration::from_millis(250);
/// Maximum wait before starting to flush a continuous burst of deletes.
pub const DELETE_MAX_WAIT: Duration = Duration::from_millis(1500);
/// Poll interval while sync is paused (also woken immediately via `OutboxQueue::wake`).
const PAUSE_POLL: Duration = Duration::from_secs(1);
/// Maximum exponential backoff for transient errors (60 seconds).
const MAX_BACKOFF_SECS: u64 = 60;

/// Kind of locally accepted mutation persisted in the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboxKind {
    Delete,
    Move { parent_id: String, name: String },
}

/// A locally accepted delete, rename, or move waiting to be replayed to the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEntry {
    pub seq: i64,
    pub item_id: String,
    pub kind: OutboxKind,
    /// Display name of the item (for logs and refusal reporting).
    pub name: String,
    /// Local path at the time the operation was accepted.
    pub local_path: String,
    pub attempts: u32,
    /// Unix timestamp (seconds) before which this entry should not be retried.
    pub next_retry_at: i64,
}

/// Bounded exponential backoff in seconds: 2, 4, 8, 16, 32, 60, 60, ...
pub fn backoff_secs(attempts: u32) -> u64 {
    let shift = attempts.saturating_sub(1).min(5);
    2u64.saturating_mul(1u64 << shift).min(MAX_BACKOFF_SECS)
}

pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Case-insensitive path ancestor check (Windows paths use `\` or `/`).
pub(crate) fn is_ancestor_path_str(ancestor: &str, descendant: &str) -> bool {
    let anc = ancestor.to_lowercase();
    let desc = descendant.to_lowercase();
    let anc = anc.trim_end_matches(['\\', '/']);
    if anc.is_empty() || desc.len() <= anc.len() || !desc.starts_with(anc) {
        return false;
    }
    matches!(desc.as_bytes().get(anc.len()), Some(b'\\' | b'/'))
}

/// Snapshot of pending deletes and moves used during `reconcile` and
/// `fetch_placeholders` to prevent resurrecting deleted items or reverting moves.
#[derive(Debug, Default, Clone)]
pub struct OutboxShield {
    deletes: HashSet<String>,
    /// `item_id -> (target_parent_id, target_name)`.
    moves: HashMap<String, (String, String)>,
}

impl OutboxShield {
    pub fn from_entries(entries: &[OutboxEntry]) -> Self {
        let mut shield = Self::default();
        for entry in entries {
            match &entry.kind {
                OutboxKind::Delete => {
                    shield.add_delete(entry.item_id.clone());
                }
                OutboxKind::Move { parent_id, name } => {
                    shield.add_move(entry.item_id.clone(), parent_id.clone(), name.clone());
                }
            }
        }
        shield
    }

    pub fn add_delete(&mut self, item_id: String) {
        self.moves.remove(&item_id);
        self.deletes.insert(item_id);
    }

    pub fn add_move(&mut self, item_id: String, parent_id: String, name: String) {
        if !self.deletes.contains(&item_id) {
            self.moves.insert(item_id, (parent_id, name));
        }
    }

    /// True if `id` has a pending delete.
    pub fn is_deleted(&self, id: &str) -> bool {
        self.deletes.contains(id)
    }

    /// True if `id` has a pending rename or move.
    pub fn is_moved(&self, id: &str) -> bool {
        self.moves.contains_key(id)
    }

    /// True if `reconcile` must NOT recreate a missing placeholder for `id`
    /// (either it is pending deletion, or it was moved away from its old folder).
    pub fn should_skip_create(&self, id: &str) -> bool {
        self.is_deleted(id) || self.is_moved(id)
    }

    /// True if `reconcile` must NOT delete a local placeholder that is absent from
    /// the remote folder's `children()` list (because it was moved into this folder).
    pub fn should_keep_missing_local(&self, id: &str) -> bool {
        self.is_moved(id)
    }

    /// True if `reconcile` must NOT rename a local placeholder back to its old remote name.
    pub fn should_skip_rename_back(&self, id: &str) -> bool {
        self.is_moved(id)
    }

    /// True if `fetch_placeholders` for `folder_id` should omit `id` (pending delete,
    /// or moved to a different parent folder).
    pub fn should_hide_in_folder(&self, id: &str, folder_id: &str) -> bool {
        if self.is_deleted(id) {
            return true;
        }
        self.moves
            .get(id)
            .is_some_and(|(target_parent, _)| target_parent != folder_id)
    }
}

/// Outcome of a single `replay_one_step` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    /// No pending entries remain.
    Empty,
    /// Sync is paused; pending entries are left untouched.
    Paused,
    /// Head entry is in exponential backoff until the given Unix timestamp (seconds).
    WaitUntil(i64),
    /// Head entry succeeded or was permanently refused and removed; check next immediately.
    Progressed,
}

#[derive(Default)]
struct OutboxState {
    /// Fallback in-memory queue used ONLY when `Source::enqueue_*` returns `Ok(false)`
    /// (e.g. in-memory test sources without SQLite).
    fallback: Vec<OutboxEntry>,
    next_fallback_seq: i64,
    settle_until: Option<Instant>,
    first_delete_queued: Option<Instant>,
    /// True on startup and whenever an event/wake occurs so persisted SQLite entries are checked.
    dirty: bool,
    closed: bool,
}

/// Coordinates durable outbox enqueues (via `Source`), delete-burst settling,
/// pause wakeups, and graceful worker shutdown.
pub struct OutboxQueue {
    state: Mutex<OutboxState>,
    wake: Condvar,
}

impl Default for OutboxQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl OutboxQueue {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(OutboxState {
                dirty: true, // Check persisted SQLite outbox immediately on startup.
                ..OutboxState::default()
            }),
            wake: Condvar::new(),
        }
    }

    /// Durably enqueues a delete via `source` (falling back to in-memory only if
    /// `source.enqueue_delete` returns `Ok(false)`), arms the delete settle window,
    /// and wakes the background worker.
    pub fn enqueue_delete(
        &self,
        source: &dyn Source,
        stale: &AtomicBool,
        id: String,
        name: String,
        local_path: String,
    ) {
        let persisted = match source.enqueue_delete(&id, &name, &local_path) {
            Ok(p) => p,
            Err(reason) => {
                stale.store(true, Ordering::SeqCst);
                source.refused("delete", &name, &reason);
                return;
            }
        };
        let now = Instant::now();
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.closed {
            return;
        }
        if !persisted {
            fallback_enqueue_delete(&mut st, id, name, local_path);
        }
        if st.first_delete_queued.is_none() {
            st.first_delete_queued = Some(now);
        }
        st.settle_until = Some(now + DELETE_SETTLE);
        st.dirty = true;
        self.wake.notify_one();
    }

    /// Durably enqueues a rename or move via `source` (falling back to in-memory
    /// only if `source.enqueue_move` returns `Ok(false)`) and wakes the worker.
    pub fn enqueue_move(
        &self,
        source: &dyn Source,
        stale: &AtomicBool,
        id: String,
        parent_id: String,
        name: String,
        local_path: String,
    ) {
        let persisted = match source.enqueue_move(&id, &parent_id, &name, &local_path) {
            Ok(p) => p,
            Err(reason) => {
                stale.store(true, Ordering::SeqCst);
                source.refused("move", &name, &reason);
                return;
            }
        };
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.closed {
            return;
        }
        if !persisted {
            fallback_enqueue_move(&mut st, id, parent_id, name, local_path);
        }
        st.dirty = true;
        self.wake.notify_one();
    }

    /// Builds an [`OutboxShield`] from both persisted `source.pending_mutations()`
    /// and any in-memory fallback entries.
    pub fn shield(&self, source: &dyn Source) -> OutboxShield {
        let mut entries = source.pending_mutations().unwrap_or_default();
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !st.fallback.is_empty() {
            entries.extend(st.fallback.iter().cloned());
        }
        OutboxShield::from_entries(&entries)
    }

    /// Wakes the background worker (e.g. when sync resumes from pause).
    pub fn wake(&self) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if !st.closed {
            st.dirty = true;
            self.wake.notify_one();
        }
    }

    /// Stops the background worker cleanly without dropping persisted entries.
    pub fn close(&self) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.closed = true;
        self.wake.notify_all();
    }

    fn load_entries(&self, source: &dyn Source) -> Vec<OutboxEntry> {
        let persisted = source.pending_mutations().unwrap_or_default();
        if !persisted.is_empty() {
            return persisted;
        }
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.fallback.clone()
    }

    fn complete(&self, source: &dyn Source, entry: &OutboxEntry) {
        let _ = source.complete_mutation(entry.seq);
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.fallback.retain(|e| e.seq != entry.seq);
    }

    fn defer(&self, source: &dyn Source, entry: &OutboxEntry, attempts: u32, next_retry_at: i64) {
        let _ = source.defer_mutation(entry.seq, attempts, next_retry_at);
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(e) = st.fallback.iter_mut().find(|e| e.seq == entry.seq) {
            e.attempts = attempts;
            e.next_retry_at = next_retry_at;
        }
    }
}

fn fallback_enqueue_delete(st: &mut OutboxState, id: String, name: String, local_path: String) {
    if st
        .fallback
        .iter()
        .any(|e| e.item_id == id && matches!(e.kind, OutboxKind::Delete))
    {
        return;
    }
    if !local_path.is_empty()
        && st
            .fallback
            .iter()
            .any(|e| matches!(e.kind, OutboxKind::Delete) && is_ancestor_path_str(&e.local_path, &local_path))
    {
        st.fallback.retain(|e| e.item_id != id);
        return;
    }
    st.fallback.retain(|e| {
        if e.item_id == id {
            return false;
        }
        let path_child = !local_path.is_empty() && is_ancestor_path_str(&local_path, &e.local_path);
        let move_into = matches!(&e.kind, OutboxKind::Move { parent_id, .. } if parent_id == &id);
        !(path_child || move_into)
    });
    st.next_fallback_seq += 1;
    let seq = st.next_fallback_seq;
    st.fallback.push(OutboxEntry {
        seq,
        item_id: id,
        kind: OutboxKind::Delete,
        name,
        local_path,
        attempts: 0,
        next_retry_at: 0,
    });
}

fn fallback_enqueue_move(
    st: &mut OutboxState,
    id: String,
    parent_id: String,
    name: String,
    local_path: String,
) {
    st.fallback.retain(|e| e.item_id != id);
    st.next_fallback_seq += 1;
    let seq = st.next_fallback_seq;
    st.fallback.push(OutboxEntry {
        seq,
        item_id: id,
        kind: OutboxKind::Move {
            parent_id,
            name: name.clone(),
        },
        name,
        local_path,
        attempts: 0,
        next_retry_at: 0,
    });
}

/// Runs one replay step against the head-of-line outbox entry in strict causal order.
pub fn replay_one_step(
    queue: &OutboxQueue,
    source: &dyn Source,
    stale: &AtomicBool,
    now_unix: i64,
    on_move_synced: &impl Fn(&str),
) -> StepOutcome {
    if source.is_paused() {
        return StepOutcome::Paused;
    }
    let entries = queue.load_entries(source);
    let Some(entry) = entries.into_iter().next() else {
        return StepOutcome::Empty;
    };
    if entry.next_retry_at > now_unix {
        return StepOutcome::WaitUntil(entry.next_retry_at);
    }
    let (action, result) = match &entry.kind {
        OutboxKind::Delete => ("delete", source.delete(&entry.item_id)),
        OutboxKind::Move { parent_id, name } => ("move", source.move_item(&entry.item_id, parent_id, name)),
    };
    match result {
        Ok(()) => {
            queue.complete(source, &entry);
            if matches!(entry.kind, OutboxKind::Move { .. }) {
                on_move_synced(&entry.local_path);
            }
            StepOutcome::Progressed
        }
        Err(reason) => {
            if source.is_paused() {
                // Sync was paused while the call was starting: leave entry untouched.
                return StepOutcome::Paused;
            }
            if source.passing() {
                let attempts = entry.attempts.saturating_add(1);
                let wait = backoff_secs(attempts);
                let next_retry_at = now_unix.saturating_add(wait as i64);
                queue.defer(source, &entry, attempts, next_retry_at);
                StepOutcome::WaitUntil(next_retry_at)
            } else {
                queue.complete(source, &entry);
                stale.store(true, Ordering::SeqCst);
                source.refused(action, &entry.name, &reason);
                StepOutcome::Progressed
            }
        }
    }
}

/// Spawns the background thread that replays queued deletes and moves in causal order.
pub fn spawn_worker<F>(
    queue: Arc<OutboxQueue>,
    source: Arc<dyn Source>,
    stale: Arc<AtomicBool>,
    on_move_synced: F,
) -> Option<std::thread::JoinHandle<()>>
where
    F: Fn(&str) + Send + 'static,
{
    std::thread::Builder::new()
        .name("betterdrive-outbox".into())
        .spawn(move || loop {
            {
                let mut st = queue.state.lock().unwrap_or_else(|p| p.into_inner());
                loop {
                    if st.closed {
                        return;
                    }
                    if !st.dirty {
                        st = queue.wake.wait(st).unwrap_or_else(|p| p.into_inner());
                        continue;
                    }
                    // Wait out the delete-burst settle window so bottom-up folder deletes coalesce.
                    if let Some(settle) = st.settle_until {
                        let now = Instant::now();
                        let max_deadline = st.first_delete_queued.map_or(settle, |f| f + DELETE_MAX_WAIT);
                        let deadline = settle.min(max_deadline);
                        if now < deadline {
                            let (guard, _) = queue
                                .wake
                                .wait_timeout(st, deadline.saturating_duration_since(now))
                                .unwrap_or_else(|p| p.into_inner());
                            st = guard;
                            continue;
                        }
                        st.settle_until = None;
                        st.first_delete_queued = None;
                    }
                    break;
                }
            }

            let now = unix_now();
            match replay_one_step(&queue, source.as_ref(), &stale, now, &on_move_synced) {
                StepOutcome::Progressed => continue,
                StepOutcome::Empty => {
                    let mut st = queue.state.lock().unwrap_or_else(|p| p.into_inner());
                    // Only clear `dirty` if nothing arrived while we were checking.
                    if st.fallback.is_empty() && st.settle_until.is_none() {
                        st.dirty = false;
                    }
                }
                StepOutcome::Paused => {
                    let st = queue.state.lock().unwrap_or_else(|p| p.into_inner());
                    if !st.closed {
                        let _ = queue.wake.wait_timeout(st, PAUSE_POLL);
                    }
                }
                StepOutcome::WaitUntil(retry_at) => {
                    let secs = retry_at.saturating_sub(unix_now()).max(1) as u64;
                    let st = queue.state.lock().unwrap_or_else(|p| p.into_inner());
                    if !st.closed {
                        let _ = queue.wake.wait_timeout(st, Duration::from_secs(secs));
                    }
                }
            }
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Entry;

    #[derive(Default)]
    struct FakeSource {
        paused: AtomicBool,
        passing_err: AtomicBool,
        fail_next: Mutex<Option<String>>,
        entries: Mutex<Vec<OutboxEntry>>,
        next_seq: Mutex<i64>,
        calls: Mutex<Vec<String>>,
        refusals: Mutex<Vec<(String, String, String)>>,
    }

    impl FakeSource {
        fn new() -> Self {
            Self::default()
        }

        fn push_entry(&self, item_id: &str, kind: OutboxKind, name: &str, path: &str) -> i64 {
            let mut seq = self.next_seq.lock().unwrap();
            *seq += 1;
            let s = *seq;
            self.entries.lock().unwrap().push(OutboxEntry {
                seq: s,
                item_id: item_id.into(),
                kind,
                name: name.into(),
                local_path: path.into(),
                attempts: 0,
                next_retry_at: 0,
            });
            s
        }
    }

    impl Source for FakeSource {
        fn children(&self, _folder_id: &str) -> Result<Vec<Entry>, String> {
            Ok(Vec::new())
        }

        fn read(&self, _file_id: &str, _offset: u64, _len: u64) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }

        fn is_paused(&self) -> bool {
            self.paused.load(Ordering::SeqCst)
        }

        fn enqueue_delete(&self, id: &str, name: &str, local_path: &str) -> Result<bool, String> {
            let mut list = self.entries.lock().unwrap();
            list.retain(|e| e.item_id != id);
            drop(list);
            self.push_entry(id, OutboxKind::Delete, name, local_path);
            Ok(true)
        }

        fn enqueue_move(&self, id: &str, parent_id: &str, name: &str, local_path: &str) -> Result<bool, String> {
            let mut list = self.entries.lock().unwrap();
            list.retain(|e| e.item_id != id);
            drop(list);
            self.push_entry(
                id,
                OutboxKind::Move {
                    parent_id: parent_id.into(),
                    name: name.into(),
                },
                name,
                local_path,
            );
            Ok(true)
        }

        fn pending_mutations(&self) -> Result<Vec<OutboxEntry>, String> {
            let mut list = self.entries.lock().unwrap().clone();
            list.sort_by_key(|e| e.seq);
            Ok(list)
        }

        fn complete_mutation(&self, seq: i64) -> Result<(), String> {
            self.entries.lock().unwrap().retain(|e| e.seq != seq);
            Ok(())
        }

        fn defer_mutation(&self, seq: i64, attempts: u32, next_retry_at: i64) -> Result<(), String> {
            if let Some(e) = self.entries.lock().unwrap().iter_mut().find(|e| e.seq == seq) {
                e.attempts = attempts;
                e.next_retry_at = next_retry_at;
            }
            Ok(())
        }

        fn delete(&self, id: &str) -> Result<(), String> {
            self.calls.lock().unwrap().push(format!("delete {id}"));
            if let Some(err) = self.fail_next.lock().unwrap().clone() {
                return Err(err);
            }
            Ok(())
        }

        fn move_item(&self, id: &str, parent_id: &str, name: &str) -> Result<(), String> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("move {id} -> {parent_id}/{name}"));
            if let Some(err) = self.fail_next.lock().unwrap().clone() {
                return Err(err);
            }
            Ok(())
        }

        fn passing(&self) -> bool {
            self.passing_err.load(Ordering::SeqCst)
        }

        fn refused(&self, action: &str, what: &str, reason: &str) {
            self.refusals
                .lock()
                .unwrap()
                .push((action.into(), what.into(), reason.into()));
        }
    }

    #[test]
    fn backoff_is_exponential_and_bounded_at_60s() {
        assert_eq!(backoff_secs(1), 2);
        assert_eq!(backoff_secs(2), 4);
        assert_eq!(backoff_secs(3), 8);
        assert_eq!(backoff_secs(4), 16);
        assert_eq!(backoff_secs(5), 32);
        assert_eq!(backoff_secs(6), 60);
        assert_eq!(backoff_secs(10), 60);
        assert_eq!(backoff_secs(100), 60);
    }

    #[test]
    fn paused_replay_does_not_execute_fail_or_mark_stale() {
        let src = FakeSource::new();
        src.paused.store(true, Ordering::SeqCst);
        let q = OutboxQueue::new();
        let stale = AtomicBool::new(false);

        q.enqueue_delete(&src, &stale, "f1".into(), "old.txt".into(), r"C:\D\old.txt".into());
        q.enqueue_move(
            &src,
            &stale,
            "f2".into(),
            "dir1".into(),
            "new.txt".into(),
            r"C:\D\dir1\new.txt".into(),
        );

        let outcome = replay_one_step(&q, &src, &stale, 1000, &|_| {});
        assert_eq!(outcome, StepOutcome::Paused);
        assert!(src.calls.lock().unwrap().is_empty());
        assert!(src.refusals.lock().unwrap().is_empty());
        assert!(!stale.load(Ordering::SeqCst));
        assert_eq!(src.pending_mutations().unwrap().len(), 2);

        // Unpausing replays both in causal order.
        src.paused.store(false, Ordering::SeqCst);
        let synced_paths = Mutex::new(Vec::new());
        assert_eq!(
            replay_one_step(&q, &src, &stale, 1000, &|p| synced_paths.lock().unwrap().push(p.to_owned())),
            StepOutcome::Progressed
        );
        assert_eq!(
            replay_one_step(&q, &src, &stale, 1000, &|p| synced_paths.lock().unwrap().push(p.to_owned())),
            StepOutcome::Progressed
        );
        assert_eq!(replay_one_step(&q, &src, &stale, 1000, &|_| {}), StepOutcome::Empty);
        assert_eq!(
            *src.calls.lock().unwrap(),
            vec!["delete f1", "move f2 -> dir1/new.txt"]
        );
        assert_eq!(*synced_paths.lock().unwrap(), vec![r"C:\D\dir1\new.txt"]);
        assert!(!stale.load(Ordering::SeqCst));
    }

    #[test]
    fn transient_errors_retry_beyond_30s_without_dropping_or_marking_stale() {
        let src = FakeSource::new();
        src.passing_err.store(true, Ordering::SeqCst);
        *src.fail_next.lock().unwrap() = Some("network unreachable".into());
        let q = OutboxQueue::new();
        let stale = AtomicBool::new(false);

        q.enqueue_move(
            &src,
            &stale,
            "f1".into(),
            "dir2".into(),
            "report.docx".into(),
            r"C:\D\dir2\report.docx".into(),
        );

        let mut now = 10_000i64;
        // Simulate 8 consecutive transient failures spanning > 200 seconds.
        for expected_attempt in 1..=8u32 {
            let outcome = replay_one_step(&q, &src, &stale, now, &|_| {});
            let expected_wait = backoff_secs(expected_attempt) as i64;
            assert_eq!(outcome, StepOutcome::WaitUntil(now + expected_wait));
            assert!(!stale.load(Ordering::SeqCst));
            assert!(src.refusals.lock().unwrap().is_empty());
            // Before retry_at, replay waits without calling the source again.
            assert_eq!(
                replay_one_step(&q, &src, &stale, now + expected_wait - 1, &|_| {}),
                StepOutcome::WaitUntil(now + expected_wait)
            );
            now += expected_wait;
        }
        assert_eq!(src.pending_mutations().unwrap().len(), 1);
        assert_eq!(src.pending_mutations().unwrap()[0].attempts, 8);

        // Connectivity returns -> succeeds cleanly.
        *src.fail_next.lock().unwrap() = None;
        assert_eq!(replay_one_step(&q, &src, &stale, now, &|_| {}), StepOutcome::Progressed);
        assert!(src.pending_mutations().unwrap().is_empty());
        assert!(!stale.load(Ordering::SeqCst));
    }

    #[test]
    fn permanent_error_drops_entry_reports_refusal_and_marks_stale() {
        let src = FakeSource::new();
        src.passing_err.store(false, Ordering::SeqCst);
        *src.fail_next.lock().unwrap() = Some("403 forbidden".into());
        let q = OutboxQueue::new();
        let stale = AtomicBool::new(false);

        q.enqueue_delete(&src, &stale, "f1".into(), "locked.pdf".into(), r"C:\D\locked.pdf".into());
        assert_eq!(replay_one_step(&q, &src, &stale, 1000, &|_| {}), StepOutcome::Progressed);
        assert!(src.pending_mutations().unwrap().is_empty());
        assert!(stale.load(Ordering::SeqCst));
        assert_eq!(
            *src.refusals.lock().unwrap(),
            vec![("delete".into(), "locked.pdf".into(), "403 forbidden".into())]
        );
    }

    #[test]
    fn close_preserves_persisted_entries_across_restart() {
        let src = Arc::new(FakeSource::new());
        src.paused.store(true, Ordering::SeqCst);
        let q = Arc::new(OutboxQueue::new());
        let stale = Arc::new(AtomicBool::new(false));

        q.enqueue_delete(src.as_ref(), &stale, "f1".into(), "a.txt".into(), r"C:\D\a.txt".into());
        let worker = spawn_worker(q.clone(), src.clone(), stale.clone(), |_| {}).unwrap();
        q.close();
        worker.join().unwrap();

        // Persisted entry is still in `src` after worker shutdown.
        assert_eq!(src.pending_mutations().unwrap().len(), 1);

        // Simulated restart with a fresh OutboxQueue replays it once unpaused.
        src.paused.store(false, Ordering::SeqCst);
        let q2 = OutboxQueue::new();
        assert_eq!(replay_one_step(&q2, src.as_ref(), &stale, 2000, &|_| {}), StepOutcome::Progressed);
        assert!(src.pending_mutations().unwrap().is_empty());
    }

    #[test]
    fn outbox_shield_suppresses_resurrection_and_move_reversion() {
        let entries = vec![
            OutboxEntry {
                seq: 1,
                item_id: "del-1".into(),
                kind: OutboxKind::Delete,
                name: "gone.txt".into(),
                local_path: r"C:\D\gone.txt".into(),
                attempts: 0,
                next_retry_at: 0,
            },
            OutboxEntry {
                seq: 2,
                item_id: "mov-1".into(),
                kind: OutboxKind::Move {
                    parent_id: "dest-dir".into(),
                    name: "renamed.txt".into(),
                },
                name: "renamed.txt".into(),
                local_path: r"C:\D\Dest\renamed.txt".into(),
                attempts: 0,
                next_retry_at: 0,
            },
        ];
        let shield = OutboxShield::from_entries(&entries);

        // Pending delete: never recreated, hidden from folder listing.
        assert!(shield.is_deleted("del-1"));
        assert!(shield.should_skip_create("del-1"));
        assert!(shield.should_hide_in_folder("del-1", "root"));
        assert!(!shield.should_keep_missing_local("del-1"));

        // Pending move: not recreated at old folder, not removed at new folder, not renamed back.
        assert!(shield.is_moved("mov-1"));
        assert!(shield.should_skip_create("mov-1"));
        assert!(shield.should_keep_missing_local("mov-1"));
        assert!(shield.should_skip_rename_back("mov-1"));
        assert!(shield.should_hide_in_folder("mov-1", "old-dir"));
        assert!(!shield.should_hide_in_folder("mov-1", "dest-dir"));

        // Untouched item: reconciled normally.
        assert!(!shield.should_skip_create("normal"));
        assert!(!shield.should_keep_missing_local("normal"));
        assert!(!shield.should_skip_rename_back("normal"));
        assert!(!shield.should_hide_in_folder("normal", "root"));
    }

    #[test]
    fn fallback_coalesces_child_deletes_under_parent_delete() {
        let mut st = OutboxState::default();
        fallback_enqueue_delete(&mut st, "c1".into(), "a.txt".into(), r"D:\Docs\Cache\sub\a.txt".into());
        fallback_enqueue_move(
            &mut st,
            "c2".into(),
            "sub".into(),
            "b.txt".into(),
            r"D:\Docs\Cache\sub\b.txt".into(),
        );
        fallback_enqueue_delete(&mut st, "sibling".into(), "keep.txt".into(), r"D:\Docs\Cache2\keep.txt".into());
        fallback_enqueue_delete(&mut st, "root".into(), "Cache".into(), r"D:\Docs\Cache".into());

        let ids: Vec<&str> = st.fallback.iter().map(|e| e.item_id.as_str()).collect();
        assert_eq!(ids, vec!["sibling", "root"]);
    }
}
