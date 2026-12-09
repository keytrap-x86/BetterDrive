//! Shared offline outbox enqueueing and causal background replay worker.
//!
//! Used by both `bd-mount` (Windows Cloud Files / Linux FUSE tick loop) and
//! `bd-ffi` (macOS File Provider refresh path).

use std::collections::HashSet;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use bd_graph::{GraphError, RemoteDrive};
use bd_model::{ItemPermissions, RemoteItem};
use bd_store::{is_provisional_id, PendingOp, PendingOpKind, Store};

use crate::write::{is_transient_graph_error, Op, Plan, WriteError};
use crate::{append_refusal, write_code, REFUSALS_FILE};

/// Maximum retry backoff (5 minutes) so transient offline periods wait
/// indefinitely without abandoning ops or hammering an unreachable network.
const MAX_BACKOFF_SECS: i64 = 300;

/// Summary of one replay pass over `pending_ops`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReplaySummary {
    pub replayed: usize,
    pub remapped: usize,
    pub coalesced: usize,
    pub refused: usize,
    pub deferred: usize,
    pub skipped_locked: bool,
}

impl ReplaySummary {
    /// True if the local tree / native mount should reconcile after this pass.
    pub fn changed(&self) -> bool {
        self.replayed > 0 || self.remapped > 0 || self.refused > 0
    }
}

/// Computes capped exponential backoff in seconds for retry attempt `retry_count` (1-indexed).
pub fn backoff_secs(retry_count: u32) -> i64 {
    let shift = retry_count.min(8);
    let secs = 2_i64.saturating_pow(shift);
    secs.min(MAX_BACKOFF_SECS)
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Returns `true` if `op` MUST be queued into `pending_ops` rather than sent directly
/// to Graph (because it references a provisional `local:<seq>` ID or an item that
/// already has an active queued mutation).
pub fn must_queue_structural(store: &Store, drive: i64, op: &Op) -> Result<bool, bd_store::StoreError> {
    if !op.is_structural() {
        return Ok(false);
    }
    match op {
        Op::CreateFolder { parent, .. } => {
            if is_provisional_id(parent) {
                return Ok(true);
            }
            Ok(store.latest_pending_seq_for(drive, parent)?.is_some())
        }
        Op::Move { id, parent, .. } => {
            if is_provisional_id(id) || is_provisional_id(parent) {
                return Ok(true);
            }
            Ok(store.latest_pending_seq_for(drive, id)?.is_some()
                || store.latest_pending_seq_for(drive, parent)?.is_some())
        }
        Op::Delete { id, .. } => {
            if is_provisional_id(id) {
                return Ok(true);
            }
            Ok(store.latest_pending_seq_for(drive, id)?.is_some())
        }
        Op::CreateFile { .. } | Op::Replace { .. } => Ok(false),
    }
}

/// Enqueues a pre-checked structural `Plan` into `pending_ops` and returns the optimistic
/// `RemoteItem` (for `CreateFolder` / `Move`) or `None` (for `Delete`).
///
/// The caller MUST have already validated `plan` with `write::Guard::check`.
pub fn enqueue_structural(store: &Store, drive: i64, plan: &Plan) -> Result<Option<RemoteItem>, WriteError> {
    match plan.op() {
        Op::CreateFolder { parent, name } => {
            let parent_resolved = store.resolve_id(drive, parent)?;
            let dep = store.latest_pending_seq_for(drive, &parent_resolved)?;
            let op = store.enqueue_create_folder(drive, &parent_resolved, name, dep)?;
            Ok(Some(RemoteItem {
                id: op.target_id,
                parent_id: op.parent_id,
                name: name.clone(),
                is_folder: true,
                size: 0,
                etag: Some(format!("local-etag-{}", op.seq)),
                ctag: None,
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: None,
                remote_drive_id: None,
                remote_item_id: None,
            }))
        }
        Op::Move { id, parent, name, .. } => {
            let id_resolved = store.resolve_id(drive, id)?;
            let parent_resolved = store.resolve_id(drive, parent)?;
            let dep_id = store.latest_pending_seq_for(drive, &id_resolved)?;
            let dep_parent = store.latest_pending_seq_for(drive, &parent_resolved)?;
            let dep = match (dep_id, dep_parent) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let existing = store.effective_get(drive, &id_resolved)?;
            let _op = store.enqueue_move(drive, &id_resolved, &parent_resolved, name, dep)?;
            Ok(Some(RemoteItem {
                id: id_resolved,
                parent_id: Some(parent_resolved),
                name: name.clone(),
                is_folder: existing.as_ref().is_some_and(|r| r.is_folder),
                size: existing.as_ref().map_or(0, |r| r.size),
                etag: existing.as_ref().and_then(|r| r.etag.clone()),
                ctag: None,
                quick_xor_hash: existing.as_ref().and_then(|r| r.hash.clone()),
                modified: existing.as_ref().and_then(|r| r.modified.clone()),
                package: false,
                shared: existing.as_ref().is_some_and(|r| r.shared),
                checked_out_by: existing.as_ref().and_then(|r| r.checked_out_by.clone()),
                remote_drive_id: existing.as_ref().and_then(|r| r.remote_drive_id.clone()),
                remote_item_id: existing.as_ref().and_then(|r| r.remote_item_id.clone()),
            }))
        }
        Op::Delete { id, recursive, .. } => {
            let id_resolved = store.resolve_id(drive, id)?;
            let dep = store.latest_pending_seq_for(drive, &id_resolved)?;
            let _op = store.enqueue_delete(drive, &id_resolved, plan.if_match(), *recursive, dep)?;
            Ok(None)
        }
        Op::CreateFile { .. } | Op::Replace { .. } => Err(WriteError::OutOfScope(
            "file content staging is not queued in pending_ops".into(),
        )),
    }
}

/// Optional refusal / activity reporting context for [`replay_due`].
pub struct ReplayContext<'a> {
    /// Account data directory holding `outbox.lock` and `refusals.jsonl`.
    /// When `None` (in-memory unit tests), cross-process file locking and refusal file
    /// logging are skipped.
    pub data_dir: Option<&'a Path>,
    /// Account identifier for `bd_activity` logging.
    pub account: Option<&'a str>,
}

