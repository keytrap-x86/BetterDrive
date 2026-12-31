//! Small, durable checkpoints. The immutable inventory is the only source
//! of candidate paths. Icon positions are optional and never authorize removal.
//! A committed server ID survives a crash before placeholder creation or
//! removal. A finished path is never eligible for a second removal.
use std::path::Path;

use bd_ffi::known_folders::MoveState;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use super::{changed, journal_error};
use crate::desktop_icons::Layout;

pub(super) enum Receipt {
    New,
    Started,
    Sent(String),
    /// Server ID and, for files, the version whose bytes were read back.
    Done(String, Option<String>),
}

pub(super) struct Receipts(Connection);

fn db_error(error: rusqlite::Error) -> String {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
        return journal_error(std::io::ErrorKind::StorageFull.into());
    }
    journal_error(std::io::Error::other(error))
}

impl Receipts {
    fn connect(path: &Path) -> Result<Self, String> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let db = Connection::open_with_flags(path, flags).map_err(db_error)?;
        db.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA synchronous = FULL; PRAGMA journal_mode = DELETE;")
            .map_err(db_error)?;
        Ok(Self(db))
    }

    pub(super) fn create(
        dir: &Path,
        movement: &MoveState,
        layout: Option<Layout>,
    ) -> Result<tempfile::TempPath, String> {
        let path = movement.receipts_path(dir).ok_or_else(changed)?;
        let file = bd_model::private_fs::open_private_new(&path).map_err(journal_error)?;
        drop(file);
        let cleanup = tempfile::TempPath::try_from_path(&path).map_err(journal_error)?;
        let db = Self::connect(&path)?;
        db.0.execute_batch(
            "CREATE TABLE binding(seal TEXT PRIMARY KEY NOT NULL, desktop BLOB);
             CREATE TABLE receipt(
                path TEXT PRIMARY KEY NOT NULL,
                remote TEXT UNIQUE,
                etag TEXT,
                done INTEGER NOT NULL DEFAULT 0 CHECK(done IN (0,1)),
                CHECK (done = 0 OR remote IS NOT NULL)
             );",
        )
        .map_err(db_error)?;
        db.0.execute(
            "INSERT INTO binding(seal) VALUES (?1)",
            [movement.seal().ok_or_else(changed)?],
        )
        .map_err(db_error)?;
        if let Some(layout) = layout {
            // A separate transaction keeps a failed layout write independent
            // of the binding needed for file recovery.
            let saved = serde_json::to_vec(&layout)
                .map_err(|e| e.to_string())
                .and_then(|bytes| {
                    db.0.execute("UPDATE binding SET desktop = ?1", [bytes])
                        .map_err(db_error)
                });
            if let Err(error) = saved {
                tracing::warn!(%error, "could not save desktop icon positions");
            }
        }
        Ok(cleanup)
    }

    pub(super) fn open(dir: &Path, movement: &MoveState) -> Result<Self, String> {
        let path = movement.receipts_path(dir).ok_or_else(changed)?;
        let db = Self::connect(&path)?;
        let seal: String =
            db.0.query_row("SELECT seal FROM binding", [], |row| row.get(0))
                .map_err(db_error)?;
        if Some(seal.as_str()) != movement.seal() {
            return Err(changed());
        }
        Ok(db)
    }

    pub(super) fn take_desktop(&self) -> Result<Option<Layout>, String> {
        let bytes = match self.0.query_row("SELECT * FROM binding", [], |row| {
            row.get::<_, Option<Vec<u8>>>("desktop")
        }) {
            Ok(Some(bytes)) => bytes,
            // In-flight moves from older builds have only the seal column.
            Ok(None) | Err(rusqlite::Error::InvalidColumnName(_)) => return Ok(None),
            Err(error) => return Err(db_error(error)),
        };
        self.0
            .execute("UPDATE binding SET desktop = NULL", [])
            .map_err(db_error)?;
        serde_json::from_slice(&bytes).map(Some).map_err(|e| e.to_string())
    }

    pub(super) fn get(&self, path: &str) -> Result<Receipt, String> {
        let row = self
            .0
            .query_row(
                "SELECT remote, done, etag FROM receipt WHERE path = ?1",
                [path],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(db_error)?;
        match row {
            None => Ok(Receipt::New),
            Some((None, 0, None)) => Ok(Receipt::Started),
            Some((Some(id), 0, None)) if !id.is_empty() => Ok(Receipt::Sent(id)),
            Some((Some(id), 1, version)) if !id.is_empty() => Ok(Receipt::Done(id, version)),
            _ => Err(changed()),
        }
    }

    pub(super) fn begin(&self, path: &str) -> Result<(), String> {
        self.0
            .execute("INSERT INTO receipt(path) VALUES (?1)", [path])
            .map_err(db_error)?;
        Ok(())
    }

    /// An explicit refusal cannot be recovered as a lost successful write.
    /// Forget only the unaccepted intent, never a server ID or a completion.
    pub(super) fn rejected(&self, path: &str) -> Result<(), String> {
        if self
            .0
            .execute(
                "DELETE FROM receipt WHERE path=?1 AND remote IS NULL AND done=0",
                [path],
            )
            .map_err(db_error)?
            != 1
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(super) fn sent(&self, path: &str, id: &str) -> Result<(), String> {
        if id.is_empty()
            || self
                .0
                .execute(
                    "UPDATE receipt SET remote=?2 WHERE path=?1 AND remote IS NULL AND done=0",
                    params![path, id],
                )
                .map_err(db_error)?
                != 1
        {
            return Err(changed());
        }
        Ok(())
    }

    pub(super) fn finish(&self, path: &str, id: &str, etag: Option<&str>) -> Result<(), String> {
        if self
            .0
            .execute(
                "UPDATE receipt SET done=1, etag=?3 WHERE path=?1 AND remote=?2 AND done=0",
                params![path, id, etag],
            )
            .map_err(db_error)?
            != 1
        {
            return Err(changed());
        }
        Ok(())
    }
}
