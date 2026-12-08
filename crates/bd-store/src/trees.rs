//! The engine's three trees: remote (`items`), local (`local_nodes`) and
//! synced (`synced`, the last state both sides agreed on).

use bd_model::RemoteItem;
use rusqlite::{params, OptionalExtension, Row};

use crate::{Result, Store};

pub(crate) const SCHEMA_V2: &str = r#"
ALTER TABLE drives ADD COLUMN scan_id INTEGER NOT NULL DEFAULT 0;

CREATE TABLE local_nodes (
    node_id      INTEGER PRIMARY KEY,
    drive_id     INTEGER NOT NULL REFERENCES drives(drive_id) ON DELETE CASCADE,
    -- NULL for the root of the synced folder.
    parent_node  INTEGER REFERENCES local_nodes(node_id) ON DELETE CASCADE,
    name         TEXT NOT NULL,
    is_folder    INTEGER NOT NULL,
    size         INTEGER NOT NULL DEFAULT 0,
    mtime_ns     INTEGER NOT NULL DEFAULT 0,
    -- Identifier of the file on the volume (inode), 0 if unknown: detects a
    -- file replaced by another of the same size and date.
    file_id      INTEGER NOT NULL DEFAULT 0,
    -- Content hash, cleared as soon as the scan sees a change.
    hash         TEXT,
    present      INTEGER NOT NULL DEFAULT 1,
    dirty        INTEGER NOT NULL DEFAULT 1,
    seen_scan    INTEGER NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX local_nodes_path ON local_nodes (drive_id, parent_node, name);
CREATE INDEX local_nodes_dirty ON local_nodes (drive_id) WHERE dirty = 1;

CREATE TABLE synced (
    drive_id          INTEGER NOT NULL REFERENCES drives(drive_id) ON DELETE CASCADE,
    remote_id         TEXT NOT NULL,
    node_id           INTEGER NOT NULL UNIQUE REFERENCES local_nodes(node_id) ON DELETE CASCADE,
    parent_remote_id  TEXT,
    name              TEXT NOT NULL,
    is_folder         INTEGER NOT NULL,
    hash              TEXT,
    etag              TEXT,
    local_size        INTEGER NOT NULL DEFAULT 0,
    local_mtime_ns    INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (drive_id, remote_id)
);
CREATE INDEX synced_parent ON synced (drive_id, parent_remote_id);
"#;

pub(crate) const SCHEMA_V4: &str = r#"
-- Lookup of a child by name, case-insensitive like OneDrive. Without this
-- index, every lookup read all the children of the folder: quadratic
-- on a folder of 20,000 photos (measured on a real account, 2026-12-05).
DROP INDEX items_parent;
CREATE INDEX items_child ON items (drive_id, remote_parent_id, name COLLATE NOCASE);
"#;

pub(crate) const SCHEMA_V5: &str = r#"
-- OneNote notebooks: folders Graph marks as “package”, not to be synced
-- as folders. Rows already stored lack the information: the delta cursor
-- is forgotten so that the next read enumerates the drive again.
ALTER TABLE items ADD COLUMN package INTEGER NOT NULL DEFAULT 0;
UPDATE drives SET delta_link = NULL, resume_link = NULL;
"#;

pub(crate) const SCHEMA_V6: &str = r#"
-- Sequence number of the last remote change of each item. System
-- integrations (File Provider, Cloud Files) ask “what is new since this
-- point?”: the point is this number.
ALTER TABLE items ADD COLUMN change_seq INTEGER NOT NULL DEFAULT 0;
ALTER TABLE drives ADD COLUMN change_seq INTEGER NOT NULL DEFAULT 0;
CREATE INDEX items_seq ON items (drive_id, change_seq);
"#;

pub(crate) const SCHEMA_V7: &str = r#"
-- Missing indexes for parent lookups, live children pagination, and unique local root;
-- drop unused synced_parent; track remote_epoch so 410 Gone full resyncs sweep removed items.
CREATE INDEX IF NOT EXISTS local_nodes_parent ON local_nodes (parent_node);
CREATE INDEX IF NOT EXISTS items_parent_live ON items (drive_id, remote_parent_id, local_id) WHERE remote_deleted = 0;
CREATE UNIQUE INDEX IF NOT EXISTS local_nodes_root ON local_nodes (drive_id) WHERE parent_node IS NULL;
DROP INDEX IF EXISTS synced_parent;
ALTER TABLE drives ADD COLUMN remote_epoch INTEGER NOT NULL DEFAULT 0;
ALTER TABLE drives ADD COLUMN active_epoch INTEGER;
ALTER TABLE items ADD COLUMN remote_epoch INTEGER NOT NULL DEFAULT 0;
"#;

pub(crate) const SCHEMA_V8: &str = r#"
-- Remember items/folders where OneDrive or SharePoint denied write permission (403)
-- so Finder, Explorer, and FUSE reflect the user's real permissions.
ALTER TABLE items ADD COLUMN read_only INTEGER NOT NULL DEFAULT 0;
"#;

pub(crate) const SCHEMA_V9: &str = r#"
-- Track Graph's `shared` facet so Explorer and Finder show the native Shared badge.
-- Reset the delta cursor once so existing items receive their shared status.
ALTER TABLE items ADD COLUMN shared INTEGER NOT NULL DEFAULT 0;
UPDATE drives SET delta_link = NULL, resume_link = NULL;
"#;

pub(crate) const SCHEMA_V3: &str = r#"
-- Node parked by the engine under a temporary name: not a rename by the user.
ALTER TABLE local_nodes ADD COLUMN parked INTEGER NOT NULL DEFAULT 0;
CREATE INDEX local_nodes_file ON local_nodes (drive_id, file_id) WHERE file_id <> 0;
"#;

#[derive(Debug, Clone)]
pub struct RemoteRow {
    pub local_id: i64,
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub is_folder: bool,
    pub size: u64,
    pub hash: Option<String>,
    pub etag: Option<String>,
    pub deleted: bool,
    /// Carnet OneNote (paquet) : voir `RemoteItem::package`.
    pub package: bool,
    /// Modification date, ISO 8601 as Graph returns it.
    pub modified: Option<String>,
    /// True when OneDrive/SharePoint denied write permission on this item or folder.
    pub read_only: bool,
    /// True when Graph reports a `shared` facet on this item or folder.
    pub shared: bool,
}

#[derive(Debug, Clone)]
pub struct LocalRow {
    pub node_id: i64,
    pub parent_node: Option<i64>,
    pub name: String,
    pub is_folder: bool,
    pub size: u64,
    pub mtime_ns: i64,
    pub file_id: u64,
    pub hash: Option<String>,
    pub present: bool,
    /// Parked under a temporary name by the engine.
    pub parked: bool,
}

#[derive(Debug, Clone)]
pub struct SyncedRow {
    pub remote_id: String,
    pub node_id: i64,
    pub parent_remote_id: Option<String>,
    pub name: String,
    pub is_folder: bool,
    pub hash: Option<String>,
    pub etag: Option<String>,
    pub local_size: u64,
    pub local_mtime_ns: i64,
}

/// Separates the original name from the suffix of a moved tombstone. Contains
/// “/”, which no file name can contain. Stored in databases: do not change it.
const TOMBSTONE_MARK: &str = "/remplacé/";

/// Original name of a node, without the tombstone suffix if any.
pub fn clean_name(name: &str) -> &str {
    name.split('/').next().unwrap_or(name)
}

const REMOTE_COLS: &str = "local_id, remote_id, remote_parent_id, name, is_folder, remote_size, remote_hash, remote_etag, remote_deleted, package, remote_modified, read_only, shared";
const LOCAL_COLS: &str = "node_id, parent_node, name, is_folder, size, mtime_ns, hash, present, file_id, parked";
const SYNCED_COLS: &str =
    "remote_id, node_id, parent_remote_id, name, is_folder, hash, etag, local_size, local_mtime_ns";

fn remote_row(r: &Row<'_>) -> rusqlite::Result<RemoteRow> {
    Ok(RemoteRow {
        local_id: r.get(0)?,
        id: r.get(1)?,
        parent_id: r.get(2)?,
        name: r.get(3)?,
        is_folder: r.get(4)?,
        size: r.get::<_, i64>(5)? as u64,
        hash: r.get(6)?,
        etag: r.get(7)?,
        deleted: r.get(8)?,
        package: r.get(9)?,
        modified: r.get(10)?,
        read_only: r.get(11)?,
        shared: r.get(12)?,
    })
}

fn local_row(r: &Row<'_>) -> rusqlite::Result<LocalRow> {
    Ok(LocalRow {
        node_id: r.get(0)?,
        parent_node: r.get(1)?,
        name: r.get(2)?,
        is_folder: r.get(3)?,
        size: r.get::<_, i64>(4)? as u64,
        mtime_ns: r.get(5)?,
        hash: r.get(6)?,
        present: r.get(7)?,
        file_id: r.get::<_, i64>(8)? as u64,
        parked: r.get(9)?,
    })
}

fn synced_row(r: &Row<'_>) -> rusqlite::Result<SyncedRow> {
    Ok(SyncedRow {
        remote_id: r.get(0)?,
        node_id: r.get(1)?,
        parent_remote_id: r.get(2)?,
        name: r.get(3)?,
        is_folder: r.get(4)?,
        hash: r.get(5)?,
        etag: r.get(6)?,
        local_size: r.get::<_, i64>(7)? as u64,
        local_mtime_ns: r.get(8)?,
    })
}

impl Store {
    /// Groups many writes in one transaction (disk scan).
    pub fn begin(&self) -> Result<()> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        Ok(())
    }

    pub fn commit(&self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        Ok(())
    }

    pub fn rollback(&self) -> Result<()> {
        if !self.conn.is_autocommit() {
            self.conn.execute_batch("ROLLBACK")?;
        }
        Ok(())
    }

    /// Runs `f` inside an IMMEDIATE transaction (or a SAVEPOINT if already
    /// inside an outer transaction), rolling back automatically on error.
    pub(crate) fn immediate_tx<T>(&self, f: impl FnOnce(&rusqlite::Connection) -> Result<T>) -> Result<T> {
        let nested = !self.conn.is_autocommit();
        if nested {
            self.conn.execute_batch("SAVEPOINT bd_inner")?;
        } else {
            self.conn.execute_batch("BEGIN IMMEDIATE")?;
        }
        match f(&self.conn) {
            Ok(v) => {
                if nested {
                    self.conn.execute_batch("RELEASE SAVEPOINT bd_inner")?;
                } else {
                    self.conn.execute_batch("COMMIT")?;
                }
                Ok(v)
            }
            Err(e) => {
                if nested {
                    let _ = self
                        .conn
                        .execute_batch("ROLLBACK TO SAVEPOINT bd_inner; RELEASE SAVEPOINT bd_inner");
                } else {
                    let _ = self.conn.execute_batch("ROLLBACK");
                }
                Err(e)
            }
        }
    }

    /// Public scoped transaction helper with automatic rollback on error.
    pub fn in_transaction<T, E: From<crate::StoreError>>(&self, f: impl FnOnce() -> std::result::Result<T, E>) -> std::result::Result<T, E> {
        let nested = !self.conn.is_autocommit();
        if nested {
            self.conn.execute_batch("SAVEPOINT bd_tx").map_err(crate::StoreError::from)?;
        } else {
            self.conn.execute_batch("BEGIN IMMEDIATE").map_err(crate::StoreError::from)?;
        }
        match f() {
            Ok(v) => {
                if nested {
                    self.conn.execute_batch("RELEASE SAVEPOINT bd_tx").map_err(crate::StoreError::from)?;
                } else {
                    self.conn.execute_batch("COMMIT").map_err(crate::StoreError::from)?;
                }
                Ok(v)
            }
            Err(e) => {
                if nested {
                    let _ = self
                        .conn
                        .execute_batch("ROLLBACK TO SAVEPOINT bd_tx; RELEASE SAVEPOINT bd_tx");
                } else {
                    let _ = self.conn.execute_batch("ROLLBACK");
                }
                Err(e)
            }
        }
    }

    // ----- Remote tree -----

    /// Remote items to reconcile, in pages: `after` is the `local_id` of the last one received.
    pub fn dirty_remote(&self, drive: i64, after: i64, limit: u32) -> Result<Vec<RemoteRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {REMOTE_COLS} FROM items
             WHERE drive_id = ?1 AND dirty = 1 AND local_id > ?2 ORDER BY local_id LIMIT ?3"
        ))?;
        let rows = st.query_map(params![drive, after, limit], remote_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Identifier of the drive root (the item with no parent), if known.
    pub fn remote_root(&self, drive: i64) -> Result<Option<String>> {
        let mut st = self.conn.prepare_cached(
            "SELECT remote_id FROM items
             WHERE drive_id = ?1 AND remote_parent_id IS NULL AND remote_deleted = 0 LIMIT 1",
        )?;
        Ok(st.query_row([drive], |r| r.get(0)).optional()?)
    }

    // ----- Views for system integrations -----

    /// Number of the last remote change recorded for this drive.
    pub fn change_anchor(&self, drive: i64) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| {
                r.get(0)
            })?)
    }

    /// One page of the live children of a remote folder, in a stable order.
    pub fn remote_children_page(&self, drive: i64, parent_id: &str, after: i64, limit: u32) -> Result<Vec<RemoteRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {REMOTE_COLS} FROM items
             WHERE drive_id = ?1 AND remote_parent_id = ?2 AND remote_deleted = 0 AND local_id > ?3
             ORDER BY local_id LIMIT ?4"
        ))?;
        let rows = st.query_map(params![drive, parent_id, after, limit], remote_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Direct non-package child folders of `parent_id`, sorted by name (avoids scanning files).
    pub fn remote_child_folders(&self, drive: i64, parent_id: &str) -> Result<Vec<RemoteRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {REMOTE_COLS} FROM items
             WHERE drive_id = ?1 AND remote_parent_id = ?2 AND is_folder = 1
               AND remote_deleted = 0 AND package = 0
             ORDER BY name COLLATE NOCASE"
        ))?;
        let rows = st.query_map(params![drive, parent_id], remote_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Items changed after `anchor`, oldest first, each with its number.
    /// A deleted item appears with `deleted`.
    pub fn remote_changes_since(&self, drive: i64, anchor: i64, limit: u32) -> Result<Vec<(i64, RemoteRow)>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT change_seq, {REMOTE_COLS} FROM items
             WHERE drive_id = ?1 AND change_seq > ?2 ORDER BY change_seq LIMIT ?3"
        ))?;
        let rows = st.query_map(params![drive, anchor, limit], |r| {
            Ok((
                r.get(0)?,
                RemoteRow {
                    local_id: r.get(1)?,
                    id: r.get(2)?,
                    parent_id: r.get(3)?,
                    name: r.get(4)?,
                    is_folder: r.get(5)?,
                    size: r.get::<_, i64>(6)? as u64,
                    hash: r.get(7)?,
                    etag: r.get(8)?,
                    deleted: r.get(9)?,
                    package: r.get(10)?,
                    modified: r.get(11)?,
                    read_only: r.get(12)?,
                    shared: r.get(13)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn remote_is_dirty(&self, drive: i64, id: &str) -> Result<bool> {
        let mut st = self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM items WHERE drive_id = ?1 AND remote_id = ?2 AND dirty = 1)",
        )?;
        Ok(st.query_row(params![drive, id], |r| r.get(0))?)
    }

    pub fn remote_get(&self, drive: i64, id: &str) -> Result<Option<RemoteRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {REMOTE_COLS} FROM items WHERE drive_id = ?1 AND remote_id = ?2"
        ))?;
        Ok(st.query_row(params![drive, id], remote_row).optional()?)
    }

    /// Live child of a remote folder, by name (ASCII case-insensitive, like OneDrive).
    pub fn remote_child(&self, drive: i64, parent_id: &str, name: &str) -> Result<Option<RemoteRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {REMOTE_COLS} FROM items
             WHERE drive_id = ?1 AND remote_parent_id = ?2 AND name = ?3 COLLATE NOCASE
               AND remote_deleted = 0 LIMIT 1"
        ))?;
        Ok(st.query_row(params![drive, parent_id, name], remote_row).optional()?)
    }

    pub fn remote_has_live_children(&self, drive: i64, parent_id: &str) -> Result<bool> {
        let mut st = self.conn.prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM items
             WHERE drive_id = ?1 AND remote_parent_id = ?2 AND remote_deleted = 0)",
        )?;
        Ok(st.query_row(params![drive, parent_id], |r| r.get(0))?)
    }

    /// Marks as deleted the direct children still alive of a deleted folder:
    /// depending on the account type, delta does not always report every descendant.
    pub fn remote_cascade_delete(&self, drive: i64, parent_id: &str) -> Result<usize> {
        self.immediate_tx(|conn| {
            let ids: Vec<i64> = {
                let mut sel = conn.prepare_cached(
                    "SELECT local_id FROM items
                     WHERE drive_id = ?1 AND remote_parent_id = ?2 AND remote_deleted = 0
                     ORDER BY local_id",
                )?;
                let rows = sel.query_map(params![drive, parent_id], |r| r.get(0))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            if ids.is_empty() {
                return Ok(0);
            }
            let mut seq: i64 =
                conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| r.get(0))?;
            let mut upd = conn.prepare_cached(
                "UPDATE items SET remote_deleted = 1, dirty = 1, change_seq = ?2 WHERE local_id = ?1",
            )?;
            for lid in &ids {
                seq += 1;
                upd.execute(params![lid, seq])?;
            }
            conn.execute(
                "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                params![drive, seq],
            )?;
            Ok(ids.len())
        })
    }

    /// Records the state of an item we just wrote on the server ourselves.
    pub fn remote_put(&self, drive: i64, it: &RemoteItem) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size,
                                    remote_etag, remote_ctag, remote_hash, remote_modified, package, shared,
                                    remote_deleted, dirty, remote_epoch)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, 0,
                         (SELECT remote_epoch FROM drives WHERE drive_id = ?1))
                 ON CONFLICT (drive_id, remote_id) DO UPDATE SET
                    remote_parent_id = excluded.remote_parent_id, name = excluded.name,
                    is_folder = excluded.is_folder, remote_size = excluded.remote_size,
                    remote_etag = excluded.remote_etag, remote_ctag = excluded.remote_ctag,
                    remote_hash = excluded.remote_hash, remote_modified = excluded.remote_modified,
                    package = excluded.package, shared = excluded.shared,
                    remote_deleted = 0, dirty = 0, remote_epoch = excluded.remote_epoch",
            )?
            .execute(params![
                drive,
                it.id,
                it.parent_id,
                it.name,
                it.is_folder,
                it.size as i64,
                it.etag,
                it.ctag,
                it.quick_xor_hash,
                it.modified,
                it.package,
                it.shared
            ])?;
        Ok(())
    }

    /// Like `remote_put`, and also lists it among the changes: system
    /// integrations (Finder) will see it at the next “what is new?”.
    pub fn remote_record_write(&self, drive: i64, it: &RemoteItem) -> Result<()> {
        self.immediate_tx(|conn| {
            let seq: i64 = conn.query_row(
                "UPDATE drives SET change_seq = change_seq + 1 WHERE drive_id = ?1 RETURNING change_seq",
                [drive],
                |r| r.get(0),
            )?;
            conn.prepare_cached(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size,
                                    remote_etag, remote_ctag, remote_hash, remote_modified, package, shared,
                                    remote_deleted, dirty, change_seq, remote_epoch)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 0, 0, ?13,
                         (SELECT remote_epoch FROM drives WHERE drive_id = ?1))
                 ON CONFLICT (drive_id, remote_id) DO UPDATE SET
                    remote_parent_id = excluded.remote_parent_id, name = excluded.name,
                    is_folder = excluded.is_folder, remote_size = excluded.remote_size,
                    remote_etag = excluded.remote_etag, remote_ctag = excluded.remote_ctag,
                    remote_hash = excluded.remote_hash, remote_modified = excluded.remote_modified,
                    package = excluded.package, shared = excluded.shared,
                    remote_deleted = 0, dirty = 0, change_seq = excluded.change_seq,
                    remote_epoch = excluded.remote_epoch",
            )?
            .execute(params![
                drive,
                it.id,
                it.parent_id,
                it.name,
                it.is_folder,
                it.size as i64,
                it.etag,
                it.ctag,
                it.quick_xor_hash,
                it.modified,
                it.package,
                it.shared,
                seq
            ])?;
            Ok(())
        })
    }

    /// Marks as deleted an item we just deleted on the server, with all its
    /// descendants, and lists them among the changes with unique `change_seq` values.
    /// Commits in chunks of 2,000 rows so large subtrees do not starve concurrent readers.
    pub fn remote_record_delete(&self, drive: i64, id: &str) -> Result<usize> {
        let ids: Vec<i64> = {
            let mut sel = self.conn.prepare_cached(
                "WITH RECURSIVE sub(rid, lid) AS (
                     SELECT remote_id, local_id FROM items
                     WHERE drive_id = ?1 AND remote_id = ?2 AND remote_deleted = 0
                     UNION
                     SELECT i.remote_id, i.local_id
                     FROM sub CROSS JOIN items i
                     WHERE i.drive_id = ?1 AND i.remote_parent_id = sub.rid AND i.remote_deleted = 0
                 )
                 SELECT lid FROM sub ORDER BY lid",
            )?;
            let rows = sel.query_map(params![drive, id], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if ids.is_empty() {
            return Ok(0);
        }
        for chunk in ids.chunks(2000) {
            self.immediate_tx(|conn| {
                let mut seq: i64 =
                    conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| r.get(0))?;
                let mut upd = conn.prepare_cached(
                    "UPDATE items SET remote_deleted = 1, dirty = 0, change_seq = ?2 WHERE local_id = ?1",
                )?;
                for lid in chunk {
                    seq += 1;
                    upd.execute(params![lid, seq])?;
                }
                conn.execute(
                    "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                    params![drive, seq],
                )?;
                Ok(())
            })?;
        }
        Ok(ids.len())
    }

    /// Lists a folder and all its descendants among the changes with unique
    /// `change_seq` values so paginated change queries never drop items.
    /// Commits in chunks of 2,000 rows so large subtrees do not starve concurrent readers.
    pub fn remote_touch_subtree(&self, drive: i64, id: &str) -> Result<usize> {
        let ids: Vec<i64> = {
            let mut sel = self.conn.prepare_cached(
                "WITH RECURSIVE sub(rid, lid) AS (
                     SELECT remote_id, local_id FROM items
                     WHERE drive_id = ?1 AND remote_id = ?2 AND remote_deleted = 0
                     UNION
                     SELECT i.remote_id, i.local_id
                     FROM sub CROSS JOIN items i
                     WHERE i.drive_id = ?1 AND i.remote_parent_id = sub.rid AND i.remote_deleted = 0
                 )
                 SELECT lid FROM sub ORDER BY lid",
            )?;
            let rows = sel.query_map(params![drive, id], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if ids.is_empty() {
            return Ok(0);
        }
        for chunk in ids.chunks(2000) {
            self.immediate_tx(|conn| {
                let mut seq: i64 =
                    conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| r.get(0))?;
                let mut upd = conn.prepare_cached("UPDATE items SET change_seq = ?2 WHERE local_id = ?1")?;
                for lid in chunk {
                    seq += 1;
                    upd.execute(params![lid, seq])?;
                }
                conn.execute(
                    "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                    params![drive, seq],
                )?;
                Ok(())
            })?;
        }
        Ok(ids.len())
    }

    pub fn remote_set_dirty(&self, drive: i64, id: &str, dirty: bool) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE items SET dirty = ?3 WHERE drive_id = ?1 AND remote_id = ?2")?
            .execute(params![drive, id, dirty])?;
        Ok(())
    }

    /// Marks an item or folder as read-only (or writable again) and bumps `change_seq`
    /// so Finder / Explorer / FUSE immediately update its write capabilities.
    pub fn remote_set_read_only(&self, drive: i64, id: &str, read_only: bool) -> Result<()> {
        self.immediate_tx(|conn| {
            let seq: i64 =
                conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| {
                    r.get::<_, i64>(0)
                })? + 1;
            let changed = conn.execute(
                "UPDATE items SET read_only = ?3, change_seq = ?4
                 WHERE drive_id = ?1 AND remote_id = ?2 AND read_only != ?3",
                params![drive, id, read_only, seq],
            )?;
            if changed > 0 {
                conn.execute(
                    "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                    params![drive, seq],
                )?;
            }
            Ok(())
        })
    }

    /// Clears cached read-only flags on a drive (e.g. on an explicit user refresh)
    /// so newly granted OneDrive/SharePoint permissions take effect immediately.
    pub fn remote_clear_read_only(&self, drive: i64) -> Result<usize> {
        let ids: Vec<i64> = {
            let mut sel = self.conn.prepare_cached(
                "SELECT local_id FROM items
                 WHERE drive_id = ?1 AND remote_deleted = 0 AND read_only = 1
                 ORDER BY local_id",
            )?;
            let rows = sel.query_map([drive], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if ids.is_empty() {
            return Ok(0);
        }
        for chunk in ids.chunks(2000) {
            self.immediate_tx(|conn| {
                let mut seq: i64 =
                    conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| r.get(0))?;
                let mut upd = conn.prepare_cached(
                    "UPDATE items SET read_only = 0, change_seq = ?2 WHERE local_id = ?1",
                )?;
                for lid in chunk {
                    seq += 1;
                    upd.execute(params![lid, seq])?;
                }
                conn.execute(
                    "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                    params![drive, seq],
                )?;
                Ok(())
            })?;
        }
        Ok(ids.len())
    }

    pub fn remote_forget(&self, drive: i64, id: &str) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM items WHERE drive_id = ?1 AND remote_id = ?2")?
            .execute(params![drive, id])?;
        Ok(())
    }

    // ----- Local tree -----

    pub fn local_root(&self, drive: i64) -> Result<i64> {
        self.conn
            .prepare_cached(
                "INSERT OR IGNORE INTO local_nodes (drive_id, parent_node, name, is_folder, dirty)
                 VALUES (?1, NULL, '', 1, 0)",
            )?
            .execute([drive])?;
        Ok(self
            .conn
            .prepare_cached("SELECT node_id FROM local_nodes WHERE drive_id = ?1 AND parent_node IS NULL")?
            .query_row([drive], |r| r.get(0))?)
    }

    pub fn next_scan_id(&self, drive: i64) -> Result<i64> {
        self.conn
            .execute("UPDATE drives SET scan_id = scan_id + 1 WHERE drive_id = ?1", [drive])?;
        Ok(self
            .conn
            .query_row("SELECT scan_id FROM drives WHERE drive_id = ?1", [drive], |r| r.get(0))?)
    }

    /// Notes what the disk scan saw. An item that is new, back, or whose size
    /// or date changed becomes “dirty” and loses its hash.
    #[allow(clippy::too_many_arguments)]
    pub fn local_seen(
        &self,
        drive: i64,
        parent: i64,
        name: &str,
        is_folder: bool,
        size: u64,
        mtime_ns: i64,
        file_id: u64,
        scan: i64,
    ) -> Result<i64> {
        let existing = self.local_child(drive, parent, name)?;
        match existing {
            Some(l) if l.is_folder != is_folder => {
                // A file replaced by a folder of the same name (or the reverse) is a
                // different item: the old one becomes a tombstone, stored under a name
                // impossible on disk to free the place. It stays “present” until the
                // end of the scan: if it was only renamed, the scan will find it
                // elsewhere through its file identifier.
                self.conn.execute(
                    "UPDATE local_nodes SET name = name || ?2 || node_id, dirty = 1 WHERE node_id = ?1",
                    params![l.node_id, TOMBSTONE_MARK],
                )?;
                self.local_seen(drive, parent, name, is_folder, size, mtime_ns, file_id, scan)
            }
            Some(l) => {
                let same =
                    l.present && (is_folder || (l.size == size && l.mtime_ns == mtime_ns && l.file_id == file_id));
                if same {
                    self.conn
                        .prepare_cached("UPDATE local_nodes SET seen_scan = ?2 WHERE node_id = ?1")?
                        .execute(params![l.node_id, scan])?;
                } else {
                    self.conn
                        .prepare_cached(
                            "UPDATE local_nodes SET is_folder = ?2, size = ?3, mtime_ns = ?4, hash = NULL,
                                present = 1, dirty = 1, seen_scan = ?5, file_id = ?6 WHERE node_id = ?1",
                        )?
                        .execute(params![
                            l.node_id,
                            is_folder,
                            size as i64,
                            mtime_ns,
                            scan,
                            file_id as i64
                        ])?;
                }
                Ok(l.node_id)
            }
            None => {
                self.conn.prepare_cached(
                    "INSERT INTO local_nodes (drive_id, parent_node, name, is_folder, size, mtime_ns, present, dirty,
                                              seen_scan, file_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, 1, ?7, ?8)",
                )?
                .execute(params![drive, parent, name, is_folder, size as i64, mtime_ns, scan, file_id as i64])?;
                Ok(self.conn.last_insert_rowid())
            }
        }
    }

    /// The scan could not read this folder: this node and all its descendants
    /// count as seen, so they are kept as we knew them.
    pub fn local_keep_subtree(&self, drive: i64, node: i64, scan: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "WITH RECURSIVE sub(id) AS (
                 SELECT ?2
                 UNION
                 SELECT n.node_id FROM sub CROSS JOIN local_nodes n
                 WHERE n.parent_node = sub.id AND n.drive_id = ?1
             )
             UPDATE local_nodes SET seen_scan = ?3 WHERE present = 1 AND node_id IN (SELECT id FROM sub)",
            params![drive, node, scan],
        )?)
    }

    /// End of scan: everything not seen has disappeared from the disk.
    pub fn local_finish_scan(&self, drive: i64, scan: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "UPDATE local_nodes SET present = 0, dirty = 1
             WHERE drive_id = ?1 AND present = 1 AND seen_scan <> ?2 AND parent_node IS NOT NULL",
            params![drive, scan],
        )?)
    }

    pub fn dirty_local(&self, drive: i64, after: i64, limit: u32) -> Result<Vec<LocalRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {LOCAL_COLS} FROM local_nodes
             WHERE drive_id = ?1 AND dirty = 1 AND node_id > ?2 ORDER BY node_id LIMIT ?3"
        ))?;
        let rows = st.query_map(params![drive, after, limit], local_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn local_get(&self, node: i64) -> Result<Option<LocalRow>> {
        let mut st = self
            .conn
            .prepare_cached(&format!("SELECT {LOCAL_COLS} FROM local_nodes WHERE node_id = ?1"))?;
        Ok(st.query_row([node], local_row).optional()?)
    }

    /// Child of a local folder by exact name, tombstones included.
    pub fn local_child(&self, drive: i64, parent: i64, name: &str) -> Result<Option<LocalRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {LOCAL_COLS} FROM local_nodes WHERE drive_id = ?1 AND parent_node = ?2 AND name = ?3"
        ))?;
        Ok(st.query_row(params![drive, parent, name], local_row).optional()?)
    }

    pub fn local_has_present_children(&self, node: i64) -> Result<bool> {
        let mut st = self
            .conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM local_nodes WHERE parent_node = ?1 AND present = 1)")?;
        Ok(st.query_row([node], |r| r.get(0))?)
    }

    /// True if nodes remain under this one, tombstones included.
    pub fn local_has_children(&self, node: i64) -> Result<bool> {
        let mut st = self
            .conn
            .prepare_cached("SELECT EXISTS (SELECT 1 FROM local_nodes WHERE parent_node = ?1)")?;
        Ok(st.query_row([node], |r| r.get(0))?)
    }

    /// Records an item we just wrote to disk ourselves.
    #[allow(clippy::too_many_arguments)]
    pub fn local_insert(
        &self,
        drive: i64,
        parent: i64,
        name: &str,
        is_folder: bool,
        size: u64,
        mtime_ns: i64,
        file_id: u64,
        hash: Option<&str>,
    ) -> Result<i64> {
        self.conn
            .prepare_cached(
                "INSERT INTO local_nodes (drive_id, parent_node, name, is_folder, size, mtime_ns, hash, present, dirty,
                                          seen_scan, file_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, 0, (SELECT scan_id FROM drives WHERE drive_id = ?1), ?8)",
            )?
            .execute(params![
                drive,
                parent,
                name,
                is_folder,
                size as i64,
                mtime_ns,
                hash,
                file_id as i64
            ])?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn local_set_stat(&self, node: i64, size: u64, mtime_ns: i64, file_id: u64, hash: Option<&str>) -> Result<()> {
        self.conn
            .prepare_cached(
                "UPDATE local_nodes SET size = ?2, mtime_ns = ?3, hash = ?4, file_id = ?5 WHERE node_id = ?1",
            )?
            .execute(params![node, size as i64, mtime_ns, hash, file_id as i64])?;
        Ok(())
    }

    pub fn local_set_hash(&self, node: i64, hash: &str) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE local_nodes SET hash = ?2 WHERE node_id = ?1")?
            .execute(params![node, hash])?;
        Ok(())
    }

    /// Changes a node's place. `parked` means a temporary name chosen by the engine.
    pub fn local_move(&self, node: i64, new_parent: i64, new_name: &str, parked: bool) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE local_nodes SET parent_node = ?2, name = ?3, parked = ?4 WHERE node_id = ?1")?
            .execute(params![node, new_parent, new_name, parked])?;
        Ok(())
    }

    /// Present nodes carrying this file identifier and not yet seen again by
    /// the current scan: candidates for “it is the same one, renamed”.
    // “file_id <> 0” is repeated in the query so SQLite can use the partial
    // index local_nodes_file; without it, every call read the whole table.
    pub fn local_rename_candidates(
        &self,
        drive: i64,
        file_id: u64,
        is_folder: bool,
        scan: i64,
    ) -> Result<Vec<LocalRow>> {
        if file_id == 0 {
            return Ok(Vec::new());
        }
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {LOCAL_COLS} FROM local_nodes
             WHERE drive_id = ?1 AND file_id = ?2 AND file_id <> 0 AND is_folder = ?3 AND present = 1
               AND seen_scan <> ?4 AND parent_node IS NOT NULL"
        ))?;
        let rows = st.query_map(params![drive, file_id as i64, is_folder, scan], local_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The scan recognised this node at a new place: same item, renamed or moved.
    pub fn local_renamed(&self, node: i64, new_parent: i64, new_name: &str, mtime_ns: i64, scan: i64) -> Result<()> {
        self.conn
            .prepare_cached(
                "UPDATE local_nodes SET parent_node = ?2, name = ?3, mtime_ns = ?4, parked = 0, dirty = 1, seen_scan = ?5
                 WHERE node_id = ?1",
            )?
            .execute(params![node, new_parent, new_name, mtime_ns, scan])?;
        Ok(())
    }

    /// A locally deleted folder that we just recreated on disk.
    pub fn local_revive(&self, node: i64) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE local_nodes SET present = 1 WHERE node_id = ?1")?
            .execute([node])?;
        Ok(())
    }

    /// An item we just removed from disk ourselves.
    pub fn local_mark_absent(&self, node: i64) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE local_nodes SET present = 0, dirty = 1 WHERE node_id = ?1")?
            .execute([node])?;
        Ok(())
    }

    pub fn local_set_dirty(&self, node: i64, dirty: bool) -> Result<()> {
        self.conn
            .prepare_cached("UPDATE local_nodes SET dirty = ?2 WHERE node_id = ?1")?
            .execute(params![node, dirty])?;
        Ok(())
    }

    /// Forgets a local node (and, by cascade, its descendants and their links).
    pub fn local_forget(&self, node: i64) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM local_nodes WHERE node_id = ?1")?
            .execute([node])?;
        Ok(())
    }

    /// Components of a node's relative path, from the root down to it.
    pub fn local_path(&self, node: i64) -> Result<Vec<String>> {
        let mut parts = Vec::new();
        let mut cur = Some(node);
        let mut st = self
            .conn
            .prepare_cached("SELECT parent_node, name FROM local_nodes WHERE node_id = ?1")?;
        for _ in 0..4096 {
            let Some(id) = cur else { break };
            let row: Option<(Option<i64>, String)> = st.query_row([id], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            match row {
                Some((Some(parent), name)) => {
                    parts.push(clean_name(&name).to_owned());
                    cur = Some(parent);
                }
                _ => break, // root or unknown node
            }
        }
        parts.reverse();
        Ok(parts)
    }

    // ----- Synced tree -----

    pub fn synced_by_remote(&self, drive: i64, remote_id: &str) -> Result<Option<SyncedRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {SYNCED_COLS} FROM synced WHERE drive_id = ?1 AND remote_id = ?2"
        ))?;
        Ok(st.query_row(params![drive, remote_id], synced_row).optional()?)
    }

    pub fn synced_by_node(&self, node: i64) -> Result<Option<SyncedRow>> {
        let mut st = self
            .conn
            .prepare_cached(&format!("SELECT {SYNCED_COLS} FROM synced WHERE node_id = ?1"))?;
        Ok(st.query_row([node], synced_row).optional()?)
    }

    pub fn synced_put(&self, drive: i64, s: &SyncedRow) -> Result<()> {
        self.conn
            .prepare_cached(
                "INSERT INTO synced (drive_id, remote_id, node_id, parent_remote_id, name, is_folder, hash, etag,
                                     local_size, local_mtime_ns)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT (drive_id, remote_id) DO UPDATE SET
                    node_id = excluded.node_id, parent_remote_id = excluded.parent_remote_id,
                    name = excluded.name, is_folder = excluded.is_folder, hash = excluded.hash,
                    etag = excluded.etag, local_size = excluded.local_size,
                    local_mtime_ns = excluded.local_mtime_ns",
            )?
            .execute(params![
                drive,
                s.remote_id,
                s.node_id,
                s.parent_remote_id,
                s.name,
                s.is_folder,
                s.hash,
                s.etag,
                s.local_size as i64,
                s.local_mtime_ns
            ])?;
        Ok(())
    }

    pub fn synced_forget(&self, drive: i64, remote_id: &str) -> Result<()> {
        self.conn
            .prepare_cached("DELETE FROM synced WHERE drive_id = ?1 AND remote_id = ?2")?
            .execute(params![drive, remote_id])?;
        Ok(())
    }

    pub fn synced_count(&self, drive: i64) -> Result<u64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM synced WHERE drive_id = ?1", [drive], |r| {
                r.get::<_, i64>(0)
            })? as u64)
    }
}
