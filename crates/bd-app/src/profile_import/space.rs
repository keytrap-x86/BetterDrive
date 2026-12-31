//! A quota estimate from directory listings. Only the full preview resolves
//! destination names, checks exclusions and opens files to verify readability.

use std::fs;
use std::path::{Path, PathBuf};

use bd_ffi::known_folders::{self, Folder};
use bd_model::names;
use rust_i18n::t;

use super::tree::unsafe_entry;
use super::{catalog, changed, io_error, journal_error, Job, Preview};
#[cfg(windows)]
use super::{tree::Location, win_io};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SpaceCheck {
    /// Logical and upload bytes per folder for the current picker session.
    pub folders: Vec<(Folder, u64, u64)>,
    pub bytes: u64,
    pub upload: u64,
    pub cloud_free: Option<u64>,
    pub full: bool,
    /// During enumeration totals are lower bounds. Only complete folders are reusable.
    pub measuring: bool,
}

impl SpaceCheck {
    pub(crate) fn insufficient(&self) -> bool {
        self.full || self.cloud_free.is_some_and(|free| self.upload > free)
    }

    fn add(&mut self, folder: Folder, bytes: u64, upload: u64) {
        self.folders.push((folder, bytes, upload));
        self.bytes = self.bytes.saturating_add(bytes);
        self.upload = self.upload.saturating_add(upload);
    }
}

impl Preview {
    pub(crate) fn space_check(&self) -> SpaceCheck {
        let mut check = SpaceCheck {
            bytes: self.bytes,
            cloud_free: self.cloud_free,
            ..Default::default()
        };
        for item in &self.items {
            check
                .folders
                .push((item.record.folder, item.summary.bytes, item.summary.upload));
            check.upload = check.upload.saturating_add(item.summary.upload);
        }
        check
    }
}

impl Job<'_> {
    pub(crate) fn check_space(
        &self,
        selection: &[(Folder, PathBuf)],
        previous: &[(Folder, u64, u64)],
        mut progress: impl FnMut(&SpaceCheck),
    ) -> Result<SpaceCheck, String> {
        self.check_cancel()?;
        if selection.is_empty() || selection.len() > Folder::ALL.len() {
            return Err(changed());
        }
        let env = self.system.inspect_for_space()?;
        if self.engine.data_dir() != Some(env.data_dir.as_path()) {
            return Err(changed());
        }
        env.check()?;
        self.check_cancel()?;
        let (cloud_free, full) = catalog::quota(self.engine, &env)?;
        self.check_cancel()?;
        let records = known_folders::read(&env.data_dir).map_err(journal_error)?;
        let mut check = SpaceCheck {
            cloud_free,
            full,
            measuring: true,
            ..Default::default()
        };
        progress(&check);
        let mut last_update = std::time::Instant::now();
        for (folder, source) in selection {
            self.check_cancel()?;
            if check.folders.iter().any(|(id, ..)| id == folder) {
                return Err(changed());
            }
            env.require_local(*folder, source, &records)?;
            // Ticking another folder shouldn't rescan a large Documents tree.
            // Only reuse estimates while the same picker and paths are open.
            // Explicit refresh and the actual import review always start fresh.
            if let Some(&(_, bytes, upload)) = previous.iter().find(|(id, ..)| id == folder) {
                check.add(*folder, bytes, upload);
                progress(&check);
                continue;
            }
            let (mut bytes, mut upload) = (0u64, 0u64);
            let mut over = check.insufficient();
            self.measure_directory(source, 0, *folder == Folder::Documents, &mut |size, local| {
                bytes = bytes.saturating_add(size);
                if !local {
                    upload = upload.saturating_add(size);
                }
                // Surface a shortfall immediately, then keep counting for the
                // final amount. Throttle normal updates on large directories.
                let short = cloud_free.is_some_and(|free| check.upload.saturating_add(upload) > free);
                if (!over && short) || last_update.elapsed().as_millis() >= 200 {
                    let mut partial = check.clone();
                    partial.bytes = partial.bytes.saturating_add(bytes);
                    partial.upload = partial.upload.saturating_add(upload);
                    progress(&partial);
                    last_update = std::time::Instant::now();
                    over = short;
                }
            })?;
            check.add(*folder, bytes, upload);
            progress(&check);
        }
        self.check_cancel()?;
        check.measuring = false;
        Ok(check)
    }

    fn measure_directory(
        &self,
        dir: &Path,
        depth: usize,
        _documents_root: bool,
        file: &mut impl FnMut(u64, bool),
    ) -> Result<(), String> {
        self.check_cancel()?;
        // Keep each ancestor stable while descending, just like the full preview.
        #[cfg(windows)]
        let guard = win_io::hold_directory(dir, Location::Local)?;
        #[cfg(windows)]
        if depth == 0 {
            let meta = guard.metadata().map_err(|e| io_error(dir, e))?;
            win_io::check_entry(dir, &meta, Location::Local, win_io::Readiness::Contents)?;
        }
        for entry in fs::read_dir(dir).map_err(|e| io_error(dir, e))? {
            self.check_cancel()?;
            let entry = entry.map_err(|e| io_error(dir, e))?;
            let path = entry.path();
            // On Windows this uses the size and attributes in the directory listing.
            let meta = entry.metadata().map_err(|e| io_error(&path, e))?;
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt as _;
                use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
                if _documents_root
                    && meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0
                    && win_io::is_compatibility_link(&path, &meta)
                {
                    continue;
                }
                win_io::check_entry(&path, &meta, Location::Local, win_io::Readiness::Contents)?;
            }
            if depth >= 200 || meta.is_symlink() || (!meta.is_file() && !meta.is_dir()) {
                return Err(unsafe_entry(&path));
            }
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| unsafe_entry(&path))?;
            let local = names::is_local_only(name);
            if meta.is_dir() {
                if local {
                    return Err(t!("profile.excluded", path = path.display().to_string()).into_owned());
                }
                self.measure_directory(&path, depth + 1, false, file)?;
            } else {
                file(meta.len(), local);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quota_counts_only_uploads_across_the_whole_selection() {
        let mut check = SpaceCheck {
            cloud_free: Some(50),
            ..Default::default()
        };
        check.add(Folder::Desktop, 100, 30);
        check.add(Folder::Documents, 20, 20);
        assert_eq!((check.bytes, check.upload), (120, 50));
        assert!(!check.insufficient());
        check.add(Folder::Pictures, 1, 1);
        assert!(check.insufficient());
        check.cloud_free = None;
        assert!(!check.insufficient());
        check.full = true;
        assert!(check.insufficient());
    }
}
