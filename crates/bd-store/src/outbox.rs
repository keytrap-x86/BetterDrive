//! Durable SQLite offline outbox (`pending_ops`) for structural mutations
//! (`create_folder`, `move`, `delete`) and optimistic overlay helpers.

use std::collections::{HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use bd_model::{ItemPermissions, RemoteItem};
use rusqlite::{params, OptionalExtension, Row};

use crate::{RemoteRow, Result, Store};

/// Deterministic prefix for provisional IDs assigned to offline `create_folder` ops.
pub const PROVISIONAL_PREFIX: &str = "local:";

/// Returns `true` if `id` is a provisional offline folder ID (`local:<seq>`).
pub fn is_provisional_id(id: &str) -> bool {
    id.starts_with(PROVISIONAL_PREFIX)
}

/// Parses the sequence number from a provisional ID (`local:<seq>`).
pub fn provisional_seq(id: &str) -> Option<i64> {
    id.strip_prefix(PROVISIONAL_PREFIX)?.parse::<i64>().ok()
}

pub(crate) const SCHEMA_V15: &str = r#"
-- Durable offline outbox for structural mutations (create_folder, move, delete)
-- and provisional-to-remote ID remappings for offline-created folders.
CREATE TABLE pending_ops (
    seq               INTEGER PRIMARY KEY AUTOINCREMENT,
    drive_id          INTEGER NOT NULL REFERENCES drives(drive_id) ON DELETE CASCADE,
    kind              TEXT NOT NULL CHECK (kind IN ('create_folder', 'move', 'delete')),
    target_id         TEXT NOT NULL,
    parent_id         TEXT,
    name              TEXT,
    expected_version  TEXT,
    dep_seq           INTEGER,
    recursive         INTEGER NOT NULL DEFAULT 1,
    retry_count       INTEGER NOT NULL DEFAULT 0,
    next_retry_at     INTEGER NOT NULL DEFAULT 0,
    last_error        TEXT,
    change_seq        INTEGER NOT NULL DEFAULT 0,
    created_at        INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX pending_ops_drive_seq ON pending_ops (drive_id, seq);
CREATE INDEX pending_ops_target ON pending_ops (drive_id, target_id);
CREATE INDEX pending_ops_change_seq ON pending_ops (drive_id, change_seq);

CREATE TABLE pending_id_remaps (
    drive_id    INTEGER NOT NULL REFERENCES drives(drive_id) ON DELETE CASCADE,
    local_id    TEXT NOT NULL,
    remote_id   TEXT NOT NULL,
    change_seq  INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (drive_id, local_id)
);
CREATE INDEX pending_id_remaps_seq ON pending_id_remaps (drive_id, change_seq);
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOpKind {
    CreateFolder,
    Move,
    Delete,
}

impl PendingOpKind {
    pub fn as_str(self) -> &'static str {
        match self {
            PendingOpKind::CreateFolder => "create_folder",
            PendingOpKind::Move => "move",
            PendingOpKind::Delete => "delete",
        }
    }

    fn from_str(s: &str) -> rusqlite::Result<Self> {
        match s {
            "create_folder" => Ok(PendingOpKind::CreateFolder),
            "move" => Ok(PendingOpKind::Move),
            "delete" => Ok(PendingOpKind::Delete),
            other => Err(rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                format!("unknown pending_op kind: {other}").into(),
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingOp {
    pub seq: i64,
    pub drive_id: i64,
    pub kind: PendingOpKind,
    pub target_id: String,
    pub parent_id: Option<String>,
    pub name: Option<String>,
    pub expected_version: Option<String>,
    pub dep_seq: Option<i64>,
    pub recursive: bool,
    pub retry_count: u32,
    pub next_retry_at: i64,
    pub last_error: Option<String>,
    pub change_seq: i64,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdRemap {
    pub local_id: String,
    pub remote_id: String,
    pub change_seq: i64,
}

fn pending_op_row(r: &Row<'_>) -> rusqlite::Result<PendingOp> {
    let kind_str: String = r.get(2)?;
    Ok(PendingOp {
        seq: r.get(0)?,
        drive_id: r.get(1)?,
        kind: PendingOpKind::from_str(&kind_str)?,
        target_id: r.get(3)?,
        parent_id: r.get(4)?,
        name: r.get(5)?,
        expected_version: r.get(6)?,
        dep_seq: r.get(7)?,
        recursive: r.get(8)?,
        retry_count: r.get::<_, i64>(9)?.max(0) as u32,
        next_retry_at: r.get(10)?,
        last_error: r.get(11)?,
        change_seq: r.get(12)?,
        created_at: r.get(13)?,
    })
}

const PENDING_COLS: &str = "seq, drive_id, kind, target_id, parent_id, name, expected_version, dep_seq, recursive, retry_count, next_retry_at, last_error, change_seq, created_at";

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Optimistic projection of active `pending_ops` on top of `items` for a single drive.
#[derive(Debug, Default, Clone)]
pub struct PendingOverlay {
    /// Synthetic rows for offline-created folders (`local:<seq>` -> `RemoteRow`),
    /// already incorporating any subsequent offline renames/moves.
    pub created: HashMap<String, RemoteRow>,
    /// Final `(parent_id, name)` for existing remote items with queued moves.
    pub moved: HashMap<String, (String, String)>,
    /// Explicitly deleted IDs (either remote or provisional).
    pub deleted: HashSet<String>,
    /// Ordered list of active ops (oldest first).
    pub ops: Vec<PendingOp>,
}

impl PendingOverlay {
    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    /// True if `id` is explicitly deleted in the overlay.
    pub fn is_explicitly_deleted(&self, id: &str) -> bool {
        self.deleted.contains(id)
    }

    /// Applies move/delete overrides to a base `RemoteRow`.
    pub fn apply_to_row(&self, mut row: RemoteRow) -> RemoteRow {
        if self.deleted.contains(&row.id) {
            row.deleted = true;
            return row;
        }
        if let Some((parent, name)) = self.moved.get(&row.id) {
            row.parent_id = Some(parent.clone());
            row.name = name.clone();
            row.deleted = false;
        }
        row
    }
}

impl Store {
    /// Returns `true` if the drive has at least one active row in `pending_ops`.
    pub fn has_pending_ops(&self, drive: i64) -> Result<bool> {
        let mut st = self
            .conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM pending_ops WHERE drive_id = ?1)")?;
        Ok(st.query_row([drive], |r| r.get(0))?)
    }

    /// Lists all active `pending_ops` for `drive`, oldest first (`seq ASC`).
    pub fn pending_ops(&self, drive: i64) -> Result<Vec<PendingOp>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {PENDING_COLS} FROM pending_ops WHERE drive_id = ?1 ORDER BY seq ASC"
        ))?;
        let rows = st.query_map([drive], pending_op_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Lists active `pending_ops` for `drive` with `change_seq > anchor`, ordered by `change_seq ASC`.
    pub fn pending_ops_since(&self, drive: i64, anchor: i64) -> Result<Vec<PendingOp>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {PENDING_COLS} FROM pending_ops WHERE drive_id = ?1 AND change_seq > ?2 ORDER BY change_seq ASC"
        ))?;
        let rows = st.query_map(params![drive, anchor], pending_op_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Lists provisional-to-remote ID remappings recorded after `anchor`, ordered by `change_seq ASC`.
    pub fn pending_id_remaps_since(&self, drive: i64, anchor: i64) -> Result<Vec<IdRemap>> {
        let mut st = self.conn.prepare_cached(
            "SELECT local_id, remote_id, change_seq FROM pending_id_remaps
             WHERE drive_id = ?1 AND change_seq > ?2 ORDER BY change_seq ASC",
        )?;
        let rows = st.query_map(params![drive, anchor], |r| {
            Ok(IdRemap {
                local_id: r.get(0)?,
                remote_id: r.get(1)?,
                change_seq: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Resolves a provisional ID (`local:<seq>`) to its real OneDrive item ID if it has
    /// already been replayed and remapped; otherwise returns `id` unchanged.
    pub fn resolve_id(&self, drive: i64, id: &str) -> Result<String> {
        if !is_provisional_id(id) {
            return Ok(id.to_owned());
        }
        let mapped: Option<String> = self
            .conn
            .prepare_cached("SELECT remote_id FROM pending_id_remaps WHERE drive_id = ?1 AND local_id = ?2")?
            .query_row(params![drive, id], |r| r.get(0))
            .optional()?;
        Ok(mapped.unwrap_or_else(|| id.to_owned()))
    }

    /// Returns the most recent pending `seq` targeting `id` (if any), for causal dependency chaining.
    pub fn latest_pending_seq_for(&self, drive: i64, id: &str) -> Result<Option<i64>> {
        let resolved = self.resolve_id(drive, id)?;
        let mut st = self.conn.prepare_cached(
            "SELECT MAX(seq) FROM pending_ops WHERE drive_id = ?1 AND target_id = ?2",
        )?;
        Ok(st.query_row(params![drive, resolved], |r| r.get(0))?)
    }

    /// Enqueues an offline `create_folder` mutation and assigns it a deterministic provisional ID `local:<seq>`.
    pub fn enqueue_create_folder(
        &self,
        drive: i64,
        parent_id: &str,
        name: &str,
        dep_seq: Option<i64>,
    ) -> Result<PendingOp> {
        let now = now_unix_secs();
        let parent_resolved = self.resolve_id(drive, parent_id)?;
        self.immediate_tx(|conn| {
            let change_seq: i64 = conn.query_row(
                "UPDATE drives SET change_seq = change_seq + 1 WHERE drive_id = ?1 RETURNING change_seq",
                [drive],
                |r| r.get(0),
            )?;
            let seq: i64 = conn.query_row(
                "INSERT INTO pending_ops (drive_id, kind, target_id, parent_id, name, dep_seq, recursive, change_seq, created_at)
                 VALUES (?1, 'create_folder', '', ?2, ?3, ?4, 1, ?5, ?6)
                 RETURNING seq",
                params![drive, parent_resolved, name, dep_seq, change_seq, now],
                |r| r.get(0),
            )?;
            let target_id = format!("{PROVISIONAL_PREFIX}{seq}");
            conn.execute(
                "UPDATE pending_ops SET target_id = ?2 WHERE seq = ?1",
                params![seq, target_id],
            )?;
            Ok(PendingOp {
                seq,
                drive_id: drive,
                kind: PendingOpKind::CreateFolder,
                target_id,
                parent_id: Some(parent_resolved),
                name: Some(name.to_owned()),
                expected_version: None,
                dep_seq,
                recursive: true,
                retry_count: 0,
                next_retry_at: 0,
                last_error: None,
                change_seq,
                created_at: now,
            })
        })
    }

    /// Enqueues an offline `move` / rename mutation.
    pub fn enqueue_move(
        &self,
        drive: i64,
        target_id: &str,
        parent_id: &str,
        name: &str,
        dep_seq: Option<i64>,
    ) -> Result<PendingOp> {
        let now = now_unix_secs();
        let target_resolved = self.resolve_id(drive, target_id)?;
        let parent_resolved = self.resolve_id(drive, parent_id)?;
        self.immediate_tx(|conn| {
            let change_seq: i64 = conn.query_row(
                "UPDATE drives SET change_seq = change_seq + 1 WHERE drive_id = ?1 RETURNING change_seq",
                [drive],
                |r| r.get(0),
            )?;
            let seq: i64 = conn.query_row(
                "INSERT INTO pending_ops (drive_id, kind, target_id, parent_id, name, dep_seq, recursive, change_seq, created_at)
                 VALUES (?1, 'move', ?2, ?3, ?4, ?5, 1, ?6, ?7)
                 RETURNING seq",
                params![drive, target_resolved, parent_resolved, name, dep_seq, change_seq, now],
                |r| r.get(0),
            )?;
            Ok(PendingOp {
                seq,
                drive_id: drive,
                kind: PendingOpKind::Move,
                target_id: target_resolved,
                parent_id: Some(parent_resolved),
                name: Some(name.to_owned()),
                expected_version: None,
                dep_seq,
                recursive: true,
                retry_count: 0,
                next_retry_at: 0,
                last_error: None,
                change_seq,
                created_at: now,
            })
        })
    }

    /// Enqueues an offline `delete` mutation.
    pub fn enqueue_delete(
        &self,
        drive: i64,
        target_id: &str,
        expected_version: Option<&str>,
        recursive: bool,
        dep_seq: Option<i64>,
    ) -> Result<PendingOp> {
        let now = now_unix_secs();
        let target_resolved = self.resolve_id(drive, target_id)?;
        self.immediate_tx(|conn| {
            let change_seq: i64 = conn.query_row(
                "UPDATE drives SET change_seq = change_seq + 1 WHERE drive_id = ?1 RETURNING change_seq",
                [drive],
                |r| r.get(0),
            )?;
            let seq: i64 = conn.query_row(
                "INSERT INTO pending_ops (drive_id, kind, target_id, expected_version, dep_seq, recursive, change_seq, created_at)
                 VALUES (?1, 'delete', ?2, ?3, ?4, ?5, ?6, ?7)
                 RETURNING seq",
                params![
                    drive,
                    target_resolved,
                    expected_version,
                    dep_seq,
                    recursive,
                    change_seq,
                    now
                ],
                |r| r.get(0),
            )?;
            Ok(PendingOp {
                seq,
                drive_id: drive,
                kind: PendingOpKind::Delete,
                target_id: target_resolved,
                parent_id: None,
                name: None,
                expected_version: expected_version.map(str::to_owned),
                dep_seq,
                recursive,
                retry_count: 0,
                next_retry_at: 0,
                last_error: None,
                change_seq,
                created_at: now,
            })
        })
    }

    /// Atomically records a replayed `create_folder`: writes the real `RemoteItem`,
    /// remaps all remaining `pending_ops` references from `provisional_id` to `real.id`,
    /// records the remap in `pending_id_remaps`, and deletes `seq`.
    pub fn complete_pending_create_folder(
        &self,
        drive: i64,
        seq: i64,
        provisional_id: &str,
        real: &RemoteItem,
    ) -> Result<()> {
        self.immediate_tx(|conn| {
            self.remote_record_write(drive, real)?;
            let remap_seq: i64 = conn.query_row(
                "UPDATE drives SET change_seq = change_seq + 1 WHERE drive_id = ?1 RETURNING change_seq",
                [drive],
                |r| r.get(0),
            )?;
            conn.execute(
                "INSERT INTO pending_id_remaps (drive_id, local_id, remote_id, change_seq)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (drive_id, local_id) DO UPDATE SET remote_id = excluded.remote_id, change_seq = excluded.change_seq",
                params![drive, provisional_id, real.id, remap_seq],
            )?;
            conn.execute(
                "UPDATE pending_ops SET target_id = ?3 WHERE drive_id = ?1 AND target_id = ?2 AND seq <> ?4",
                params![drive, provisional_id, real.id, seq],
            )?;
            conn.execute(
                "UPDATE pending_ops SET parent_id = ?3 WHERE drive_id = ?1 AND parent_id = ?2",
                params![drive, provisional_id, real.id],
            )?;
            conn.execute(
                "UPDATE pending_ops SET dep_seq = NULL WHERE drive_id = ?1 AND dep_seq = ?2",
                params![drive, seq],
            )?;
            conn.execute("DELETE FROM pending_ops WHERE seq = ?1", [seq])?;
            Ok(())
        })
    }

    /// Atomically records a replayed `move`: updates `items` and deletes `seq`.
    pub fn complete_pending_move(&self, drive: i64, seq: i64, real: &RemoteItem) -> Result<()> {
        self.immediate_tx(|conn| {
            self.remote_record_write(drive, real)?;
            conn.execute(
                "UPDATE pending_ops SET dep_seq = NULL WHERE drive_id = ?1 AND dep_seq = ?2",
                params![drive, seq],
            )?;
            conn.execute("DELETE FROM pending_ops WHERE seq = ?1", [seq])?;
            Ok(())
        })
    }

    /// Atomically records a replayed `delete`: marks the item (and descendants) deleted and removes `seq`.
    pub fn complete_pending_delete(&self, drive: i64, seq: i64, target_id: &str) -> Result<()> {
        self.immediate_tx(|conn| {
            self.remote_record_delete(drive, target_id)?;
            conn.execute(
                "UPDATE pending_ops SET dep_seq = NULL WHERE drive_id = ?1 AND dep_seq = ?2",
                params![drive, seq],
            )?;
            conn.execute("DELETE FROM pending_ops WHERE seq = ?1", [seq])?;
            Ok(())
        })
    }

    /// Updates retry metadata after a transient replay failure.
    pub fn record_pending_retry(
        &self,
        seq: i64,
        retry_count: u32,
        next_retry_at: i64,
        last_error: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE pending_ops SET retry_count = ?2, next_retry_at = ?3, last_error = ?4 WHERE seq = ?1",
            params![seq, retry_count as i64, next_retry_at, last_error],
        )?;
        Ok(())
    }

    /// Removes a permanently refused op and any queued ops that transitively depend on it
    /// (for example, child creates/moves referencing a failed provisional folder).
    /// Bumps `change_seq` and `dirty = 1` on affected remote items so the next refresh restores server truth.
    pub fn remove_pending_op_and_dependents(&self, drive: i64, seq: i64) -> Result<Vec<PendingOp>> {
        let all = self.pending_ops(drive)?;
        let Some(root_op) = all.iter().find(|o| o.seq == seq) else {
            return Ok(Vec::new());
        };
        let mut to_remove_seqs: HashSet<i64> = HashSet::new();
        let mut dead_provisional: HashSet<String> = HashSet::new();
        to_remove_seqs.insert(root_op.seq);
        if root_op.kind == PendingOpKind::CreateFolder && is_provisional_id(&root_op.target_id) {
            dead_provisional.insert(root_op.target_id.clone());
        }
        loop {
            let before = to_remove_seqs.len();
            for op in &all {
                if to_remove_seqs.contains(&op.seq) {
                    continue;
                }
                let dep_dead = op.dep_seq.is_some_and(|d| to_remove_seqs.contains(&d));
                let target_dead = dead_provisional.contains(&op.target_id);
                let parent_dead = op
                    .parent_id
                    .as_deref()
                    .is_some_and(|p| dead_provisional.contains(p));
                if dep_dead || target_dead || parent_dead {
                    to_remove_seqs.insert(op.seq);
                    if op.kind == PendingOpKind::CreateFolder && is_provisional_id(&op.target_id) {
                        dead_provisional.insert(op.target_id.clone());
                    }
                }
            }
            if to_remove_seqs.len() == before {
                break;
            }
        }
        let removed: Vec<PendingOp> = all
            .into_iter()
            .filter(|o| to_remove_seqs.contains(&o.seq))
            .collect();
        self.immediate_tx(|conn| {
            let mut change_seq: i64 =
                conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| r.get(0))?;
            for op in &removed {
                conn.execute("DELETE FROM pending_ops WHERE seq = ?1", [op.seq])?;
                if !is_provisional_id(&op.target_id) {
                    change_seq += 1;
                    conn.execute(
                        "UPDATE items SET dirty = 1, change_seq = ?3 WHERE drive_id = ?1 AND remote_id = ?2",
                        params![drive, op.target_id, change_seq],
                    )?;
                } else if op.kind == PendingOpKind::CreateFolder {
                    // Emit a deletion for the abandoned provisional ID so File Provider drops it.
                    change_seq += 1;
                    conn.execute(
                        "INSERT INTO pending_id_remaps (drive_id, local_id, remote_id, change_seq)
                         VALUES (?1, ?2, '', ?3)
                         ON CONFLICT (drive_id, local_id) DO UPDATE SET remote_id = '', change_seq = excluded.change_seq",
                        params![drive, op.target_id, change_seq],
                    )?;
                }
            }
            conn.execute(
                "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                params![drive, change_seq],
            )?;
            Ok(())
        })?;
        Ok(removed)
    }

    /// Touches a single item in `items` (`dirty = 1` and bumped `change_seq`) so the next
    /// refresh reconciles it cleanly.
    pub fn remote_touch_item(&self, drive: i64, id: &str) -> Result<bool> {
        self.immediate_tx(|conn| {
            let seq: i64 = conn.query_row(
                "UPDATE drives SET change_seq = change_seq + 1 WHERE drive_id = ?1 RETURNING change_seq",
                [drive],
                |r| r.get(0),
            )?;
            let n = conn.execute(
                "UPDATE items SET dirty = 1, change_seq = ?3 WHERE drive_id = ?1 AND remote_id = ?2",
                params![drive, id, seq],
            )?;
            Ok(n > 0)
        })
    }

    /// Collapses redundant bottom-up child deletes under an ancestor recursive folder delete,
    /// and cancels `create_folder` + `delete` pairs for uncreated provisional folders when no
    /// existing remote items were moved into them.
    pub fn coalesce_pending_deletes(&self, drive: i64) -> Result<usize> {
        let ops = self.pending_ops(drive)?;
        if ops.is_empty() {
            return Ok(0);
        }
        // Build parent map before deletes so we can detect ancestor-descendant delete pairs.
        let mut parent_of: HashMap<String, Option<String>> = HashMap::new();
        for op in &ops {
            match op.kind {
                PendingOpKind::CreateFolder => {
                    parent_of.insert(op.target_id.clone(), op.parent_id.clone());
                }
                PendingOpKind::Move => {
                    parent_of.insert(op.target_id.clone(), op.parent_id.clone());
                }
                PendingOpKind::Delete => {}
            }
        }
        let recursive_deleted: HashSet<String> = ops
            .iter()
            .filter(|o| o.kind == PendingOpKind::Delete && o.recursive)
            .map(|o| o.target_id.clone())
            .collect();

        let mut drop_seqs: HashSet<i64> = HashSet::new();

        // 1. Drop child deletes whose ancestor folder is also recursively deleted.
        for op in &ops {
            if op.kind != PendingOpKind::Delete {
                continue;
            }
            let mut cur = op.target_id.clone();
            let mut has_deleted_ancestor = false;
            for _ in 0..4096 {
                let p = if let Some(over) = parent_of.get(&cur) {
                    over.clone()
                } else {
                    self.remote_get(drive, &cur)?.and_then(|r| r.parent_id)
                };
                let Some(parent_id) = p else { break };
                if recursive_deleted.contains(&parent_id) {
                    has_deleted_ancestor = true;
                    break;
                }
                cur = parent_id;
            }
            if has_deleted_ancestor {
                drop_seqs.insert(op.seq);
            }
        }

        // 2. Cancel uncreated provisional folder `create_folder` + `delete` if no remote item
        // was moved into that provisional folder (or its provisional subtree).
        let remote_moved_parents: HashSet<String> = ops
            .iter()
            .filter(|o| o.kind == PendingOpKind::Move && !is_provisional_id(&o.target_id))
            .filter_map(|o| o.parent_id.clone())
            .collect();
        for op in &ops {
            if op.kind == PendingOpKind::Delete && is_provisional_id(&op.target_id) && !drop_seqs.contains(&op.seq) {
                // Check if any remote item was moved into this provisional folder or any descendant.
                let mut subtree: HashSet<String> = HashSet::new();
                subtree.insert(op.target_id.clone());
                loop {
                    let before = subtree.len();
                    for other in &ops {
                        if other.kind == PendingOpKind::CreateFolder
                            && other.parent_id.as_deref().is_some_and(|p| subtree.contains(p))
                        {
                            subtree.insert(other.target_id.clone());
                        }
                    }
                    if subtree.len() == before {
                        break;
                    }
                }
                let has_remote_move_inside = subtree.iter().any(|id| remote_moved_parents.contains(id));
                if !has_remote_move_inside {
                    for other in &ops {
                        if subtree.contains(&other.target_id) {
                            drop_seqs.insert(other.seq);
                        }
                    }
                }
            }
        }

        if drop_seqs.is_empty() {
            return Ok(0);
        }
        let count = drop_seqs.len();
        self.immediate_tx(|conn| {
            for seq in &drop_seqs {
                conn.execute(
                    "UPDATE pending_ops SET dep_seq = NULL WHERE drive_id = ?1 AND dep_seq = ?2",
                    params![drive, seq],
                )?;
                conn.execute("DELETE FROM pending_ops WHERE seq = ?1", [seq])?;
            }
            Ok(())
        })?;
        Ok(count)
    }

    /// Builds the optimistic overlay for `drive` from its active `pending_ops`.
    pub fn pending_overlay(&self, drive: i64) -> Result<PendingOverlay> {
        let ops = self.pending_ops(drive)?;
        if ops.is_empty() {
            return Ok(PendingOverlay::default());
        }
        let mut overlay = PendingOverlay {
            created: HashMap::new(),
            moved: HashMap::new(),
            deleted: HashSet::new(),
            ops: ops.clone(),
        };
        for op in &ops {
            match op.kind {
                PendingOpKind::CreateFolder => {
                    let parent_id = op.parent_id.clone();
                    let name = op.name.clone().unwrap_or_default();
                    let parent_perms = parent_id
                        .as_deref()
                        .and_then(|pid| {
                            overlay
                                .created
                                .get(pid)
                                .map(|r| r.perms)
                                .or_else(|| self.remote_get(drive, pid).ok().flatten().map(|r| r.perms))
                        })
                        .unwrap_or(ItemPermissions::FULL)
                        .without(ItemPermissions::CHECKED_OUT_OTHER);
                    let row = RemoteRow {
                        // Negative synthetic local_id so it never collides with positive SQLite rowids.
                        local_id: -op.seq,
                        id: op.target_id.clone(),
                        parent_id,
                        name,
                        is_folder: true,
                        size: 0,
                        hash: None,
                        etag: Some(format!("local-etag-{}", op.seq)),
                        deleted: false,
                        package: false,
                        modified: None,
                        read_only: parent_perms.is_read_only(true),
                        shared: false,
                        perms: parent_perms,
                        checked_out_by: None,
                        remote_drive_id: None,
                        remote_item_id: None,
                        mount_id: None,
                    };
                    overlay.deleted.remove(&op.target_id);
                    overlay.created.insert(op.target_id.clone(), row);
                }
                PendingOpKind::Move => {
                    let parent = op.parent_id.clone().unwrap_or_default();
                    let name = op.name.clone().unwrap_or_default();
                    if let Some(created) = overlay.created.get_mut(&op.target_id) {
                        created.parent_id = Some(parent);
                        created.name = name;
                    } else {
                        overlay.moved.insert(op.target_id.clone(), (parent, name));
                    }
                    overlay.deleted.remove(&op.target_id);
                }
                PendingOpKind::Delete => {
                    overlay.created.remove(&op.target_id);
                    overlay.moved.remove(&op.target_id);
                    overlay.deleted.insert(op.target_id.clone());
                }
            }
        }
        Ok(overlay)
    }

    /// Effective `RemoteRow` for `id`, applying `pending_ops` overlay and `pending_id_remaps`.
    pub fn effective_get(&self, drive: i64, id: &str) -> Result<Option<RemoteRow>> {
        let resolved = self.resolve_id(drive, id)?;
        if !self.has_pending_ops(drive)? {
            return self.remote_get(drive, &resolved);
        }
        let overlay = self.pending_overlay(drive)?;
        self.effective_get_with_overlay(drive, &resolved, &overlay)
    }

    /// Effective `RemoteRow` using a pre-loaded `PendingOverlay` (avoids repeated overlay builds).
    pub fn effective_get_with_overlay(
        &self,
        drive: i64,
        id: &str,
        overlay: &PendingOverlay,
    ) -> Result<Option<RemoteRow>> {
        if overlay.is_explicitly_deleted(id) {
            return Ok(None);
        }
        let base = if let Some(created) = overlay.created.get(id) {
            created.clone()
        } else {
            let Some(row) = self.remote_get(drive, id)? else {
                return Ok(None);
            };
            if row.deleted {
                return Ok(Some(row));
            }
            overlay.apply_to_row(row)
        };
        if base.deleted {
            return Ok(Some(base));
        }
        // Check if any ancestor in the effective parent chain is deleted.
        let mut cur = base.parent_id.clone();
        for _ in 0..4096 {
            let Some(pid) = cur else { break };
            if overlay.is_explicitly_deleted(&pid) {
                let mut deleted = base;
                deleted.deleted = true;
                return Ok(Some(deleted));
            }
            if let Some(c) = overlay.created.get(&pid) {
                cur = c.parent_id.clone();
            } else if let Some((moved_parent, _)) = overlay.moved.get(&pid) {
                cur = Some(moved_parent.clone());
            } else if let Some(p) = self.remote_get(drive, &pid)? {
                if p.deleted {
                    let mut deleted = base;
                    deleted.deleted = true;
                    return Ok(Some(deleted));
                }
                cur = p.parent_id;
            } else {
                break;
            }
        }
        Ok(Some(base))
    }

    /// Effective relative path of `id`, reflecting queued creates and moves.
    pub fn effective_path_of(&self, drive: i64, id: &str) -> Result<Option<String>> {
        let resolved = self.resolve_id(drive, id)?;
        if !self.has_pending_ops(drive)? {
            return self.path_of(drive, &resolved);
        }
        let overlay = self.pending_overlay(drive)?;
        let mut parts: Vec<String> = Vec::new();
        let mut current = resolved;
        for _ in 0..4096 {
            let row = self.effective_get_with_overlay(drive, &current, &overlay)?;
            match row {
                None if parts.is_empty() => return Ok(None),
                None => break,
                Some(r) if r.deleted && parts.is_empty() => return Ok(None),
                Some(r) => match r.parent_id {
                    Some(p) => {
                        parts.push(r.name);
                        current = p;
                    }
                    None => break,
                },
            }
        }
        parts.reverse();
        Ok(Some(parts.join("/")))
    }

    /// Effective live child of `parent_id` with `name` (NFC-normalized and case-insensitive, like OneDrive).
    pub fn effective_child(&self, drive: i64, parent_id: &str, name: &str) -> Result<Option<RemoteRow>> {
        let parent_resolved = self.resolve_id(drive, parent_id)?;
        let nfc_name = crate::trees::to_nfc(name);
        if !self.has_pending_ops(drive)? {
            return self.remote_child(drive, &parent_resolved, nfc_name.as_ref());
        }
        let same = |candidate: &str| {
            crate::trees::to_nfc(candidate).eq_ignore_ascii_case(nfc_name.as_ref())
        };
        let overlay = self.pending_overlay(drive)?;
        // 1. Check created folders in this parent.
        for row in overlay.created.values() {
            if row.parent_id.as_deref() == Some(parent_resolved.as_str())
                && same(&row.name)
                && !overlay.is_explicitly_deleted(&row.id)
            {
                if let Some(eff) = self.effective_get_with_overlay(drive, &row.id, &overlay)? {
                    if !eff.deleted {
                        return Ok(Some(eff));
                    }
                }
            }
        }
        // 2. Check moved items whose effective parent is `parent_resolved`.
        for (id, (p, n)) in &overlay.moved {
            if p == &parent_resolved && same(n) && !overlay.is_explicitly_deleted(id) {
                if let Some(eff) = self.effective_get_with_overlay(drive, id, &overlay)? {
                    if !eff.deleted {
                        return Ok(Some(eff));
                    }
                }
            }
        }
        // 3. Check DB child, ensuring it was not deleted or moved away in overlay.
        if let Some(db_child) = self.remote_child(drive, &parent_resolved, nfc_name.as_ref())? {
            if let Some(eff) = self.effective_get_with_overlay(drive, &db_child.id, &overlay)? {
                if !eff.deleted
                    && eff.parent_id.as_deref() == Some(parent_resolved.as_str())
                    && same(&eff.name)
                {
                    return Ok(Some(eff));
                }
            }
        }
        Ok(None)
    }

    /// True if `parent_id` has at least one effective live child (considering `pending_ops`).
    pub fn effective_has_live_children(&self, drive: i64, parent_id: &str) -> Result<bool> {
        let parent_resolved = self.resolve_id(drive, parent_id)?;
        if !self.has_pending_ops(drive)? {
            return self.remote_has_live_children(drive, &parent_resolved);
        }
        let overlay = self.pending_overlay(drive)?;
        // Any offline-created folder inside `parent_resolved`?
        for row in overlay.created.values() {
            if row.parent_id.as_deref() == Some(parent_resolved.as_str())
                && !overlay.is_explicitly_deleted(&row.id)
            {
                return Ok(true);
            }
        }
        // Any offline-moved item into `parent_resolved`?
        for (id, (p, _)) in &overlay.moved {
            if p == &parent_resolved && !overlay.is_explicitly_deleted(id) {
                return Ok(true);
            }
        }
        // Any live DB child that wasn't deleted or moved out of `parent_resolved`?
        let mut after = 0i64;
        loop {
            let page = self.remote_children_page(drive, &parent_resolved, after, 500)?;
            if page.is_empty() {
                return Ok(false);
            }
            for row in &page {
                if let Some(eff) = self.effective_get_with_overlay(drive, &row.id, &overlay)? {
                    if !eff.deleted && eff.parent_id.as_deref() == Some(parent_resolved.as_str()) {
                        return Ok(true);
                    }
                }
            }
            after = page.last().map_or(after, |r| r.local_id);
        }
    }

    /// Returns all overlaid additions (created folders + items moved into `parent_id`)
    /// whose effective parent is `parent_id` and which are not deleted.
    pub fn overlay_additions_in(
        &self,
        drive: i64,
        parent_id: &str,
        overlay: &PendingOverlay,
    ) -> Result<Vec<RemoteRow>> {
        let mut out = Vec::new();
        for row in overlay.created.values() {
            if row.parent_id.as_deref() == Some(parent_id) && !overlay.is_explicitly_deleted(&row.id) {
                if let Some(eff) = self.effective_get_with_overlay(drive, &row.id, overlay)? {
                    if !eff.deleted {
                        out.push(eff);
                    }
                }
            }
        }
        for (id, (p, _)) in &overlay.moved {
            if p == parent_id && !overlay.is_explicitly_deleted(id) {
                if let Some(base) = self.remote_get(drive, id)? {
                    // Only treat as an addition if its DB parent was different (same-parent
                    // renames are already returned in-place by `remote_children_page`).
                    if base.parent_id.as_deref() != Some(parent_id) {
                        if let Some(eff) = self.effective_get_with_overlay(drive, id, overlay)? {
                            if !eff.deleted {
                                out.push(eff);
                            }
                        }
                    }
                }
            }
        }
        // Deterministic ordering by name then id.
        out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bd_model::{AccountKind, RemoteChange, RemoteItem};

    fn mk_item(id: &str, parent: Option<&str>, name: &str, folder: bool) -> RemoteChange {
        RemoteChange::Upsert(RemoteItem {
            id: id.into(),
            parent_id: parent.map(Into::into),
            name: name.into(),
            is_folder: folder,
            size: if folder { 0 } else { 42 },
            etag: Some(format!("etag-{id}")),
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: false,
            checked_out_by: None,
            remote_drive_id: None,
            remote_item_id: None,
        })
    }

    fn seed_store(store: &mut Store) -> i64 {
        let acc = store
            .upsert_account(AccountKind::Personal, None, "u@example.com")
            .unwrap();
        let d = store.upsert_drive(acc, "drive1").unwrap();
        store
            .apply_delta_page(
                d,
                &[
                    mk_item("root", None, "root", true),
                    mk_item("dir", Some("root"), "Docs", true),
                    mk_item("sub", Some("dir"), "Sub", true),
                    mk_item("f1", Some("sub"), "a.txt", false),
                    mk_item("f2", Some("dir"), "b.txt", false),
                ],
                None,
                Some("d1"),
            )
            .unwrap();
        d
    }

    #[test]
    fn pending_ops_persist_across_reopen_and_clear_on_forget_everything() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("bd-store-outbox-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("state.db");
        let drive = {
            let mut s = Store::open(&db).unwrap();
            let d = seed_store(&mut s);
            let op1 = s.enqueue_create_folder(d, "root", "OfflineDir", None).unwrap();
            assert!(is_provisional_id(&op1.target_id));
            let op2 = s
                .enqueue_move(d, "f2", &op1.target_id, "moved.txt", Some(op1.seq))
                .unwrap();
            assert_eq!(op2.dep_seq, Some(op1.seq));
            d
        };

        // Reopen from disk to confirm restart persistence.
        let s = Store::open(&db).unwrap();
        let ops = s.pending_ops(drive).unwrap();
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].kind, PendingOpKind::CreateFolder);
        assert_eq!(ops[1].kind, PendingOpKind::Move);
        assert_eq!(ops[1].parent_id.as_deref(), Some(ops[0].target_id.as_str()));

        // Effective path reflects queued folder & move.
        assert_eq!(
            s.effective_path_of(drive, "f2").unwrap().as_deref(),
            Some("OfflineDir/moved.txt")
        );

        // Unlink clears pending_ops and pending_id_remaps cleanly.
        s.forget_everything().unwrap();
        assert!(s.pending_ops(drive).unwrap().is_empty());
        drop(s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn delta_reconciliation_holds_items_with_active_pending_ops() {
        let mut s = Store::open_in_memory().unwrap();
        let d = seed_store(&mut s);
        s.enqueue_move(d, "f2", "root", "local-renamed.txt", None).unwrap();

        // Incoming delta trying to overwrite or delete f2 is held while pending_ops is active.
        let stats = s
            .apply_delta_page(
                d,
                &[
                    mk_item("f2", Some("dir"), "remote-renamed.txt", false),
                    RemoteChange::Deleted { id: "f2".into() },
                ],
                None,
                Some("d2"),
            )
            .unwrap();
        assert_eq!(stats.upserted, 0);
        assert_eq!(stats.deleted, 0);
        // Raw row in items is untouched; effective view shows our queued move.
        assert_eq!(s.remote_get(d, "f2").unwrap().unwrap().name, "b.txt");
        assert_eq!(s.effective_get(d, "f2").unwrap().unwrap().name, "local-renamed.txt");
    }

    #[test]
    fn bottom_up_delete_coalescing_collapses_descendants_and_cancels_uncreated_provisional() {
        let mut s = Store::open_in_memory().unwrap();
        let d = seed_store(&mut s);

        // Delete leaf, then sub, then dir: coalescing should collapse to only `dir`.
        s.enqueue_delete(d, "f1", Some("etag-f1"), true, None).unwrap();
        s.enqueue_delete(d, "sub", None, true, None).unwrap();
        s.enqueue_delete(d, "dir", None, true, None).unwrap();

        // Also create and delete a provisional folder offline: both should cancel out.
        let prov = s.enqueue_create_folder(d, "root", "TempOffline", None).unwrap();
        s.enqueue_delete(d, &prov.target_id, None, true, Some(prov.seq))
            .unwrap();

        let collapsed = s.coalesce_pending_deletes(d).unwrap();
        assert_eq!(collapsed, 4);
        let remaining = s.pending_ops(d).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].kind, PendingOpKind::Delete);
        assert_eq!(remaining[0].target_id, "dir");
    }
}
