//! SQLite state database. It is the only local source of truth: no in-memory
//! structure holds the whole tree.

use std::path::Path;

use bd_model::{AccountKind, RemoteChange};
use rusqlite::{params, Connection, OptionalExtension};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("unknown database schema (version {0}), newer than this binary")]
    SchemaTooNew(i64),
}

pub type Result<T> = std::result::Result<T, StoreError>;

const SCHEMA_VERSION: i64 = 6;

mod trees;
pub use trees::{clean_name, LocalRow, RemoteRow, SyncedRow};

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
        Self::init(Connection::open(path)?)
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        // WAL: concurrent readers (UI, File Provider extension) while writing.
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // The app and the system extension open the same database: wait for the other rather than fail.
        conn.busy_timeout(std::time::Duration::from_secs(15))?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        // Page cache cap: 16 MiB (a negative value means KiB).
        conn.pragma_update(None, "cache_size", -16 * 1024)?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        // Migrations in order: a database at version N gets steps N.. .
        let steps: [&str; 6] = [
            SCHEMA_V1,
            trees::SCHEMA_V2,
            trees::SCHEMA_V3,
            trees::SCHEMA_V4,
            trees::SCHEMA_V5,
            trees::SCHEMA_V6,
        ];
        if version > SCHEMA_VERSION {
            return Err(StoreError::SchemaTooNew(version));
        }
        if version < SCHEMA_VERSION {
            let pending = steps[version as usize..].join("\n");
            conn.execute_batch(&format!(
                "BEGIN; {pending} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"
            ))?;
        }
        Ok(Self { conn })
    }

    /// Forgets every account, drive and item: the state after "unlink this
    /// computer". The file and its schema stay.
    pub fn forget_everything(&self) -> Result<()> {
        let tables: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")?;
            let names = stmt.query_map([], |r| r.get(0))?;
            names.collect::<std::result::Result<_, _>>()?
        };
        self.conn.execute_batch("PRAGMA foreign_keys = OFF; BEGIN;")?;
        for table in &tables {
            self.conn.execute(&format!("DELETE FROM \"{table}\""), [])?;
        }
        self.conn.execute_batch("COMMIT; PRAGMA foreign_keys = ON;")?;
        Ok(())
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
    pub fn apply_delta_page(
        &mut self,
        drive_id: i64,
        changes: &[RemoteChange],
        next_link: Option<&str>,
        delta_link: Option<&str>,
    ) -> Result<ApplyStats> {
        let tx = self.conn.transaction()?;
        let mut stats = ApplyStats::default();
        let mut seq: i64 = tx.query_row("SELECT change_seq FROM drives WHERE drive_id = ?1", [drive_id], |r| {
            r.get(0)
        })?;
        {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder,
                                    remote_size, remote_etag, remote_ctag, remote_hash,
                                    remote_modified, package, remote_deleted, dirty, change_seq)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, 1, ?12)
                 ON CONFLICT (drive_id, remote_id) DO UPDATE SET
                    remote_parent_id = excluded.remote_parent_id,
                    name             = excluded.name,
                    is_folder        = excluded.is_folder,
                    remote_size      = excluded.remote_size,
                    remote_etag      = excluded.remote_etag,
                    remote_ctag      = excluded.remote_ctag,
                    remote_hash      = excluded.remote_hash,
                    remote_modified  = excluded.remote_modified,
                    package          = excluded.package,
                    remote_deleted   = 0,
                    dirty            = 1,
                    change_seq       = excluded.change_seq",
            )?;
            let mut delete = tx.prepare_cached(
                "UPDATE items SET remote_deleted = 1, dirty = 1, change_seq = ?3
                 WHERE drive_id = ?1 AND remote_id = ?2",
            )?;
            // An item can appear several times in the feed: applying in order
            // guarantees that the last occurrence wins.
            for change in changes {
                match change {
                    RemoteChange::Upsert(it) => {
                        seq += 1;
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
                            seq,
                        ])?;
                        stats.upserted += 1;
                    }
                    RemoteChange::Deleted { id } => {
                        seq += 1;
                        stats.deleted += delete.execute(params![drive_id, id, seq])? as u64;
                    }
                }
            }
        }
        tx.execute(
            "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
            params![drive_id, seq],
        )?;
        match delta_link {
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
        Ok(stats)
    }

    /// Forgets the delta cursor (after a 410 Gone): the next request starts from scratch.
    /// Items stay in the database; reconciliation decides what to do with them.
    pub fn reset_delta(&self, drive_id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE drives SET delta_link = NULL, resume_link = NULL WHERE drive_id = ?1",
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
                Some((name, parent)) => match parent {
                    Some(p) => {
                        parts.push(name);
                        current = p;
                    }
                    None => break, // root: its name (“root”) is not part of the path
                },
            }
        }
        parts.reverse();
        Ok(Some(parts.join("/")))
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
}