/// Drains due `pending_ops` for `drive` in causal sequence order.
///
/// Acquires a non-blocking cross-process lock (`outbox.lock`) when `ctx.data_dir` is set,
/// performs bottom-up delete coalescing, and executes each due op against `remote`
/// without holding a SQLite write transaction across network I/O.
pub async fn replay_due<R: RemoteDrive>(
    store: &Store,
    drive: i64,
    remote: &mut R,
    ctx: ReplayContext<'_>,
) -> ReplaySummary {
    replay_due_at(store, drive, remote, ctx, now_unix_secs()).await
}

/// Like [`replay_due`], with an explicit `now` timestamp (Unix seconds) for deterministic testing.
pub async fn replay_due_at<R: RemoteDrive>(
    store: &Store,
    drive: i64,
    remote: &mut R,
    ctx: ReplayContext<'_>,
    now: i64,
) -> ReplaySummary {
    let mut summary = ReplaySummary::default();

    // Cross-process non-blocking lock so bd-mount and bd-ffi never race on the same outbox.
    let _lock_file = if let Some(dir) = ctx.data_dir {
        let lock_path = dir.join("outbox.lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .ok();
        if let Some(ref f) = file {
            if matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
                summary.skipped_locked = true;
                return summary;
            }
        }
        file
    } else {
        None
    };

    if let Ok(coalesced) = store.coalesce_pending_deletes(drive) {
        summary.coalesced = coalesced;
    }

    // Track seqs we already deferred in this pass so we never loop infinitely.
    let mut deferred_seqs: HashSet<i64> = HashSet::new();

    loop {
        let ops = match store.pending_ops(drive) {
            Ok(ops) => ops,
            Err(_) => break,
        };
        if ops.is_empty() {
            break;
        }
        let active_seqs: HashSet<i64> = ops.iter().map(|o| o.seq).collect();
        let next_op = ops.into_iter().find(|op| {
            if deferred_seqs.contains(&op.seq) {
                return false;
            }
            if op.next_retry_at > now {
                return false;
            }
            if let Some(dep) = op.dep_seq {
                if active_seqs.contains(&dep) {
                    return false;
                }
            }
            // Wait if a parent or target is still an unremapped provisional ID (except
            // `create_folder` whose own `target_id` is provisional).
            let parent_provisional = op.parent_id.as_deref().is_some_and(is_provisional_id);
            let target_provisional = op.kind != PendingOpKind::CreateFolder && is_provisional_id(&op.target_id);
            !parent_provisional && !target_provisional
        });

        let Some(op) = next_op else {
            break;
        };

        let result = execute_one(&op, remote).await;
        match result {
            Ok(Executed::CreatedFolder(real)) => {
                if store
                    .complete_pending_create_folder(drive, op.seq, &op.target_id, &real)
                    .is_ok()
                {
                    summary.replayed += 1;
                    summary.remapped += 1;
                } else {
                    deferred_seqs.insert(op.seq);
                    summary.deferred += 1;
                }
            }
            Ok(Executed::Moved(real)) => {
                if store.complete_pending_move(drive, op.seq, &real).is_ok() {
                    summary.replayed += 1;
                } else {
                    deferred_seqs.insert(op.seq);
                    summary.deferred += 1;
                }
            }
            Ok(Executed::Deleted) => {
                if store.complete_pending_delete(drive, op.seq, &op.target_id).is_ok() {
                    summary.replayed += 1;
                } else {
                    deferred_seqs.insert(op.seq);
                    summary.deferred += 1;
                }
            }
            Err(ReplayErr::Transient(err_text)) => {
                let retries = op.retry_count.saturating_add(1);
                let next_at = now.saturating_add(backoff_secs(retries));
                let _ = store.record_pending_retry(op.seq, retries, next_at, &err_text);
                deferred_seqs.insert(op.seq);
                summary.deferred += 1;
                // Stop this pass on network/throttling failures so we don't hammer Graph.
                break;
            }
            Err(ReplayErr::Permanent(write_err)) => {
                handle_permanent_refusal(store, drive, &op, &write_err, &ctx);
                summary.refused += 1;
                // Continue draining unrelated queued ops!
            }
        }
    }

    summary
}

