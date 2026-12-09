//! Persistent outbox for locally accepted Windows Cloud Files deletes, renames,
//! and moves. Survives sync pause, offline periods, and process restarts.

use std::collections::HashSet;

use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::{Result, Store};

pub(crate) const SCHEMA_V12: &str = r#"
-- Persistent outbox for locally accepted Windows deletes, renames, and moves.
CREATE TABLE pending_mutations (
    seq           INTEGER PRIMARY KEY AUTOINCREMENT,
    drive_id      INTEGER NOT NULL REFERENCES drives(drive_id) ON DELETE CASCADE,
    item_id       TEXT NOT NULL,
    kind          TEXT NOT NULL CHECK (kind IN ('delete', 'move')),
    parent_id     TEXT,
    name          TEXT NOT NULL,
    local_path    TEXT NOT NULL DEFAULT '',
    attempts      INTEGER NOT NULL DEFAULT 0,
    next_retry_at INTEGER NOT NULL DEFAULT 0,
    UNIQUE (drive_id, item_id)
);
CREATE INDEX pending_mutations_order ON pending_mutations (drive_id, seq);
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingMutationKind {
    Delete,
    Move { parent_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMutation {
    pub seq: i64,
    pub item_id: String,
    pub kind: PendingMutationKind,
    pub name: String,
    pub local_path: String,
    pub attempts: u32,
    pub next_retry_at: i64,
}

fn mutation_row(r: &Row<'_>) -> rusqlite::Result<PendingMutation> {
    let kind_str: String = r.get(2)?;
    let parent_id: Option<String> = r.get(3)?;
    let kind = match kind_str.as_str() {
        "delete" => PendingMutationKind::Delete,
        "move" => PendingMutationKind::Move {
            parent_id: parent_id.unwrap_or_default(),
        },
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                2,
                rusqlite::types::Type::Text,
                format!("unknown pending_mutations kind: {other}").into(),
            ));
        }
    };
    Ok(PendingMutation {
        seq: r.get(0)?,
        item_id: r.get(1)?,
        kind,
        name: r.get(4)?,
        local_path: r.get(5)?,
        attempts: r.get::<_, i64>(6)?.max(0) as u32,
        next_retry_at: r.get(7)?,
    })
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

/// Returns all remote descendant `remote_id`s of `folder_id` in `items` for `drive_id`.
fn remote_descendants(conn: &Connection, drive_id: i64, folder_id: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE tree(rid) AS (
             SELECT remote_id FROM items WHERE drive_id = ?1 AND remote_parent_id = ?2
             UNION ALL
             SELECT i.remote_id FROM items i JOIN tree t ON i.remote_parent_id = t.rid
             WHERE i.drive_id = ?1
         )
         SELECT rid FROM tree",
    )?;
    let mut set = HashSet::new();
    for id in stmt.query_map(params![drive_id, folder_id], |r| r.get::<_, String>(0))? {
        set.insert(id?);
    }
    Ok(set)
}

