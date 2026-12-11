//! The engine's three trees: remote (`items`), local (`local_nodes`) and
//! synced (`synced`, the last state both sides agreed on).

use std::borrow::Cow;
use std::collections::HashMap;

use bd_model::{extract_etag_guid, ItemPermissions, RemoteItem};
use rusqlite::{params, Connection, OptionalExtension, Row};
use unicode_normalization::UnicodeNormalization;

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

pub(crate) const SCHEMA_V10: &str = r#"
-- Granular per-item SharePoint/OneDrive permissions bitmask (`ItemPermissions`),
-- SharePoint checkout owner, indexed `unique_id` for O(log N) SharePoint REST permission
-- sync, and library-level permission metadata.
ALTER TABLE items ADD COLUMN perms INTEGER NOT NULL DEFAULT 7;
ALTER TABLE items ADD COLUMN checked_out_by TEXT;
ALTER TABLE items ADD COLUMN unique_id TEXT;
UPDATE items SET perms = 0 WHERE read_only = 1;
CREATE INDEX IF NOT EXISTS items_unique_id ON items (drive_id, unique_id) WHERE unique_id IS NOT NULL;
ALTER TABLE drives ADD COLUMN perms_synced_at INTEGER NOT NULL DEFAULT 0;
ALTER TABLE drives ADD COLUMN force_checkout INTEGER NOT NULL DEFAULT 0;
"#;

pub(crate) const SCHEMA_V11: &str = r#"
-- Partial index for stale-epoch sweeps after full re-enumerations so
-- `sweep_stale_epoch_chunked` avoids full-drive scans and temporary B-tree sorts.
CREATE INDEX IF NOT EXISTS items_stale_epoch
    ON items (drive_id, remote_epoch, local_id)
    WHERE remote_deleted = 0 AND remote_parent_id IS NOT NULL;
"#;

pub(crate) const SCHEMA_V12: &str = r#"
-- SharePoint change log cursor (`GetChanges`), cached SharePoint numeric user ID,
-- and last known root folder effective permissions for incremental permission sync.
ALTER TABLE drives ADD COLUMN perms_change_token TEXT;
ALTER TABLE drives ADD COLUMN current_user_id INTEGER;
ALTER TABLE drives ADD COLUMN root_perms INTEGER;
"#;

pub(crate) const SCHEMA_V13: &str = r#"
-- Track the previous parent and sequence number when an item moves between folders
-- so per-folder change enumerations emit deletions only for items deleted or moved out
-- of the target folder.
ALTER TABLE items ADD COLUMN prev_parent_id TEXT;
ALTER TABLE items ADD COLUMN moved_seq INTEGER NOT NULL DEFAULT 0;
CREATE INDEX IF NOT EXISTS items_parent_seq ON items (drive_id, remote_parent_id, change_seq);
CREATE INDEX IF NOT EXISTS items_prev_parent_seq ON items (drive_id, prev_parent_id, moved_seq) WHERE prev_parent_id IS NOT NULL;
"#;

pub(crate) const SCHEMA_V3: &str = r#"
-- Node parked by the engine under a temporary name: not a rename by the user.
ALTER TABLE local_nodes ADD COLUMN parked INTEGER NOT NULL DEFAULT 0;
CREATE INDEX local_nodes_file ON local_nodes (drive_id, file_id) WHERE file_id <> 0;
"#;

pub(crate) const SCHEMA_V16: &str = r#"
-- Heal stranded CHECKED_OUT_OTHER (bit 8) flags left behind by earlier reactive
-- 423 Locked responses on drives without authoritative SharePoint REST sync, and
-- bump change_seq so mounts refresh stale read-only/lock attributes on disk.
UPDATE drives
SET change_seq = change_seq + 1
WHERE perms_synced_at = 0
  AND EXISTS (
      SELECT 1 FROM items
      WHERE items.drive_id = drives.drive_id
        AND (items.perms & 8) != 0
        AND items.checked_out_by IS NULL
  );

UPDATE items
SET perms = (perms & ~8),
    read_only = CASE
        WHEN is_folder != 0 THEN ((perms & 1) = 0 OR (perms & 16) != 0)
        ELSE ((perms & 2) = 0 OR ((perms & ~8) & 24) != 0)
    END,
    change_seq = (SELECT change_seq FROM drives WHERE drives.drive_id = items.drive_id)
WHERE (perms & 8) != 0
  AND checked_out_by IS NULL
  AND drive_id IN (SELECT drive_id FROM drives WHERE perms_synced_at = 0);
"#;

pub(crate) const SCHEMA_V17: &str = r#"
-- Track whether a folder's direct children have been fetched for lazy on-demand
-- mounting + parallel background fill. Existing rows default to 1 (loaded) so
-- drives populated via full delta keep identical behavior.
ALTER TABLE items ADD COLUMN children_loaded INTEGER NOT NULL DEFAULT 1;
CREATE INDEX IF NOT EXISTS items_unloaded_folders
    ON items (drive_id, remote_id)
    WHERE is_folder = 1 AND remote_deleted = 0 AND children_loaded = 0;
"#;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrivePermsState {
    pub synced_at: i64,
    pub force_checkout: bool,
    pub change_token: Option<String>,
    pub current_user_id: Option<i64>,
    pub root_perms: Option<ItemPermissions>,
}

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
    /// Granular effective permissions (`AddListItems`, `EditListItems`, `DeleteListItems`, checkout lock).
    pub perms: ItemPermissions,
    /// Email/ID of the user who currently has this item checked out on SharePoint, if any.
    pub checked_out_by: Option<String>,
    /// Target drive ID for cross-drive shortcuts and mounted shared items.
    pub remote_drive_id: Option<String>,
    /// Target item ID in `remote_drive_id` for cross-drive shortcuts and mounted shared items.
    pub remote_item_id: Option<String>,
    /// Foreign key to `shared_mounts.mount_id` for items living inside a mounted share.
    pub mount_id: Option<i64>,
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

/// Normalizes a filename to Unicode NFC (OneDrive's canonical form), borrowing
/// without allocation when already NFC (including all ASCII names).
pub(crate) fn to_nfc(name: &str) -> Cow<'_, str> {
    if unicode_normalization::is_nfc(name) {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(name.nfc().collect())
    }
}

/// Resolves the inherited permissions from a live parent folder (stripping
/// `CHECKED_OUT_OTHER`, bit 8), falling back to `default_perms` when `parent_id`
/// is `None` or no live parent row exists.
pub(crate) fn resolve_parent_perms(
    conn: &Connection,
    drive_id: i64,
    parent_id: Option<&str>,
    default_perms: ItemPermissions,
) -> Result<ItemPermissions> {
    let Some(parent_id) = parent_id else {
        return Ok(default_perms);
    };
    let bits: Option<i64> = conn
        .prepare_cached("SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?2 AND remote_deleted = 0")?
        .query_row(params![drive_id, parent_id], |r| r.get(0))
        .optional()?;
    Ok(match bits {
        Some(b) => ItemPermissions::from_bits(u8::try_from(b).unwrap_or(default_perms.bits())),
        None => default_perms,
    })
}