enum Executed {
    CreatedFolder(RemoteItem),
    Moved(RemoteItem),
    Deleted,
}

enum ReplayErr {
    Transient(String),
    Permanent(WriteError),
}

async fn execute_one<R: RemoteDrive>(op: &PendingOp, remote: &mut R) -> Result<Executed, ReplayErr> {
    match op.kind {
        PendingOpKind::CreateFolder => {
            let parent = op.parent_id.as_deref().unwrap_or("");
            let name = op.name.as_deref().unwrap_or("");
            match remote.create_folder(parent, name).await {
                Ok(item) => Ok(Executed::CreatedFolder(item)),
                Err(e) if is_transient_graph_error(&e) => Err(ReplayErr::Transient(e.to_string())),
                Err(e) => Err(ReplayErr::Permanent(e.into())),
            }
        }
        PendingOpKind::Move => {
            let parent = op.parent_id.as_deref().unwrap_or("");
            let name = op.name.as_deref().unwrap_or("");
            match remote
                .move_item(&op.target_id, parent, name, op.expected_version.as_deref())
                .await
            {
                Ok(item) => Ok(Executed::Moved(item)),
                Err(e) if is_transient_graph_error(&e) => Err(ReplayErr::Transient(e.to_string())),
                Err(e) => Err(ReplayErr::Permanent(e.into())),
            }
        }
        PendingOpKind::Delete => {
            if !op.recursive {
                match remote.has_children(&op.target_id).await {
                    Ok(true) => return Err(ReplayErr::Permanent(WriteError::NotEmpty)),
                    Ok(false) => {}
                    Err(GraphError::NotFound) => return Ok(Executed::Deleted),
                    Err(e) if is_transient_graph_error(&e) => return Err(ReplayErr::Transient(e.to_string())),
                    Err(e) => return Err(ReplayErr::Permanent(e.into())),
                }
            }
            match remote.delete(&op.target_id, op.expected_version.as_deref()).await {
                Ok(()) | Err(GraphError::NotFound) => Ok(Executed::Deleted),
                Err(e) if is_transient_graph_error(&e) => Err(ReplayErr::Transient(e.to_string())),
                Err(e) => Err(ReplayErr::Permanent(e.into())),
            }
        }
    }
}