/// Returns `true` if `item_id` exists in `items` for `drive_id`.
fn exists_in_items(conn: &Connection, drive_id: i64, item_id: &str) -> Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM items WHERE drive_id = ?1 AND remote_id = ?2 LIMIT 1",
            params![drive_id, item_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

/// Returns `true` if `ancestor_id` is a remote ancestor of `item_id` in `items`.
fn is_remote_ancestor(conn: &Connection, drive_id: i64, ancestor_id: &str, item_id: &str) -> Result<bool> {
    let found: Option<i64> = conn
        .query_row(
            "WITH RECURSIVE up(pid) AS (
                 SELECT remote_parent_id FROM items WHERE drive_id = ?1 AND remote_id = ?2
                 UNION ALL
                 SELECT i.remote_parent_id FROM items i JOIN up u ON i.remote_id = u.pid
                 WHERE i.drive_id = ?1 AND u.pid IS NOT NULL
             )
             SELECT 1 FROM up WHERE pid = ?3 LIMIT 1",
            params![drive_id, item_id, ancestor_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn list_in_tx(conn: &Connection, drive_id: i64) -> Result<Vec<PendingMutation>> {
    let mut stmt = conn.prepare_cached(
        "SELECT seq, item_id, kind, parent_id, name, local_path, attempts, next_retry_at
         FROM pending_mutations
         WHERE drive_id = ?1
         ORDER BY seq ASC",
    )?;
    let mut rows = Vec::new();
    for row in stmt.query_map([drive_id], mutation_row)? {
        rows.push(row?);
    }
    Ok(rows)
}

impl Store {
    /// Durably records a locally accepted delete in `pending_mutations`.
    ///
    /// Coalescing rules:
    /// - Duplicate delete for `item_id` is an idempotent no-op.
    /// - Replaces any prior queued `move` for `item_id` with this `delete` (advancing `seq`).
    /// - If an ancestor folder already has a queued `delete` (and `item_id` is not a foreign item
    ///   moved in from outside that folder), this child delete is collapsed immediately.
    /// - Collapses any queued child deletes or child moves under this folder delete; if a child
    ///   was moved into this folder from outside while offline (its remote parent is outside this
    ///   folder), its queued move is converted into a standalone delete so it is not resurrected
    ///   at its old remote location.
    ///
    /// Returns the number of existing child entries collapsed.
    pub fn outbox_enqueue_delete(&self, drive_id: i64, item_id: &str, name: &str, local_path: &str) -> Result<usize> {
        self.immediate_tx(|conn| {
            let existing = list_in_tx(conn, drive_id)?;

            // Idempotent if this exact item already has a pending delete.
            if existing
                .iter()
                .any(|m| m.item_id == item_id && matches!(m.kind, PendingMutationKind::Delete))
            {
                return Ok(0);
            }

            // If an ancestor folder already has a pending delete and this item is remotely under
            // that ancestor (or not tracked in `items`), collapse this child delete immediately.
            let item_tracked = exists_in_items(conn, drive_id, item_id)?;
            for anc in existing
                .iter()
                .filter(|m| matches!(m.kind, PendingMutationKind::Delete))
            {
                let path_child = !local_path.is_empty() && is_ancestor_path_str(&anc.local_path, local_path);
                let remote_child = item_tracked && is_remote_ancestor(conn, drive_id, &anc.item_id, item_id)?;
                if remote_child || (path_child && !item_tracked) {
                    // Also drop any prior move for `item_id` since the parent delete covers it.
                    conn.execute(
                        "DELETE FROM pending_mutations WHERE drive_id = ?1 AND item_id = ?2",
                        params![drive_id, item_id],
                    )?;
                    return Ok(1);
                }
            }

            // Collapse existing child deletes/moves under this folder delete.
            let descendants = remote_descendants(conn, drive_id, item_id)?;
            let mut collapsed = 0usize;
            for child in &existing {
                if child.item_id == item_id {
                    continue;
                }
                let is_remote_desc = descendants.contains(&child.item_id);
                let is_path_desc = !local_path.is_empty() && is_ancestor_path_str(local_path, &child.local_path);
                let is_move_target_desc = matches!(
                    &child.kind,
                    PendingMutationKind::Move { parent_id }
                        if parent_id == item_id || descendants.contains(parent_id)
                );
                if !(is_remote_desc || is_path_desc || is_move_target_desc) {
                    continue;
                }
                let child_tracked = exists_in_items(conn, drive_id, &child.item_id)?;
                if is_remote_desc || !child_tracked {
                    // Deleting `item_id` on OneDrive deletes `child` recursively too.
                    conn.execute(
                        "DELETE FROM pending_mutations WHERE drive_id = ?1 AND seq = ?2",
                        params![drive_id, child.seq],
                    )?;
                    collapsed += 1;
                } else if matches!(child.kind, PendingMutationKind::Move { .. }) {
                    // `child` was moved into `item_id` from outside while offline: converting its
                    // pending move into a standalone delete ensures it is deleted at its old
                    // remote location instead of being resurrected.
                    conn.execute(
                        "UPDATE pending_mutations
                         SET kind = 'delete', parent_id = NULL, attempts = 0, next_retry_at = 0
                         WHERE drive_id = ?1 AND seq = ?2",
                        params![drive_id, child.seq],
                    )?;
                }
            }

            // Replace any prior move for `item_id` and insert this delete at the tail of `seq`.
            conn.execute(
                "DELETE FROM pending_mutations WHERE drive_id = ?1 AND item_id = ?2",
                params![drive_id, item_id],
            )?;
            conn.execute(
                "INSERT INTO pending_mutations (drive_id, item_id, kind, parent_id, name, local_path)
                 VALUES (?1, ?2, 'delete', NULL, ?3, ?4)",
                params![drive_id, item_id, name, local_path],
            )?;
            Ok(collapsed)
        })
    }

    /// Durably records a locally accepted rename or move in `pending_mutations`.
    ///
    /// Supersedes any older queued move for `item_id`, advancing its `seq` to the tail of the
    /// causal queue and resetting retry state.
    pub fn outbox_enqueue_move(
        &self,
        drive_id: i64,
        item_id: &str,
        parent_id: &str,
        name: &str,
        local_path: &str,
    ) -> Result<()> {
        self.immediate_tx(|conn| {
            conn.execute(
                "DELETE FROM pending_mutations WHERE drive_id = ?1 AND item_id = ?2",
                params![drive_id, item_id],
            )?;
            conn.execute(
                "INSERT INTO pending_mutations (drive_id, item_id, kind, parent_id, name, local_path)
                 VALUES (?1, ?2, 'move', ?3, ?4, ?5)",
                params![drive_id, item_id, parent_id, name, local_path],
            )?;
            Ok(())
        })
    }

    /// Lists all pending outbox mutations for `drive_id` in causal order (`seq ASC`).
    pub fn outbox_list(&self, drive_id: i64) -> Result<Vec<PendingMutation>> {
        list_in_tx(&self.conn, drive_id)
    }

    /// Looks up the pending outbox mutation for a single item, if any.
    pub fn outbox_get(&self, drive_id: i64, item_id: &str) -> Result<Option<PendingMutation>> {
        Ok(self
            .conn
            .query_row(
                "SELECT seq, item_id, kind, parent_id, name, local_path, attempts, next_retry_at
                 FROM pending_mutations
                 WHERE drive_id = ?1 AND item_id = ?2",
                params![drive_id, item_id],
                mutation_row,
            )
            .optional()?)
    }

    /// Removes a completed or permanently refused mutation by its sequence number.
    ///
    /// Guarded by `seq` so a concurrent superseding operation for the same `item_id` is never lost.
    pub fn outbox_complete(&self, drive_id: i64, seq: i64) -> Result<bool> {
        let deleted = self.conn.execute(
            "DELETE FROM pending_mutations WHERE drive_id = ?1 AND seq = ?2",
            params![drive_id, seq],
        )?;
        Ok(deleted > 0)
    }

    /// Records a transient failure on a pending mutation, updating its attempt count and next retry time.
    pub fn outbox_defer(&self, drive_id: i64, seq: i64, attempts: u32, next_retry_at: i64) -> Result<bool> {
        let updated = self.conn.execute(
            "UPDATE pending_mutations
             SET attempts = ?3, next_retry_at = ?4
             WHERE drive_id = ?1 AND seq = ?2",
            params![drive_id, seq, i64::from(attempts), next_retry_at],
        )?;
        Ok(updated > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bd_model::{AccountKind, RemoteChange, RemoteItem};

    fn mk_drive(s: &Store) -> i64 {
        let a = s.upsert_account(AccountKind::Personal, None, "alice@example.com").unwrap();
        s.upsert_drive(a, "drive-1").unwrap()
    }

    fn remote(id: &str, parent: Option<&str>, name: &str, is_folder: bool) -> RemoteChange {
        RemoteChange::Upsert(RemoteItem {
            id: id.into(),
            parent_id: parent.map(str::to_owned),
            name: name.into(),
            is_folder,
            size: 0,
            etag: Some("e1".into()),
            ctag: Some("c1".into()),
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: false,
            checked_out_by: None,
        })
    }

    #[test]
    fn schema_v12_migrates_from_v11_and_cascades_on_drive_delete() {
        let dir = std::env::temp_dir().join(format!("bd-store-v11-mig-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("state.db");

        // Build a v11 database by running migrations 1..=11 directly.
        {
            let conn = Connection::open(&db).unwrap();
            let v1_to_v11 = [
                crate::SCHEMA_V1,
                crate::trees::SCHEMA_V2,
                crate::trees::SCHEMA_V3,
                crate::trees::SCHEMA_V4,
                crate::trees::SCHEMA_V5,
                crate::trees::SCHEMA_V6,
                crate::trees::SCHEMA_V7,
                crate::trees::SCHEMA_V8,
                crate::trees::SCHEMA_V9,
                crate::trees::SCHEMA_V10,
                crate::trees::SCHEMA_V11,
            ]
            .join("\n");
            conn.execute_batch(&format!("{v1_to_v11}\nPRAGMA user_version = 11;"))
                .unwrap();
        }

        // Opening with Store upgrades v11 -> v12 cleanly.
        let store = Store::open(&db).unwrap();
        let ver: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ver, 12);

        let d = mk_drive(&store);
        store
            .outbox_enqueue_delete(d, "f1", "old.txt", r"C:\Drive\old.txt")
            .unwrap();
        assert_eq!(store.outbox_list(d).unwrap().len(), 1);

        // Deleting the drive cascades to pending_mutations.
        store
            .conn
            .execute("DELETE FROM drives WHERE drive_id = ?1", [d])
            .unwrap();
        assert!(store.outbox_list(d).unwrap().is_empty());

        // Also cleared on forget_everything.
        let d2 = mk_drive(&store);
        store
            .outbox_enqueue_move(d2, "f2", "root", "renamed.txt", r"C:\Drive\renamed.txt")
            .unwrap();
        assert_eq!(store.outbox_list(d2).unwrap().len(), 1);
        store.forget_everything().unwrap();
        assert!(store.outbox_list(d2).unwrap().is_empty());

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn coalesces_moves_and_replaces_move_with_delete() {
        let s = Store::open_in_memory().unwrap();
        let d = mk_drive(&s);

        s.outbox_enqueue_move(d, "f1", "dir1", "a.txt", r"C:\Drive\dir1\a.txt")
            .unwrap();
        let first = s.outbox_list(d).unwrap();
        assert_eq!(first.len(), 1);
        let seq1 = first[0].seq;

        // Newer move supersedes older move and advances seq.
        s.outbox_enqueue_move(d, "f1", "dir2", "b.txt", r"C:\Drive\dir2\b.txt")
            .unwrap();
        let second = s.outbox_list(d).unwrap();
        assert_eq!(second.len(), 1);
        assert!(second[0].seq > seq1);
        assert_eq!(
            second[0].kind,
            PendingMutationKind::Move {
                parent_id: "dir2".into()
            }
        );
        assert_eq!(second[0].name, "b.txt");

        // Completing stale seq1 must NOT delete newer seq2.
        assert!(!s.outbox_complete(d, seq1).unwrap());
        assert_eq!(s.outbox_list(d).unwrap().len(), 1);

        // Deleting the moved item replaces the move with a delete.
        s.outbox_enqueue_delete(d, "f1", "b.txt", r"C:\Drive\dir2\b.txt")
            .unwrap();
        let third = s.outbox_list(d).unwrap();
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].kind, PendingMutationKind::Delete);

        // Duplicate delete is idempotent and preserves seq/attempts.
        let seq3 = third[0].seq;
        s.outbox_defer(d, seq3, 3, 9999).unwrap();
        s.outbox_enqueue_delete(d, "f1", "b.txt", r"C:\Drive\dir2\b.txt")
            .unwrap();
        let fourth = s.outbox_list(d).unwrap();
        assert_eq!(fourth.len(), 1);
        assert_eq!(fourth[0].seq, seq3);
        assert_eq!(fourth[0].attempts, 3);
        assert_eq!(fourth[0].next_retry_at, 9999);
    }

    #[test]
    fn parent_folder_delete_collapses_child_deletes_and_moves_safely() {
        let mut s = Store::open_in_memory().unwrap();
        let d = mk_drive(&s);
        s.apply_delta_page(
            d,
            &[
                remote("root", None, "root", true),
                remote("dir", Some("root"), "Projects", true),
                remote("sub", Some("dir"), "Sub", true),
                remote("child_del", Some("sub"), "a.txt", false),
                remote("child_mov", Some("dir"), "b.txt", false),
                remote("outside", Some("root"), "outside.txt", false),
                remote("sibling", Some("root"), "keep.txt", false),
            ],
            None,
            Some("d1"),
        )
        .unwrap();

        // Child delete + child rename inside `dir`, plus an outside file moved INTO `dir`, plus a sibling delete.
        s.outbox_enqueue_delete(d, "child_del", "a.txt", r"C:\Drive\Projects\Sub\a.txt")
            .unwrap();
        s.outbox_enqueue_move(d, "child_mov", "sub", "b2.txt", r"C:\Drive\Projects\Sub\b2.txt")
            .unwrap();
        s.outbox_enqueue_move(d, "outside", "dir", "outside.txt", r"C:\Drive\Projects\outside.txt")
            .unwrap();
        s.outbox_enqueue_delete(d, "sibling", "keep.txt", r"C:\Drive\keep.txt")
            .unwrap();

        // Deleting `dir` collapses `child_del` and `child_mov`, converts `outside`'s move into
        // a standalone delete (since remotely `outside` is still in `root`), and keeps `sibling`.
        let collapsed = s
            .outbox_enqueue_delete(d, "dir", "Projects", r"C:\Drive\Projects")
            .unwrap();
        assert_eq!(collapsed, 2);

        let list = s.outbox_list(d).unwrap();
        let summary: Vec<(&str, &PendingMutationKind)> =
            list.iter().map(|m| (m.item_id.as_str(), &m.kind)).collect();
        assert_eq!(
            summary,
            vec![
                ("outside", &PendingMutationKind::Delete),
                ("sibling", &PendingMutationKind::Delete),
                ("dir", &PendingMutationKind::Delete),
            ]
        );
    }
}
