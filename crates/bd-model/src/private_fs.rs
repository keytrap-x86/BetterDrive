//! Unix-safe private directory (`0700`) and file (`0600`) helpers.
//!
//! On Unix, newly created directories and files are restricted to the current
//! user without changing the process-wide `umask`, and existing BetterDrive
//! paths are tightened on open without touching parent directories above them.
//! On non-Unix platforms (such as Windows), these helpers fall back to standard
//! `std::fs` operations.

use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};

/// Mode for BetterDrive-owned private directories on Unix (`rwx------`).
#[cfg(unix)]
pub const PRIVATE_DIR_MODE: u32 = 0o700;

/// Mode for BetterDrive-owned private files on Unix (`rw-------`).
#[cfg(unix)]
pub const PRIVATE_FILE_MODE: u32 = 0o600;

/// Creates `path` and any missing parent directories with mode `0700` on Unix,
/// and tightens `path` itself to `0700` if it already existed.
///
/// Existing ancestor directories above `path` are never modified.
pub fn create_private_dir_all(path: &Path) -> io::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    #[cfg(unix)]
    let existed = path.exists();
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(PRIVATE_DIR_MODE);
    builder.create(path)?;
    #[cfg(unix)]
    {
        // Never tighten shared sticky directories (such as `/tmp`) or pre-existing
        // directories not owned by the current user.
        let is_sticky = existed
            && std::fs::metadata(path)
                .map(|m| m.permissions().mode() & 0o1000 != 0)
                .unwrap_or(false);
        if !is_sticky {
            match std::fs::set_permissions(path, std::fs::Permissions::from_mode(PRIVATE_DIR_MODE)) {
                Ok(()) => {}
                Err(e) if existed && e.kind() == io::ErrorKind::PermissionDenied => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// Tightens an existing file to mode `0600` on Unix. No-op on non-Unix.
pub fn tighten_file(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Tightens `path` to mode `0600` on Unix if it exists, ignoring `NotFound`.
pub fn tighten_file_if_exists(path: &Path) -> io::Result<()> {
    match tighten_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Opens `path` for reading and writing, creating it with mode `0600` on Unix
/// if missing, and tightens existing files to `0600`.
pub fn open_private(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    opts.mode(PRIVATE_FILE_MODE);
    let file = opts.open(path)?;
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    Ok(file)
}

/// Creates a brand-new file (`create_new(true)`) for reading and writing with
/// mode `0600` on Unix. Fails with `AlreadyExists` if `path` exists.
pub fn open_private_new(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    #[cfg(unix)]
    opts.mode(PRIVATE_FILE_MODE);
    opts.open(path)
}

/// Opens `path` for writing, creating with mode `0600` on Unix or truncating
/// and tightening an existing file to `0600`.
pub fn open_private_truncate(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    opts.mode(PRIVATE_FILE_MODE);
    let file = opts.open(path)?;
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    Ok(file)
}

/// Opens `path` for appending, creating it with mode `0600` on Unix if missing,
/// and tightens existing files to `0600`.
pub fn open_private_append(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    opts.mode(PRIVATE_FILE_MODE);
    let file = opts.open(path)?;
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(PRIVATE_FILE_MODE))?;
    Ok(file)
}

/// Copies `from` to `to` while ensuring `to` is created with mode `0600` on
/// Unix (never briefly world-readable and never inheriting looser permissions).
pub fn copy_private(from: &Path, to: &Path) -> io::Result<u64> {
    let mut src = File::open(from)?;
    let mut dst = open_private_truncate(to)?;
    io::copy(&mut src, &mut dst)
}

fn is_transient_win_io(e: &io::Error) -> bool {
    #[cfg(windows)]
    {
        // ERROR_ACCESS_DENIED (5) or ERROR_SHARING_VIOLATION (32)
        matches!(e.raw_os_error(), Some(5) | Some(32))
    }
    #[cfg(not(windows))]
    {
        let _ = e;
        false
    }
}

fn temp_sibling(path: &Path) -> PathBuf {
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".tmp-{}-{serial}", std::process::id()));
    PathBuf::from(os)
}

fn write_private_atomic_inner(path: &Path, bytes: &[u8], sync: bool) -> io::Result<()> {
    let tmp = temp_sibling(path);
    let write_res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(PRIVATE_FILE_MODE);
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        if sync {
            f.sync_all()?;
        }
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    for attempt in 0..5 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < 4 && is_transient_win_io(&e) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Atomically writes `bytes` to `path` via a unique sibling `.tmp` file created
/// with mode `0600` on Unix before renaming into place.
pub fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_private_atomic_inner(path, bytes, false)
}

/// Like [`write_private_atomic`], but calls `sync_all()` on the temporary file
/// before renaming it into place.
pub fn write_private_atomic_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_private_atomic_inner(path, bytes, true)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("bd-private-fs-{label}-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn create_private_dir_sets_0700_without_touching_existing_parent() {
        let parent = TempDir::new("dir");
        let target = parent.0.join("BetterDrive");
        create_private_dir_all(&target).unwrap();

        assert_eq!(mode(&parent.0), 0o755, "parent dir must not be modified");
        assert_eq!(mode(&target), 0o700);
        assert_eq!(mode(&target) & 0o077, 0);

        // Tightens an existing world-readable directory on re-open.
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(mode(&target), 0o755);
        create_private_dir_all(&target).unwrap();
        assert_eq!(mode(&target), 0o700);
        assert_eq!(mode(&parent.0), 0o755);
    }

    #[test]
    fn private_file_helpers_enforce_0600_and_tighten_existing() {
        let parent = TempDir::new("files");

        let atomic = parent.0.join("meta.json");
        write_private_atomic(&atomic, b"{\"ok\":true}").unwrap();
        assert_eq!(mode(&atomic), 0o600);

        let synced = parent.0.join("token.json");
        write_private_atomic_synced(&synced, b"secret").unwrap();
        assert_eq!(mode(&synced), 0o600);

        let existing = parent.0.join("existing.dat");
        std::fs::write(&existing, b"old").unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(mode(&existing), 0o644);
        let _f = open_private(&existing).unwrap();
        assert_eq!(mode(&existing), 0o600);

        let appended = parent.0.join("journal.jsonl");
        std::fs::write(&appended, b"line1\n").unwrap();
        std::fs::set_permissions(&appended, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut f = open_private_append(&appended).unwrap();
        writeln!(f, "line2").unwrap();
        assert_eq!(mode(&appended), 0o600);

        let staged = parent.0.join("staged.bin");
        let _new = open_private_new(&staged).unwrap();
        assert_eq!(mode(&staged), 0o600);

        let copied = parent.0.join("copied.bin");
        copy_private(&existing, &copied).unwrap();
        assert_eq!(mode(&copied), 0o600);
        assert_eq!(std::fs::read(&copied).unwrap(), b"old");

        assert_eq!(mode(&parent.0), 0o755, "parent dir must not be modified");
    }
}
