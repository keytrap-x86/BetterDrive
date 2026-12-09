//! Cross-drive shared folder and shortcut mounts (`shared_mounts` table).

use bd_model::{extract_etag_guid, ItemPermissions, RemoteChange, RemoteItem};
use rusqlite::{params, OptionalExtension, Row, TransactionBehavior};

use crate::{ApplyStats, Result, Store};

/// Virtual folder under drive root holding direct `sharedWithMe` folders without a shortcut.
pub const SHARED_WITH_ME_ROOT_ID: &str = "bd:shared-with-me";

/// Builds the locally unique `items.remote_id` for an item living inside a mounted share.
pub fn mount_item_id(mount_id: i64, target_item_id: &str) -> String {
    format!("mount:{mount_id}:{target_item_id}")
}

pub(crate) const SCHEMA_V14: &str = r#"
-- Cross-drive shared folders and shortcuts: target drive/item coordinates on `items`,
-- plus a `shared_mounts` table storing per-share delta cursors and epochs.
ALTER TABLE items ADD COLUMN remote_drive_id TEXT;
ALTER TABLE items ADD COLUMN remote_item_id TEXT;
ALTER TABLE items ADD COLUMN mount_id INTEGER;

CREATE TABLE shared_mounts (
    mount_id        INTEGER PRIMARY KEY,
    drive_id        INTEGER NOT NULL REFERENCES drives(drive_id) ON DELETE CASCADE,
    anchor_item_id  TEXT NOT NULL,
    target_drive_id TEXT NOT NULL,
    target_item_id  TEXT NOT NULL,
    name            TEXT NOT NULL,
    source_kind     TEXT NOT NULL DEFAULT 'shortcut' CHECK (source_kind IN ('shortcut', 'shared_with_me')),
    sync_mode       TEXT NOT NULL DEFAULT 'delta' CHECK (sync_mode IN ('delta', 'children')),
    delta_link      TEXT,
    resume_link     TEXT,
    remote_epoch    INTEGER NOT NULL DEFAULT 0,
    active_epoch    INTEGER,
    read_only       INTEGER NOT NULL DEFAULT 0,
    inaccessible    INTEGER NOT NULL DEFAULT 0,
    last_error      TEXT,
    UNIQUE (drive_id, anchor_item_id)
);

CREATE INDEX IF NOT EXISTS shared_mounts_drive ON shared_mounts (drive_id);
CREATE INDEX IF NOT EXISTS shared_mounts_target ON shared_mounts (drive_id, target_drive_id, target_item_id);
CREATE INDEX IF NOT EXISTS items_mount ON items (drive_id, mount_id) WHERE mount_id IS NOT NULL;
-- Reset delta cursor once so existing shortcuts receive their `remoteItem` metadata.
UPDATE drives SET delta_link = NULL, resume_link = NULL;
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountSourceKind {
    Shortcut,
    SharedWithMe,
}