fn handle_permanent_refusal(store: &Store, drive: i64, op: &PendingOp, err: &WriteError, ctx: &ReplayContext<'_>) {
    // Update reactive permission / lock bits in `items` on 403 / 423.
    match err {
        WriteError::AccessDenied(_) => match op.kind {
            PendingOpKind::CreateFolder => {
                if let Some(parent) = op.parent_id.as_deref() {
                    let _ = store.remote_clear_perm_bit(drive, parent, ItemPermissions::ADD);
                }
            }
            PendingOpKind::Delete => {
                let _ = store.remote_clear_perm_bit(drive, &op.target_id, ItemPermissions::DELETE);
            }
            PendingOpKind::Move => {
                let same_parent = store
                    .remote_get(drive, &op.target_id)
                    .ok()
                    .flatten()
                    .is_some_and(|r| r.parent_id.as_deref() == op.parent_id.as_deref());
                if same_parent {
                    let _ = store.remote_clear_perm_bit(drive, &op.target_id, ItemPermissions::EDIT);
                }
            }
        },
        WriteError::Locked(_) => {
            if matches!(op.kind, PendingOpKind::Move | PendingOpKind::Delete) {
                let _ = store.remote_set_perm_bit(drive, &op.target_id, ItemPermissions::CHECKED_OUT_OTHER);
            }
        }
        _ => {}
    }

    let action = op.kind.as_str();
    let what = op
        .name
        .clone()
        .or_else(|| store.path_of(drive, &op.target_id).ok().flatten())
        .unwrap_or_else(|| op.target_id.clone());
    let code = write_code(err);
    let reason = err.to_string();

    if let Some(dir) = ctx.data_dir {
        append_refusal(&dir.join(REFUSALS_FILE), action, &what, code, &reason);
    }
    if let Some(account) = ctx.account {
        let kind = match op.kind {
            PendingOpKind::CreateFolder => bd_activity::Kind::CreateFolder,
            PendingOpKind::Move => bd_activity::Kind::Move,
            PendingOpKind::Delete => bd_activity::Kind::Delete,
        };
        bd_activity::note(account, kind, &what, bd_activity::Outcome::Refused, 0, &reason);
    }

    // Remove the blocked op and any dependent ops (which also marks affected items dirty/touched).
    let _ = store.remove_pending_op_and_dependents(drive, op.seq);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::write::{Guard, WriteScope};
    use async_trait::async_trait;
    use bd_graph::{DeltaSource, MemoryDrive, MEMORY_ROOT_ID as ROOT_ID};
    use bd_model::{AccountKind, DeltaPage};
    use std::path::Path as StdPath;

    async fn setup_world() -> (tempfile::TempDir, Store, i64, MemoryDrive, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("state.db");
        let mut remote = MemoryDrive::new();
        let docs = remote.put_folder(ROOT_ID, "Docs").unwrap();
        let file = remote.put_file(&docs, "report.txt", b"hello").unwrap();

        let mut store = Store::open(&db).unwrap();
        let acc = store
            .upsert_account(AccountKind::Personal, None, "user@example.com")
            .unwrap();
        let drive = store.upsert_drive(acc, "d1").unwrap();
        bd_sync::observe_remote(&mut remote, &mut store, drive, |_| {})
            .await
            .unwrap();
        (dir, store, drive, remote, docs, file)
    }

    #[tokio::test]
    async fn offline_create_move_delete_survives_restart_and_replays_in_causal_order() {
        let (dir, store, drive, mut remote, docs, file) = setup_world().await;
        let db = dir.path().join("state.db");

        // 1. Offline: create folder "Projects", nested folder "2026", move report.txt into "2026".
        let guard = Guard {
            store: &store,
            drive,
            scope: WriteScope::All,
        };
        let p1 = guard
            .check(Op::CreateFolder {
                parent: ROOT_ID.into(),
                name: "Projects".into(),
            })
            .unwrap();
        let projects = enqueue_structural(&store, drive, &p1).unwrap().unwrap();
        assert!(is_provisional_id(&projects.id));

        // Guard::check rejects duplicate name and cycle against the effective tree state immediately!
        assert!(matches!(
            guard.check(Op::CreateFolder {
                parent: ROOT_ID.into(),
                name: "projects".into(),
            }),
            Err(WriteError::NameTaken)
        ));

        let p2 = guard
            .check(Op::CreateFolder {
                parent: projects.id.clone(),
                name: "2026".into(),
            })
            .unwrap();
        let nested = enqueue_structural(&store, drive, &p2).unwrap().unwrap();
        assert!(is_provisional_id(&nested.id));

        // Cycle check must reject moving Projects into its own offline-created child 2026.
        assert!(matches!(
            guard.check(Op::Move {
                id: projects.id.clone(),
                parent: nested.id.clone(),
                name: "Projects".into(),
                base: None,
            }),
            Err(WriteError::Cycle)
        ));

        let p3 = guard
            .check(Op::Move {
                id: file.clone(),
                parent: nested.id.clone(),
                name: "q1.txt".into(),
                base: None,
            })
            .unwrap();
        enqueue_structural(&store, drive, &p3).unwrap();

        let p4 = guard
            .check(Op::Delete {
                id: docs.clone(),
                base: None,
                recursive: true,
            })
            .unwrap();
        enqueue_structural(&store, drive, &p4).unwrap();

        // Simulate restart by closing and reopening state.db.
        drop(store);
        let reopened = Store::open(&db).unwrap();
        assert_eq!(reopened.pending_ops(drive).unwrap().len(), 4);

        let summary = replay_due(
            &reopened,
            drive,
            &mut remote,
            ReplayContext {
                data_dir: Some(dir.path()),
                account: None,
            },
        )
        .await;
        assert_eq!(summary.replayed, 4);
        assert_eq!(summary.remapped, 2);
        assert_eq!(summary.refused, 0);
        assert!(reopened.pending_ops(drive).unwrap().is_empty());

        // Verify OneDrive remote state matches user intent.
        let snap = remote.snapshot();
        assert_eq!(
            snap.get("Projects/2026/q1.txt").and_then(|v| v.as_deref()),
            Some(&b"hello"[..])
        );
        assert!(!snap.contains_key("Docs/report.txt"));
        assert!(!snap.contains_key("Docs"));
    }

    #[tokio::test]
    async fn delete_not_found_is_treated_as_satisfied() {
        let (_dir, store, drive, mut remote, _docs, file) = setup_world().await;
        // Delete remotely before our offline delete replays.
        remote.delete(&file, None).await.unwrap();

        let guard = Guard {
            store: &store,
            drive,
            scope: WriteScope::All,
        };
        let plan = guard
            .check(Op::Delete {
                id: file.clone(),
                base: None,
                recursive: true,
            })
            .unwrap();
        enqueue_structural(&store, drive, &plan).unwrap();

        let summary = replay_due(
            &store,
            drive,
            &mut remote,
            ReplayContext {
                data_dir: None,
                account: None,
            },
        )
        .await;
        assert_eq!(summary.replayed, 1);
        assert_eq!(summary.refused, 0);
        assert!(store.pending_ops(drive).unwrap().is_empty());
        assert!(store.remote_get(drive, &file).unwrap().unwrap().deleted);
    }

    struct FaultyDrive {
        inner: MemoryDrive,
        fail_transient: bool,
        fail_403_target: Option<String>,
        fail_409_name: Option<String>,
        fail_412_target: Option<String>,
    }

    #[async_trait]
    impl DeltaSource for FaultyDrive {
        async fn delta_page(&mut self, link: Option<&str>) -> bd_graph::Result<DeltaPage> {
            self.inner.delta_page(link).await
        }
    }

    #[async_trait]
    impl RemoteDrive for FaultyDrive {
        async fn get_item(&mut self, id: &str) -> bd_graph::Result<RemoteItem> {
            self.inner.get_item(id).await
        }
        async fn download(
            &mut self,
            id: &str,
            dest: &StdPath,
            expected: &bd_graph::DownloadExpectation,
        ) -> bd_graph::Result<bd_graph::DownloadReceipt> {
            self.inner.download(id, dest, expected).await
        }
        async fn upload_new(&mut self, parent: &str, name: &str, src: &StdPath) -> bd_graph::Result<RemoteItem> {
            self.inner.upload_new(parent, name, src).await
        }
        async fn upload_replace(&mut self, id: &str, if_match: &str, src: &StdPath) -> bd_graph::Result<RemoteItem> {
            self.inner.upload_replace(id, if_match, src).await
        }
        async fn create_folder(&mut self, parent: &str, name: &str) -> bd_graph::Result<RemoteItem> {
            if self.fail_transient {
                return Err(GraphError::Status {
                    status: 503,
                    body: "offline".into(),
                });
            }
            if self.fail_409_name.as_deref() == Some(name) {
                return Err(GraphError::NameConflict);
            }
            self.inner.create_folder(parent, name).await
        }
        async fn move_item(
            &mut self,
            id: &str,
            new_parent: &str,
            new_name: &str,
            if_match: Option<&str>,
        ) -> bd_graph::Result<RemoteItem> {
            if self.fail_transient {
                return Err(GraphError::Status {
                    status: 503,
                    body: "offline".into(),
                });
            }
            if self.fail_403_target.as_deref() == Some(id) {
                return Err(GraphError::AccessDenied("forbidden".into()));
            }
            self.inner.move_item(id, new_parent, new_name, if_match).await
        }
        async fn delete(&mut self, id: &str, if_match: Option<&str>) -> bd_graph::Result<()> {
            if self.fail_transient {
                return Err(GraphError::Status {
                    status: 503,
                    body: "offline".into(),
                });
            }
            if self.fail_412_target.as_deref() == Some(id) {
                return Err(GraphError::PreconditionFailed);
            }
            self.inner.delete(id, if_match).await
        }
        async fn has_children(&mut self, id: &str) -> bd_graph::Result<bool> {
            self.inner.has_children(id).await
        }
    }

    #[tokio::test]
    async fn transient_retries_never_abandon_after_five_attempts() {
        let (_dir, store, drive, remote, _docs, file) = setup_world().await;
        store.enqueue_delete(drive, &file, None, true, None).unwrap();

        let mut faulty = FaultyDrive {
            inner: remote,
            fail_transient: true,
            fail_403_target: None,
            fail_409_name: None,
            fail_412_target: None,
        };

        let mut now = 1_000_000i64;
        for attempt in 1..=7 {
            let s = replay_due_at(
                &store,
                drive,
                &mut faulty,
                ReplayContext {
                    data_dir: None,
                    account: None,
                },
                now,
            )
            .await;
            assert_eq!(s.deferred, 1);
            assert_eq!(s.refused, 0);
            let ops = store.pending_ops(drive).unwrap();
            assert_eq!(ops.len(), 1, "must not abandon delete on attempt {attempt}");
            assert_eq!(ops[0].retry_count, attempt);
            assert!(ops[0].next_retry_at > now);
            assert!(ops[0].next_retry_at - now <= MAX_BACKOFF_SECS);
            now = ops[0].next_retry_at;
        }

        // Back online: delete succeeds on attempt 8.
        faulty.fail_transient = false;
        let s = replay_due_at(
            &store,
            drive,
            &mut faulty,
            ReplayContext {
                data_dir: None,
                account: None,
            },
            now,
        )
        .await;
        assert_eq!(s.replayed, 1);
        assert!(store.pending_ops(drive).unwrap().is_empty());
    }

    #[tokio::test]
    async fn permanent_4xx_refusals_clear_blocked_op_log_refusal_and_continue_unrelated_ops() {
        let (dir, store, drive, mut remote, docs, file) = setup_world().await;
        let other = remote.put_file(&docs, "keep.txt", b"ok").unwrap();
        store
            .remote_record_write(
                drive,
                &RemoteItem {
                    id: other.clone(),
                    parent_id: Some(docs.clone()),
                    name: "keep.txt".into(),
                    is_folder: false,
                    size: 2,
                    etag: Some("e-keep".into()),
                    ctag: None,
                    quick_xor_hash: None,
                    modified: None,
                    package: false,
                    shared: false,
                    checked_out_by: None,
                    remote_drive_id: None,
                    remote_item_id: None,
                },
            )
            .unwrap();

        // Queue:
        // 1. create_folder "ConflictDir" -> will fail with 409 NameConflict (and its dependent move must also be dropped)
        // 2. move `file` -> will fail with 403 AccessDenied
        // 3. delete `other` -> unrelated op, MUST still succeed!
        let c = store
            .enqueue_create_folder(drive, ROOT_ID, "ConflictDir", None)
            .unwrap();
        store
            .enqueue_move(drive, &file, &c.target_id, "dep.txt", Some(c.seq))
            .unwrap();
        store.enqueue_move(drive, &file, &docs, "forbidden.txt", None).unwrap();
        store.enqueue_delete(drive, &other, None, true, None).unwrap();

        let mut faulty = FaultyDrive {
            inner: remote,
            fail_transient: false,
            fail_403_target: Some(file.clone()),
            fail_409_name: Some("ConflictDir".into()),
            fail_412_target: None,
        };

        let summary = replay_due(
            &store,
            drive,
            &mut faulty,
            ReplayContext {
                data_dir: Some(dir.path()),
                account: None,
            },
        )
        .await;
        assert_eq!(summary.refused, 2, "409 create_folder + 403 move refused");
        assert_eq!(summary.replayed, 1, "unrelated delete still succeeded");
        assert!(store.pending_ops(drive).unwrap().is_empty());
        assert!(store.remote_get(drive, &other).unwrap().unwrap().deleted);

        // Refusals file must record both permanent failures.
        let refusals = std::fs::read_to_string(dir.path().join(REFUSALS_FILE)).unwrap();
        assert!(refusals.contains("name_taken"));
        assert!(refusals.contains("access_denied"));
    }

    #[tokio::test]
    async fn cross_process_lock_skips_concurrent_replay() {
        let (dir, store, drive, mut remote, _docs, file) = setup_world().await;
        store.enqueue_delete(drive, &file, None, true, None).unwrap();

        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.path().join("outbox.lock"))
            .unwrap();
        lock_file.lock().unwrap();

        let summary = replay_due(
            &store,
            drive,
            &mut remote,
            ReplayContext {
                data_dir: Some(dir.path()),
                account: None,
            },
        )
        .await;
        assert!(summary.skipped_locked);
        assert_eq!(summary.replayed, 0);
        assert_eq!(store.pending_ops(drive).unwrap().len(), 1);
        drop(lock_file);
    }
}
