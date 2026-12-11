//! SQLite state database. It is the only local source of truth: no in-memory
//! structure holds the whole tree.

use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use bd_model::{extract_etag_guid, AccountKind, ItemPermissions, RemoteChange};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("unknown database schema (version {0}), newer than this binary")]
    SchemaTooNew(i64),
    #[error("operation cancelled")]
    Cancelled,
}

impl StoreError {
    /// True when SQLite reported a malformed database file or corrupted index/table B-tree.
    pub fn is_corrupt(&self) -> bool {
        matches!(
            self,
            Self::Sqlite(rusqlite::Error::SqliteFailure(err, _))
                if matches!(
                    err.code,
                    rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
                )
        )
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

const SCHEMA_VERSION: i64 = 17;

mod mounts;
pub mod onedrive_import;
pub mod outbox;
mod trees;
pub use mounts::{mount_item_id, MountSourceKind, MountSyncMode, SharedMountRow, SHARED_WITH_ME_ROOT_ID};
pub use onedrive_import::{
    compute_spo_drive_item_id, extract_spo_drive_prefix4, find_scope_for_folder, inspect_onedrive_db_scopes,
    unix_secs_to_rfc3339, OneDriveDbImportReport, OneDriveDbMatch, OneDriveDbScope,
};
pub use outbox::{
    is_provisional_id, provisional_seq, IdRemap, PendingOp, PendingOpKind, PendingOverlay, PROVISIONAL_PREFIX,
};
pub use trees::{clean_name, DrivePermsState, LocalRow, RemoteRow, SyncedRow};

const APPLY_DELTA_UPSERT_SQL: &str = "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder,
                        remote_size, remote_etag, remote_ctag, remote_hash,
                        remote_modified, package, shared, checked_out_by, unique_id,
                        perms, read_only, remote_drive_id, remote_item_id,
                        remote_deleted, dirty, change_seq, remote_epoch)
     VALUES (
        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
        ?15, ?16, ?20, ?21, 0, 1, ?18, ?19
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
                          AND perms = (CASE
                              WHEN ?17 != 0 THEN (perms | 8)
                              WHEN checked_out_by IS NOT NULL THEN (perms & ~8)
                              ELSE perms
                          END)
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
                               AND perms = (CASE
                                   WHEN ?17 != 0 THEN (perms | 8)
                                   WHEN checked_out_by IS NOT NULL THEN (perms & ~8)
                                   ELSE perms
                               END)
                          THEN change_seq ELSE excluded.change_seq END,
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
        perms            = CASE
            WHEN ?17 != 0 THEN (perms | 8)
            WHEN checked_out_by IS NOT NULL THEN (perms & ~8)
            ELSE perms
        END,
        read_only        = CASE
            WHEN excluded.is_folder != 0 THEN ((perms & 1) = 0 OR (perms & 16) != 0)
            ELSE ((perms & 2) = 0 OR ((CASE
                WHEN ?17 != 0 THEN (perms | 8)
                WHEN checked_out_by IS NOT NULL THEN (perms & ~8)
                ELSE perms
            END) & 24) != 0)
        END,
        remote_deleted   = 0,
        remote_epoch     = excluded.remote_epoch
     RETURNING change_seq";

/// Remote columns only for now; the “local” and “synced” sets of the
/// three-tree model come with `bd-sync`.
const SCHEMA_V1: &str = r#"
CREATE TABLE accounts (
    account_id  INTEGER PRIMARY KEY,
    kind        TEXT NOT NULL CHECK (kind IN ('personal', 'business')),
    tenant_id   TEXT,
    username    TEXT NOT NULL,
    UNIQUE (kind, username)
);

CREATE TABLE drives (
    drive_id     INTEGER PRIMARY KEY,
    account_id   INTEGER NOT NULL REFERENCES accounts(account_id) ON DELETE CASCADE,
    remote_id    TEXT NOT NULL,
    local_root   TEXT,
    delta_link   TEXT,
    -- Link to resume an interrupted enumeration (nextLink of the last page written).
    resume_link  TEXT,
    UNIQUE (account_id, remote_id)
);

CREATE TABLE items (
    local_id          INTEGER PRIMARY KEY,
    drive_id          INTEGER NOT NULL REFERENCES drives(drive_id) ON DELETE CASCADE,
    remote_id         TEXT NOT NULL,
    remote_parent_id  TEXT,
    name              TEXT NOT NULL,
    is_folder         INTEGER NOT NULL,
    remote_size       INTEGER NOT NULL DEFAULT 0,
    remote_etag       TEXT,
    remote_ctag       TEXT,
    remote_hash       TEXT,
    remote_modified   TEXT,
    remote_deleted    INTEGER NOT NULL DEFAULT 0,
    dirty             INTEGER NOT NULL DEFAULT 1,
    UNIQUE (drive_id, remote_id)
);

CREATE INDEX items_parent ON items (drive_id, remote_parent_id);
CREATE INDEX items_dirty  ON items (drive_id) WHERE dirty = 1;
"#;

pub struct Store {
    pub(crate) conn: Connection,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ApplyStats {
    pub upserted: u64,
    pub deleted: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DriveCounts {
    pub files: u64,
    pub folders: u64,
    pub bytes: u64,
    pub dirty: u64,
}

#[derive(Debug, Clone)]
pub struct DriveSummary {
    pub drive_id: i64,
    pub username: String,
    pub kind: String,
    pub has_delta_link: bool,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        let started = Instant::now();
        let is_file = !path.as_os_str().is_empty() && path != Path::new(":memory:");
        if is_file {
            // Pre-create with 0600 or tighten an existing DB file before SQLite opens it.
            let _ = bd_model::private_fs::open_private(path)?;
        }
        let store = Self::init(Connection::open(path)?)?;
        if is_file {
            bd_model::private_fs::tighten_file_if_exists(path)?;
            for suffix in ["-wal", "-shm"] {
                let mut sidecar = path.as_os_str().to_os_string();
                sidecar.push(suffix);
                bd_model::private_fs::tighten_file_if_exists(Path::new(&sidecar))?;
            }
            tracing::info!(
                target: "bd::store",
                db = %path.file_name().and_then(|n| n.to_str()).unwrap_or("state.db"),
                schema_version = SCHEMA_VERSION,
                duration_ms = started.elapsed().as_millis() as u64,
                "store opened"
            );
        }
        Ok(store)
    }

    /// Opens a read-only SQLite WAL connection for concurrent metadata queries.
    /// The database must already exist and have been initialized in WAL mode by [`Store::open`].
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let conn =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(std::time::Duration::from_secs(15))?;
        conn.pragma_update(None, "query_only", true)?;
        conn.pragma_update(None, "cache_size", -1024)?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> Result<Self> {
        // Set busy timeout BEFORE journal_mode=WAL: switching journal mode acquires a lock
        // and would immediately fail with SQLITE_BUSY if another process holds the DB.
        conn.busy_timeout(std::time::Duration::from_secs(15))?;
        // WAL: concurrent readers (UI, File Provider extension) while writing.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        // Cap WAL file growth and checkpoint every 1000 pages (~4 MiB).
        conn.pragma_update(None, "journal_size_limit", 64 * 1024 * 1024_i64)?;
        conn.pragma_update(None, "wal_autocheckpoint", 1000_i64)?;
        // Page cache cap: 1 MiB (negative value means KiB) to keep RSS small across multiple accounts/connections.
        conn.pragma_update(None, "cache_size", -1024)?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        // Migrations in order: a database at version N gets steps N.. .
        let steps: [&str; 17] = [
            SCHEMA_V1,
            trees::SCHEMA_V2,
            trees::SCHEMA_V3,
            trees::SCHEMA_V4,
            trees::SCHEMA_V5,
            trees::SCHEMA_V6,
            trees::SCHEMA_V7,
            trees::SCHEMA_V8,
            trees::SCHEMA_V9,
            trees::SCHEMA_V10,
            trees::SCHEMA_V11,
            trees::SCHEMA_V12,
            trees::SCHEMA_V13,
            mounts::SCHEMA_V14,
            outbox::SCHEMA_V15,
            trees::SCHEMA_V16,
            trees::SCHEMA_V17,
        ];
        if !(0..=SCHEMA_VERSION).contains(&version) {
            tracing::warn!(
                target: "bd::store",
                version,
                supported = SCHEMA_VERSION,
                "database schema newer than binary"
            );
            return Err(StoreError::SchemaTooNew(version));
        }
        if version < SCHEMA_VERSION {
            let migrate_started = Instant::now();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
            if !(0..=SCHEMA_VERSION).contains(&current) {
                tracing::warn!(
                    target: "bd::store",
                    version = current,
                    supported = SCHEMA_VERSION,
                    "database schema newer than binary"
                );
                return Err(StoreError::SchemaTooNew(current));
            }
            if current < SCHEMA_VERSION {
                let pending = steps[current as usize..].join("\n");
                tx.execute_batch(&format!("{pending}\nPRAGMA user_version = {SCHEMA_VERSION};"))?;
            }
            tx.commit()?;
            if current < SCHEMA_VERSION {
                tracing::info!(
                    target: "bd::store",
                    from = current,
                    to = SCHEMA_VERSION,
                    duration_ms = migrate_started.elapsed().as_millis() as u64,
                    "schema migrated"
                );
            }
        }
        Ok(Self { conn })
    }

    /// Forgets every account, drive and item: the state after "unlink this
    /// computer". The file and its schema stay.
    pub fn forget_everything(&self) -> Result<()> {
        self.immediate_tx(|conn| {
            // Delete in child-to-parent order so foreign_keys remains ON and rollback is safe.
            for table in [
                "pending_ops",
                "pending_id_remaps",
                "shared_mounts",
                "synced",
                "local_nodes",
                "items",
                "drives",
                "accounts",
            ] {
                conn.execute(&format!("DELETE FROM \"{table}\""), [])?;
            }
            Ok(())
        })?;
        self.checkpoint_wal();
        Ok(())
    }

    /// Best-effort passive WAL checkpoint so long-running syncs never leave a giant WAL file.
    pub fn checkpoint_wal(&self) {
        let started = Instant::now();
        match self.conn.query_row("PRAGMA wal_checkpoint(PASSIVE);", [], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?))
        }) {
            Ok((busy, log, checkpointed)) => {
                let duration_ms = started.elapsed().as_millis() as u64;
                if busy != 0 || duration_ms >= 200 {
                    tracing::warn!(
                        target: "bd::store",
                        busy,
                        log_frames = log,
                        checkpointed_frames = checkpointed,
                        duration_ms,
                        "wal checkpoint slow or busy"
                    );
                } else if log > 0 {
                    tracing::debug!(
                        target: "bd::store",
                        busy,
                        log_frames = log,
                        checkpointed_frames = checkpointed,
                        duration_ms,
                        "wal checkpoint complete"
                    );
                }
            }
            Err(err) => {
                tracing::debug!(
                    target: "bd::store",
                    duration_ms = started.elapsed().as_millis() as u64,
                    err = %err,
                    "wal checkpoint failed"
                );
            }
        }
    }

    /// Asks SQLite to release non-essential cached pages and scratch buffers back to the allocator.
    pub fn shrink_memory(&self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
    }

    /// Rebuilds secondary SQLite indexes (`REINDEX`) and verifies basic B-tree integrity.
    /// Returns `Ok(true)` when `PRAGMA quick_check(1)` passes after `REINDEX`.
    pub fn try_repair_indexes(&mut self) -> Result<bool> {
        let started = Instant::now();
        tracing::warn!(target: "bd::store", "SQLite corruption detected; running REINDEX");
        self.conn.execute_batch("REINDEX;")?;
        let check: String = self.conn.query_row("PRAGMA quick_check(1);", [], |r| r.get(0))?;
        let ok = check.eq_ignore_ascii_case("ok");
        let duration_ms = started.elapsed().as_millis() as u64;
        if ok {
            tracing::info!(
                target: "bd::store",
                duration_ms,
                "SQLite secondary indexes rebuilt cleanly"
            );
        } else {
            tracing::warn!(
                target: "bd::store",
                duration_ms,
                quick_check = %check,
                "SQLite REINDEX completed but integrity check still failed"
            );
        }
        Ok(ok)
    }

    /// Moves an unrecoverable SQLite database (and any `-wal`/`-shm` sidecars) aside with a
    /// `.corrupt.<unix_secs>` suffix and initializes a clean replacement database at `path`.
    pub fn quarantine_and_recreate(path: &Path) -> Result<Self> {
        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("state.db");
        let mut moved = Vec::new();
        for suffix in ["", "-wal", "-shm"] {
            let mut src = path.as_os_str().to_os_string();
            src.push(suffix);
            let src_path = Path::new(&src);
            let dst_name = format!("{file_name}{suffix}.corrupt.{ts}");
            let dst_path = path.with_file_name(dst_name);
            match std::fs::rename(src_path, &dst_path) {
                Ok(()) => moved.push(dst_path.display().to_string()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::Io(err)),
            }
        }
        tracing::warn!(
            target: "bd::store",
            db = %path.display(),
            quarantined = ?moved,
            "quarantined corrupted SQLite database and recreating clean store"
        );
        Self::open(path)
    }