pub(crate) const REMOTE_PUT_SQL: &str =
    "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size,
                        remote_etag, remote_ctag, remote_hash, remote_modified, package, shared,
                        checked_out_by, unique_id, perms, read_only,
                        remote_drive_id, remote_item_id,
                        remote_deleted, dirty, remote_epoch)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, 0, 0,
             (SELECT remote_epoch FROM drives WHERE drive_id = ?1))
     ON CONFLICT (drive_id, remote_id) DO UPDATE SET
        remote_parent_id = excluded.remote_parent_id, name = excluded.name,
        is_folder = excluded.is_folder, remote_size = excluded.remote_size,
        remote_etag = excluded.remote_etag, remote_ctag = excluded.remote_ctag,
        remote_hash = excluded.remote_hash, remote_modified = excluded.remote_modified,
        package = excluded.package, shared = excluded.shared,
        checked_out_by = excluded.checked_out_by,
        unique_id = COALESCE(excluded.unique_id, unique_id),
        remote_drive_id = COALESCE(excluded.remote_drive_id, remote_drive_id),
        remote_item_id = COALESCE(excluded.remote_item_id, remote_item_id),
        remote_deleted = 0, dirty = 0, remote_epoch = excluded.remote_epoch";

pub(crate) const REMOTE_RECORD_WRITE_SQL: &str =
    "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size,
                        remote_etag, remote_ctag, remote_hash, remote_modified, package, shared,
                        checked_out_by, unique_id, perms, read_only,
                        remote_drive_id, remote_item_id,
                        remote_deleted, dirty, change_seq, remote_epoch)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?19, ?20, 0, 0, ?17, ?18)
     ON CONFLICT (drive_id, remote_id) DO UPDATE SET
        prev_parent_id = CASE
            WHEN remote_deleted = 0 AND remote_parent_id IS NOT excluded.remote_parent_id
            THEN remote_parent_id
            ELSE prev_parent_id
        END,
        moved_seq = CASE
            WHEN remote_deleted = 0 AND remote_parent_id IS NOT excluded.remote_parent_id
            THEN excluded.change_seq
            ELSE moved_seq
        END,
        remote_parent_id = excluded.remote_parent_id, name = excluded.name,
        is_folder = excluded.is_folder, remote_size = excluded.remote_size,
        remote_etag = excluded.remote_etag, remote_ctag = excluded.remote_ctag,
        remote_hash = excluded.remote_hash, remote_modified = excluded.remote_modified,
        package = excluded.package, shared = excluded.shared,
        checked_out_by = excluded.checked_out_by,
        unique_id = COALESCE(excluded.unique_id, unique_id),
        remote_drive_id = COALESCE(excluded.remote_drive_id, remote_drive_id),
        remote_item_id = COALESCE(excluded.remote_item_id, remote_item_id),
        remote_deleted = 0, dirty = 0, change_seq = excluded.change_seq,
        remote_epoch = excluded.remote_epoch";

const REMOTE_COLS: &str = "local_id, remote_id, remote_parent_id, name, is_folder, remote_size, remote_hash, remote_etag, remote_deleted, package, remote_modified, read_only, shared, perms, checked_out_by, remote_drive_id, remote_item_id, mount_id";
const LOCAL_COLS: &str = "node_id, parent_node, name, is_folder, size, mtime_ns, hash, present, file_id, parked";
const SYNCED_COLS: &str =
    "remote_id, node_id, parent_remote_id, name, is_folder, hash, etag, local_size, local_mtime_ns";

