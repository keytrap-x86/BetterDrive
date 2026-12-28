//! The move covers only files compared during this import. Keep the inventory
//! outside the synced tree and out of profile-folders.json (read on every
//! protected operation). Stream one record at a time even for large profiles.
use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::io;
use std::io::{BufRead, BufReader, BufWriter, Read, Seek, Write};
use std::path::{Component, Path};

use bd_ffi::known_folders::{MoveState, Record};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempPath};

use super::{changed, io_error, journal_error};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Identity {
    pub volume: u64,
    pub object: [u8; 16],
    pub created: u64,
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Content {
    pub size: u64,
    pub modified: u64,
    /// Compare both local copies to the exact bytes seen before the switch.
    pub sha256: String,
    /// OneDrive's content checksum. Only meaningful with a clean Cloud Files
    /// identity, matching parent, item ID, name, size and local byte checks.
    pub quick_xor: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Entry {
    pub rel: std::path::PathBuf,
    pub identity: Identity,
    pub content: Option<Content>,
}

#[cfg(windows)]
pub(super) use super::win_io::{identity, modified};

#[cfg(unix)]
pub(super) fn identity(file: &File) -> io::Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok(Identity {
        volume: m.dev(),
        object: u128::from(m.ino()).to_le_bytes(),
        created: m
            .created()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |t| t.as_nanos() as u64),
    })
}

#[cfg(unix)]
pub(super) fn modified(file: &File) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    Ok((m.mtime() as u64)
        .wrapping_mul(1_000_000_000)
        .wrapping_add(m.mtime_nsec() as u64))
}

pub(super) struct Inventory(BufWriter<NamedTempFile>);

impl Inventory {
    pub fn new(dir: &Path) -> Result<Self, String> {
        let temp = tempfile::Builder::new()
            .prefix(".profile-inventory-")
            .tempfile_in(dir)
            .map_err(|e| io_error(dir, e))?;
        Ok(Self(BufWriter::new(temp)))
    }

    pub fn push(&mut self, rel: &Path, file: &File, content: Option<Content>) -> Result<(), String> {
        let identity = identity(file).map_err(journal_error)?;
        serde_json::to_writer(
            &mut self.0,
            &Entry {
                rel: rel.to_owned(),
                identity,
                content,
            },
        )
        .map_err(|e| e.to_string())?;
        self.0.write_all(b"\n").map_err(journal_error)
    }

    /// The seal binds the inventory to the original and new paths, account,
    /// drive and unique server reservation. An old file cannot authorize a
    /// new move even if all the display names match.
    pub fn save(self, data: &Path, record: &Record) -> Result<(MoveState, TempPath), String> {
        let mut file = self.0.into_inner().map_err(|e| journal_error(e.into_error()))?;
        file.as_file().sync_all().map_err(journal_error)?;
        let state = MoveState::Pending(digest(file.as_file_mut(), record)?);
        let path = state.inventory_path(data).ok_or_else(changed)?;
        file.persist_noclobber(&path).map_err(|e| journal_error(e.error))?;
        // Until the journal commits, a failure (including ENOSPC) must
        // release the space occupied by this newly created inventory.
        Ok((state, TempPath::try_from_path(path).map_err(journal_error)?))
    }
}

fn digest(file: &mut File, record: &Record) -> Result<String, String> {
    let descriptor = (
        &record.folder,
        record.account,
        &record.drive_id,
        &record.remote_id,
        &record.original,
        &record.target,
    );
    let mut sha = Sha256::new();
    sha.update(serde_json::to_vec(&descriptor).map_err(|e| e.to_string())?);
    sha.update(b"\n");
    file.rewind().map_err(journal_error)?;
    let mut buf = vec![0; 128 * 1024];
    loop {
        let count = file.read(&mut buf).map_err(journal_error)?;
        if count == 0 {
            break;
        }
        sha.update(&buf[..count]);
    }
    file.rewind().map_err(journal_error)?;
    Ok(format!("{:x}", sha.finalize()))
}

pub(super) struct Reader(BufReader<File>);

fn open_file(dir: &Path, record: &Record) -> Result<Option<File>, String> {
    let path = record.movement.inventory_path(dir).ok_or_else(changed)?;
    let mut opt = OpenOptions::new();
    opt.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ,
        };
        opt.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
    }
    let file = match opt.open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_error(&path, e)),
    };
    if record.movement.progressive() {
        // A second process may read the shared journal, but it cannot
        // concurrently upload or retire entries from this inventory.
        file.try_lock().map_err(|e| journal_error(e.into()))?;
    }
    Ok(Some(file))
}

/// Stopping is still possible if metadata is missing or damaged. A different
/// process must finish its current pass before the receipt file can be retired.
pub(super) fn lock_to_forget(dir: &Path, record: &Record) -> Result<Option<File>, String> {
    if record.movement.progressive() {
        return open_file(dir, record);
    }
    Ok(None)
}

impl Reader {
    pub fn open(dir: &Path, record: &Record) -> Result<Self, String> {
        let mut file = open_file(dir, record)?.ok_or_else(changed)?;
        if !file.metadata().map_err(journal_error)?.is_file()
            || record.movement.seal() != Some(digest(&mut file, record)?.as_str())
        {
            return Err(changed());
        }
        Ok(Self(BufReader::new(file)))
    }

    pub fn rewind(&mut self) -> Result<(), String> {
        self.0.rewind().map_err(journal_error)
    }

    pub fn next(&mut self) -> Result<Option<Entry>, String> {
        let mut line = Vec::new();
        if self
            .0
            .by_ref()
            .take(16384)
            .read_until(b'\n', &mut line)
            .map_err(journal_error)?
            == 0
        {
            return Ok(None);
        }
        if line.last() != Some(&b'\n') {
            return Err(changed());
        }
        let entry: Entry = serde_json::from_slice(&line).map_err(|_| changed())?;
        if entry.rel.components().any(|p| {
            !matches!(p, Component::Normal(s) if s.to_str().is_some_and(|s|
                bd_model::names::is_safe_filename(s) && bd_model::names::check_name(s).is_none() && !bd_model::names::is_local_only(s)))
        }) || (entry.rel.as_os_str().is_empty() && entry.content.is_some()) {
            return Err(changed());
        }
        Ok(Some(entry))
    }
}