impl MountSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MountSourceKind::Shortcut => "shortcut",
            MountSourceKind::SharedWithMe => "shared_with_me",
        }
    }

    fn from_db(s: &str) -> Self {
        match s {
            "shared_with_me" => MountSourceKind::SharedWithMe,
            _ => MountSourceKind::Shortcut,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountSyncMode {
    Delta,
    Children,
}

impl MountSyncMode {
    pub fn as_str(self) -> &'static str {
        match self {
            MountSyncMode::Delta => "delta",
            MountSyncMode::Children => "children",
        }
    }

    fn from_db(s: &str) -> Self {
        match s {
            "children" => MountSyncMode::Children,
            _ => MountSyncMode::Delta,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedMountRow {
    pub mount_id: i64,
    pub drive_id: i64,
    pub anchor_item_id: String,
    pub target_drive_id: String,
    pub target_item_id: String,
    pub name: String,
    pub source_kind: MountSourceKind,
    pub sync_mode: MountSyncMode,
    pub delta_link: Option<String>,
    pub resume_link: Option<String>,
    pub remote_epoch: i64,
    pub active_epoch: Option<i64>,
    pub read_only: bool,
    pub inaccessible: bool,
    pub last_error: Option<String>,
}

const MOUNT_COLS: &str = "mount_id, drive_id, anchor_item_id, target_drive_id, target_item_id, name, source_kind, sync_mode, delta_link, resume_link, remote_epoch, active_epoch, read_only, inaccessible, last_error";

fn mount_row(r: &Row<'_>) -> rusqlite::Result<SharedMountRow> {
    let source_str: String = r.get(6)?;
    let mode_str: String = r.get(7)?;
    Ok(SharedMountRow {
        mount_id: r.get(0)?,
        drive_id: r.get(1)?,
        anchor_item_id: r.get(2)?,
        target_drive_id: r.get(3)?,
        target_item_id: r.get(4)?,
        name: r.get(5)?,
        source_kind: MountSourceKind::from_db(&source_str),
        sync_mode: MountSyncMode::from_db(&mode_str),
        delta_link: r.get(8)?,
        resume_link: r.get(9)?,
        remote_epoch: r.get(10)?,
        active_epoch: r.get(11)?,
        read_only: r.get(12)?,
        inaccessible: r.get(13)?,
        last_error: r.get(14)?,
    })
}

/// Checks whether mounting `(target_drive_id, target_item_id)` at `anchor_item_id`
/// would create a recursive cycle with `anchor_item_id` or any of its ancestors.
pub(crate) fn has_shortcut_cycle_conn(
    conn: &rusqlite::Connection,
    drive_id: i64,
    anchor_item_id: &str,
    target_drive_id: &str,
    target_item_id: &str,
) -> Result<bool> {
    let primary_drive_id: Option<String> = conn
        .query_row("SELECT remote_id FROM drives WHERE drive_id = ?1", [drive_id], |r| {
            r.get(0)
        })
        .optional()?;
    if primary_drive_id.as_deref() == Some(target_drive_id) && anchor_item_id == target_item_id {
        return Ok(true);
    }
    let mut stmt = conn.prepare_cached(
        "SELECT remote_parent_id, remote_drive_id, remote_item_id, mount_id
         FROM items WHERE drive_id = ?1 AND remote_id = ?2",
    )?;
    let mut cur = Some(anchor_item_id.to_owned());
    let mut depth = 0usize;
    while let Some(id) = cur {
        if depth > 4096 {
            return Ok(true);
        }
        struct AncestorRow {
            parent_id: Option<String>,
            remote_drive_id: Option<String>,
            remote_item_id: Option<String>,
        }
        let row = stmt
            .query_row(params![drive_id, id], |r| {
                Ok(AncestorRow {
                    parent_id: r.get(0)?,
                    remote_drive_id: r.get(1)?,
                    remote_item_id: r.get(2)?,
                })
            })
            .optional()?;
        let Some(AncestorRow {
            parent_id,
            remote_drive_id: r_drive,
            remote_item_id: r_item,
        }) = row
        else {
            break;
        };
        if depth > 0 {
            if primary_drive_id.as_deref() == Some(target_drive_id) && id == target_item_id {
                return Ok(true);
            }
            if r_drive.as_deref() == Some(target_drive_id) && r_item.as_deref() == Some(target_item_id) {
                return Ok(true);
            }
        }
        cur = parent_id;
        depth += 1;
    }
    Ok(false)
}

impl Store {
    /// Returns `true` if mounting `(target_drive_id, target_item_id)` at `anchor_item_id`
    /// would form a recursive shortcut cycle.
    pub fn has_shortcut_cycle(
        &self,
        drive_id: i64,
        anchor_item_id: &str,
        target_drive_id: &str,
        target_item_id: &str,
    ) -> Result<bool> {
        has_shortcut_cycle_conn(&self.conn, drive_id, anchor_item_id, target_drive_id, target_item_id)
    }

    /// Registers or updates a cross-drive mount anchored at `anchor_item_id`.
    pub fn upsert_shared_mount(
        &self,
        drive_id: i64,
        anchor_item_id: &str,
        target_drive_id: &str,
        target_item_id: &str,
        name: &str,
        source_kind: MountSourceKind,
    ) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO shared_mounts (drive_id, anchor_item_id, target_drive_id, target_item_id, name, source_kind)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (drive_id, anchor_item_id) DO UPDATE SET
                target_drive_id = excluded.target_drive_id,
                target_item_id = excluded.target_item_id,
                name = excluded.name",
            params![
                drive_id,
                anchor_item_id,
                target_drive_id,
                target_item_id,
                name,
                source_kind.as_str()
            ],
        )?;
        Ok(self.conn.query_row(
            "SELECT mount_id FROM shared_mounts WHERE drive_id = ?1 AND anchor_item_id = ?2",
            params![drive_id, anchor_item_id],
            |r| r.get(0),
        )?)
    }

    /// Mounts a direct `sharedWithMe` folder under a virtual `"Shared with me"` root folder
    /// if `(target_drive_id, target_item_id)` is not already mounted on `drive_id`.
    /// Returns `Ok(Some(mount_id))` if newly mounted, or `Ok(None)` if already mounted or cyclic.
    pub fn mount_shared_with_me_folder(
        &self,
        drive_id: i64,
        target_drive_id: &str,
        target_item_id: &str,
        name: &str,
    ) -> Result<Option<i64>> {
        let already: Option<i64> = self
            .conn
            .query_row(
                "SELECT mount_id FROM shared_mounts
                 WHERE drive_id = ?1 AND target_drive_id = ?2 AND target_item_id = ?3
                 LIMIT 1",
                params![drive_id, target_drive_id, target_item_id],
                |r| r.get(0),
            )
            .optional()?;
        if already.is_some() {
            return Ok(None);
        }
        let Some(root_id) = self.remote_root(drive_id)? else {
            return Ok(None);
        };
        let anchor_id = format!("bd:swm:{target_drive_id}:{target_item_id}");
        if self.has_shortcut_cycle(drive_id, &root_id, target_drive_id, target_item_id)? {
            return Ok(None);
        }
        let mount_id = self.immediate_tx(|conn| {
            let mut seq: i64 =
                conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive_id], |r| r.get(0))?;
            // Ensure virtual "Shared with me" root exists (read-only container).
            seq += 1;
            conn.execute(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder,
                                    remote_size, package, shared, perms, read_only,
                                    remote_deleted, dirty, change_seq, remote_epoch)
                 VALUES (?1, ?2, ?3, 'Shared with me', 1, 0, 0, 1, 0, 1, 0, 1, ?4,
                         (SELECT remote_epoch FROM drives WHERE drive_id = ?1))
                 ON CONFLICT (drive_id, remote_id) DO UPDATE SET remote_deleted = 0",
                params![drive_id, SHARED_WITH_ME_ROOT_ID, root_id, seq],
            )?;
            // Create anchor folder for this shared folder.
            seq += 1;
            conn.execute(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder,
                                    remote_size, package, shared, perms, read_only,
                                    remote_drive_id, remote_item_id,
                                    remote_deleted, dirty, change_seq, remote_epoch)
                 VALUES (?1, ?2, ?3, ?4, 1, 0, 0, 1, 7, 0, ?5, ?6, 0, 1, ?7,
                         (SELECT remote_epoch FROM drives WHERE drive_id = ?1))
                 ON CONFLICT (drive_id, remote_id) DO UPDATE SET
                    name = excluded.name,
                    remote_drive_id = excluded.remote_drive_id,
                    remote_item_id = excluded.remote_item_id,
                    remote_deleted = 0,
                    dirty = 1,
                    change_seq = excluded.change_seq",
                params![
                    drive_id,
                    anchor_id,
                    SHARED_WITH_ME_ROOT_ID,
                    name,
                    target_drive_id,
                    target_item_id,
                    seq
                ],
            )?;
            conn.execute(
                "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                params![drive_id, seq],
            )?;
            conn.execute(
                "INSERT INTO shared_mounts (drive_id, anchor_item_id, target_drive_id, target_item_id, name, source_kind)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'shared_with_me')
                 ON CONFLICT (drive_id, anchor_item_id) DO UPDATE SET
                    name = excluded.name,
                    inaccessible = 0,
                    last_error = NULL",
                params![drive_id, anchor_id, target_drive_id, target_item_id, name],
            )?;
            Ok(conn.query_row(
                "SELECT mount_id FROM shared_mounts WHERE drive_id = ?1 AND anchor_item_id = ?2",
                params![drive_id, anchor_id],
                |r| r.get(0),
            )?)
        })?;
        Ok(Some(mount_id))
    }

    pub fn list_active_mounts(&self, drive_id: i64) -> Result<Vec<SharedMountRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {MOUNT_COLS} FROM shared_mounts
             WHERE drive_id = ?1 AND inaccessible = 0
             ORDER BY mount_id"
        ))?;
        let rows = st.query_map([drive_id], mount_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn list_mounts(&self, drive_id: i64) -> Result<Vec<SharedMountRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {MOUNT_COLS} FROM shared_mounts
             WHERE drive_id = ?1
             ORDER BY mount_id"
        ))?;
        let rows = st.query_map([drive_id], mount_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn get_mount(&self, mount_id: i64) -> Result<Option<SharedMountRow>> {
        let mut st = self
            .conn
            .prepare_cached(&format!("SELECT {MOUNT_COLS} FROM shared_mounts WHERE mount_id = ?1"))?;
        Ok(st.query_row([mount_id], mount_row).optional()?)
    }

    pub fn get_mount_by_anchor(&self, drive_id: i64, anchor_item_id: &str) -> Result<Option<SharedMountRow>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {MOUNT_COLS} FROM shared_mounts
             WHERE drive_id = ?1 AND anchor_item_id = ?2"
        ))?;
        Ok(st.query_row(params![drive_id, anchor_item_id], mount_row).optional()?)
    }

    pub fn is_mount_inaccessible(&self, mount_id: i64) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT inaccessible != 0 FROM shared_mounts WHERE mount_id = ?1",
                [mount_id],
                |r| r.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    pub fn next_mount_delta_request(&self, mount_id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT COALESCE(resume_link, delta_link) FROM shared_mounts WHERE mount_id = ?1",
                [mount_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    pub fn reset_mount_delta(&self, mount_id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE shared_mounts SET delta_link = NULL, resume_link = NULL, active_epoch = NULL WHERE mount_id = ?1",
            [mount_id],
        )?;
        Ok(())
    }

    pub fn set_mount_sync_mode(&self, mount_id: i64, mode: MountSyncMode) -> Result<()> {
        self.conn.execute(
            "UPDATE shared_mounts SET sync_mode = ?2, delta_link = NULL, resume_link = NULL WHERE mount_id = ?1",
            params![mount_id, mode.as_str()],
        )?;
        Ok(())
    }

    /// Marks a mount inaccessible (e.g. after HTTP 403/404 when a share is revoked)
    /// without deleting any local data outside the share.
    pub fn mark_mount_inaccessible(&self, mount_id: i64, error: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE shared_mounts SET inaccessible = 1, last_error = ?2 WHERE mount_id = ?1",
            params![mount_id, error],
        )?;
        Ok(())
    }

    /// Marks a mount and all of its items (including its anchor) read-only.
    pub fn mark_mount_read_only(&self, drive_id: i64, mount_id: i64) -> Result<()> {
        self.immediate_tx(|conn| {
            let anchor: Option<String> = conn
                .query_row(
                    "SELECT anchor_item_id FROM shared_mounts WHERE mount_id = ?1 AND drive_id = ?2",
                    params![mount_id, drive_id],
                    |r| r.get(0),
                )
                .optional()?;
            conn.execute(
                "UPDATE shared_mounts SET read_only = 1 WHERE mount_id = ?1 AND drive_id = ?2",
                params![mount_id, drive_id],
            )?;
            let mut seq: i64 =
                conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive_id], |r| {
                    r.get(0)
                })?;
            seq += 1;
            conn.execute(
                "UPDATE items SET read_only = 1, perms = 0, change_seq = ?3
                 WHERE drive_id = ?1 AND mount_id = ?2 AND remote_deleted = 0",
                params![drive_id, mount_id, seq],
            )?;
            if let Some(anchor_id) = anchor {
                seq += 1;
                conn.execute(
                    "UPDATE items SET read_only = 1, perms = 0, change_seq = ?3
                     WHERE drive_id = ?1 AND remote_id = ?2 AND remote_deleted = 0",
                    params![drive_id, anchor_id, seq],
                )?;
            }
            conn.execute(
                "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                params![drive_id, seq],
            )?;
            Ok(())
        })
    }

    /// Writes one page of a mounted share's delta feed and updates the mount cursor atomically.
    pub fn apply_mount_delta_page(
        &mut self,
        drive_id: i64,
        mount_id: i64,
        changes: &[RemoteChange],
        next_link: Option<&str>,
        delta_link: Option<&str>,
    ) -> Result<ApplyStats> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stats = ApplyStats::default();
        let (mut seq, account_username): (i64, String) = tx.query_row(
            "SELECT d.change_seq, a.username
             FROM drives d JOIN accounts a USING (account_id)
             WHERE d.drive_id = ?1",
            [drive_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let (mut remote_epoch, mut active_epoch, prev_delta, prev_resume, mount_ro): (
            i64,
            Option<i64>,
            Option<String>,
            Option<String>,
            bool,
        ) = tx.query_row(
            "SELECT remote_epoch, active_epoch, delta_link, resume_link, read_only
             FROM shared_mounts WHERE mount_id = ?1 AND drive_id = ?2",
            params![mount_id, drive_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        if prev_delta.is_none() && prev_resume.is_none() && active_epoch.is_none() {
            remote_epoch += 1;
            active_epoch = Some(remote_epoch);
            tx.execute(
                "UPDATE shared_mounts SET remote_epoch = ?2, active_epoch = ?2 WHERE mount_id = ?1",
                params![mount_id, remote_epoch],
            )?;
        }
        let stamp_epoch = active_epoch.unwrap_or(remote_epoch);
        let default_perms_bits = if mount_ro {
            ItemPermissions::READ_ONLY.bits() as i64
        } else {
            ItemPermissions::FULL.bits() as i64
        };
        {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder,
                                    remote_size, remote_etag, remote_ctag, remote_hash,
                                    remote_modified, package, shared, checked_out_by, unique_id,
                                    perms, read_only, remote_drive_id, remote_item_id, mount_id,
                                    remote_deleted, dirty, change_seq, remote_epoch)
                 VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                    (COALESCE(
                        (SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0),
                        ?15
                    ) | (CASE WHEN ?16 != 0 THEN 8 ELSE 0 END)),
                    CASE
                        WHEN ?5 != 0 THEN (((COALESCE((SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0), ?15)) & 1) = 0 OR ((COALESCE((SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0), ?15)) & 16) != 0)
                        ELSE (((COALESCE((SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0), ?15)) & 2) = 0 OR (((COALESCE((SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0), ?15)) | (CASE WHEN ?16 != 0 THEN 8 ELSE 0 END)) & 24) != 0)
                    END,
                    ?17, ?18, ?19,
                    0, 1, ?20, ?21
                 )
                 ON CONFLICT (drive_id, remote_id) DO UPDATE SET
                    dirty = CASE WHEN remote_deleted = 0
                                      AND remote_parent_id IS excluded.remote_parent_id
                                      AND name IS excluded.name
                                      AND is_folder = excluded.is_folder
                                      AND remote_size = excluded.remote_size
                                      AND remote_etag IS excluded.remote_etag
                                      AND remote_ctag IS excluded.remote_ctag
                                      AND remote_hash IS excluded.remote_hash
                                      AND remote_modified IS excluded.remote_modified
                                      AND package = excluded.package
                                      AND shared = excluded.shared
                                      AND checked_out_by IS excluded.checked_out_by
                                      AND remote_drive_id IS excluded.remote_drive_id
                                      AND remote_item_id IS excluded.remote_item_id
                                      AND mount_id IS excluded.mount_id
                                 THEN dirty ELSE 1 END,
                    change_seq = CASE WHEN remote_deleted = 0
                                           AND remote_parent_id IS excluded.remote_parent_id
                                           AND name IS excluded.name
                                           AND is_folder = excluded.is_folder
                                           AND remote_size = excluded.remote_size
                                           AND remote_etag IS excluded.remote_etag
                                           AND remote_ctag IS excluded.remote_ctag
                                           AND remote_hash IS excluded.remote_hash
                                           AND remote_modified IS excluded.remote_modified
                                           AND package = excluded.package
                                           AND shared = excluded.shared
                                           AND checked_out_by IS excluded.checked_out_by
                                           AND remote_drive_id IS excluded.remote_drive_id
                                           AND remote_item_id IS excluded.remote_item_id
                                           AND mount_id IS excluded.mount_id
                                      THEN change_seq ELSE excluded.change_seq END,
                    remote_parent_id = excluded.remote_parent_id,
                    name             = excluded.name,
                    is_folder        = excluded.is_folder,
                    remote_size      = excluded.remote_size,
                    remote_etag      = excluded.remote_etag,
                    remote_ctag      = excluded.remote_ctag,
                    remote_hash      = excluded.remote_hash,
                    remote_modified  = excluded.remote_modified,
                    package          = excluded.package,
                    shared           = excluded.shared,
                    checked_out_by   = excluded.checked_out_by,
                    unique_id        = COALESCE(excluded.unique_id, unique_id),
                    remote_drive_id  = excluded.remote_drive_id,
                    remote_item_id   = excluded.remote_item_id,
                    mount_id         = excluded.mount_id,
                    remote_deleted   = 0,
                    remote_epoch     = excluded.remote_epoch",
            )?;
            let mut delete = tx.prepare_cached(
                "UPDATE items SET remote_deleted = 1, dirty = 1, change_seq = ?3
                 WHERE drive_id = ?1 AND remote_id = ?2 AND mount_id = ?4",
            )?;
            for change in changes {
                match change {
                    RemoteChange::Upsert(it) => {
                        seq += 1;
                        let unique_id = it.etag.as_deref().and_then(extract_etag_guid);
                        let checked_out_other = it.checked_out_by.as_deref().is_some_and(|who| {
                            !who.is_empty()
                                && (account_username.is_empty() || !who.eq_ignore_ascii_case(&account_username))
                        });
                        upsert.execute(params![
                            drive_id,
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
                            default_perms_bits,
                            checked_out_other,
                            it.remote_drive_id,
                            it.remote_item_id,
                            mount_id,
                            seq,
                            stamp_epoch,
                        ])?;
                        stats.upserted += 1;
                    }
                    RemoteChange::Deleted { id } => {
                        let is_folder: Option<bool> = tx
                            .prepare_cached(
                                "SELECT is_folder FROM items
                                 WHERE drive_id = ?1 AND remote_id = ?2 AND mount_id = ?3 AND remote_deleted = 0",
                            )?
                            .query_row(params![drive_id, id, mount_id], |r| r.get(0))
                            .optional()?;
                        if is_folder == Some(true) {
                            let desc_ids: Vec<i64> = {
                                let mut sel = tx.prepare_cached(
                                    "WITH RECURSIVE sub(rid, lid) AS (
                                         SELECT remote_id, local_id FROM items
                                         WHERE drive_id = ?1 AND remote_id = ?2 AND mount_id = ?3 AND remote_deleted = 0
                                         UNION
                                         SELECT i.remote_id, i.local_id
                                         FROM sub CROSS JOIN items i
                                         WHERE i.drive_id = ?1 AND i.remote_parent_id = sub.rid AND i.mount_id = ?3 AND i.remote_deleted = 0
                                     )
                                     SELECT lid FROM sub ORDER BY lid",
                                )?;
                                let rows = sel.query_map(params![drive_id, id, mount_id], |r| r.get(0))?;
                                rows.collect::<rusqlite::Result<_>>()?
                            };
                            let mut mark = tx.prepare_cached(
                                "UPDATE items SET remote_deleted = 1, dirty = 1, change_seq = ?2 WHERE local_id = ?1",
                            )?;
                            for lid in desc_ids {
                                seq += 1;
                                stats.deleted += mark.execute(params![lid, seq])? as u64;
                            }
                        } else {
                            seq += 1;
                            stats.deleted += delete.execute(params![drive_id, id, seq, mount_id])? as u64;
                        }
                    }
                }
            }
        }
        tx.execute(
            "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
            params![drive_id, seq],
        )?;
        let sweep_epoch = if delta_link.is_some() { active_epoch } else { None };
        match delta_link {
            Some(link) if sweep_epoch.is_none() => tx.execute(
                "UPDATE shared_mounts SET delta_link = ?2, resume_link = NULL, active_epoch = NULL WHERE mount_id = ?1",
                params![mount_id, link],
            )?,
            Some(link) => tx.execute(
                "UPDATE shared_mounts SET delta_link = ?2, resume_link = NULL WHERE mount_id = ?1",
                params![mount_id, link],
            )?,
            None => tx.execute(
                "UPDATE shared_mounts SET resume_link = ?2 WHERE mount_id = ?1",
                params![mount_id, next_link],
            )?,
        };
        tx.commit()?;
        if let Some(ep) = sweep_epoch {
            stats.deleted += self.sweep_stale_mount_epoch_chunked(drive_id, mount_id, ep)?;
        }
        Ok(stats)
    }

    /// Starts a paged-children refresh epoch for a Personal OneDrive mount.
    pub fn begin_mount_children_refresh(&self, mount_id: i64) -> Result<i64> {
        self.immediate_tx(|conn| {
            let next_epoch: i64 = conn.query_row(
                "UPDATE shared_mounts
                 SET remote_epoch = remote_epoch + 1, active_epoch = remote_epoch + 1
                 WHERE mount_id = ?1
                 RETURNING remote_epoch",
                [mount_id],
                |r| r.get(0),
            )?;
            Ok(next_epoch)
        })
    }

    /// Writes one page of children discovered during a Personal OneDrive paged-children refresh.
    pub fn apply_mount_children_page(
        &mut self,
        drive_id: i64,
        mount_id: i64,
        epoch: i64,
        items: &[RemoteItem],
    ) -> Result<ApplyStats> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stats = ApplyStats::default();
        let (mut seq, account_username): (i64, String) = tx.query_row(
            "SELECT d.change_seq, a.username
             FROM drives d JOIN accounts a USING (account_id)
             WHERE d.drive_id = ?1",
            [drive_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mount_ro: bool = tx.query_row(
            "SELECT read_only FROM shared_mounts WHERE mount_id = ?1 AND drive_id = ?2",
            params![mount_id, drive_id],
            |r| r.get(0),
        )?;
        let default_perms_bits = if mount_ro {
            ItemPermissions::READ_ONLY.bits() as i64
        } else {
            ItemPermissions::FULL.bits() as i64
        };
        {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder,
                                    remote_size, remote_etag, remote_ctag, remote_hash,
                                    remote_modified, package, shared, checked_out_by, unique_id,
                                    perms, read_only, remote_drive_id, remote_item_id, mount_id,
                                    remote_deleted, dirty, change_seq, remote_epoch)
                 VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                    (COALESCE(
                        (SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0),
                        ?15
                    ) | (CASE WHEN ?16 != 0 THEN 8 ELSE 0 END)),
                    CASE
                        WHEN ?5 != 0 THEN (((COALESCE((SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0), ?15)) & 1) = 0 OR ((COALESCE((SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0), ?15)) & 16) != 0)
                        ELSE (((COALESCE((SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0), ?15)) & 2) = 0 OR (((COALESCE((SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0), ?15)) | (CASE WHEN ?16 != 0 THEN 8 ELSE 0 END)) & 24) != 0)
                    END,
                    ?17, ?18, ?19,
                    0, 1, ?20, ?21
                 )
                 ON CONFLICT (drive_id, remote_id) DO UPDATE SET
                    dirty = CASE WHEN remote_deleted = 0
                                      AND remote_parent_id IS excluded.remote_parent_id
                                      AND name IS excluded.name
                                      AND is_folder = excluded.is_folder
                                      AND remote_size = excluded.remote_size
                                      AND remote_etag IS excluded.remote_etag
                                      AND remote_ctag IS excluded.remote_ctag
                                      AND remote_hash IS excluded.remote_hash
                                      AND remote_modified IS excluded.remote_modified
                                      AND package = excluded.package
                                      AND shared = excluded.shared
                                      AND checked_out_by IS excluded.checked_out_by
                                      AND remote_drive_id IS excluded.remote_drive_id
                                      AND remote_item_id IS excluded.remote_item_id
                                      AND mount_id IS excluded.mount_id
                                 THEN dirty ELSE 1 END,
                    change_seq = CASE WHEN remote_deleted = 0
                                           AND remote_parent_id IS excluded.remote_parent_id
                                           AND name IS excluded.name
                                           AND is_folder = excluded.is_folder
                                           AND remote_size = excluded.remote_size
                                           AND remote_etag IS excluded.remote_etag
                                           AND remote_ctag IS excluded.remote_ctag
                                           AND remote_hash IS excluded.remote_hash
                                           AND remote_modified IS excluded.remote_modified
                                           AND package = excluded.package
                                           AND shared = excluded.shared
                                           AND checked_out_by IS excluded.checked_out_by
                                           AND remote_drive_id IS excluded.remote_drive_id
                                           AND remote_item_id IS excluded.remote_item_id
                                           AND mount_id IS excluded.mount_id
                                      THEN change_seq ELSE excluded.change_seq END,
                    remote_parent_id = excluded.remote_parent_id,
                    name             = excluded.name,
                    is_folder        = excluded.is_folder,
                    remote_size      = excluded.remote_size,
                    remote_etag      = excluded.remote_etag,
                    remote_ctag      = excluded.remote_ctag,
                    remote_hash      = excluded.remote_hash,
                    remote_modified  = excluded.remote_modified,
                    package          = excluded.package,
                    shared           = excluded.shared,
                    checked_out_by   = excluded.checked_out_by,
                    unique_id        = COALESCE(excluded.unique_id, unique_id),
                    remote_drive_id  = excluded.remote_drive_id,
                    remote_item_id   = excluded.remote_item_id,
                    mount_id         = excluded.mount_id,
                    remote_deleted   = 0,
                    remote_epoch     = excluded.remote_epoch",
            )?;
            for it in items {
                seq += 1;
                let unique_id = it.etag.as_deref().and_then(extract_etag_guid);
                let checked_out_other = it.checked_out_by.as_deref().is_some_and(|who| {
                    !who.is_empty() && (account_username.is_empty() || !who.eq_ignore_ascii_case(&account_username))
                });
                upsert.execute(params![
                    drive_id,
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
                    default_perms_bits,
                    checked_out_other,
                    it.remote_drive_id,
                    it.remote_item_id,
                    mount_id,
                    seq,
                    epoch,
                ])?;
                stats.upserted += 1;
            }
        }
        tx.execute(
            "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
            params![drive_id, seq],
        )?;
        tx.commit()?;
        Ok(stats)
    }

    /// Completes a paged-children refresh and sweeps any previously known items in `mount_id`
    /// that were not seen in `epoch`.
    pub fn finish_mount_children_refresh(&self, drive_id: i64, mount_id: i64, epoch: i64) -> Result<u64> {
        self.sweep_stale_mount_epoch_chunked(drive_id, mount_id, epoch)
    }

    fn sweep_stale_mount_epoch_chunked(&self, drive_id: i64, mount_id: i64, epoch: i64) -> Result<u64> {
        const CHUNK: i64 = 2000;
        let mut total = 0u64;
        loop {
            let chunk_deleted = self.immediate_tx(|conn| {
                let stale_ids: Vec<i64> = {
                    let mut sel = conn.prepare_cached(
                        "SELECT local_id FROM items
                         WHERE drive_id = ?1 AND mount_id = ?2 AND remote_deleted = 0
                           AND remote_epoch < ?3
                         ORDER BY local_id LIMIT ?4",
                    )?;
                    let rows = sel.query_map(params![drive_id, mount_id, epoch, CHUNK], |r| r.get(0))?;
                    rows.collect::<rusqlite::Result<_>>()?
                };
                if stale_ids.is_empty() {
                    conn.execute(
                        "UPDATE shared_mounts SET active_epoch = NULL WHERE mount_id = ?1",
                        [mount_id],
                    )?;
                    return Ok(0u64);
                }
                let mut seq: i64 =
                    conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive_id], |r| {
                        r.get(0)
                    })?;
                let mut mark_stale = conn.prepare_cached(
                    "UPDATE items SET remote_deleted = 1, dirty = 1, change_seq = ?2 WHERE local_id = ?1",
                )?;
                let count = stale_ids.len() as u64;
                for lid in stale_ids {
                    seq += 1;
                    mark_stale.execute(params![lid, seq])?;
                }
                conn.execute(
                    "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                    params![drive_id, seq],
                )?;
                Ok(count)
            })?;
            total += chunk_deleted;
            if chunk_deleted == 0 {
                break;
            }
        }
        Ok(total)
    }

    /// Records a locally initiated write to an item inside `mount_id`, preserving
    /// `mount_id`, `remote_drive_id`, `remote_item_id`, and bumping `change_seq`.
    pub fn remote_record_write_in_mount(&self, drive: i64, mount_id: i64, it: &RemoteItem) -> Result<()> {
        let unique_id = it.etag.as_deref().and_then(extract_etag_guid);
        let default_perms = ItemPermissions::FULL.bits() as i64;
        self.immediate_tx(|conn| {
            let seq: i64 = conn.query_row(
                "UPDATE drives SET change_seq = change_seq + 1 WHERE drive_id = ?1 RETURNING change_seq",
                [drive],
                |r| r.get(0),
            )?;
            let mount_epoch: i64 = conn
                .query_row(
                    "SELECT remote_epoch FROM shared_mounts WHERE mount_id = ?1",
                    [mount_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            conn.prepare_cached(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size,
                                    remote_etag, remote_ctag, remote_hash, remote_modified, package, shared,
                                    checked_out_by, unique_id, perms, read_only,
                                    remote_drive_id, remote_item_id, mount_id,
                                    remote_deleted, dirty, change_seq, remote_epoch)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                         COALESCE(
                             (SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0),
                             ?16
                         ),
                         CASE
                             WHEN ?5 != 0 THEN ((COALESCE((SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0), ?16) & 1) = 0 OR (COALESCE((SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0), ?16) & 16) != 0)
                             ELSE ((COALESCE((SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0), ?16) & 2) = 0 OR (COALESCE((SELECT perms & ~8 FROM items WHERE drive_id = ?1 AND remote_id = ?3 AND remote_deleted = 0), ?16) & 24) != 0)
                         END,
                         ?17, ?18, ?19,
                         0, 0, ?15, ?20)
                 ON CONFLICT (drive_id, remote_id) DO UPDATE SET
                    remote_parent_id = excluded.remote_parent_id, name = excluded.name,
                    is_folder = excluded.is_folder, remote_size = excluded.remote_size,
                    remote_etag = excluded.remote_etag, remote_ctag = excluded.remote_ctag,
                    remote_hash = excluded.remote_hash, remote_modified = excluded.remote_modified,
                    package = excluded.package, shared = excluded.shared,
                    checked_out_by = excluded.checked_out_by,
                    unique_id = COALESCE(excluded.unique_id, unique_id),
                    remote_drive_id = excluded.remote_drive_id,
                    remote_item_id = excluded.remote_item_id,
                    mount_id = excluded.mount_id,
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
                it.checked_out_by,
                unique_id,
                seq,
                default_perms,
                it.remote_drive_id,
                it.remote_item_id,
                mount_id,
                mount_epoch
            ])?;
            Ok(())
        })
    }
}