fn remote_row(r: &Row<'_>) -> rusqlite::Result<RemoteRow> {
    let is_folder: bool = r.get(4)?;
    let perms = ItemPermissions::from_bits(r.get::<_, i64>(13)? as u8);
    Ok(RemoteRow {
        local_id: r.get(0)?,
        id: r.get(1)?,
        parent_id: r.get(2)?,
        name: r.get(3)?,
        is_folder,
        size: r.get::<_, i64>(5)? as u64,
        hash: r.get(6)?,
        etag: r.get(7)?,
        deleted: r.get(8)?,
        package: r.get(9)?,
        modified: r.get(10)?,
        read_only: perms.is_read_only(is_folder) || r.get::<_, bool>(11)?,
        shared: r.get(12)?,
        perms,
        checked_out_by: r.get(14)?,
        remote_drive_id: r.get(15)?,
        remote_item_id: r.get(16)?,
        mount_id: r.get(17)?,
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
    pub fn in_transaction<T, E: From<crate::StoreError>>(
        &self,
        f: impl FnOnce() -> std::result::Result<T, E>,
    ) -> std::result::Result<T, E> {
        let nested = !self.conn.is_autocommit();
        if nested {
            self.conn
                .execute_batch("SAVEPOINT bd_tx")
                .map_err(crate::StoreError::from)?;
        } else {
            self.conn
                .execute_batch("BEGIN IMMEDIATE")
                .map_err(crate::StoreError::from)?;
        }
        match f() {
            Ok(v) => {
                if nested {
                    self.conn
                        .execute_batch("RELEASE SAVEPOINT bd_tx")
                        .map_err(crate::StoreError::from)?;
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
            let is_folder: bool = r.get(5)?;
            let perms = ItemPermissions::from_bits(r.get::<_, i64>(14)? as u8);
            Ok((
                r.get(0)?,
                RemoteRow {
                    local_id: r.get(1)?,
                    id: r.get(2)?,
                    parent_id: r.get(3)?,
                    name: r.get(4)?,
                    is_folder,
                    size: r.get::<_, i64>(6)? as u64,
                    hash: r.get(7)?,
                    etag: r.get(8)?,
                    deleted: r.get(9)?,
                    package: r.get(10)?,
                    modified: r.get(11)?,
                    read_only: perms.is_read_only(is_folder) || r.get::<_, bool>(12)?,
                    shared: r.get(13)?,
                    perms,
                    checked_out_by: r.get(15)?,
                    remote_drive_id: r.get(16)?,
                    remote_item_id: r.get(17)?,
                    mount_id: r.get(18)?,
                },
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Items changed after `anchor` that affect `parent_id` (updated/deleted children of
    /// `parent_id`, or items moved out of `parent_id`), oldest first.
    pub fn remote_changes_since_in_parent(
        &self,
        drive: i64,
        parent_id: &str,
        anchor: i64,
        limit: u32,
    ) -> Result<Vec<(i64, RemoteRow)>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT CASE
                        WHEN remote_parent_id = ?2 AND change_seq > ?3 THEN change_seq
                        ELSE moved_seq
                    END AS eff_seq,
                    {REMOTE_COLS}
             FROM items
             WHERE drive_id = ?1
               AND (
                   (remote_parent_id = ?2 AND change_seq > ?3)
                   OR (prev_parent_id = ?2 AND moved_seq > ?3 AND (remote_parent_id IS NOT ?2 OR remote_deleted = 1))
               )
             ORDER BY eff_seq ASC
             LIMIT ?4"
        ))?;
        let rows = st.query_map(params![drive, parent_id, anchor, limit], |r| {
            let is_folder: bool = r.get(5)?;
            let perms = ItemPermissions::from_bits(r.get::<_, i64>(14)? as u8);
            Ok((
                r.get(0)?,
                RemoteRow {
                    local_id: r.get(1)?,
                    id: r.get(2)?,
                    parent_id: r.get(3)?,
                    name: r.get(4)?,
                    is_folder,
                    size: r.get::<_, i64>(6)? as u64,
                    hash: r.get(7)?,
                    etag: r.get(8)?,
                    deleted: r.get(9)?,
                    package: r.get(10)?,
                    modified: r.get(11)?,
                    read_only: perms.is_read_only(is_folder) || r.get::<_, bool>(12)?,
                    shared: r.get(13)?,
                    perms,
                    checked_out_by: r.get(15)?,
                    remote_drive_id: r.get(16)?,
                    remote_item_id: r.get(17)?,
                    mount_id: r.get(18)?,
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

    /// Live child of a remote folder, by name (NFC-normalized and ASCII case-insensitive, like OneDrive).
    pub fn remote_child(&self, drive: i64, parent_id: &str, name: &str) -> Result<Option<RemoteRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {REMOTE_COLS} FROM items
             WHERE drive_id = ?1 AND remote_parent_id = ?2 AND name = ?3 COLLATE NOCASE
               AND remote_deleted = 0 LIMIT 1"
        ))?;
        let nfc = to_nfc(name);
        if let Some(row) = st
            .query_row(params![drive, parent_id, nfc.as_ref()], remote_row)
            .optional()?
        {
            return Ok(Some(row));
        }
        if matches!(nfc, Cow::Owned(_)) {
            return Ok(st.query_row(params![drive, parent_id, name], remote_row).optional()?);
        }
        Ok(None)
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
            let mut seq: i64 = conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| {
                r.get(0)
            })?;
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
    /// On INSERT, inherits the parent folder's permissions (minus checkout lock) so newly
    /// created items inside restricted SharePoint folders (e.g. Contribute without Delete)
    /// immediately reflect the folder's effective permissions.
    pub fn remote_put(&self, drive: i64, it: &RemoteItem) -> Result<()> {
        let unique_id = it.etag.as_deref().and_then(extract_etag_guid);
        let perms = resolve_parent_perms(&self.conn, drive, it.parent_id.as_deref(), ItemPermissions::FULL)?;
        let read_only = perms.is_read_only(it.is_folder);
        self.conn.prepare_cached(REMOTE_PUT_SQL)?.execute(params![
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
            it.checked_out_by,
            unique_id,
            perms.bits() as i64,
            read_only,
            it.remote_drive_id,
            it.remote_item_id,
        ])?;
        Ok(())
    }

    /// Like `remote_put`, and also lists it among the changes: system
    /// integrations (Finder) will see it at the next “what is new?”.
    pub fn remote_record_write(&self, drive: i64, it: &RemoteItem) -> Result<()> {
        let unique_id = it.etag.as_deref().and_then(extract_etag_guid);
        self.immediate_tx(|conn| {
            let (seq, remote_epoch): (i64, i64) = conn.query_row(
                "UPDATE drives SET change_seq = change_seq + 1 WHERE drive_id = ?1 RETURNING change_seq, remote_epoch",
                [drive],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let perms = resolve_parent_perms(conn, drive, it.parent_id.as_deref(), ItemPermissions::FULL)?;
            let read_only = perms.is_read_only(it.is_folder);
            conn.prepare_cached(REMOTE_RECORD_WRITE_SQL)?.execute(params![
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
                it.checked_out_by,
                unique_id,
                perms.bits() as i64,
                read_only,
                seq,
                remote_epoch,
                it.remote_drive_id,
                it.remote_item_id,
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
                    conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| {
                        r.get(0)
                    })?;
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
                    conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| {
                        r.get(0)
                    })?;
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
        let perms = if read_only {
            ItemPermissions::READ_ONLY
        } else {
            ItemPermissions::FULL
        };
        let _ = self.remote_set_perms(drive, id, perms)?;
        Ok(())
    }

    /// Sets exact granular `ItemPermissions` on one item, bumping `change_seq` only if changed.
    pub fn remote_set_perms(&self, drive: i64, id: &str, perms: ItemPermissions) -> Result<bool> {
        self.remote_update_perms(drive, id, |_| perms)
    }

    fn remote_update_perms(
        &self,
        drive: i64,
        id: &str,
        update: impl FnOnce(ItemPermissions) -> ItemPermissions,
    ) -> Result<bool> {
        let mut update = Some(update);
        self.immediate_tx(|conn| {
            let row: Option<(bool, i64, bool)> = conn
                .prepare_cached("SELECT is_folder, perms, read_only FROM items WHERE drive_id = ?1 AND remote_id = ?2")?
                .query_row(params![drive, id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            let Some((is_folder, old_bits, old_read_only)) = row else {
                return Ok(false);
            };
            let current = ItemPermissions::from_bits(u8::try_from(old_bits).unwrap_or(ItemPermissions::FULL.bits()));
            let next = update.take().expect("called once")(current);
            let new_bits = next.bits() as i64;
            let read_only = next.is_read_only(is_folder);
            if old_bits == new_bits && old_read_only == read_only {
                return Ok(false);
            }
            let seq: i64 = conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| {
                r.get::<_, i64>(0)
            })? + 1;
            conn.execute(
                "UPDATE items SET perms = ?3, read_only = ?4, change_seq = ?5
                 WHERE drive_id = ?1 AND remote_id = ?2",
                params![drive, id, new_bits, read_only, seq],
            )?;
            conn.execute(
                "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                params![drive, seq],
            )?;
            Ok(true)
        })
    }

    /// Clears a single permission bit (e.g. `ADD` after a 403 on create, `DELETE` after a 403 on delete).
    pub fn remote_clear_perm_bit(&self, drive: i64, id: &str, bit: u8) -> Result<bool> {
        self.remote_update_perms(drive, id, |p| p.without(bit))
    }

    /// Sets a single permission/lock bit (e.g. `CHECKED_OUT_OTHER` after a 423 Locked response).
    pub fn remote_set_perm_bit(&self, drive: i64, id: &str, bit: u8) -> Result<bool> {
        self.remote_update_perms(drive, id, |p| p.with(bit))
    }

    /// Unix timestamp (seconds) when SharePoint REST permissions were last synced for this drive.
    pub fn drive_perms_synced_at(&self, drive: i64) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT perms_synced_at FROM drives WHERE drive_id = ?1", [drive], |r| {
                r.get(0)
            })?)
    }

    /// Loads the persisted SharePoint permission sync state (last sync time, `ForceCheckout`,
    /// `GetChanges` token, cached SharePoint numeric user ID, and last root permissions).
    pub fn drive_perms_state(&self, drive: i64) -> Result<DrivePermsState> {
        Ok(self.conn.query_row(
            "SELECT perms_synced_at, force_checkout, perms_change_token, current_user_id, root_perms
             FROM drives WHERE drive_id = ?1",
            [drive],
            |r| {
                let root_bits: Option<i64> = r.get(4)?;
                Ok(DrivePermsState {
                    synced_at: r.get(0)?,
                    force_checkout: r.get(1)?,
                    change_token: r.get(2)?,
                    current_user_id: r.get(3)?,
                    root_perms: root_bits.map(|b| ItemPermissions::from_bits(b as u8)),
                })
            },
        )?)
    }

    /// Records the last SharePoint REST permission sync timestamp and library `ForceCheckout` flag.
    pub fn drive_set_perms_meta(&self, drive: i64, synced_at: i64, force_checkout: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE drives SET perms_synced_at = ?2, force_checkout = ?3 WHERE drive_id = ?1",
            params![drive, synced_at, force_checkout],
        )?;
        Ok(())
    }

    /// Persists the SharePoint permission sync state after an incremental check or full sweep.
    pub fn drive_set_perms_state(
        &self,
        drive: i64,
        synced_at: i64,
        force_checkout: bool,
        change_token: Option<&str>,
        current_user_id: Option<i64>,
        root_perms: Option<ItemPermissions>,
    ) -> Result<()> {
        let root_bits = root_perms.map(|p| p.bits() as i64);
        self.conn.execute(
            "UPDATE drives
             SET perms_synced_at = ?2,
                 force_checkout = ?3,
                 perms_change_token = ?4,
                 current_user_id = ?5,
                 root_perms = ?6
             WHERE drive_id = ?1",
            params![
                drive,
                synced_at,
                force_checkout,
                change_token,
                current_user_id,
                root_bits
            ],
        )?;
        Ok(())
    }

    /// Ensures existing rows upgraded from older schemas have `unique_id` populated from `remote_etag`.
    pub fn backfill_unique_ids(&self, drive: i64) -> Result<usize> {
        let missing: Vec<(i64, String)> = {
            let mut sel = self.conn.prepare_cached(
                "SELECT local_id, remote_etag FROM items
                 WHERE drive_id = ?1 AND unique_id IS NULL AND remote_etag IS NOT NULL AND remote_deleted = 0",
            )?;
            let rows = sel.query_map([drive], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if missing.is_empty() {
            return Ok(0);
        }
        let mut updated = 0usize;
        for chunk in missing.chunks(2000) {
            self.immediate_tx(|conn| {
                let mut upd = conn.prepare_cached("UPDATE items SET unique_id = ?2 WHERE local_id = ?1")?;
                for (lid, etag) in chunk {
                    if let Some(guid) = extract_etag_guid(etag) {
                        upd.execute(params![lid, guid])?;
                        updated += 1;
                    }
                }
                Ok(())
            })?;
        }
        Ok(updated)
    }

    /// Applies one streamed page of SharePoint REST `EffectiveBasePermissions` updates
    /// (matched by indexed `unique_id`, plus optional root folder permissions).
    /// Fetches existing rows in a batched read BEFORE opening `immediate_tx`, skips opening
    /// a write transaction when nothing changed, and bumps `change_seq` ONLY for rows whose
    /// effective permissions changed.
    pub fn remote_apply_sharepoint_perms_page(
        &self,
        drive: i64,
        root_perms: Option<ItemPermissions>,
        by_unique_id: &HashMap<String, ItemPermissions>,
    ) -> Result<usize> {
        let (changed, _) = self.remote_apply_sharepoint_perms_page_inner(drive, root_perms, by_unique_id)?;
        Ok(changed)
    }

    pub(crate) fn remote_apply_sharepoint_perms_page_inner(
        &self,
        drive: i64,
        root_perms: Option<ItemPermissions>,
        by_unique_id: &HashMap<String, ItemPermissions>,
    ) -> Result<(usize, usize)> {
        // Phase 1: read-only batched lookup outside any write transaction.
        let mut pending: Vec<(i64, i64, bool)> = Vec::new();
        let mut select_queries = 0usize;

        if let Some(rp) = root_perms {
            select_queries += 1;
            let root: Option<(i64, i64)> = self
                .conn
                .prepare_cached(
                    "SELECT local_id, perms FROM items
                     WHERE drive_id = ?1 AND remote_parent_id IS NULL AND remote_deleted = 0 LIMIT 1",
                )?
                .query_row([drive], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            if let Some((lid, old_bits)) = root {
                let new_bits = rp.bits() as i64;
                if old_bits != new_bits {
                    pending.push((lid, new_bits, rp.is_read_only(true)));
                }
            }
        }

        if !by_unique_id.is_empty() {
            // Stay comfortably below SQLite's 32,766 variable limit (a standard 2,000-item page runs in 1 query).
            const BATCH_SIZE: usize = 10_000;
            let keys: Vec<&str> = by_unique_id.keys().map(String::as_str).collect();
            for chunk in keys.chunks(BATCH_SIZE) {
                select_queries += 1;
                let mut sql = String::with_capacity(110 + chunk.len() * 2);
                sql.push_str(
                    "SELECT unique_id, local_id, is_folder, perms FROM items \
                     WHERE drive_id = ?1 AND remote_deleted = 0 AND unique_id IS NOT NULL AND unique_id IN (",
                );
                for i in 0..chunk.len() {
                    if i > 0 {
                        sql.push(',');
                    }
                    sql.push('?');
                }
                sql.push(')');

                let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + chunk.len());
                params_vec.push(&drive);
                for guid in chunk {
                    params_vec.push(guid);
                }

                let mut stmt = self.conn.prepare(&sql)?;
                let mut rows = stmt.query(params_vec.as_slice())?;
                while let Some(row) = rows.next()? {
                    let guid: String = row.get(0)?;
                    let lid: i64 = row.get(1)?;
                    let is_folder: bool = row.get(2)?;
                    let old_bits: i64 = row.get(3)?;
                    if let Some(perms) = by_unique_id.get(&guid) {
                        let new_bits = perms.bits() as i64;
                        if old_bits != new_bits {
                            pending.push((lid, new_bits, perms.is_read_only(is_folder)));
                        }
                    }
                }
            }
        }

        if pending.is_empty() {
            return Ok((0, select_queries));
        }

        // Phase 2: open an IMMEDIATE write transaction only when at least one row changed.
        let changed = self.immediate_tx(|conn| {
            let mut seq: i64 = conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| {
                r.get(0)
            })?;
            let start_seq = seq;
            let mut upd = conn
                .prepare_cached("UPDATE items SET perms = ?2, read_only = ?3, change_seq = ?4 WHERE local_id = ?1")?;
            let mut changed = 0usize;
            for &(lid, new_bits, read_only) in &pending {
                seq += 1;
                upd.execute(params![lid, new_bits, read_only, seq])?;
                changed += 1;
            }
            if seq != start_seq {
                conn.execute(
                    "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                    params![drive, seq],
                )?;
            }
            Ok(changed)
        })?;
        Ok((changed, select_queries))
    }

    /// Applies library-wide root permissions (and `ForceCheckout`) to every live item on
    /// a drive when item-level SharePoint REST enumeration is unavailable (fallback path).
    pub fn remote_apply_drive_default_perms(&self, drive: i64, perms: ItemPermissions) -> Result<usize> {
        let targets: Vec<(i64, bool)> = {
            let mut sel = self.conn.prepare_cached(
                "SELECT local_id, is_folder FROM items
                 WHERE drive_id = ?1 AND remote_deleted = 0 AND perms != ?2
                 ORDER BY local_id",
            )?;
            let rows = sel.query_map(params![drive, perms.bits() as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if targets.is_empty() {
            return Ok(0);
        }
        let bits = perms.bits() as i64;
        for chunk in targets.chunks(2000) {
            self.immediate_tx(|conn| {
                let mut seq: i64 =
                    conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| {
                        r.get(0)
                    })?;
                let mut upd = conn.prepare_cached(
                    "UPDATE items SET perms = ?2, read_only = ?3, change_seq = ?4 WHERE local_id = ?1",
                )?;
                for &(lid, is_folder) in chunk {
                    seq += 1;
                    upd.execute(params![lid, bits, perms.is_read_only(is_folder), seq])?;
                }
                conn.execute(
                    "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                    params![drive, seq],
                )?;
                Ok(())
            })?;
        }
        Ok(targets.len())
    }

    /// Clears cached reactive read-only flags on a drive (e.g. on an explicit user refresh
    /// for drives without authoritative SharePoint REST permission sync) so newly granted
    /// permissions take effect immediately. Preserves `REQUIRE_CHECKOUT` and authoritative
    /// SharePoint checkout locks (`checked_out_by IS NOT NULL`), while clearing any stranded
    /// `CHECKED_OUT_OTHER` bit whose `checked_out_by` is NULL.
    pub fn remote_clear_read_only(&self, drive: i64) -> Result<usize> {
        let full = ItemPermissions::FULL.bits() as i64;
        let targets: Vec<(i64, bool, i64, bool, bool)> = {
            let mut sel = self.conn.prepare_cached(
                "SELECT local_id, is_folder, perms, read_only, checked_out_by IS NOT NULL FROM items
                 WHERE drive_id = ?1 AND remote_deleted = 0
                   AND (
                       (perms & ?2) != ?2
                       OR (read_only = 1 AND (perms & 24) = 0)
                       OR ((perms & 8) != 0 AND checked_out_by IS NULL)
                   )
                 ORDER BY local_id",
            )?;
            let rows = sel.query_map(params![drive, full], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if targets.is_empty() {
            return Ok(0);
        }
        let mut changed = 0usize;
        for chunk in targets.chunks(2000) {
            self.immediate_tx(|conn| {
                let mut seq: i64 =
                    conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive], |r| {
                        r.get(0)
                    })?;
                let start_seq = seq;
                let mut upd = conn.prepare_cached(
                    "UPDATE items SET perms = ?2, read_only = ?3, change_seq = ?4 WHERE local_id = ?1",
                )?;
                for &(lid, is_folder, old_bits, old_ro, has_checkout_owner) in chunk {
                    let preserved_mask = if has_checkout_owner {
                        ItemPermissions::CHECKED_OUT_OTHER | ItemPermissions::REQUIRE_CHECKOUT
                    } else {
                        ItemPermissions::REQUIRE_CHECKOUT
                    };
                    let restored = ItemPermissions::from_bits(
                        (u8::try_from(old_bits).unwrap_or(0) & preserved_mask) | ItemPermissions::FULL.bits(),
                    );
                    let new_bits = restored.bits() as i64;
                    let new_ro = restored.is_read_only(is_folder);
                    if new_bits != old_bits || new_ro != old_ro {
                        seq += 1;
                        upd.execute(params![lid, new_bits, new_ro, seq])?;
                        changed += 1;
                    }
                }
                if seq != start_seq {
                    conn.execute(
                        "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                        params![drive, seq],
                    )?;
                }
                Ok(())
            })?;
        }
        Ok(changed)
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

    /// End of scan: everything not seen has disappeared from the disk, and any
    /// present, clean, non-root node missing a `synced` link (e.g. stranded by
    /// an earlier crash) is marked dirty so reconciliation picks it up again.
    pub fn local_finish_scan(&self, drive: i64, scan: i64) -> Result<usize> {
        self.immediate_tx(|conn| {
            let absent = conn.execute(
                "UPDATE local_nodes SET present = 0, dirty = 1
                 WHERE drive_id = ?1 AND present = 1 AND seen_scan <> ?2 AND parent_node IS NOT NULL",
                params![drive, scan],
            )?;
            conn.execute(
                "UPDATE local_nodes SET dirty = 1
                 WHERE drive_id = ?1 AND present = 1 AND dirty = 0 AND parent_node IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM synced WHERE synced.node_id = local_nodes.node_id)",
                params![drive],
            )?;
            Ok(absent)
        })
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

#[cfg(test)]
mod tests {
    use super::*;
    use bd_model::AccountKind;

    fn setup() -> (Store, i64) {
        let store = Store::open_in_memory().unwrap();
        let acc = store
            .upsert_account(AccountKind::Business, Some("tenant-1"), "alice@example.com")
            .unwrap();
        let drive = store.upsert_drive(acc, "drive-1").unwrap();
        (store, drive)
    }

    fn remote_item(id: &str, parent: Option<&str>, name: &str, is_folder: bool) -> RemoteItem {
        RemoteItem {
            id: id.into(),
            parent_id: parent.map(str::to_owned),
            name: name.into(),
            is_folder,
            size: if is_folder { 0 } else { 128 },
            etag: Some("\"{11111111-2222-3333-4444-555555555555},1\"".into()),
            ctag: Some("c1".into()),
            quick_xor_hash: Some("hash-1".into()),
            modified: Some("2026-01-01T00:00:00Z".into()),
            package: false,
            shared: false,
            checked_out_by: None,
            remote_drive_id: None,
            remote_item_id: None,
        }
    }

    #[test]
    fn clean_name_strips_tombstone_suffix() {
        assert_eq!(clean_name("report.docx"), "report.docx");
        assert_eq!(clean_name(&format!("report.docx{TOMBSTONE_MARK}42")), "report.docx");
    }

    #[test]
    fn transactions_commit_rollback_and_nest_with_savepoints() {
        let (store, drive) = setup();
        store.begin().unwrap();
        store.remote_put(drive, &remote_item("r1", None, "root", true)).unwrap();
        store.rollback().unwrap();
        assert!(store.remote_get(drive, "r1").unwrap().is_none());

        store.begin().unwrap();
        store.remote_put(drive, &remote_item("r1", None, "root", true)).unwrap();
        store.commit().unwrap();
        assert!(store.remote_get(drive, "r1").unwrap().is_some());

        // Scoped transaction with nested failing savepoint preserves outer work.
        store
            .in_transaction::<_, crate::StoreError>(|| {
                store
                    .remote_put(drive, &remote_item("outer", Some("r1"), "outer.txt", false))
                    .unwrap();
                let inner: Result<()> = store.in_transaction(|| {
                    store
                        .remote_put(drive, &remote_item("inner", Some("r1"), "inner.txt", false))
                        .unwrap();
                    Err(crate::StoreError::SchemaTooNew(999))
                });
                assert!(inner.is_err());
                Ok(())
            })
            .unwrap();
        assert!(store.remote_get(drive, "outer").unwrap().is_some());
        assert!(store.remote_get(drive, "inner").unwrap().is_none());
    }

    #[test]
    fn remote_tree_crud_queries_pagination_and_cascade_delete() {
        let (store, drive) = setup();
        store
            .remote_put(drive, &remote_item("root", None, "root", true))
            .unwrap();
        assert_eq!(store.remote_root(drive).unwrap().as_deref(), Some("root"));

        let mut pkg = remote_item("onenote", Some("root"), "Notebook", true);
        pkg.package = true;
        store
            .remote_record_write(drive, &remote_item("dir_b", Some("root"), "beta", true))
            .unwrap();
        store
            .remote_record_write(drive, &remote_item("dir_a", Some("root"), "Alpha", true))
            .unwrap();
        store.remote_record_write(drive, &pkg).unwrap();
        store
            .remote_record_write(drive, &remote_item("f1", Some("dir_a"), "Doc.txt", false))
            .unwrap();
        store
            .remote_record_write(drive, &remote_item("f2", Some("dir_a"), "Notes.txt", false))
            .unwrap();

        // Case-insensitive lookup and child folder listing (excludes packages and files, sorted NOCASE).
        assert_eq!(store.remote_child(drive, "dir_a", "doc.TXT").unwrap().unwrap().id, "f1");
        let folders: Vec<String> = store
            .remote_child_folders(drive, "root")
            .unwrap()
            .into_iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(folders, vec!["dir_a", "dir_b"]);
        assert!(store.remote_has_live_children(drive, "dir_a").unwrap());
        assert!(!store.remote_has_live_children(drive, "dir_b").unwrap());

        // Paginated children listing.
        let page1 = store.remote_children_page(drive, "root", 0, 2).unwrap();
        assert_eq!(page1.len(), 2);
        let page2 = store
            .remote_children_page(drive, "root", page1.last().unwrap().local_id, 2)
            .unwrap();
        assert_eq!(page2.len(), 1);

        // Dirty flag helpers.
        assert!(!store.remote_is_dirty(drive, "f1").unwrap());
        store.remote_set_dirty(drive, "f1", true).unwrap();
        assert!(store.remote_is_dirty(drive, "f1").unwrap());
        let dirty = store.dirty_remote(drive, 0, 10).unwrap();
        assert_eq!(dirty.len(), 1);
        assert_eq!(dirty[0].id, "f1");

        // Cascade delete marks direct children deleted and dirty.
        let cascaded = store.remote_cascade_delete(drive, "dir_a").unwrap();
        assert_eq!(cascaded, 2);
        assert!(store.remote_get(drive, "f1").unwrap().unwrap().deleted);
        assert!(store.remote_is_dirty(drive, "f2").unwrap());
        assert!(!store.remote_has_live_children(drive, "dir_a").unwrap());

        // Recursive remote_record_delete deletes folder + descendants cleanly (dirty = 0).
        store
            .remote_record_write(drive, &remote_item("sub", Some("dir_b"), "Sub", true))
            .unwrap();
        store
            .remote_record_write(drive, &remote_item("leaf", Some("sub"), "leaf.txt", false))
            .unwrap();
        let before_seq = store.change_anchor(drive).unwrap();
        let deleted_count = store.remote_record_delete(drive, "dir_b").unwrap();
        assert_eq!(deleted_count, 3);
        let changes = store.remote_changes_since(drive, before_seq, 10).unwrap();
        assert_eq!(changes.len(), 3);
        assert!(changes.iter().all(|(_, r)| r.deleted));

        // remote_forget removes row entirely.
        store.remote_forget(drive, "leaf").unwrap();
        assert!(store.remote_get(drive, "leaf").unwrap().is_none());
    }

    #[test]
    fn remote_permissions_backfill_and_drive_perms_meta() {
        let (store, drive) = setup();
        store
            .remote_put(drive, &remote_item("root", None, "root", true))
            .unwrap();
        store
            .remote_put(drive, &remote_item("f1", Some("root"), "a.txt", false))
            .unwrap();
        store
            .remote_put(drive, &remote_item("f2", Some("root"), "b.txt", false))
            .unwrap();

        // Clear/set individual bits and read-only toggle.
        assert!(store
            .remote_clear_perm_bit(drive, "f1", ItemPermissions::DELETE)
            .unwrap());
        assert!(!store
            .remote_clear_perm_bit(drive, "f1", ItemPermissions::DELETE)
            .unwrap());
        let f1 = store.remote_get(drive, "f1").unwrap().unwrap();
        assert!(!f1.perms.can_delete());
        assert!(f1.perms.can_edit());

        assert!(store
            .remote_set_perm_bit(drive, "f1", ItemPermissions::CHECKED_OUT_OTHER)
            .unwrap());
        assert!(store.remote_get(drive, "f1").unwrap().unwrap().read_only);
        // Mark f1 with an authoritative SharePoint checkout owner so remote_clear_read_only preserves it.
        store
            .conn
            .execute(
                "UPDATE items SET checked_out_by = 'colleague@example.com' WHERE drive_id = ?1 AND remote_id = 'f1'",
                [drive],
            )
            .unwrap();

        // Add f3 with an orphaned CHECKED_OUT_OTHER bit (no checked_out_by, e.g. legacy reactive 423).
        store
            .remote_put(drive, &remote_item("f3", Some("root"), "c.txt", false))
            .unwrap();
        assert!(store
            .remote_set_perm_bit(drive, "f3", ItemPermissions::CHECKED_OUT_OTHER)
            .unwrap());
        assert!(store.remote_get(drive, "f3").unwrap().unwrap().read_only);

        store.remote_set_read_only(drive, "f2", true).unwrap();
        assert!(store.remote_get(drive, "f2").unwrap().unwrap().read_only);

        // remote_clear_read_only restores FULL bits, preserves authoritative checkouts (f1),
        // and clears orphaned reactive locks without a checkout owner (f3).
        let cleared = store.remote_clear_read_only(drive).unwrap();
        assert_eq!(cleared, 3);
        let f1_after = store.remote_get(drive, "f1").unwrap().unwrap();
        assert_ne!(f1_after.perms.bits() & ItemPermissions::DELETE, 0);
        assert!(f1_after.perms.is_checked_out_other());
        assert!(!f1_after.perms.can_delete()); // still locked by another user's checkout
        let f2_after = store.remote_get(drive, "f2").unwrap().unwrap();
        assert!(!f2_after.read_only);
        let f3_after = store.remote_get(drive, "f3").unwrap().unwrap();
        assert!(!f3_after.perms.is_checked_out_other());
        assert!(f3_after.perms.can_delete());
        assert!(!f3_after.read_only);

        // Drive-wide default perms fallback.
        let applied = store
            .remote_apply_drive_default_perms(drive, ItemPermissions::READ_ONLY)
            .unwrap();
        assert_eq!(applied, 4);
        assert_eq!(
            store
                .remote_apply_drive_default_perms(drive, ItemPermissions::READ_ONLY)
                .unwrap(),
            0
        );

        // Drive perms metadata.
        assert_eq!(store.drive_perms_synced_at(drive).unwrap(), 0);
        store.drive_set_perms_meta(drive, 1_700_000_000, true).unwrap();
        assert_eq!(store.drive_perms_synced_at(drive).unwrap(), 1_700_000_000);

        // Backfill unique_id when NULL on upgraded rows.
        store
            .conn
            .execute("UPDATE items SET unique_id = NULL WHERE drive_id = ?1", [drive])
            .unwrap();
        let backfilled = store.backfill_unique_ids(drive).unwrap();
        assert_eq!(backfilled, 4);
        assert_eq!(store.backfill_unique_ids(drive).unwrap(), 0);
    }

    #[test]
    fn local_tree_scan_tombstones_renames_paths_and_forget() {
        let (store, drive) = setup();
        let root = store.local_root(drive).unwrap();
        assert_eq!(store.local_root(drive).unwrap(), root);

        let scan1 = store.next_scan_id(drive).unwrap();
        assert_eq!(scan1, 1);

        let dir = store.local_seen(drive, root, "Docs", true, 0, 100, 10, scan1).unwrap();
        let file = store
            .local_seen(drive, dir, "a.txt", false, 50, 200, 20, scan1)
            .unwrap();
        store.local_set_hash(file, "h1").unwrap();
        store.local_set_dirty(file, false).unwrap();
        assert_eq!(store.local_path(file).unwrap(), vec!["Docs", "a.txt"]);
        assert!(store.local_has_present_children(dir).unwrap());
        assert!(store.local_has_children(dir).unwrap());

        // Rescanning identical file preserves hash and clean state.
        let scan2 = store.next_scan_id(drive).unwrap();
        assert_eq!(
            store.local_seen(drive, root, "Docs", true, 0, 100, 10, scan2).unwrap(),
            dir
        );
        assert_eq!(
            store
                .local_seen(drive, dir, "a.txt", false, 50, 200, 20, scan2)
                .unwrap(),
            file
        );
        let row = store.local_get(file).unwrap().unwrap();
        assert_eq!(row.hash.as_deref(), Some("h1"));
        assert!(store
            .dirty_local(drive, 0, 10)
            .unwrap()
            .iter()
            .all(|r| r.node_id != file));

        // Modifying size/mtime clears hash and marks dirty.
        store
            .local_seen(drive, dir, "a.txt", false, 60, 250, 20, scan2)
            .unwrap();
        let row = store.local_get(file).unwrap().unwrap();
        assert!(row.hash.is_none());
        assert_eq!(row.size, 60);
        assert!(store
            .dirty_local(drive, 0, 10)
            .unwrap()
            .iter()
            .any(|r| r.node_id == file));

        // Replacing a file with a folder of the same name tombstones the old file.
        let dir_replacing = store.local_seen(drive, dir, "a.txt", true, 0, 300, 30, scan2).unwrap();
        assert_ne!(dir_replacing, file);
        let old = store.local_get(file).unwrap().unwrap();
        assert!(old.name.contains(TOMBSTONE_MARK));
        assert_eq!(store.local_path(file).unwrap(), vec!["Docs", "a.txt"]);

        // local_keep_subtree preserves unread subtrees across local_finish_scan.
        let scan3 = store.next_scan_id(drive).unwrap();
        assert_eq!(store.local_rename_candidates(drive, 0, false, scan3).unwrap().len(), 0);
        let candidates = store.local_rename_candidates(drive, 20, false, scan3).unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].node_id, file);

        store.local_renamed(file, root, "renamed.txt", 400, scan3).unwrap();
        assert_eq!(store.local_path(file).unwrap(), vec!["renamed.txt"]);

        store.local_keep_subtree(drive, dir, scan3).unwrap();
        let vanished = store.local_finish_scan(drive, scan3).unwrap();
        assert_eq!(vanished, 0);

        // Mark absent, revive, move (parked), insert, set_stat, and forget cascade.
        store.local_mark_absent(file).unwrap();
        assert!(!store.local_get(file).unwrap().unwrap().present);
        store.local_revive(file).unwrap();
        assert!(store.local_get(file).unwrap().unwrap().present);

        store.local_move(file, dir, ".parked", true).unwrap();
        let moved = store.local_get(file).unwrap().unwrap();
        assert!(moved.parked);
        assert_eq!(moved.parent_node, Some(dir));

        let inserted = store
            .local_insert(drive, dir, "written.txt", false, 10, 500, 99, Some("h99"))
            .unwrap();
        store.local_set_stat(inserted, 15, 550, 100, Some("h100")).unwrap();
        let ins = store.local_get(inserted).unwrap().unwrap();
        assert_eq!((ins.size, ins.file_id, ins.hash.as_deref()), (15, 100, Some("h100")));

        store.local_forget(dir).unwrap();
        assert!(store.local_get(dir).unwrap().is_none());
        assert!(store.local_get(inserted).unwrap().is_none());
    }

    #[test]
    fn synced_tree_put_upsert_lookup_count_and_forget() {
        let (store, drive) = setup();
        let root = store.local_root(drive).unwrap();
        let node = store
            .local_insert(drive, root, "doc.txt", false, 42, 1000, 7, Some("h1"))
            .unwrap();

        let initial = SyncedRow {
            remote_id: "rem-1".into(),
            node_id: node,
            parent_remote_id: Some("root".into()),
            name: "doc.txt".into(),
            is_folder: false,
            hash: Some("h1".into()),
            etag: Some("e1".into()),
            local_size: 42,
            local_mtime_ns: 1000,
        };
        store.synced_put(drive, &initial).unwrap();
        assert_eq!(store.synced_count(drive).unwrap(), 1);

        let by_rem = store.synced_by_remote(drive, "rem-1").unwrap().unwrap();
        assert_eq!(by_rem.node_id, node);
        assert_eq!(by_rem.etag.as_deref(), Some("e1"));

        let by_node = store.synced_by_node(node).unwrap().unwrap();
        assert_eq!(by_node.remote_id, "rem-1");

        // Upsert updates existing synced row in place.
        let updated = SyncedRow {
            etag: Some("e2".into()),
            local_size: 84,
            ..initial
        };
        store.synced_put(drive, &updated).unwrap();
        assert_eq!(store.synced_count(drive).unwrap(), 1);
        let after = store.synced_by_remote(drive, "rem-1").unwrap().unwrap();
        assert_eq!(after.etag.as_deref(), Some("e2"));
        assert_eq!(after.local_size, 84);

        store.synced_forget(drive, "rem-1").unwrap();
        assert_eq!(store.synced_count(drive).unwrap(), 0);
        assert!(store.synced_by_node(node).unwrap().is_none());
    }

    #[test]
    fn remote_child_and_effective_child_match_nfd_against_nfc() {
        let (store, drive) = setup();
        store
            .remote_put(drive, &remote_item("root", None, "root", true))
            .unwrap();
        store
            .remote_put(drive, &remote_item("vid", Some("root"), "Vid\u{00E9}os", true))
            .unwrap();
        store
            .remote_put(drive, &remote_item("pj", Some("root"), "Pi\u{00E8}ces jointes", true))
            .unwrap();

        // NFD decomposed names must match NFC rows in both remote_child and effective_child.
        assert_eq!(
            store.remote_child(drive, "root", "Vide\u{0301}os").unwrap().unwrap().id,
            "vid"
        );
        assert_eq!(
            store
                .remote_child(drive, "root", "Pie\u{0300}ces jointes")
                .unwrap()
                .unwrap()
                .id,
            "pj"
        );
        assert_eq!(
            store
                .effective_child(drive, "root", "Vide\u{0301}os")
                .unwrap()
                .unwrap()
                .id,
            "vid"
        );
        assert_eq!(
            store
                .effective_child(drive, "root", "Pie\u{0300}ces jointes")
                .unwrap()
                .unwrap()
                .id,
            "pj"
        );
    }

    #[test]
    fn schema_v16_heals_stranded_reactive_423_locks_while_preserving_real_checkouts() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        {
            let store = Store::open(&db_path).unwrap();
            let acc = store
                .upsert_account(AccountKind::Personal, None, "user@example.com")
                .unwrap();
            let personal_drive = store.upsert_drive(acc, "personal-drive").unwrap();
            let sp_drive = store.upsert_drive(acc, "sp-drive").unwrap();

            store
                .remote_put(personal_drive, &remote_item("root", None, "root", true))
                .unwrap();
            store
                .remote_put(personal_drive, &remote_item("stuck", Some("root"), "deck.pptx", false))
                .unwrap();
            store
                .remote_put(
                    personal_drive,
                    &remote_item("checked_out", Some("root"), "co.docx", false),
                )
                .unwrap();
            store
                .remote_put(sp_drive, &remote_item("sp_root", None, "root", true))
                .unwrap();
            store
                .remote_put(sp_drive, &remote_item("sp_file", Some("sp_root"), "sp.docx", false))
                .unwrap();

            // Simulate pre-v16 stranded reactive 423 lock (bit 8, checked_out_by IS NULL, perms_synced_at = 0).
            store
                .remote_set_perm_bit(personal_drive, "stuck", ItemPermissions::CHECKED_OUT_OTHER)
                .unwrap();
            // Simulate genuine checkout (checked_out_by IS NOT NULL).
            store
                .remote_set_perm_bit(personal_drive, "checked_out", ItemPermissions::CHECKED_OUT_OTHER)
                .unwrap();
            store
                .conn
                .execute(
                    "UPDATE items SET checked_out_by = 'alice@example.com' WHERE drive_id = ?1 AND remote_id = 'checked_out'",
                    [personal_drive],
                )
                .unwrap();
            // Simulate SharePoint drive with REST perms sync (perms_synced_at > 0).
            store.drive_set_perms_meta(sp_drive, 1_700_000_000, false).unwrap();
            store
                .remote_set_perm_bit(sp_drive, "sp_file", ItemPermissions::CHECKED_OUT_OTHER)
                .unwrap();

            // Rewind schema & user_version to v15 so reopening runs SCHEMA_V16 -> SCHEMA_V17.
            store
                .conn
                .execute_batch(
                    "DROP INDEX IF EXISTS items_unloaded_folders;
                     ALTER TABLE items DROP COLUMN children_loaded;
                     PRAGMA user_version = 15;",
                )
                .unwrap();
        }

        let reopened = Store::open(&db_path).unwrap();
        let drives = reopened.list_drives().unwrap();
        let personal_drive = drives.iter().find(|d| d.kind == "personal").unwrap().drive_id;
        let sp_drive = drives.iter().find(|d| d.drive_id != personal_drive).unwrap().drive_id;

        let stuck = reopened.remote_get(personal_drive, "stuck").unwrap().unwrap();
        assert!(!stuck.perms.is_checked_out_other(), "stranded 423 lock must be healed");
        assert!(stuck.perms.can_delete());
        assert!(!stuck.read_only);

        let checked_out = reopened.remote_get(personal_drive, "checked_out").unwrap().unwrap();
        assert!(
            checked_out.perms.is_checked_out_other(),
            "real checkout must stay locked"
        );
        assert!(checked_out.read_only);

        let sp_file = reopened.remote_get(sp_drive, "sp_file").unwrap().unwrap();
        assert!(
            sp_file.perms.is_checked_out_other(),
            "SharePoint REST checkout must stay locked"
        );
    }
}
