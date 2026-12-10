//! OS and filesystem helpers for the sync engine.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use bd_model::names;

/// Prefix of the engine's temporary files, ignored by the scan.
pub(crate) const TMP_PREFIX: &str = ".~bd-";

pub(crate) struct Stat {
    pub(crate) is_folder: bool,
    pub(crate) is_regular_or_dir: bool,
    pub(crate) size: u64,
    pub(crate) mtime_ns: i64,
    pub(crate) file_id: u64,
}

/// Removes a temporary download file on drop unless disarmed after commit.
pub(crate) struct TempGuard(Option<PathBuf>);

impl TempGuard {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    pub(crate) fn path(&self) -> &Path {
        self.0.as_deref().expect("temp path active")
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Stable identifier of the file on its volume: it survives renames and
/// moves, which lets us recognise them. 0 if unknown.
#[cfg(unix)]
pub(crate) fn file_id(_: &Path, m: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(m)
}

/// On Windows: the NTFS file index. The item has to be opened (without
/// reading its content, so without recalling an “online-only” file).
#[cfg(windows)]
pub(crate) fn file_id(path: &Path, _: &std::fs::Metadata) -> u64 {
    winapi_util::Handle::from_path_any(path)
        .and_then(|h| winapi_util::file::information(&h))
        .map(|info| info.file_index())
        .unwrap_or(0)
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn file_id(_: &Path, _: &std::fs::Metadata) -> u64 {
    0
}

pub(crate) fn stat(path: &Path) -> std::io::Result<Stat> {
    let m = std::fs::symlink_metadata(path)?;
    let ft = m.file_type();
    let mtime_ns = m
        .modified()
        .ok()
        .map(|t| match t.duration_since(UNIX_EPOCH) {
            Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
            Err(e) => -(i64::try_from(e.duration().as_nanos()).unwrap_or(i64::MAX)),
        })
        .unwrap_or(0);
    Ok(Stat {
        is_folder: ft.is_dir(),
        is_regular_or_dir: !ft.is_symlink() && (ft.is_dir() || ft.is_file()),
        size: if ft.is_dir() { 0 } else { m.len() },
        mtime_ns,
        file_id: file_id(path, &m),
    })
}

/// Removes `dir`, first clearing any OS-ignored junk files (such as `.DS_Store`
/// or `Thumbs.db`) that would otherwise keep a remotely deleted folder stuck forever.
pub(crate) fn remove_dir_ignoring_junk(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(orig) => {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return Err(orig);
            };
            let mut junk = Vec::new();
            for entry in entries {
                let Ok(entry) = entry else { return Err(orig) };
                let Ok(name) = entry.file_name().into_string() else {
                    return Err(orig);
                };
                if names::is_ignored(&name) || name.starts_with(TMP_PREFIX) {
                    junk.push(entry.path());
                } else {
                    return Err(orig);
                }
            }
            for p in junk {
                let _ = std::fs::remove_file(p);
            }
            match std::fs::remove_dir(dir) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
    }
}

/// Checks whether the parent directory listing contains an entry with the exact
/// filename of `path`. Distinguishes real hard links from case-only renames on
/// case-insensitive filesystems (APFS, NTFS) where `stat(old_name)` still succeeds.
pub(crate) fn exact_entry_exists(path: &Path) -> bool {
    let (Some(parent), Some(wanted)) = (path.parent(), path.file_name()) else {
        return false;
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return false;
    };
    entries.flatten().any(|entry| entry.file_name() == wanted)
}

/// Temporary file path beside `dest` for staging downloads.
pub(crate) fn tmp_beside(dest: &Path, id: &str) -> PathBuf {
    let safe: String = id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    dest.with_file_name(format!("{TMP_PREFIX}{safe}"))
}

/// Path relative to `root`, formatted with `/` separators for user messages.
pub(crate) fn rel_path(root: &Path, path: &Path) -> String {
    let rel = path.strip_prefix(root).unwrap_or(path);
    if rel.as_os_str().is_empty() {
        ".".into()
    } else {
        rel.to_string_lossy().replace('\\', "/")
    }
}

#[cfg(test)]
mod tests {
    use super::exact_entry_exists;

    #[test]
    fn exact_entry_exists_distinguishes_case_only_renames() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("Report.txt");
        std::fs::write(&file, b"hello").unwrap();
        assert!(exact_entry_exists(&file));
        assert!(!exact_entry_exists(&dir.path().join("report.txt")));
        assert!(!exact_entry_exists(&dir.path().join("missing.txt")));
    }
}