    pub fn upsert_account(&self, kind: AccountKind, tenant_id: Option<&str>, username: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO accounts (kind, tenant_id, username) VALUES (?1, ?2, ?3)
             ON CONFLICT (kind, username) DO UPDATE SET tenant_id = excluded.tenant_id",
            params![kind.as_str(), tenant_id, username],
        )?;
        Ok(self.conn.query_row(
            "SELECT account_id FROM accounts WHERE kind = ?1 AND username = ?2",
            params![kind.as_str(), username],
            |r| r.get(0),
        )?)
    }

    pub fn upsert_drive(&self, account_id: i64, remote_id: &str) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO drives (account_id, remote_id) VALUES (?1, ?2)
             ON CONFLICT (account_id, remote_id) DO NOTHING",
            params![account_id, remote_id],
        )?;
        Ok(self.conn.query_row(
            "SELECT drive_id FROM drives WHERE account_id = ?1 AND remote_id = ?2",
            params![account_id, remote_id],
            |r| r.get(0),
        )?)
    }

    /// True once at least one full enumeration has finished (`delta_link` is set).
    pub fn has_completed_initial_sync(&self, drive_id: i64) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT delta_link IS NOT NULL FROM drives WHERE drive_id = ?1",
                [drive_id],
                |r| r.get::<_, bool>(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    /// Link to use for the next delta request: resume an interrupted enumeration
    /// first, otherwise the last `deltaLink`, otherwise `None` (start from scratch).
    pub fn next_delta_request(&self, drive_id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT COALESCE(resume_link, delta_link) FROM drives WHERE drive_id = ?1",
                [drive_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Writes a delta page and its cursor in a single transaction: after a hard
    /// stop we resume exactly at the next page, with no gap and no duplicate.
    /// Automatically attempts a one-shot `REINDEX` repair if SQLite reports a
    /// corrupted secondary index during upsert.
    pub fn apply_delta_page(
        &mut self,
        drive_id: i64,
        changes: &[RemoteChange],
        next_link: Option<&str>,
        delta_link: Option<&str>,
    ) -> Result<ApplyStats> {
        match self.apply_delta_page_once(drive_id, changes, next_link, delta_link) {
            Ok(stats) => Ok(stats),
            Err(err) if err.is_corrupt() => {
                tracing::warn!(
                    target: "bd::store",
                    drive_id,
                    err = %err,
                    "apply_delta_page hit SQLite corruption; attempting REINDEX recovery"
                );
                if matches!(self.try_repair_indexes(), Ok(true)) {
                    self.apply_delta_page_once(drive_id, changes, next_link, delta_link)
                } else {
                    Err(err)
                }
            }
            Err(err) => Err(err),
        }
    }

    fn apply_delta_page_once(
        &mut self,
        drive_id: i64,
        changes: &[RemoteChange],
        next_link: Option<&str>,
        delta_link: Option<&str>,
    ) -> Result<ApplyStats> {
        let started = Instant::now();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stats = ApplyStats::default();
        let (mut seq, mut remote_epoch, mut active_epoch, prev_delta, prev_resume, force_checkout, account_username): (
            i64,
            i64,
            Option<i64>,
            Option<String>,
            Option<String>,
            bool,
            String,
        ) = tx.query_row(
            "SELECT d.change_seq, d.remote_epoch, d.active_epoch, d.delta_link, d.resume_link, d.force_checkout, a.username
             FROM drives d JOIN accounts a USING (account_id)
             WHERE d.drive_id = ?1",
            [drive_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )?;
        // Starting a fresh full enumeration (first sync or after 410 Gone reset):
        // bump remote_epoch so items absent from the completed enumeration can be swept.
        if prev_delta.is_none() && prev_resume.is_none() && active_epoch.is_none() {
            remote_epoch += 1;
            active_epoch = Some(remote_epoch);
            tx.execute(
                "UPDATE drives SET remote_epoch = ?2, active_epoch = ?2 WHERE drive_id = ?1",
                params![drive_id, remote_epoch],
            )?;
        }
        let stamp_epoch = active_epoch.unwrap_or(remote_epoch);
        let default_perms = if force_checkout {
            ItemPermissions::FULL.with(ItemPermissions::REQUIRE_CHECKOUT)
        } else {
            ItemPermissions::FULL
        };
        let pending_targets: std::collections::HashSet<String> = {
            let mut sel = tx.prepare_cached("SELECT DISTINCT target_id FROM pending_ops WHERE drive_id = ?1")?;
            let rows = sel.query_map([drive_id], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        {
            // On INSERT of a brand-new item, inherit the parent folder's permissions (or drive default)
            // so new items inside read-only SharePoint folders are immediately protected before the next
            // SharePoint REST permissions pass. Parent permissions are cached per delta page in Rust so
            // each distinct parent folder runs at most one SQLite lookup.
            // On UPDATE of an existing item, PRESERVE existing `perms` so SharePoint REST permissions
            // are never wiped out by routine Graph delta events. Update `CHECKED_OUT_OTHER` (bit 8)
            // when Graph reports a checkout by someone else, or clear bit 8 when Graph transitions
            // `checked_out_by` from non-NULL back to NULL (leaving SharePoint REST's bit 8 intact
            // when Graph omits the `publication` facet).
            let mut parent_perms_cache: HashMap<&str, ItemPermissions> = HashMap::new();
            let mut upsert = tx.prepare_cached(APPLY_DELTA_UPSERT_SQL)?;
            let mut prev_parent = tx.prepare_cached(
                "SELECT remote_parent_id FROM items
                 WHERE drive_id = ?1 AND remote_id = ?2 AND remote_deleted = 0",
            )?;
            let mut touch_parent = tx.prepare_cached(
                "UPDATE items SET change_seq = ?3
                 WHERE drive_id = ?1 AND remote_id = ?2 AND remote_deleted = 0",
            )?;
            let mut upsert_mount = tx.prepare_cached(
                "INSERT INTO shared_mounts (drive_id, anchor_item_id, target_drive_id, target_item_id, name, source_kind)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'shortcut')
                 ON CONFLICT (drive_id, anchor_item_id) DO UPDATE SET
                    target_drive_id = excluded.target_drive_id,
                    target_item_id = excluded.target_item_id,
                    name = excluded.name",
            )?;
            let mut delete_mount =
                tx.prepare_cached("DELETE FROM shared_mounts WHERE drive_id = ?1 AND anchor_item_id = ?2")?;
            let mut delete = tx.prepare_cached(
                "UPDATE items SET remote_deleted = 1, dirty = 1, change_seq = ?3
                 WHERE drive_id = ?1 AND remote_id = ?2 AND remote_deleted = 0",
            )?;
            // An item can appear several times in the feed: applying in order
            // guarantees that the last occurrence wins. Hold delta reconciliation for
            // items with active `pending_ops` entries until replay completes or resolves.
            for change in changes {
                match change {
                    RemoteChange::Upsert(it) => {
                        if pending_targets.contains(&it.id) {
                            continue;
                        }
                        let old_parent: Option<String> = prev_parent
                            .query_row(params![drive_id, it.id], |r| r.get(0))
                            .optional()?
                            .flatten();
                        let candidate_seq = seq + 1;
                        let unique_id = it.etag.as_deref().and_then(extract_etag_guid);
                        let checked_out_other = it.checked_out_by.as_deref().is_some_and(|who| {
                            !who.is_empty()
                                && (account_username.is_empty() || !who.eq_ignore_ascii_case(&account_username))
                        });
                        let inherited_perms = match it.parent_id.as_deref() {
                            Some(pid) => {
                                if let Some(&cached) = parent_perms_cache.get(pid) {
                                    cached
                                } else {
                                    let resolved =
                                        trees::resolve_parent_perms(&tx, drive_id, Some(pid), default_perms)?;
                                    parent_perms_cache.insert(pid, resolved);
                                    resolved
                                }
                            }
                            None => default_perms,
                        };
                        let insert_perms = if checked_out_other {
                            inherited_perms.with(ItemPermissions::CHECKED_OUT_OTHER)
                        } else {
                            inherited_perms
                        };
                        let insert_read_only = insert_perms.is_read_only(it.is_folder);
                        let returned_seq: i64 = upsert.query_row(
                            params![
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
                                insert_perms.bits() as i64,
                                insert_read_only,
                                checked_out_other,
                                candidate_seq,
                                stamp_epoch,
                                it.remote_drive_id,
                                it.remote_item_id,
                            ],
                            |r| r.get(0),
                        )?;
                        if it.is_folder && !it.package {
                            if let (Some(rd), Some(ri)) = (it.remote_drive_id.as_deref(), it.remote_item_id.as_deref())
                            {
                                if !rd.is_empty()
                                    && !ri.is_empty()
                                    && !mounts::has_shortcut_cycle_conn(&tx, drive_id, &it.id, rd, ri)?
                                {
                                    upsert_mount.execute(params![drive_id, it.id, rd, ri, it.name])?;
                                }
                            }
                        }
                        if it.is_folder {
                            parent_perms_cache.remove(it.id.as_str());
                        }
                        if returned_seq == candidate_seq {
                            seq = candidate_seq;
                            stats.upserted += 1;
                            if let Some(prev_pid) = old_parent {
                                if it.parent_id.as_deref() != Some(prev_pid.as_str()) {
                                    let bump_seq = seq + 1;
                                    if touch_parent.execute(params![drive_id, prev_pid, bump_seq])? > 0 {
                                        seq = bump_seq;
                                    }
                                }
                            }
                        }
                    }
                    RemoteChange::Deleted { id } => {
                        if pending_targets.contains(id) {
                            continue;
                        }
                        delete_mount.execute(params![drive_id, id])?;
                        let is_folder: Option<bool> = tx
                            .prepare_cached(
                                "SELECT is_folder FROM items WHERE drive_id = ?1 AND remote_id = ?2 AND remote_deleted = 0",
                            )?
                            .query_row(params![drive_id, id], |r| r.get(0))
                            .optional()?;
                        if is_folder == Some(true) {
                            // Business / SharePoint delta feeds often report only the deleted folder,
                            // omitting descendants. Cascade-mark live descendants so they don't become zombies.
                            let desc_rows: Vec<(String, i64)> = {
                                // `CROSS JOIN` forces SQLite to drive from `sub` into
                                // `items_parent_live (drive_id, remote_parent_id)` (O(N)
                                // instead of an O(N^2) full-drive scan per level).
                                let mut sel = tx.prepare_cached(
                                    "WITH RECURSIVE sub(rid, lid) AS (
                                         SELECT remote_id, local_id FROM items
                                         WHERE drive_id = ?1 AND remote_id = ?2 AND remote_deleted = 0
                                         UNION
                                         SELECT i.remote_id, i.local_id
                                         FROM sub CROSS JOIN items i
                                         WHERE i.drive_id = ?1 AND i.remote_parent_id = sub.rid AND i.remote_deleted = 0
                                     )
                                     SELECT rid, lid FROM sub ORDER BY lid",
                                )?;
                                let rows = sel.query_map(params![drive_id, id], |r| Ok((r.get(0)?, r.get(1)?)))?;
                                rows.collect::<rusqlite::Result<_>>()?
                            };
                            let mut mark = tx.prepare_cached(
                                "UPDATE items SET remote_deleted = 1, dirty = 1, change_seq = ?2
                                 WHERE local_id = ?1 AND remote_deleted = 0",
                            )?;
                            for (rid, lid) in desc_rows {
                                delete_mount.execute(params![drive_id, rid])?;
                                let candidate_seq = seq + 1;
                                let changed = mark.execute(params![lid, candidate_seq])? as u64;
                                if changed > 0 {
                                    seq = candidate_seq;
                                    stats.deleted += changed;
                                }
                            }
                            parent_perms_cache.clear();
                        } else {
                            let candidate_seq = seq + 1;
                            let changed = delete.execute(params![drive_id, id, candidate_seq])? as u64;
                            if changed > 0 {
                                seq = candidate_seq;
                                stats.deleted += changed;
                            }
                            parent_perms_cache.remove(id.as_str());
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
                "UPDATE drives SET delta_link = ?2, resume_link = NULL, active_epoch = NULL WHERE drive_id = ?1",
                params![drive_id, link],
            )?,
            Some(link) => tx.execute(
                "UPDATE drives SET delta_link = ?2, resume_link = NULL WHERE drive_id = ?1",
                params![drive_id, link],
            )?,
            None => tx.execute(
                "UPDATE drives SET resume_link = ?2 WHERE drive_id = ?1",
                params![drive_id, next_link],
            )?,
        };
        tx.commit()?;
        // Final page of a full enumeration: sweep any previously known item not seen
        // in this epoch in bounded chunks so large drives never hold a write lock for >15 s.
        if let Some(ep) = sweep_epoch {
            stats.deleted += self.sweep_stale_epoch_chunked(drive_id, ep)?;
        }
        if delta_link.is_some() {
            self.checkpoint_wal();
            self.shrink_memory();
        }
        let duration_ms = started.elapsed().as_millis() as u64;
        if duration_ms >= 250 {
            tracing::warn!(
                target: "bd::store",
                drive_id,
                changes = changes.len(),
                upserted = stats.upserted,
                deleted = stats.deleted,
                has_next = next_link.is_some(),
                has_delta = delta_link.is_some(),
                duration_ms,
                "slow apply_delta_page"
            );
        } else {
            tracing::debug!(
                target: "bd::store",
                drive_id,
                changes = changes.len(),
                upserted = stats.upserted,
                deleted = stats.deleted,
                has_next = next_link.is_some(),
                has_delta = delta_link.is_some(),
                duration_ms,
                "applied delta page"
            );
        }
        Ok(stats)
    }

    /// Persists a `deltaLink` captured via `delta?token=latest` during lazy bootstrap,
    /// marking initial sync complete so incremental delta & push notifications run immediately.
    pub fn set_delta_link(&self, drive_id: i64, delta_link: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE drives SET delta_link = ?2, resume_link = NULL, active_epoch = NULL WHERE drive_id = ?1",
            params![drive_id, delta_link],
        )?;
        Ok(())
    }

    /// Inserts or updates the drive's root folder during lazy bootstrap, leaving
    /// `children_loaded = 0` on first insert (preserved on conflict if already loaded).
    pub fn upsert_lazy_root(&mut self, drive_id: i64, root: &bd_model::RemoteItem) -> Result<()> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (mut seq, remote_epoch, force_checkout): (i64, i64, bool) = tx.query_row(
            "SELECT change_seq, remote_epoch, force_checkout FROM drives WHERE drive_id = ?1",
            [drive_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let perms = if force_checkout {
            ItemPermissions::FULL.with(ItemPermissions::REQUIRE_CHECKOUT)
        } else {
            ItemPermissions::FULL
        };
        let unique_id = root.etag.as_deref().and_then(extract_etag_guid);
        let candidate_seq = seq + 1;
        let returned_seq: i64 = tx.query_row(
            "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder,
                                remote_size, remote_etag, remote_ctag, remote_hash,
                                remote_modified, package, shared, checked_out_by, unique_id,
                                perms, read_only, remote_drive_id, remote_item_id,
                                remote_deleted, dirty, change_seq, remote_epoch, children_loaded)
             VALUES (?1, ?2, NULL, ?3, 1, 0, ?4, ?5, NULL, ?6, 0, ?7, NULL, ?8,
                     ?9, ?10, NULL, NULL, 0, 1, ?11, ?12, 0)
             ON CONFLICT (drive_id, remote_id) DO UPDATE SET
                name = excluded.name,
                remote_etag = COALESCE(excluded.remote_etag, remote_etag),
                remote_ctag = COALESCE(excluded.remote_ctag, remote_ctag),
                remote_modified = COALESCE(excluded.remote_modified, remote_modified),
                unique_id = COALESCE(excluded.unique_id, unique_id),
                remote_deleted = 0
             RETURNING change_seq",
            params![
                drive_id,
                root.id,
                root.name,
                root.etag,
                root.ctag,
                root.modified,
                root.shared,
                unique_id,
                perms.bits() as i64,
                perms.is_read_only(true),
                candidate_seq,
                remote_epoch,
            ],
            |r| r.get(0),
        )?;
        if returned_seq == candidate_seq {
            seq = candidate_seq;
            tx.execute(
                "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                params![drive_id, seq],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Commits one folder's complete direct children fetched via `/items/{id}/children`
    /// in a single transaction.
    ///
    /// Newly inserted non-empty subfolders are recorded with `children_loaded = 0` so they
    /// load on demand when opened and are picked up by parallel background fill; empty
    /// folders (`is_empty_folder == true`) and files are marked `children_loaded = 1`
    /// immediately so zero extra HTTP calls are wasted on empty folders. Existing loaded
    /// folders are never reset back to `0`.
    pub fn apply_folder_children(
        &mut self,
        drive_id: i64,
        parent_id: &str,
        children: &[(bd_model::RemoteItem, bool)],
        mark_loaded: bool,
    ) -> Result<u64> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (mut seq, remote_epoch, force_checkout, account_username): (i64, i64, bool, String) = tx.query_row(
            "SELECT d.change_seq, d.remote_epoch, d.force_checkout, a.username
             FROM drives d JOIN accounts a USING (account_id)
             WHERE d.drive_id = ?1",
            [drive_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        let default_perms = if force_checkout {
            ItemPermissions::FULL.with(ItemPermissions::REQUIRE_CHECKOUT)
        } else {
            ItemPermissions::FULL
        };
        let parent_perms = trees::resolve_parent_perms(&tx, drive_id, Some(parent_id), default_perms)?;
        let pending_targets: std::collections::HashSet<String> = {
            let mut sel = tx.prepare_cached("SELECT DISTINCT target_id FROM pending_ops WHERE drive_id = ?1")?;
            let rows = sel.query_map([drive_id], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let mut upserted = 0u64;
        {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder,
                                    remote_size, remote_etag, remote_ctag, remote_hash,
                                    remote_modified, package, shared, checked_out_by, unique_id,
                                    perms, read_only, remote_drive_id, remote_item_id,
                                    remote_deleted, dirty, change_seq, remote_epoch, children_loaded)
                 VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14,
                    ?15, ?16, ?20, ?21, 0, 1, ?18, ?19, ?22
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
                    perms            = CASE
                        WHEN ?17 != 0 THEN (perms | 8)
                        WHEN checked_out_by IS NOT NULL THEN (perms & ~8)
                        ELSE perms
                    END,
                    read_only        = CASE
                        WHEN excluded.is_folder != 0 THEN ((perms & 1) = 0 OR (perms & 16) != 0)
                        ELSE ((perms & 2) = 0 OR ((CASE
                            WHEN ?17 != 0 THEN (perms | 8)
                            WHEN checked_out_by IS NOT NULL THEN (perms & ~8)
                            ELSE perms
                        END) & 24) != 0)
                    END,
                    children_loaded  = MAX(children_loaded, excluded.children_loaded),
                    remote_deleted   = 0,
                    remote_epoch     = excluded.remote_epoch
                 RETURNING change_seq",
            )?;
            let mut upsert_mount = tx.prepare_cached(
                "INSERT INTO shared_mounts (drive_id, anchor_item_id, target_drive_id, target_item_id, name, source_kind)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'shortcut')
                 ON CONFLICT (drive_id, anchor_item_id) DO UPDATE SET
                    target_drive_id = excluded.target_drive_id,
                    target_item_id = excluded.target_item_id,
                    name = excluded.name",
            )?;
            for (it, is_empty_folder) in children {
                if pending_targets.contains(&it.id) {
                    continue;
                }
                let candidate_seq = seq + 1;
                let unique_id = it.etag.as_deref().and_then(extract_etag_guid);
                let checked_out_other = it.checked_out_by.as_deref().is_some_and(|who| {
                    !who.is_empty() && (account_username.is_empty() || !who.eq_ignore_ascii_case(&account_username))
                });
                let insert_perms = if checked_out_other {
                    parent_perms.with(ItemPermissions::CHECKED_OUT_OTHER)
                } else {
                    parent_perms
                };
                let insert_read_only = insert_perms.is_read_only(it.is_folder);
                let initial_loaded: i64 =
                    if it.is_folder && !*is_empty_folder && !it.package && !it.is_remote_shortcut() {
                        0
                    } else {
                        1
                    };
                let effective_parent = it.parent_id.as_deref().unwrap_or(parent_id);
                let returned_seq: i64 = upsert.query_row(
                    params![
                        drive_id,
                        it.id,
                        effective_parent,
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
                        insert_perms.bits() as i64,
                        insert_read_only,
                        checked_out_other,
                        candidate_seq,
                        remote_epoch,
                        it.remote_drive_id,
                        it.remote_item_id,
                        initial_loaded,
                    ],
                    |r| r.get(0),
                )?;
                if it.is_folder && !it.package {
                    if let (Some(rd), Some(ri)) = (it.remote_drive_id.as_deref(), it.remote_item_id.as_deref()) {
                        if !rd.is_empty()
                            && !ri.is_empty()
                            && !mounts::has_shortcut_cycle_conn(&tx, drive_id, &it.id, rd, ri)?
                        {
                            upsert_mount.execute(params![drive_id, it.id, rd, ri, it.name])?;
                        }
                    }
                }
                if returned_seq == candidate_seq {
                    seq = candidate_seq;
                    upserted += 1;
                }
            }
        }
        if mark_loaded {
            tx.execute(
                "UPDATE items SET children_loaded = 1 WHERE drive_id = ?1 AND remote_id = ?2",
                params![drive_id, parent_id],
            )?;
        }
        tx.execute(
            "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
            params![drive_id, seq],
        )?;
        tx.commit()?;
        Ok(upserted)
    }

    /// Marks `remote_id` as `children_loaded = 1` (e.g. when a background fill hits 404
    /// for a folder deleted remotely since lazy bootstrap).
    pub fn mark_folder_loaded(&self, drive_id: i64, remote_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE items SET children_loaded = 1 WHERE drive_id = ?1 AND remote_id = ?2",
            params![drive_id, remote_id],
        )?;
        Ok(())
    }

    /// Returns `false` only when `remote_id` is a live folder whose direct children have
    /// not been fetched yet (`children_loaded = 0`).
    pub fn is_folder_loaded(&self, drive_id: i64, remote_id: &str) -> Result<bool> {
        let unloaded: bool = self.conn.query_row(
            "SELECT EXISTS(
                    SELECT 1 FROM items
                    WHERE drive_id = ?1 AND remote_id = ?2
                      AND is_folder = 1 AND remote_deleted = 0 AND children_loaded = 0
                )",
            params![drive_id, remote_id],
            |r| r.get(0),
        )?;
        Ok(!unloaded)
    }

    /// Returns up to `limit` live folder IDs whose children have not been loaded yet,
    /// using the `items_unloaded_folders` partial index in O(limit) time.
    pub fn next_unloaded_folders(&self, drive_id: i64, limit: usize) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT remote_id FROM items
             WHERE drive_id = ?1 AND is_folder = 1 AND remote_deleted = 0 AND children_loaded = 0
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![drive_id, limit as i64], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Total number of live folders still awaiting background child enumeration.
    pub fn unloaded_folder_count(&self, drive_id: i64) -> Result<u64> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM items
             WHERE drive_id = ?1 AND is_folder = 1 AND remote_deleted = 0 AND children_loaded = 0",
            [drive_id],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as u64)
    }

    /// Returns up to `limit` direct child folder IDs of `parent_id` whose children have not
    /// been loaded yet (`children_loaded = 0`), used for shallow top-level warm-up.
    pub fn next_unloaded_child_folders(&self, drive_id: i64, parent_id: &str, limit: usize) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT remote_id FROM items
             WHERE drive_id = ?1 AND remote_parent_id = ?2
               AND is_folder = 1 AND remote_deleted = 0 AND children_loaded = 0
             LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![drive_id, parent_id, limit as i64], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Count of direct child folders of `parent_id` still awaiting child enumeration.
    pub fn unloaded_child_folder_count(&self, drive_id: i64, parent_id: &str) -> Result<u64> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM items
             WHERE drive_id = ?1 AND remote_parent_id = ?2
               AND is_folder = 1 AND remote_deleted = 0 AND children_loaded = 0",
            params![drive_id, parent_id],
            |r| r.get(0),
        )?;
        Ok(count.max(0) as u64)
    }

    fn sweep_stale_epoch_chunked(&self, drive_id: i64, epoch: i64) -> Result<u64> {
        const CHUNK: i64 = 2000;
        let started = Instant::now();
        let mut total = 0u64;
        let mut chunks = 0u64;
        loop {
            let chunk_deleted = self.immediate_tx(|conn| {
                let stale_ids: Vec<i64> = {
                    let mut sel = conn.prepare_cached(
                        "SELECT local_id FROM items
                         WHERE drive_id = ?1 AND remote_deleted = 0
                           AND remote_epoch < ?2 AND remote_parent_id IS NOT NULL
                           AND mount_id IS NULL AND remote_id NOT LIKE 'bd:%'
                           AND remote_id NOT IN (SELECT target_id FROM pending_ops WHERE drive_id = ?1)
                         ORDER BY remote_epoch, local_id LIMIT ?3",
                    )?;
                    let rows = sel.query_map(params![drive_id, epoch, CHUNK], |r| r.get(0))?;
                    rows.collect::<rusqlite::Result<_>>()?
                };
                if stale_ids.is_empty() {
                    conn.execute("UPDATE drives SET active_epoch = NULL WHERE drive_id = ?1", [drive_id])?;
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
            chunks += 1;
        }
        let duration_ms = started.elapsed().as_millis() as u64;
        if total > 0 || duration_ms >= 100 {
            tracing::info!(
                target: "bd::store",
                drive_id,
                epoch,
                chunks,
                deleted = total,
                duration_ms,
                "swept stale epoch"
            );
        } else {
            tracing::debug!(
                target: "bd::store",
                drive_id,
                epoch,
                chunks,
                deleted = total,
                duration_ms,
                "swept stale epoch"
            );
        }
        Ok(total)
    }

    /// Forgets the delta cursor (after a 410 Gone): the next request starts from scratch.
    /// Items not seen in the fresh enumeration are marked deleted once it completes.
    pub fn reset_delta(&self, drive_id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE drives SET delta_link = NULL, resume_link = NULL, active_epoch = NULL WHERE drive_id = ?1",
            [drive_id],
        )?;
        Ok(())
    }

    pub fn counts(&self, drive_id: i64) -> Result<DriveCounts> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(is_folder = 0), 0), COALESCE(SUM(is_folder = 1), 0),
                    COALESCE(SUM(CASE WHEN is_folder = 0 THEN remote_size END), 0), COALESCE(SUM(dirty), 0)
             FROM items WHERE drive_id = ?1 AND remote_deleted = 0",
            [drive_id],
            |r| {
                Ok(DriveCounts {
                    files: r.get::<_, i64>(0)? as u64,
                    folders: r.get::<_, i64>(1)? as u64,
                    bytes: r.get::<_, i64>(2)? as u64,
                    dirty: r.get::<_, i64>(3)? as u64,
                })
            },
        )?)
    }

    fn visible_counts_sql(hidden_count: usize) -> String {
        let placeholders: String = (0..hidden_count)
            .map(|i| format!("?{}", i + 2))
            .collect::<Vec<_>>()
            .join(", ");
        // `CROSS JOIN` forces SQLite to drive from `hidden_tree` into
        // `items_parent_live (drive_id, remote_parent_id)` (O(N) instead of
        // an O(N^2) full-drive scan per level). Keep `UNION` (not `UNION ALL`)
        // to deduplicate overlapping hidden roots and guard against cycles.
        format!(
            "WITH RECURSIVE hidden_tree(remote_id) AS (
                SELECT remote_id FROM items
                WHERE drive_id = ?1 AND remote_deleted = 0 AND remote_id IN ({placeholders})
                UNION
                SELECT i.remote_id
                FROM hidden_tree h CROSS JOIN items i
                WHERE i.drive_id = ?1 AND i.remote_parent_id = h.remote_id AND i.remote_deleted = 0
            )
            SELECT COALESCE(SUM(is_folder = 0), 0), COALESCE(SUM(is_folder = 1), 0),
                   COALESCE(SUM(CASE WHEN is_folder = 0 THEN remote_size END), 0), COALESCE(SUM(dirty), 0)
            FROM items
            WHERE drive_id = ?1 AND remote_deleted = 0
              AND remote_id NOT IN (SELECT remote_id FROM hidden_tree)"
        )
    }

    /// File/folder counts and total remote bytes, excluding any subtrees rooted
    /// at `hidden_folders`.
    pub fn visible_counts(&self, drive_id: i64, hidden_folders: &[String]) -> Result<DriveCounts> {
        if hidden_folders.is_empty() {
            return self.counts(drive_id);
        }
        let sql = Self::visible_counts_sql(hidden_folders.len());
        let mut bound: Vec<rusqlite::types::Value> = Vec::with_capacity(1 + hidden_folders.len());
        bound.push(drive_id.into());
        for id in hidden_folders {
            bound.push(id.clone().into());
        }
        Ok(self.conn.query_row(&sql, rusqlite::params_from_iter(bound), |r| {
            Ok(DriveCounts {
                files: r.get::<_, i64>(0)? as u64,
                folders: r.get::<_, i64>(1)? as u64,
                bytes: r.get::<_, i64>(2)? as u64,
                dirty: r.get::<_, i64>(3)? as u64,
            })
        })?)
    }

    pub fn list_drives(&self) -> Result<Vec<DriveSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT d.drive_id, a.username, a.kind, d.delta_link IS NOT NULL
             FROM drives d JOIN accounts a USING (account_id) ORDER BY d.drive_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(DriveSummary {
                drive_id: r.get(0)?,
                username: r.get(1)?,
                kind: r.get(2)?,
                has_delta_link: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    /// Returns the Graph `drives.remote_id` stored for `drive_id`, if present.
    pub fn drive_remote_id(&self, drive_id: i64) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT remote_id FROM drives WHERE drive_id = ?1", [drive_id], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .filter(|s| !s.is_empty()))
    }

    /// Relative path of an item, rebuilt from its chain of parents.
    pub fn path_of(&self, drive_id: i64, remote_id: &str) -> Result<Option<String>> {
        let mut parts: Vec<String> = Vec::new();
        let mut current = remote_id.to_owned();
        let mut stmt = self
            .conn
            .prepare_cached("SELECT name, remote_parent_id FROM items WHERE drive_id = ?1 AND remote_id = ?2")?;
        // Bound against a cycle in a corrupted database.
        for _ in 0..4096 {
            let row: Option<(String, Option<String>)> = stmt
                .query_row(params![drive_id, current], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            match row {
                None if parts.is_empty() => return Ok(None),
                // Unknown parent: it is the drive root, which has no row or no parent.
                None => break,
                Some((name, Some(p))) => {
                    parts.push(name);
                    current = p;
                }
                Some((_, None)) => break, // root: its name (“root”) is not part of the path
            }
        }
        parts.reverse();
        Ok(Some(parts.join("/")))
    }

    /// True when the drive root row itself has a `change_seq` greater than `anchor`
    /// (for example when an item moved out of the root or root permissions changed).
    pub fn root_changed_since(&self, drive_id: i64, anchor: i64) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM items
                 WHERE drive_id = ?1 AND remote_parent_id IS NULL AND remote_deleted = 0 AND change_seq > ?2
             )",
            params![drive_id, anchor],
            |r| r.get::<_, bool>(0),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bd_model::RemoteItem;

    fn item(id: &str, parent: Option<&str>, name: &str, folder: bool) -> RemoteChange {
        RemoteChange::Upsert(RemoteItem {
            id: id.into(),
            parent_id: parent.map(Into::into),
            name: name.into(),
            is_folder: folder,
            size: if folder { 0 } else { 10 },
            etag: None,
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

    fn drive(store: &Store) -> i64 {
        let acc = store
            .upsert_account(AccountKind::Personal, None, "a@example.com")
            .unwrap();
        store.upsert_drive(acc, "drive1").unwrap()
    }

    #[test]
    fn last_occurrence_wins_and_cursor_follows() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        assert_eq!(s.next_delta_request(d).unwrap(), None);

        let page = vec![
            item("root", None, "root", true),
            item("f1", Some("root"), "Docs", true),
            item("a", Some("f1"), "old.txt", false),
            item("a", Some("f1"), "new.txt", false),
        ];
        s.apply_delta_page(d, &page, Some("next1"), None).unwrap();
        assert_eq!(s.next_delta_request(d).unwrap().as_deref(), Some("next1"));
        assert_eq!(s.path_of(d, "a").unwrap().as_deref(), Some("Docs/new.txt"));

        s.apply_delta_page(d, &[], None, Some("delta1")).unwrap();
        assert_eq!(s.next_delta_request(d).unwrap().as_deref(), Some("delta1"));
        let c = s.counts(d).unwrap();
        assert_eq!((c.files, c.folders, c.bytes), (1, 2, 10));
    }

    #[test]
    fn rename_of_folder_moves_descendants_without_touching_them() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("f1", Some("root"), "Docs", true),
                item("a", Some("f1"), "a.txt", false),
            ],
            None,
            Some("d1"),
        )
        .unwrap();
        // Delta only returns the renamed folder, not its children.
        s.apply_delta_page(d, &[item("f1", Some("root"), "Papiers", true)], None, Some("d2"))
            .unwrap();
        assert_eq!(s.path_of(d, "a").unwrap().as_deref(), Some("Papiers/a.txt"));
    }

    #[test]
    fn delete_marks_tombstone_and_resurrect_clears_it() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        s.apply_delta_page(d, &[item("a", Some("root"), "a.txt", false)], None, Some("d1"))
            .unwrap();
        let st = s
            .apply_delta_page(d, &[RemoteChange::Deleted { id: "a".into() }], None, Some("d2"))
            .unwrap();
        assert_eq!(st.deleted, 1);
        assert_eq!(s.counts(d).unwrap().files, 0);
        s.apply_delta_page(d, &[item("a", Some("root"), "a.txt", false)], None, Some("d3"))
            .unwrap();
        assert_eq!(s.counts(d).unwrap().files, 1);
    }

    #[test]
    fn reset_delta_restarts_from_scratch() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        s.apply_delta_page(d, &[], None, Some("d1")).unwrap();
        s.reset_delta(d).unwrap();
        assert_eq!(s.next_delta_request(d).unwrap(), None);
    }

    #[test]
    fn reset_delta_sweeps_absent_items_on_completed_reenumeration() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("keep", Some("root"), "keep.txt", false),
                item("gone", Some("root"), "gone.txt", false),
            ],
            None,
            Some("d1"),
        )
        .unwrap();
        assert_eq!(s.counts(d).unwrap().files, 2);

        // Simulate 410 Gone reset + fresh delta enumeration containing only root & keep.
        s.reset_delta(d).unwrap();
        let stats = s
            .apply_delta_page(
                d,
                &[
                    item("root", None, "root", true),
                    item("keep", Some("root"), "keep.txt", false),
                ],
                None,
                Some("d2"),
            )
            .unwrap();
        assert_eq!(stats.deleted, 1);
        assert_eq!(s.counts(d).unwrap().files, 1);
        assert!(s.remote_get(d, "gone").unwrap().unwrap().deleted);
        assert!(!s.remote_get(d, "keep").unwrap().unwrap().deleted);
    }

    #[test]
    fn bulk_subtree_touch_assigns_unique_change_seqs_for_pagination() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        let mut page = vec![item("root", None, "root", true), item("dir", Some("root"), "Dir", true)];
        for i in 0..600 {
            page.push(item(&format!("f{i}"), Some("dir"), &format!("file-{i}.txt"), false));
        }
        s.apply_delta_page(d, &page, None, Some("d1")).unwrap();
        let before = s.change_anchor(d).unwrap();
        let touched = s.remote_touch_subtree(d, "dir").unwrap();
        assert_eq!(touched, 601);

        // Paginate in chunks of 200: every single touched item must be returned without drops.
        let mut cursor = before;
        let mut seen = std::collections::HashSet::new();
        loop {
            let chunk = s.remote_changes_since(d, cursor, 200).unwrap();
            if chunk.is_empty() {
                break;
            }
            for (seq, row) in &chunk {
                assert!(*seq > cursor);
                cursor = *seq;
                seen.insert(row.id.clone());
            }
        }
        assert_eq!(seen.len(), 601);
    }

    #[test]
    fn deleting_folder_in_delta_cascades_to_descendants() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("dir", Some("root"), "Dir", true),
                item("sub", Some("dir"), "Sub", true),
                item("leaf", Some("sub"), "leaf.txt", false),
            ],
            None,
            Some("d1"),
        )
        .unwrap();
        assert_eq!(s.counts(d).unwrap().files, 1);

        // Business/SharePoint delta often sends only the deleted folder, not its children.
        s.apply_delta_page(d, &[RemoteChange::Deleted { id: "dir".into() }], None, Some("d2"))
            .unwrap();
        assert!(s.remote_get(d, "dir").unwrap().unwrap().deleted);
        assert!(s.remote_get(d, "sub").unwrap().unwrap().deleted);
        assert!(s.remote_get(d, "leaf").unwrap().unwrap().deleted);
        assert_eq!(s.counts(d).unwrap().files, 0);
    }

    #[test]
    fn visible_counts_excludes_hidden_subtrees() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        let sized = |id: &str, parent: Option<&str>, name: &str, size: u64| {
            RemoteChange::Upsert(RemoteItem {
                id: id.into(),
                parent_id: parent.map(str::to_owned),
                name: name.into(),
                is_folder: false,
                size,
                etag: None,
                ctag: None,
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: None,
                remote_drive_id: None,
                remote_item_id: None,
            })
        };
        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("docs", Some("root"), "Documents", true),
                sized("f1", Some("docs"), "report.pdf", 1_000),
                item("vid", Some("root"), "Videos", true),
                item("vid_sub", Some("vid"), "Raw", true),
                sized("f2", Some("vid"), "clip.mp4", 50_000),
                sized("f3", Some("vid_sub"), "raw.mov", 200_000),
            ],
            None,
            Some("d1"),
        )
        .unwrap();

        let all = s.visible_counts(d, &[]).unwrap();
        assert_eq!(all.files, 3);
        assert_eq!(all.bytes, 251_000);

        let visible = s.visible_counts(d, &["vid".to_owned()]).unwrap();
        assert_eq!(visible.files, 1);
        assert_eq!(visible.bytes, 1_000);
    }

    #[test]
    fn visible_counts_cte_uses_items_parent_live_index() {
        let s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        let explain_sql = format!("EXPLAIN QUERY PLAN {}", Store::visible_counts_sql(1));
        let mut stmt = s.conn.prepare(&explain_sql).unwrap();
        let details: Vec<String> = stmt
            .query_map(params![d, "vid"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();

        let scan_h = details.iter().position(|line| line.contains("SCAN h"));
        let search_items = details.iter().position(|line| {
            line.contains("items_parent_live") && line.contains("(drive_id=? AND remote_parent_id=?)")
        });

        assert!(
            scan_h.is_some() && search_items.is_some() && scan_h < search_items,
            "expected recursive step to SCAN h before searching items_parent_live on \
             (drive_id=? AND remote_parent_id=?), got plan:\n{}",
            details.join("\n")
        );
    }

    #[test]
    fn visible_counts_edge_cases() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        let sized = |id: &str, parent: Option<&str>, name: &str, size: u64| {
            RemoteChange::Upsert(RemoteItem {
                id: id.into(),
                parent_id: parent.map(str::to_owned),
                name: name.into(),
                is_folder: false,
                size,
                etag: None,
                ctag: None,
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: None,
                remote_drive_id: None,
                remote_item_id: None,
            })
        };
        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("docs", Some("root"), "Documents", true),
                sized("f1", Some("docs"), "report.pdf", 1_000),
                item("vid", Some("root"), "Videos", true),
                item("vid_sub", Some("vid"), "Raw", true),
                sized("f2", Some("vid"), "clip.mp4", 50_000),
                sized("f3", Some("vid_sub"), "raw.mov", 200_000),
                sized("f_del", Some("vid_sub"), "deleted.mov", 9_999),
                item("music", Some("root"), "Music", true),
                sized("f4", Some("music"), "song.mp3", 7_000),
                item("del_root", Some("root"), "Old", true),
                sized("f_del2", Some("del_root"), "old.txt", 3_000),
            ],
            None,
            Some("d1"),
        )
        .unwrap();

        // Delete a file inside a hidden subtree and delete an entire folder.
        s.apply_delta_page(
            d,
            &[
                RemoteChange::Deleted { id: "f_del".into() },
                RemoteChange::Deleted { id: "del_root".into() },
            ],
            None,
            Some("d2"),
        )
        .unwrap();

        // Full live counts: root, docs, vid, vid_sub, music (5 folders); f1, f2, f3, f4 (4 files).
        let all = s.visible_counts(d, &[]).unwrap();
        assert_eq!(all.files, 4);
        assert_eq!(all.folders, 5);
        assert_eq!(all.bytes, 258_000);

        // Multiple hidden roots: hiding both `vid` and `music` leaves only `root`, `docs`, `f1`.
        let multi = s.visible_counts(d, &["vid".to_owned(), "music".to_owned()]).unwrap();
        assert_eq!(multi.files, 1);
        assert_eq!(multi.folders, 2);
        assert_eq!(multi.bytes, 1_000);

        // Nested hidden folders (and duplicate IDs) are deduplicated by `UNION`.
        let nested = s
            .visible_counts(d, &["vid".to_owned(), "vid_sub".to_owned(), "vid".to_owned()])
            .unwrap();
        assert_eq!(nested.files, 2);
        assert_eq!(nested.folders, 3);
        assert_eq!(nested.bytes, 8_000);

        // Nonexistent or already-deleted hidden folder IDs return full live counts.
        let missing = s.visible_counts(d, &["nonexistent".to_owned()]).unwrap();
        assert_eq!(missing.files, all.files);
        assert_eq!(missing.folders, all.folders);
        assert_eq!(missing.bytes, all.bytes);

        let deleted_root = s.visible_counts(d, &["del_root".to_owned()]).unwrap();
        assert_eq!(deleted_root.files, all.files);
        assert_eq!(deleted_root.folders, all.folders);
        assert_eq!(deleted_root.bytes, all.bytes);

        // Mixing nonexistent IDs with a real hidden folder still excludes the real folder.
        let mixed = s
            .visible_counts(d, &["nonexistent".to_owned(), "music".to_owned()])
            .unwrap();
        assert_eq!(mixed.files, 3);
        assert_eq!(mixed.folders, 4);
        assert_eq!(mixed.bytes, 251_000);
    }

    #[test]
    fn visible_counts_large_drive_scales_linearly() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        let sized = |id: String, parent: &str, size: u64| {
            RemoteChange::Upsert(RemoteItem {
                id: id.clone(),
                parent_id: Some(parent.to_owned()),
                name: format!("{id}.bin"),
                is_folder: false,
                size,
                etag: None,
                ctag: None,
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: None,
                remote_drive_id: None,
                remote_item_id: None,
            })
        };

        // Build 10,000 live items: 2,000 inside `hidden_root` (20 folders + 1,980 files)
        // and 8,000 visible (root + 80 folders + 7,919 files).
        let mut page = Vec::with_capacity(10_000);
        page.push(item("root", None, "root", true));
        page.push(item("hidden_root", Some("root"), "Hidden", true));
        for i in 0..19 {
            let parent = if i == 0 {
                "hidden_root".to_owned()
            } else {
                format!("hdir_{}", i - 1)
            };
            page.push(item(&format!("hdir_{i}"), Some(&parent), &format!("HDir{i}"), true));
        }
        for i in 0..1_980 {
            let parent = if i % 20 == 0 {
                "hidden_root".to_owned()
            } else {
                format!("hdir_{}", (i % 20) - 1)
            };
            page.push(sized(format!("hf_{i}"), &parent, 500));
        }
        for i in 0..80 {
            page.push(item(&format!("vdir_{i}"), Some("root"), &format!("VDir{i}"), true));
        }
        for i in 0..7_919 {
            let parent = format!("vdir_{}", i % 80);
            page.push(sized(format!("vf_{i}"), &parent, 100));
        }
        assert_eq!(page.len(), 10_000);
        s.apply_delta_page(d, &page, None, Some("d1")).unwrap();

        let start = std::time::Instant::now();
        let visible = s.visible_counts(d, &["hidden_root".to_owned()]).unwrap();
        let elapsed = start.elapsed();

        assert_eq!(visible.files, 7_919);
        assert_eq!(visible.folders, 81);
        assert_eq!(visible.bytes, 791_900);
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "expected linear-time visible_counts on 10,000 items (2,000 hidden), took {elapsed:?}"
        );
    }

    #[test]
    fn shared_flag_persists_and_bumps_change_seq() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        let mk = |shared: bool| {
            RemoteChange::Upsert(RemoteItem {
                id: "f1".into(),
                parent_id: Some("root".into()),
                name: "deck.pptx".into(),
                is_folder: false,
                size: 100,
                etag: Some("e1".into()),
                ctag: Some("c1".into()),
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared,
                checked_out_by: None,
                remote_drive_id: None,
                remote_item_id: None,
            })
        };
        s.apply_delta_page(d, &[item("root", None, "root", true), mk(false)], None, Some("d1"))
            .unwrap();
        let row1 = s.remote_get(d, "f1").unwrap().unwrap();
        assert!(!row1.shared);
        let seq1 = s.change_anchor(d).unwrap();

        // Flipping `shared` alone (same eTag/cTag) must bump change_seq so Finder/Explorer refresh the icon.
        s.apply_delta_page(d, &[mk(true)], None, Some("d2")).unwrap();
        let row2 = s.remote_get(d, "f1").unwrap().unwrap();
        assert!(row2.shared);
        let seq2 = s.change_anchor(d).unwrap();
        assert!(seq2 > seq1);

        // Unsharing flips it back and bumps again.
        s.apply_delta_page(d, &[mk(false)], None, Some("d3")).unwrap();
        let row3 = s.remote_get(d, "f1").unwrap().unwrap();
        assert!(!row3.shared);
        assert!(s.change_anchor(d).unwrap() > seq2);
    }

    #[test]
    fn sharepoint_permissions_persist_across_delta_inherit_on_insert_and_sync_by_unique_id() {
        use bd_model::ItemPermissions;

        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        let mk_item =
            |id: &str, parent: Option<&str>, name: &str, is_folder: bool, etag: Option<&str>, co: Option<&str>| {
                RemoteChange::Upsert(RemoteItem {
                    id: id.into(),
                    parent_id: parent.map(str::to_owned),
                    name: name.into(),
                    is_folder,
                    size: if is_folder { 0 } else { 42 },
                    etag: etag.map(str::to_owned),
                    ctag: Some("c1".into()),
                    quick_xor_hash: None,
                    modified: None,
                    package: false,
                    shared: false,
                    checked_out_by: co.map(str::to_owned),
                    remote_drive_id: None,
                    remote_item_id: None,
                })
            };

        // Initial delta sync with SharePoint-style GUID eTags.
        s.apply_delta_page(
            d,
            &[
                mk_item("root", None, "root", true, None, None),
                mk_item(
                    "ro_dir",
                    Some("root"),
                    "Policies",
                    true,
                    Some("\"{AAAAAAAA-BBBB-CCCC-DDDD-111111111111},1\""),
                    None,
                ),
                mk_item(
                    "doc",
                    Some("ro_dir"),
                    "Handbook.docx",
                    false,
                    Some("\"{22222222-3333-4444-5555-666666666666},3\""),
                    None,
                ),
            ],
            None,
            Some("d1"),
        )
        .unwrap();

        // Apply SharePoint REST permissions page: root writable, Policies + Handbook read-only.
        let page: std::collections::HashMap<String, ItemPermissions> = [
            (
                bd_model::normalize_guid("{AAAAAAAA-BBBB-CCCC-DDDD-111111111111}").unwrap(),
                ItemPermissions::READ_ONLY,
            ),
            (
                bd_model::normalize_guid("22222222-3333-4444-5555-666666666666").unwrap(),
                ItemPermissions::from_sp_low_mask(0x0000_0007, false, false), // add+edit, no delete
            ),
        ]
        .into_iter()
        .collect();
        let before_seq = s.change_anchor(d).unwrap();
        let changed = s
            .remote_apply_sharepoint_perms_page(d, Some(ItemPermissions::FULL), &page)
            .unwrap();
        assert_eq!(changed, 2);
        assert!(s.change_anchor(d).unwrap() > before_seq);

        let dir_row = s.remote_get(d, "ro_dir").unwrap().unwrap();
        assert_eq!(dir_row.perms, ItemPermissions::READ_ONLY);
        assert!(dir_row.read_only);

        let doc_row = s.remote_get(d, "doc").unwrap().unwrap();
        assert!(doc_row.perms.can_edit());
        assert!(!doc_row.perms.can_delete());
        assert!(!doc_row.read_only);

        // Repeating the identical SharePoint permissions sweep is a zero-churn no-op.
        let seq_after_first = s.change_anchor(d).unwrap();
        let changed_again = s
            .remote_apply_sharepoint_perms_page(d, Some(ItemPermissions::FULL), &page)
            .unwrap();
        assert_eq!(changed_again, 0);
        assert_eq!(s.change_anchor(d).unwrap(), seq_after_first);

        // Subsequent delta update on existing item must preserve perms, while a brand-new item
        // created inside `ro_dir` inherits the parent folder's read-only permissions immediately.
        s.apply_delta_page(
            d,
            &[
                mk_item(
                    "doc",
                    Some("ro_dir"),
                    "Handbook.docx",
                    false,
                    Some("\"{22222222-3333-4444-5555-666666666666},4\""),
                    Some("bob@contoso.com"),
                ),
                mk_item(
                    "new_child",
                    Some("ro_dir"),
                    "NewPolicy.pdf",
                    false,
                    Some("\"{77777777-8888-9999-AAAA-BBBBBBBBBBBB},1\""),
                    None,
                ),
            ],
            None,
            Some("d2"),
        )
        .unwrap();

        let doc_after = s.remote_get(d, "doc").unwrap().unwrap();
        assert!(!doc_after.perms.can_edit());
        assert!(!doc_after.perms.can_delete());
        assert!(doc_after.perms.is_checked_out_other());
        assert!(doc_after.read_only);
        assert_eq!(doc_after.checked_out_by.as_deref(), Some("bob@contoso.com"));

        let child_row = s.remote_get(d, "new_child").unwrap().unwrap();
        assert_eq!(child_row.perms, ItemPermissions::READ_ONLY);
        assert!(child_row.read_only);

        // Checking the file back in clears CHECKED_OUT_OTHER while still preserving non-delete rights.
        s.apply_delta_page(
            d,
            &[mk_item(
                "doc",
                Some("ro_dir"),
                "Handbook.docx",
                false,
                Some("\"{22222222-3333-4444-5555-666666666666},5\""),
                None,
            )],
            None,
            Some("d3"),
        )
        .unwrap();
        let doc_checked_in = s.remote_get(d, "doc").unwrap().unwrap();
        assert!(!doc_checked_in.perms.is_checked_out_other());
        assert!(!doc_checked_in.perms.can_delete());
        assert!(doc_checked_in.perms.can_edit());
        assert!(doc_checked_in.checked_out_by.is_none());
    }

    #[test]
    fn fresh_migration_creates_full_schema_and_indexes() {
        let store = Store::open_in_memory().unwrap();
        let version: i64 = store.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let tables: Vec<String> = store
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for required in ["accounts", "drives", "items", "local_nodes", "synced"] {
            assert!(
                tables.iter().any(|t| t == required),
                "missing table {required}: {tables:?}"
            );
        }

        let indexes: Vec<String> = store
            .conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for required in [
            "items_child",
            "items_dirty",
            "items_parent_live",
            "items_seq",
            "items_stale_epoch",
            "items_unique_id",
            "local_nodes_dirty",
            "local_nodes_file",
            "local_nodes_parent",
            "local_nodes_path",
            "local_nodes_root",
        ] {
            assert!(
                indexes.iter().any(|i| i == required),
                "missing index {required}: {indexes:?}"
            );
        }
        assert!(
            !indexes.iter().any(|i| i == "items_parent" || i == "synced_parent"),
            "dropped legacy indexes still present: {indexes:?}"
        );
    }

    #[test]
    fn sweep_stale_epoch_uses_partial_index_without_temp_btree() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("a", Some("root"), "a.txt", false),
                item("b", Some("root"), "b.txt", false),
            ],
            None,
            Some("d1"),
        )
        .unwrap();

        let mut stmt = s
            .conn
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT local_id FROM items
                 WHERE drive_id = ?1 AND remote_deleted = 0
                   AND remote_epoch < ?2 AND remote_parent_id IS NOT NULL
                 ORDER BY remote_epoch, local_id LIMIT ?3",
            )
            .unwrap();
        let plans: Vec<String> = stmt
            .query_map(params![d, 2_i64, 2000_i64], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let joined = plans.join("\n");
        assert!(
            plans.iter().any(|p| p.contains("items_stale_epoch")),
            "expected query plan to use items_stale_epoch, got:\n{joined}"
        );
        assert!(
            !plans.iter().any(|p| p.to_ascii_uppercase().contains("TEMP B-TREE")),
            "expected no temporary B-tree sort in query plan, got:\n{joined}"
        );
    }

    #[test]
    fn incremental_migrations_from_v1_through_v16_preserve_data_and_apply_side_effects() {
        let steps: [&str; 16] = [
            SCHEMA_V1,
            trees::SCHEMA_V2,
            trees::SCHEMA_V3,
            trees::SCHEMA_V4,
            trees::SCHEMA_V5,
            trees::SCHEMA_V6,
            trees::SCHEMA_V7,
            trees::SCHEMA_V8,
            trees::SCHEMA_V9,
            trees::SCHEMA_V10,
            trees::SCHEMA_V11,
            trees::SCHEMA_V12,
            trees::SCHEMA_V13,
            mounts::SCHEMA_V14,
            outbox::SCHEMA_V15,
            trees::SCHEMA_V16,
        ];

        for start_ver in 1..SCHEMA_VERSION {
            let conn = Connection::open_in_memory().unwrap();
            let prefix = steps[..start_ver as usize].join("\n");
            conn.execute_batch(&format!("{prefix}\nPRAGMA user_version = {start_ver};"))
                .unwrap();

            // Seed baseline account, drive (with a delta_link), and items at `start_ver`.
            conn.execute(
                "INSERT INTO accounts (account_id, kind, username) VALUES (1, 'business', 'alice@example.com')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO drives (drive_id, account_id, remote_id, delta_link, resume_link)
                 VALUES (1, 1, 'drv-1', 'delta-old', 'resume-old')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size, remote_etag)
                 VALUES (1, 'root', NULL, 'root', 1, 0, NULL)",
                [],
            )
            .unwrap();
            if start_ver >= 10 {
                conn.execute(
                    "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size, read_only, perms)
                     VALUES (1, 'ro-item', 'root', 'locked.txt', 0, 12, 1, 0)",
                    [],
                )
                .unwrap();
            } else if start_ver >= 8 {
                conn.execute(
                    "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size, read_only)
                     VALUES (1, 'ro-item', 'root', 'locked.txt', 0, 12, 1)",
                    [],
                )
                .unwrap();
            } else {
                conn.execute(
                    "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size)
                     VALUES (1, 'doc-1', 'root', 'hello.txt', 0, 5)",
                    [],
                )
                .unwrap();
            }

            let store = Store::init(conn).unwrap();
            let final_ver: i64 = store.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
            assert_eq!(final_ver, SCHEMA_VERSION, "upgrade from v{start_ver}");

            // V5, V9, and V14 reset delta_link and resume_link so existing shortcuts receive remoteItem metadata.
            let next_delta = store.next_delta_request(1).unwrap();
            if start_ver < 14 {
                assert!(
                    next_delta.is_none(),
                    "v{start_ver} -> v{SCHEMA_VERSION} should reset delta/resume cursors"
                );
            } else {
                assert_eq!(next_delta.as_deref(), Some("resume-old"));
            }

            // V10 maps legacy `read_only = 1` rows to `perms = 0`.
            if start_ver >= 8 {
                let row = store.remote_get(1, "ro-item").unwrap().unwrap();
                assert_eq!(row.perms, bd_model::ItemPermissions::READ_ONLY);
                assert!(row.read_only);
            } else {
                let row = store.remote_get(1, "doc-1").unwrap().unwrap();
                assert_eq!(row.name, "hello.txt");
                assert_eq!(row.perms, bd_model::ItemPermissions::FULL);
                assert!(!row.read_only);
                assert!(!row.shared);
                assert!(!row.package);
            }
        }
    }

    #[test]
    fn sweep_stale_epoch_multi_chunk_preserves_root_and_monotonic_seq() {
        let s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        let acc2 = s
            .upsert_account(AccountKind::Personal, None, "other@example.com")
            .unwrap();
        let other_drive = s.upsert_drive(acc2, "drive2").unwrap();

        // Seed drive with root (epoch 1), 1,200 stale live items at epoch 1,
        // 1,300 stale live items at epoch 2, 50 live items at current epoch 3,
        // 25 already-deleted items at epoch 1, and a stale item on another drive.
        s.immediate_tx(|conn| {
            conn.execute(
                "UPDATE drives SET remote_epoch = 3, active_epoch = 3, change_seq = 100 WHERE drive_id = ?1",
                [d],
            )?;
            let mut ins = conn.prepare(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder,
                                    remote_deleted, dirty, change_seq, remote_epoch)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, ?8)",
            )?;
            ins.execute(params![
                d,
                "root",
                Option::<&str>::None,
                "root",
                true,
                false,
                1_i64,
                1_i64
            ])?;
            for i in 0..1200_i64 {
                ins.execute(params![
                    d,
                    format!("e1_{i}"),
                    Some("root"),
                    format!("e1_{i}.txt"),
                    false,
                    false,
                    10_i64,
                    1_i64
                ])?;
            }
            for i in 0..1300_i64 {
                ins.execute(params![
                    d,
                    format!("e2_{i}"),
                    Some("root"),
                    format!("e2_{i}.txt"),
                    false,
                    false,
                    20_i64,
                    2_i64
                ])?;
            }
            for i in 0..50_i64 {
                ins.execute(params![
                    d,
                    format!("live_{i}"),
                    Some("root"),
                    format!("live_{i}.txt"),
                    false,
                    false,
                    30_i64,
                    3_i64
                ])?;
            }
            for i in 0..25_i64 {
                ins.execute(params![
                    d,
                    format!("del_{i}"),
                    Some("root"),
                    format!("del_{i}.txt"),
                    false,
                    true,
                    5_i64,
                    1_i64
                ])?;
            }
            ins.execute(params![
                other_drive,
                "other_stale",
                Some("root"),
                "other.txt",
                false,
                false,
                1_i64,
                1_i64
            ])?;
            Ok(())
        })
        .unwrap();

        let before_seq = s.change_anchor(d).unwrap();
        assert_eq!(before_seq, 100);

        let deleted = s.sweep_stale_epoch_chunked(d, 3).unwrap();
        assert_eq!(deleted, 2500);

        // Root and current-epoch live items remain live; other drive is untouched.
        assert!(!s.remote_get(d, "root").unwrap().unwrap().deleted);
        assert_eq!(s.counts(d).unwrap().files, 50);
        assert_eq!(s.counts(d).unwrap().folders, 1);
        assert!(!s.remote_get(other_drive, "other_stale").unwrap().unwrap().deleted);

        // active_epoch must be cleared once sweep finishes.
        let active_epoch: Option<i64> = s
            .conn
            .query_row("SELECT active_epoch FROM drives WHERE drive_id = ?1", [d], |r| r.get(0))
            .unwrap();
        assert_eq!(active_epoch, None);

        // Already-deleted rows must not have their change_seq bumped.
        let max_old_del_seq: i64 = s
            .conn
            .query_row(
                "SELECT MAX(change_seq) FROM items WHERE drive_id = ?1 AND remote_id LIKE 'del_%'",
                [d],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(max_old_del_seq, 5);

        // Swept items must have strictly unique monotonic change_seq values starting at before_seq + 1,
        // and epoch-1 items must be swept before epoch-2 items.
        assert_eq!(s.change_anchor(d).unwrap(), before_seq + 2500);
        let mut cursor = before_seq;
        let mut seen = Vec::new();
        loop {
            let page = s.remote_changes_since(d, cursor, 500).unwrap();
            if page.is_empty() {
                break;
            }
            for (seq, row) in page {
                assert_eq!(seq, cursor + 1);
                assert!(row.deleted);
                cursor = seq;
                seen.push(row.id);
            }
        }
        assert_eq!(seen.len(), 2500);
        assert!(seen[..1200].iter().all(|id| id.starts_with("e1_")));
        assert!(seen[1200..].iter().all(|id| id.starts_with("e2_")));
    }

    #[test]
    fn schema_v10_to_v11_upgrade_adds_index_and_preserves_cursors() {
        let conn = Connection::open_in_memory().unwrap();
        let v10_steps: [&str; 10] = [
            SCHEMA_V1,
            trees::SCHEMA_V2,
            trees::SCHEMA_V3,
            trees::SCHEMA_V4,
            trees::SCHEMA_V5,
            trees::SCHEMA_V6,
            trees::SCHEMA_V7,
            trees::SCHEMA_V8,
            trees::SCHEMA_V9,
            trees::SCHEMA_V10,
        ];
        conn.execute_batch(&format!("{}\nPRAGMA user_version = 10;", v10_steps.join("\n")))
            .unwrap();
        conn.execute(
            "INSERT INTO accounts (kind, username) VALUES ('personal', 'u@example.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO drives (account_id, remote_id, delta_link, resume_link)
             VALUES (1, 'drive1', 'keep-delta', 'keep-resume')",
            [],
        )
        .unwrap();

        let has_index_before: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'items_stale_epoch')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!has_index_before);

        // V11 alone adds `items_stale_epoch` without clearing cursors.
        conn.execute_batch(&format!("{}\nPRAGMA user_version = 11;", trees::SCHEMA_V11))
            .unwrap();
        let (delta_v11, resume_v11): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT delta_link, resume_link FROM drives WHERE drive_id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(delta_v11.as_deref(), Some("keep-delta"));
        assert_eq!(resume_v11.as_deref(), Some("keep-resume"));

        let store = Store::init(conn).unwrap();
        let version: i64 = store.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, SCHEMA_VERSION);

        let has_index_after: bool = store
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = 'items_stale_epoch')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(has_index_after);

        // V12 resets delta_link/resume_link once so existing shortcuts fetch remoteItem metadata.
        let (delta_link, resume_link): (Option<String>, Option<String>) = store
            .conn
            .query_row(
                "SELECT delta_link, resume_link FROM drives WHERE drive_id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(delta_link, None);
        assert_eq!(resume_link, None);

        // Databases newer than SCHEMA_VERSION must still fail with StoreError::SchemaTooNew.
        let future_conn = Connection::open_in_memory().unwrap();
        future_conn
            .execute_batch(&format!("PRAGMA user_version = {};", SCHEMA_VERSION + 1))
            .unwrap();
        match Store::init(future_conn) {
            Err(StoreError::SchemaTooNew(v)) => assert_eq!(v, SCHEMA_VERSION + 1),
            other => panic!("expected SchemaTooNew({}), got {:?}", SCHEMA_VERSION + 1, other.err()),
        }
    }

    #[test]
    #[ignore = "performance benchmark; run with -- --ignored --nocapture"]
    fn bench_sweep_stale_epoch_50k() {
        use std::time::Instant;

        fn run_case(label: &str, with_index: bool, stale_count: i64) {
            let path = std::env::temp_dir().join(format!(
                "bd_bench_sweep_{}_{}_{}.db",
                std::process::id(),
                if with_index { "after" } else { "before" },
                stale_count
            ));
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(format!("{}-wal", path.display()));
            let _ = std::fs::remove_file(format!("{}-shm", path.display()));

            let store = Store::open(&path).unwrap();
            store.conn.pragma_update(None, "journal_mode", "WAL").unwrap();
            store.conn.pragma_update(None, "synchronous", "NORMAL").unwrap();
            store.conn.pragma_update(None, "cache_size", -2048_i64).unwrap();
            if !with_index {
                store
                    .conn
                    .execute("DROP INDEX IF EXISTS items_stale_epoch", [])
                    .unwrap();
            }

            let d = drive(&store);
            store
                .immediate_tx(|conn| {
                    conn.execute(
                        "UPDATE drives SET remote_epoch = 2, active_epoch = 2 WHERE drive_id = ?1",
                        [d],
                    )?;
                    let mut ins = conn.prepare(
                        "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder,
                                            remote_deleted, dirty, change_seq, remote_epoch)
                         VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, 0, ?6)",
                    )?;
                    ins.execute(params![d, "root", Option::<&str>::None, "root", true, 2_i64])?;
                    for i in 0..50_000_i64 {
                        let ep = if i < stale_count { 1_i64 } else { 2_i64 };
                        ins.execute(params![
                            d,
                            format!("item_{i}"),
                            Some("root"),
                            format!("file_{i}.bin"),
                            false,
                            ep
                        ])?;
                    }
                    Ok(())
                })
                .unwrap();

            let select_sql = if with_index {
                "SELECT local_id FROM items
                 WHERE drive_id = ?1 AND remote_deleted = 0
                   AND remote_epoch < ?2 AND remote_parent_id IS NOT NULL
                 ORDER BY remote_epoch, local_id LIMIT ?3"
            } else {
                "SELECT local_id FROM items
                 WHERE drive_id = ?1 AND remote_deleted = 0
                   AND remote_epoch < ?2 AND remote_parent_id IS NOT NULL
                 ORDER BY local_id LIMIT ?3"
            };

            let total_start = Instant::now();
            let mut select_ns = 0u128;
            let mut total_deleted = 0u64;
            let mut chunks = 0u64;
            loop {
                let (chunk_deleted, chunk_sel_ns) = store
                    .immediate_tx(|conn| {
                        let t0 = Instant::now();
                        let stale_ids: Vec<i64> = {
                            let mut sel = conn.prepare_cached(select_sql)?;
                            let rows = sel.query_map(params![d, 2_i64, 2000_i64], |r| r.get(0))?;
                            rows.collect::<rusqlite::Result<_>>()?
                        };
                        let sel_elapsed = t0.elapsed().as_nanos();
                        if stale_ids.is_empty() {
                            conn.execute("UPDATE drives SET active_epoch = NULL WHERE drive_id = ?1", [d])?;
                            return Ok((0u64, sel_elapsed));
                        }
                        let mut seq: i64 =
                            conn.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [d], |r| r.get(0))?;
                        let mut mark = conn.prepare_cached(
                            "UPDATE items SET remote_deleted = 1, dirty = 1, change_seq = ?2 WHERE local_id = ?1",
                        )?;
                        let count = stale_ids.len() as u64;
                        for lid in stale_ids {
                            seq += 1;
                            mark.execute(params![lid, seq])?;
                        }
                        conn.execute("UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1", params![d, seq])?;
                        Ok((count, sel_elapsed))
                    })
                    .unwrap();
                select_ns += chunk_sel_ns;
                chunks += 1;
                total_deleted += chunk_deleted;
                if chunk_deleted == 0 {
                    break;
                }
            }
            let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;
            let select_ms = (select_ns as f64) / 1_000_000.0;
            assert_eq!(total_deleted, stale_count as u64);
            println!(
                "{label:<22} K={stale_count:<5} scans={chunks} select_ms={select_ms:>8.3} total_ms={total_ms:>8.3}"
            );

            drop(store);
            let _ = std::fs::remove_file(&path);
            let _ = std::fs::remove_file(format!("{}-wal", path.display()));
            let _ = std::fs::remove_file(format!("{}-shm", path.display()));
        }

        run_case("BEFORE (no index)", false, 0);
        run_case("AFTER  (indexed)", true, 0);
        run_case("BEFORE (no index)", false, 10_000);
        run_case("AFTER  (indexed)", true, 10_000);
    }

    #[test]
    fn same_page_folder_insert_and_revival_invalidates_parent_perms_cache() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);

        // Seed a read-only folder and then mark it deleted (keeping its READ_ONLY perms in the tombstone).
        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("ro_dir", Some("root"), "Policies", true),
            ],
            None,
            Some("d1"),
        )
        .unwrap();
        s.remote_set_perms(d, "ro_dir", ItemPermissions::READ_ONLY).unwrap();
        s.apply_delta_page(d, &[RemoteChange::Deleted { id: "ro_dir".into() }], None, Some("d2"))
            .unwrap();

        // In a single page:
        // 1. Out-of-order child arrives before `ro_dir` is revived -> falls back to FULL and caches `ro_dir -> FULL`.
        // 2. `ro_dir` is revived -> preserves READ_ONLY and invalidates `ro_dir` in the page cache.
        // 3. Subsequent child under `ro_dir` must see READ_ONLY, not the stale cached FULL.
        // 4. Nested brand-new folder `sub` under `ro_dir` inherits READ_ONLY, and its child `leaf` inherits READ_ONLY.
        s.apply_delta_page(
            d,
            &[
                item("early", Some("ro_dir"), "early.txt", false),
                item("ro_dir", Some("root"), "Policies", true),
                item("late", Some("ro_dir"), "late.txt", false),
                item("sub", Some("ro_dir"), "Sub", true),
                item("leaf", Some("sub"), "leaf.txt", false),
            ],
            None,
            Some("d3"),
        )
        .unwrap();

        let early = s.remote_get(d, "early").unwrap().unwrap();
        assert_eq!(early.perms, ItemPermissions::FULL);
        assert!(!early.read_only);

        let late = s.remote_get(d, "late").unwrap().unwrap();
        assert_eq!(late.perms, ItemPermissions::READ_ONLY);
        assert!(late.read_only);

        let sub = s.remote_get(d, "sub").unwrap().unwrap();
        assert_eq!(sub.perms, ItemPermissions::READ_ONLY);
        assert!(sub.read_only);

        let leaf = s.remote_get(d, "leaf").unwrap().unwrap();
        assert_eq!(leaf.perms, ItemPermissions::READ_ONLY);
        assert!(leaf.read_only);
    }

    #[test]
    fn mid_page_folder_cascade_delete_clears_parent_perms_cache() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);

        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("ro_dir", Some("root"), "Restricted", true),
                item("sub", Some("ro_dir"), "Nested", true),
            ],
            None,
            Some("d1"),
        )
        .unwrap();
        s.remote_set_perms(d, "ro_dir", ItemPermissions::READ_ONLY).unwrap();
        s.remote_set_perms(d, "sub", ItemPermissions::READ_ONLY).unwrap();

        // Single page:
        // 1. Insert `before_del` under `sub` -> populates cache with `sub -> READ_ONLY`.
        // 2. Delete `ro_dir` -> cascade-deletes `ro_dir` and `sub` and clears the cache.
        // 3. Insert `after_del` referencing deleted `sub` -> must fall back to FULL, not stale READ_ONLY.
        s.apply_delta_page(
            d,
            &[
                item("before_del", Some("sub"), "before.txt", false),
                RemoteChange::Deleted { id: "ro_dir".into() },
                item("after_del", Some("sub"), "after.txt", false),
            ],
            None,
            Some("d2"),
        )
        .unwrap();

        let before = s.remote_get(d, "before_del").unwrap().unwrap();
        assert!(before.deleted);
        assert_eq!(before.perms, ItemPermissions::READ_ONLY);

        let after = s.remote_get(d, "after_del").unwrap().unwrap();
        assert!(!after.deleted);
        assert_eq!(after.perms, ItemPermissions::FULL);
        assert!(!after.read_only);
    }

    #[test]
    fn force_checkout_and_checked_out_other_apply_correctly_on_insert() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        s.drive_set_perms_meta(d, 1_700_000_000, true).unwrap();

        let mk_co = |id: &str, parent: Option<&str>, name: &str, folder: bool, co: Option<&str>| {
            RemoteChange::Upsert(RemoteItem {
                id: id.into(),
                parent_id: parent.map(Into::into),
                name: name.into(),
                is_folder: folder,
                size: if folder { 0 } else { 10 },
                etag: None,
                ctag: None,
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: co.map(Into::into),
                remote_drive_id: None,
                remote_item_id: None,
            })
        };

        // Root and orphan items inherit FULL | REQUIRE_CHECKOUT when force_checkout is enabled.
        s.apply_delta_page(
            d,
            &[
                mk_co("root", None, "root", true, None),
                mk_co("orphan", Some("missing"), "orphan.docx", false, None),
            ],
            None,
            Some("d1"),
        )
        .unwrap();

        let expected_default = ItemPermissions::FULL.with(ItemPermissions::REQUIRE_CHECKOUT);
        let root = s.remote_get(d, "root").unwrap().unwrap();
        assert_eq!(root.perms, expected_default);
        assert!(root.read_only);

        let orphan = s.remote_get(d, "orphan").unwrap().unwrap();
        assert_eq!(orphan.perms, expected_default);
        assert!(orphan.read_only);

        // Give a parent folder FULL | CHECKED_OUT_OTHER (without REQUIRE_CHECKOUT) and verify:
        // - CHECKED_OUT_OTHER never leaks from parent to child.
        // - Child checked out by someone else gets CHECKED_OUT_OTHER and read_only = true.
        // - Child checked out by the account owner (case-insensitive) does NOT get CHECKED_OUT_OTHER.
        s.apply_delta_page(d, &[mk_co("dir", Some("root"), "Dir", true, None)], None, Some("d2"))
            .unwrap();
        s.remote_set_perms(d, "dir", ItemPermissions::FULL.with(ItemPermissions::CHECKED_OUT_OTHER))
            .unwrap();

        s.apply_delta_page(
            d,
            &[
                mk_co("normal", Some("dir"), "normal.docx", false, None),
                mk_co("locked", Some("dir"), "locked.docx", false, Some("other@example.com")),
                mk_co("mine", Some("dir"), "mine.docx", false, Some("A@EXAMPLE.COM")),
            ],
            None,
            Some("d3"),
        )
        .unwrap();

        let normal = s.remote_get(d, "normal").unwrap().unwrap();
        assert_eq!(normal.perms, ItemPermissions::FULL);
        assert!(!normal.read_only);

        let locked = s.remote_get(d, "locked").unwrap().unwrap();
        assert_eq!(
            locked.perms,
            ItemPermissions::FULL.with(ItemPermissions::CHECKED_OUT_OTHER)
        );
        assert!(locked.read_only);

        let mine = s.remote_get(d, "mine").unwrap().unwrap();
        assert_eq!(mine.perms, ItemPermissions::FULL);
        assert!(!mine.read_only);
    }

    #[test]
    fn remote_put_and_remote_record_write_inherit_parent_perms_and_epoch() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);

        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("contrib", Some("root"), "ContribNoDelete", true),
                item("ro_dir", Some("root"), "ReadOnly", true),
            ],
            None,
            Some("d1"),
        )
        .unwrap();

        // Contribute without Delete + CHECKED_OUT_OTHER on parent: bit 8 must be stripped on inheritance.
        let contrib_perms = ItemPermissions::from_bits(ItemPermissions::ADD | ItemPermissions::EDIT);
        s.remote_set_perms(d, "contrib", contrib_perms.with(ItemPermissions::CHECKED_OUT_OTHER))
            .unwrap();
        s.remote_set_perms(d, "ro_dir", ItemPermissions::READ_ONLY).unwrap();

        let mk_raw = |id: &str, parent: Option<&str>, name: &str, folder: bool| RemoteItem {
            id: id.into(),
            parent_id: parent.map(Into::into),
            name: name.into(),
            is_folder: folder,
            size: if folder { 0 } else { 12 },
            etag: None,
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: false,
            checked_out_by: None,
            remote_drive_id: None,
            remote_item_id: None,
        };

        // remote_put inherits parent perms (minus CHECKED_OUT_OTHER) and falls back to FULL for orphans.
        s.remote_put(d, &mk_raw("put_child", Some("contrib"), "a.txt", false))
            .unwrap();
        s.remote_put(d, &mk_raw("put_orphan", None, "root_item.txt", false))
            .unwrap();

        let put_child = s.remote_get(d, "put_child").unwrap().unwrap();
        assert_eq!(put_child.perms, contrib_perms);
        assert!(!put_child.read_only);

        let put_orphan = s.remote_get(d, "put_orphan").unwrap().unwrap();
        assert_eq!(put_orphan.perms, ItemPermissions::FULL);
        assert!(!put_orphan.read_only);

        // remote_record_write inherits parent perms, bumps change_seq, and stamps drive's remote_epoch.
        let seq_before = s.change_anchor(d).unwrap();
        s.remote_record_write(d, &mk_raw("rec_child", Some("ro_dir"), "b.txt", false))
            .unwrap();
        assert_eq!(s.change_anchor(d).unwrap(), seq_before + 1);

        let rec_child = s.remote_get(d, "rec_child").unwrap().unwrap();
        assert_eq!(rec_child.perms, ItemPermissions::READ_ONLY);
        assert!(rec_child.read_only);

        let (drive_epoch, item_epoch): (i64, i64) = s
            .conn
            .query_row(
                "SELECT d.remote_epoch, i.remote_epoch
                 FROM drives d JOIN items i ON i.drive_id = d.drive_id
                 WHERE d.drive_id = ?1 AND i.remote_id = 'rec_child'",
                [d],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(item_epoch, drive_epoch);
        assert!(drive_epoch >= 1);
    }

    #[test]
    fn upsert_query_plans_have_no_scalar_subqueries_on_items() {
        let s = Store::open_in_memory().unwrap();

        let explain = |sql: &str| -> Vec<(i64, i64, String)> {
            let mut stmt = s.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let nulls = rusqlite::params_from_iter(std::iter::repeat_n(rusqlite::types::Null, stmt.parameter_count()));
            stmt.query_map(nulls, |r| Ok((r.get(0)?, r.get(1)?, r.get(3)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };

        for (name, sql) in [
            ("apply_delta_page", APPLY_DELTA_UPSERT_SQL),
            ("remote_record_write", trees::REMOTE_RECORD_WRITE_SQL),
        ] {
            let plan = explain(sql);
            assert!(
                !plan.iter().any(|(_, _, detail)| detail.contains("SCALAR SUBQUERY")),
                "{name} query plan unexpectedly contains a SCALAR SUBQUERY: {plan:?}"
            );
        }

        // remote_put may have a primary-key lookup on `drives` for remote_epoch,
        // but must have zero SCALAR SUBQUERY nodes referencing `items`.
        let put_plan = explain(trees::REMOTE_PUT_SQL);
        let scalar_ids: std::collections::HashSet<i64> = put_plan
            .iter()
            .filter(|(_, _, detail)| detail.contains("SCALAR SUBQUERY"))
            .map(|(id, _, _)| *id)
            .collect();
        for (_, parent, detail) in &put_plan {
            if scalar_ids.contains(parent) {
                assert!(
                    !detail.contains("items"),
                    "remote_put query plan has a SCALAR SUBQUERY on items: {put_plan:?}"
                );
            }
        }
    }

    #[test]
    fn schema_too_new_and_negative_version_are_rejected() {
        for bad in [SCHEMA_VERSION + 1, -1] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!("PRAGMA user_version = {bad};")).unwrap();
            let err = match Store::init(conn) {
                Err(e) => e,
                Ok(_) => panic!("expected SchemaTooNew for version {bad}"),
            };
            assert!(
                matches!(err, StoreError::SchemaTooNew(v) if v == bad),
                "unexpected error for version {bad}: {err:?}"
            );
        }
    }

    #[test]
    fn local_finish_scan_repairs_stranded_unlinked_clean_nodes() {
        let s = Store::open_in_memory().unwrap();
        let acc = s.upsert_account(AccountKind::Personal, None, "u@example.com").unwrap();
        let d = s.upsert_drive(acc, "drive").unwrap();
        let root = s.local_root(d).unwrap();

        // Synced clean folder: should stay clean.
        let scan1 = s.next_scan_id(d).unwrap();
        let synced_dir = s.local_seen(d, root, "Synced", true, 0, 10, 1, scan1).unwrap();
        s.synced_put(
            d,
            &SyncedRow {
                remote_id: "r_synced".into(),
                node_id: synced_dir,
                parent_remote_id: Some("ROOT".into()),
                name: "Synced".into(),
                is_folder: true,
                hash: None,
                etag: Some("e1".into()),
                local_size: 0,
                local_mtime_ns: 10,
            },
        )
        .unwrap();
        s.local_set_dirty(synced_dir, false).unwrap();

        // Stranded folder: present = 1, dirty = 0, no synced row.
        let stranded_dir = s.local_seen(d, root, "Stranded", true, 0, 20, 2, scan1).unwrap();
        s.local_set_dirty(stranded_dir, false).unwrap();

        // Next scan sees both folders (local_seen skips present folders and leaves dirty = 0).
        let scan2 = s.next_scan_id(d).unwrap();
        s.local_seen(d, root, "Synced", true, 0, 10, 1, scan2).unwrap();
        s.local_seen(d, root, "Stranded", true, 0, 20, 2, scan2).unwrap();

        let absent = s.local_finish_scan(d, scan2).unwrap();
        assert_eq!(absent, 0);

        let dirty_ids: Vec<i64> = s
            .dirty_local(d, 0, 100)
            .unwrap()
            .into_iter()
            .map(|n| n.node_id)
            .collect();
        assert_eq!(
            dirty_ids,
            vec![stranded_dir],
            "only the unlinked present non-root node should be marked dirty; root and synced nodes must stay clean"
        );
    }

    #[test]
    fn noop_upserts_and_duplicate_deletes_do_not_advance_change_anchor() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        let initial = s
            .apply_delta_page(
                d,
                &[
                    item("root", None, "root", true),
                    item("f1", Some("root"), "note.txt", false),
                ],
                None,
                Some("d1"),
            )
            .unwrap();
        assert_eq!(initial.upserted, 2);
        let anchor1 = s.change_anchor(d).unwrap();

        // Re-applying identical items is a no-op: anchor and stats.upserted stay flat.
        let noop = s
            .apply_delta_page(
                d,
                &[
                    item("root", None, "root", true),
                    item("f1", Some("root"), "note.txt", false),
                ],
                None,
                Some("d2"),
            )
            .unwrap();
        assert_eq!(noop.upserted, 0);
        assert_eq!(noop.deleted, 0);
        assert_eq!(s.change_anchor(d).unwrap(), anchor1);

        // A real metadata edit advances both stats.upserted and change_anchor.
        let edited = s
            .apply_delta_page(d, &[item("f1", Some("root"), "renamed.txt", false)], None, Some("d3"))
            .unwrap();
        assert_eq!(edited.upserted, 1);
        let anchor2 = s.change_anchor(d).unwrap();
        assert!(anchor2 > anchor1);

        // Deleting an item advances once; repeating the delete is a no-op.
        let del1 = s
            .apply_delta_page(d, &[RemoteChange::Deleted { id: "f1".into() }], None, Some("d4"))
            .unwrap();
        assert_eq!(del1.deleted, 1);
        let anchor3 = s.change_anchor(d).unwrap();
        assert!(anchor3 > anchor2);

        let del2 = s
            .apply_delta_page(d, &[RemoteChange::Deleted { id: "f1".into() }], None, Some("d5"))
            .unwrap();
        assert_eq!(del2.deleted, 0);
        assert_eq!(s.change_anchor(d).unwrap(), anchor3);
    }

    #[test]
    fn noop_upserts_still_refresh_remote_epoch_for_stale_sweep() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("keep", Some("root"), "keep.txt", false),
                item("gone", Some("root"), "gone.txt", false),
            ],
            None,
            Some("d1"),
        )
        .unwrap();
        let anchor_before = s.change_anchor(d).unwrap();

        // Simulate 410 Gone re-enumeration with unchanged root & keep.txt.
        s.reset_delta(d).unwrap();
        let stats = s
            .apply_delta_page(
                d,
                &[
                    item("root", None, "root", true),
                    item("keep", Some("root"), "keep.txt", false),
                ],
                None,
                Some("d2"),
            )
            .unwrap();
        assert_eq!(stats.upserted, 0);
        assert_eq!(stats.deleted, 1);
        assert!(s.change_anchor(d).unwrap() > anchor_before);
        assert!(!s.remote_get(d, "keep").unwrap().unwrap().deleted);
        assert!(s.remote_get(d, "gone").unwrap().unwrap().deleted);
    }

    #[test]
    fn cross_parent_move_bumps_previous_parent_change_seq() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("dir_a", Some("root"), "DirA", true),
                item("dir_b", Some("root"), "DirB", true),
                item("f1", Some("dir_a"), "doc.txt", false),
                item("f2", Some("root"), "top.txt", false),
            ],
            None,
            Some("d1"),
        )
        .unwrap();
        let anchor1 = s.change_anchor(d).unwrap();
        assert!(!s.root_changed_since(d, anchor1).unwrap());

        // Move f1 from dir_a -> dir_b.
        let st1 = s
            .apply_delta_page(d, &[item("f1", Some("dir_b"), "doc.txt", false)], None, Some("d2"))
            .unwrap();
        assert_eq!(st1.upserted, 1);
        let changed1: Vec<String> = s
            .remote_changes_since(d, anchor1, 100)
            .unwrap()
            .into_iter()
            .map(|(_, r)| r.id)
            .collect();
        assert!(changed1.contains(&"f1".to_string()));
        assert!(changed1.contains(&"dir_a".to_string()));
        assert!(!s.root_changed_since(d, anchor1).unwrap());

        // Move f2 from root -> dir_b.
        let anchor2 = s.change_anchor(d).unwrap();
        let st2 = s
            .apply_delta_page(d, &[item("f2", Some("dir_b"), "top.txt", false)], None, Some("d3"))
            .unwrap();
        assert_eq!(st2.upserted, 1);
        assert!(s.root_changed_since(d, anchor2).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn store_open_enforces_0600_and_preserves_parent_dir_mode() {
        use std::os::unix::fs::PermissionsExt as _;

        let parent = std::env::temp_dir().join(format!("bd-store-perms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();

        let data_dir = parent.join("data");
        bd_model::private_fs::create_private_dir_all(&data_dir).unwrap();
        let db_path = data_dir.join("state.db");

        {
            let store = Store::open(&db_path).unwrap();
            let _ = store
                .upsert_account(AccountKind::Personal, None, "a@example.com")
                .unwrap();
            let db_mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(
                db_mode & 0o077,
                0,
                "state.db must not be group/world readable: {db_mode:o}"
            );
            for suffix in ["-wal", "-shm"] {
                let mut p = db_path.as_os_str().to_os_string();
                p.push(suffix);
                let sidecar = std::path::PathBuf::from(p);
                if sidecar.exists() {
                    let m = std::fs::metadata(&sidecar).unwrap().permissions().mode() & 0o777;
                    assert_eq!(m & 0o077, 0, "sidecar {suffix} must be private: {m:o}");
                }
            }
        }

        // Pre-existing 0644 database is tightened to 0600 on re-open.
        std::fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _reopened = Store::open(&db_path).unwrap();
        let reopened_mode = std::fs::metadata(&db_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(reopened_mode, 0o600);

        let parent_mode = std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(parent_mode, 0o755, "parent dir above data_dir must not be modified");

        let _ = std::fs::remove_dir_all(&parent);
    }

    #[test]
    fn schema_v12_persists_perms_change_token_and_current_user_id() {
        let s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        let initial = s.drive_perms_state(d).unwrap();
        assert_eq!(initial, DrivePermsState::default());

        let token = "1;3;11111111-2222-3333-4444-555555555555;638000000000000000;42";
        s.drive_set_perms_state(
            d,
            1_700_000_000,
            true,
            Some(token),
            Some(99),
            Some(ItemPermissions::READ_ONLY),
        )
        .unwrap();

        let loaded = s.drive_perms_state(d).unwrap();
        assert_eq!(loaded.synced_at, 1_700_000_000);
        assert!(loaded.force_checkout);
        assert_eq!(loaded.change_token.as_deref(), Some(token));
        assert_eq!(loaded.current_user_id, Some(99));
        assert_eq!(loaded.root_perms, Some(ItemPermissions::READ_ONLY));
    }

    #[test]
    fn batched_perms_page_2000_items_runs_one_select_and_zero_write_tx_when_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        let mut s = Store::open(&db_path).unwrap();
        let d = drive(&s);

        let mut changes = Vec::with_capacity(2001);
        changes.push(item("root", None, "root", true));
        let mut page = std::collections::HashMap::with_capacity(2000);
        for i in 0..2000u32 {
            let guid_raw = format!("00000000-0000-0000-0000-{i:012x}");
            let norm = bd_model::normalize_guid(&guid_raw).unwrap();
            changes.push(RemoteChange::Upsert(RemoteItem {
                id: format!("id_{i}"),
                parent_id: Some("root".into()),
                name: format!("file_{i}.txt"),
                is_folder: false,
                size: 10,
                etag: Some(format!("\"{{{guid_raw}}},1\"")),
                ctag: Some("c1".into()),
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: None,
                remote_drive_id: None,
                remote_item_id: None,
            }));
            page.insert(norm, ItemPermissions::FULL);
        }
        s.apply_delta_page(d, &changes, None, Some("d1")).unwrap();
        let seq_before = s.change_anchor(d).unwrap();

        // Hold an IMMEDIATE write transaction on a second connection to the same WAL DB.
        // If `remote_apply_sharepoint_perms_page` opened a write transaction on a no-op page,
        // it would fail with SQLITE_BUSY.
        let writer = Connection::open(&db_path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE;").unwrap();
        s.conn.busy_timeout(std::time::Duration::from_millis(20)).unwrap();

        let (changed, select_queries) = s.remote_apply_sharepoint_perms_page_inner(d, None, &page).unwrap();
        assert_eq!(changed, 0);
        assert_eq!(
            select_queries, 1,
            "2,000-item page must execute 1 batched SELECT, not 2,000"
        );
        assert_eq!(s.change_anchor(d).unwrap(), seq_before);

        writer.execute_batch("ROLLBACK;").unwrap();
        drop(writer);
        s.conn.busy_timeout(std::time::Duration::from_secs(15)).unwrap();

        // Mutating 1 item out of 2,000 updates only that item and bumps change_seq by 1.
        let target_guid = bd_model::normalize_guid("00000000-0000-0000-0000-00000000002a").unwrap();
        page.insert(target_guid, ItemPermissions::READ_ONLY);
        let (changed, select_queries) = s.remote_apply_sharepoint_perms_page_inner(d, None, &page).unwrap();
        assert_eq!(changed, 1);
        assert_eq!(select_queries, 1);
        assert_eq!(s.change_anchor(d).unwrap(), seq_before + 1);
        let updated = s.remote_get(d, "id_42").unwrap().unwrap();
        assert_eq!(updated.perms, ItemPermissions::READ_ONLY);
        assert!(updated.read_only);
    }

    #[test]
    fn schema_v13_migrates_cleanly_to_v14() {
        let conn = Connection::open_in_memory().unwrap();
        let v13_steps = [
            SCHEMA_V1,
            trees::SCHEMA_V2,
            trees::SCHEMA_V3,
            trees::SCHEMA_V4,
            trees::SCHEMA_V5,
            trees::SCHEMA_V6,
            trees::SCHEMA_V7,
            trees::SCHEMA_V8,
            trees::SCHEMA_V9,
            trees::SCHEMA_V10,
            trees::SCHEMA_V11,
            trees::SCHEMA_V12,
            trees::SCHEMA_V13,
        ]
        .join("\n");
        conn.execute_batch(&format!("{v13_steps}\nPRAGMA user_version = 13;"))
            .unwrap();
        conn.execute(
            "INSERT INTO accounts (account_id, kind, username) VALUES (1, 'business', 'u@contoso.com')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO drives (drive_id, account_id, remote_id, delta_link) VALUES (1, 1, 'drv1', 'old-delta')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder) VALUES (1, 'root', NULL, 'root', 1)",
            [],
        )
        .unwrap();

        let store = Store::init(conn).unwrap();
        let ver: i64 = store.conn.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(ver, SCHEMA_VERSION);
        assert_eq!(
            store.next_delta_request(1).unwrap(),
            None,
            "V14 resets delta_link once so shortcuts fetch remoteItem metadata"
        );
        let root = store.remote_get(1, "root").unwrap().unwrap();
        assert_eq!(root.remote_drive_id, None);
        assert_eq!(root.remote_item_id, None);
        assert_eq!(root.mount_id, None);
        assert!(store.list_mounts(1).unwrap().is_empty());
    }

    #[test]
    fn folder_shortcut_auto_registers_mount_and_primary_resync_preserves_mounted_children() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        let shortcut = RemoteChange::Upsert(RemoteItem {
            id: "SC1".into(),
            parent_id: Some("root".into()),
            name: "TeamDocs".into(),
            is_folder: true,
            size: 0,
            etag: Some("e-sc".into()),
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: true,
            checked_out_by: None,
            remote_drive_id: Some("OWNER_DRV".into()),
            remote_item_id: Some("OWNER_FOLDER".into()),
        });
        s.apply_delta_page(d, &[item("root", None, "root", true), shortcut], None, Some("d1"))
            .unwrap();

        let mounts = s.list_active_mounts(d).unwrap();
        assert_eq!(mounts.len(), 1);
        let mid = mounts[0].mount_id;
        assert_eq!(mounts[0].anchor_item_id, "SC1");
        assert_eq!(mounts[0].target_drive_id, "OWNER_DRV");
        assert_eq!(mounts[0].target_item_id, "OWNER_FOLDER");

        // Apply a delta page for the mounted share.
        let child_id = mount_item_id(mid, "CHILD1");
        let child = RemoteChange::Upsert(RemoteItem {
            id: child_id.clone(),
            parent_id: Some("SC1".into()),
            name: "plan.txt".into(),
            is_folder: false,
            size: 12,
            etag: Some("e-c1".into()),
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: true,
            checked_out_by: None,
            remote_drive_id: Some("OWNER_DRV".into()),
            remote_item_id: Some("CHILD1".into()),
        });
        s.apply_mount_delta_page(d, mid, &[child], None, Some("m-d1")).unwrap();
        assert_eq!(s.path_of(d, &child_id).unwrap().as_deref(), Some("TeamDocs/plan.txt"));

        // Primary drive 410 Gone resync must NOT sweep mounted children.
        s.reset_delta(d).unwrap();
        let shortcut_again = RemoteChange::Upsert(RemoteItem {
            id: "SC1".into(),
            parent_id: Some("root".into()),
            name: "TeamDocs".into(),
            is_folder: true,
            size: 0,
            etag: Some("e-sc".into()),
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: true,
            checked_out_by: None,
            remote_drive_id: Some("OWNER_DRV".into()),
            remote_item_id: Some("OWNER_FOLDER".into()),
        });
        s.apply_delta_page(d, &[item("root", None, "root", true), shortcut_again], None, Some("d2"))
            .unwrap();
        let kept = s.remote_get(d, &child_id).unwrap().unwrap();
        assert!(!kept.deleted, "mounted child must survive primary drive resync");

        // Deleting the shortcut removes the mount and cascades to mounted children.
        s.apply_delta_page(d, &[RemoteChange::Deleted { id: "SC1".into() }], None, Some("d3"))
            .unwrap();
        assert!(s.list_mounts(d).unwrap().is_empty());
        assert!(s.remote_get(d, &child_id).unwrap().unwrap().deleted);
    }

    #[test]
    fn cycle_detection_breaks_self_and_ancestor_shortcuts() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s); // primary drive remote_id = "drive1"
        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("f1", Some("root"), "Projects", true),
                item("f2", Some("f1"), "Sub", true),
            ],
            None,
            Some("d1"),
        )
        .unwrap();

        // Self-referential shortcut on primary drive.
        assert!(s.has_shortcut_cycle(d, "f2", "drive1", "f2").unwrap());
        // Shortcut pointing to an ancestor folder on primary drive.
        assert!(s.has_shortcut_cycle(d, "f2", "drive1", "f1").unwrap());
        assert!(s.has_shortcut_cycle(d, "f2", "drive1", "root").unwrap());
        // Non-cyclic shortcut to another drive.
        assert!(!s.has_shortcut_cycle(d, "f2", "other-drive", "X").unwrap());

        // Cross-drive ancestor cycle: SC1 -> (other-drive, X), nested child under SC1 -> (other-drive, X).
        let sc1 = RemoteChange::Upsert(RemoteItem {
            id: "SC1".into(),
            parent_id: Some("f1".into()),
            name: "Shared".into(),
            is_folder: true,
            size: 0,
            etag: None,
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: true,
            checked_out_by: None,
            remote_drive_id: Some("other-drive".into()),
            remote_item_id: Some("X".into()),
        });
        s.apply_delta_page(d, &[sc1], None, Some("d2")).unwrap();
        let mid = s.list_active_mounts(d).unwrap()[0].mount_id;
        let nested_sc = RemoteChange::Upsert(RemoteItem {
            id: mount_item_id(mid, "NESTED"),
            parent_id: Some("SC1".into()),
            name: "Loop".into(),
            is_folder: true,
            size: 0,
            etag: None,
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: true,
            checked_out_by: None,
            remote_drive_id: Some("other-drive".into()),
            remote_item_id: Some("X".into()),
        });
        s.apply_mount_delta_page(d, mid, &[nested_sc], None, Some("md1"))
            .unwrap();
        assert!(s
            .has_shortcut_cycle(d, &mount_item_id(mid, "NESTED"), "other-drive", "X")
            .unwrap());
    }

    #[test]
    fn lazy_folder_loading_tracks_empty_vs_unloaded_and_preserves_loaded() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);

        let root = RemoteItem {
            id: "root".into(),
            parent_id: None,
            name: "root".into(),
            is_folder: true,
            size: 0,
            etag: None,
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: false,
            checked_out_by: None,
            remote_drive_id: None,
            remote_item_id: None,
        };
        s.upsert_lazy_root(d, &root).unwrap();
        assert!(!s.is_folder_loaded(d, "root").unwrap());
        assert_eq!(s.unloaded_folder_count(d).unwrap(), 1);
        assert_eq!(s.next_unloaded_folders(d, 10).unwrap(), vec!["root"]);

        let mk = |id: &str, parent: &str, name: &str, is_folder: bool| RemoteItem {
            id: id.into(),
            parent_id: Some(parent.into()),
            name: name.into(),
            is_folder,
            size: if is_folder { 0 } else { 42 },
            etag: Some(format!("\"e-{id}\"")),
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: false,
            checked_out_by: None,
            remote_drive_id: None,
            remote_item_id: None,
        };

        // Load root with: 1 file, 1 non-empty folder (empty=false), 1 empty folder (empty=true).
        let upserted = s
            .apply_folder_children(
                d,
                "root",
                &[
                    (mk("f1", "root", "doc.txt", false), false),
                    (mk("dir_full", "root", "Projects", true), false),
                    (mk("dir_empty", "root", "Empty", true), true),
                ],
                true,
            )
            .unwrap();
        assert_eq!(upserted, 3);
        assert!(s.is_folder_loaded(d, "root").unwrap());
        assert!(
            s.is_folder_loaded(d, "dir_empty").unwrap(),
            "empty folders skip extra fetches"
        );
        assert!(
            !s.is_folder_loaded(d, "dir_full").unwrap(),
            "non-empty folders start unloaded"
        );
        assert_eq!(s.unloaded_folder_count(d).unwrap(), 1);
        assert_eq!(s.next_unloaded_folders(d, 10).unwrap(), vec!["dir_full"]);

        // Load dir_full with a nested unloaded subfolder, verify child-scoped queries stay at depth 1.
        s.apply_folder_children(
            d,
            "dir_full",
            &[
                (mk("f2", "dir_full", "plan.pdf", false), false),
                (mk("dir_deep", "dir_full", "Deep", true), false),
            ],
            true,
        )
        .unwrap();
        assert!(s.is_folder_loaded(d, "dir_full").unwrap());
        assert!(!s.is_folder_loaded(d, "dir_deep").unwrap());
        assert_eq!(
            s.unloaded_child_folder_count(d, "root").unwrap(),
            0,
            "depth-2 unloaded folder must not appear in depth-1 root warm-up"
        );
        assert_eq!(s.unloaded_child_folder_count(d, "dir_full").unwrap(), 1);
        assert_eq!(
            s.next_unloaded_child_folders(d, "dir_full", 10).unwrap(),
            vec!["dir_deep"]
        );
        assert_eq!(s.unloaded_folder_count(d).unwrap(), 1);

        s.apply_folder_children(d, "root", &[(mk("dir_full", "root", "Projects", true), false)], true)
            .unwrap();
        assert!(
            s.is_folder_loaded(d, "dir_full").unwrap(),
            "re-listing parent must never reset an already-loaded child folder back to 0"
        );

        // set_delta_link marks initial sync complete.
        assert!(!s.has_completed_initial_sync(d).unwrap());
        s.set_delta_link(d, "https://graph.microsoft.com/v1.0/delta?token=latest123")
            .unwrap();
        assert!(s.has_completed_initial_sync(d).unwrap());
        assert_eq!(
            s.next_delta_request(d).unwrap().as_deref(),
            Some("https://graph.microsoft.com/v1.0/delta?token=latest123")
        );
    }

    #[test]
    fn store_error_detects_corrupt_sqlite_codes() {
        let corrupt = StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some("database disk image is malformed".into()),
        ));
        assert!(corrupt.is_corrupt());

        let not_db = StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
            Some("file is not a database".into()),
        ));
        assert!(not_db.is_corrupt());

        let busy = StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ));
        assert!(!busy.is_corrupt());
    }

    #[test]
    fn try_repair_indexes_rebuilds_secondary_indexes_and_passes_quick_check() {
        let mut s = Store::open_in_memory().unwrap();
        let d = drive(&s);
        s.apply_delta_page(
            d,
            &[
                item("root", None, "root", true),
                item("a", Some("root"), "a.txt", false),
            ],
            None,
            Some("delta-1"),
        )
        .unwrap();
        assert!(s.try_repair_indexes().unwrap());
        assert_eq!(s.counts(d).unwrap().files, 1);
    }

    #[test]
    fn quarantine_and_recreate_moves_corrupt_db_aside_and_opens_fresh_store() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("state.db");
        std::fs::write(&db_path, b"not a valid sqlite database file").unwrap();
        std::fs::write(dir.path().join("state.db-wal"), b"garbage wal").unwrap();

        let store = Store::quarantine_and_recreate(&db_path).unwrap();
        assert_eq!(store.list_drives().unwrap().len(), 0);

        let entries: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().to_str().map(str::to_owned))
            .collect();
        assert!(entries.iter().any(|n| n.starts_with("state.db.corrupt.")));
        assert!(entries.iter().any(|n| n.starts_with("state.db-wal.corrupt.")));
    }
}
