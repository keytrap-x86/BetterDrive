//! Removal is intentionally separate from copying. No operations on the old
//! tree until all tracked items have live remote confirmation. No discovery
//! of new deletion candidates during cleanup, including after a crash.
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use bd_ffi::known_folders::online::Remote;
use bd_ffi::prefs::Prefs;
use rust_i18n::t;
use sha2::{Digest, Sha256};

use super::confirmation::{self, check_mark, waiting};
use super::inventory::{self, Entry, Reader};
use super::tree::{self, Location};
use super::{changed, exists, io_error, journal_error, Job, Journal, MoveState, Original, Record};

pub(super) fn child(root: &Path, rel: &Path) -> PathBuf {
    if rel.as_os_str().is_empty() {
        root.to_owned()
    } else {
        root.join(rel)
    }
}

pub(super) fn hold(path: &Path, location: Location) -> Result<File, String> {
    #[cfg(windows)]
    {
        super::win_io::hold_directory(path, location)
    }
    #[cfg(not(windows))]
    {
        tree::check_location(path, location)?;
        File::open(path).map_err(|e| io_error(path, e))
    }
}

pub(super) fn removable(path: &Path, entry: &Entry) -> Result<Option<File>, String> {
    if !exists(path)? {
        return Ok(None);
    }
    let metadata = path.symlink_metadata().map_err(|e| io_error(path, e))?;
    if metadata.is_symlink()
        || metadata.is_dir() != entry.content.is_none()
        || (!metadata.is_file() && !metadata.is_dir())
    {
        return Ok(None);
    }
    #[cfg(windows)]
    let file = super::win_io::open_original(path);
    #[cfg(not(windows))]
    let file = File::open(path);
    let file = file.map_err(|e| io_error(path, e))?;
    let actual = file.metadata().map_err(|e| io_error(path, e))?;
    #[cfg(windows)]
    super::win_io::check_entry(path, &actual, Location::Local, super::win_io::Readiness::Metadata)?;
    if inventory::identity(&file).map_err(|e| io_error(path, e))? != entry.identity {
        return Ok(None);
    }
    if let Some(content) = &entry.content {
        if !actual.is_file()
            || actual.len() != content.size
            || inventory::modified(&file).map_err(|e| io_error(path, e))? != content.modified
        {
            return Ok(None);
        }
    } else if !actual.is_dir() {
        return Ok(None);
    }
    Ok(Some(file))
}

pub(super) fn dispose(file: File, source: &Path, target: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        if !super::win_io::streams_safe(source, target) {
            return Ok(());
        }
        super::win_io::dispose(file).map_err(|e| io_error(source, e))
    }
    // Only the test fixture has a non-Windows host capable of a move.
    #[cfg(all(not(windows), test))]
    {
        let _ = target;
        if file.metadata().map_err(|e| io_error(source, e))?.is_dir() {
            fs::remove_dir(source)
        } else {
            fs::remove_file(source)
        }
        .map_err(|e| io_error(source, e))
    }
    #[cfg(all(not(windows), not(test)))]
    {
        let _ = (file, source, target);
        Err(changed())
    }
}

struct FolderGuard {
    entry: Entry,
    source: Option<File>,
    _target: File,
    mark: (String, String),
}

struct Removal<'a, 'b> {
    job: &'a Job<'b>,
    record: &'a Record,
    folders: Vec<FolderGuard>,
    buffers: (Vec<u8>, Vec<u8>),
    prefs: &'a Prefs,
    watch: &'a tree::Guard,
    checked: std::time::Instant,
}

impl Removal<'_, '_> {
    /// Hold the shared journal lock only over the final decision and the
    /// handle disposition. Comparing a large file must not block a pause or
    /// restore. Any such action revokes permission for the next deletion.
    fn commit(&mut self, file: File, source: &Path, target: &Path, mark: &(String, String)) -> Result<(), String> {
        self.job.check_cancel()?;
        let dir = self.job.engine.data_dir().ok_or_else(changed)?;
        let journal = Journal::open(dir).map_err(journal_error)?;
        if !journal.records().contains(self.record) {
            return Err(changed());
        }
        let current = if self.checked.elapsed() >= std::time::Duration::from_secs(2) {
            let current = ready(self.job, self.record, dir, &journal)?;
            self.checked = std::time::Instant::now();
            current
        } else {
            Prefs::load_checked(dir).map_err(journal_error)?
        };
        if current != *self.prefs
            || !self
                .job
                .system
                .still_redirected(self.record.folder, &self.record.target)
        {
            return Err(changed());
        }
        check_mark(self.job, target, mark)?;
        self.watch.unchanged()?;
        self.job.check_cancel()?;
        dispose(file, source, target)
    }

    /// A missing, replaced or moved directory invalidates all its descendants.
    /// Keep the validated parent handles open until the end of the subtree.
    fn enter(&mut self, entry: Entry, mark: (String, String)) -> Result<(), String> {
        let original = child(&self.record.original, &entry.rel);
        let target = child(&self.record.target, &entry.rel);
        let target_dir = hold(&target, Location::BetterDrive)?;
        check_mark(self.job, &target, &mark)?;
        let mut source = None;
        if self.folders.last().is_none_or(|d| d.source.is_some()) && exists(&original)? {
            let metadata = original.symlink_metadata().map_err(|e| io_error(&original, e))?;
            if !metadata.is_symlink() && metadata.is_dir() {
                let dir = hold(&original, Location::Local)?;
                if inventory::identity(&dir).map_err(|e| io_error(&original, e))? == entry.identity {
                    source = Some(dir);
                }
            }
        }
        self.folders.push(FolderGuard {
            entry,
            source,
            _target: target_dir,
            mark,
        });
        Ok(())
    }

    fn leave(&mut self) -> Result<(), String> {
        let folder = self.folders.pop().ok_or_else(changed)?;
        let Some(directory) = folder.source else { return Ok(()) };
        let original = child(&self.record.original, &folder.entry.rel);
        // Added, local-only or changed files remain at the old location.
        // Never traverse them for deletion and never recursively remove a tree.
        if fs::read_dir(&original)
            .map_err(|e| io_error(&original, e))?
            .next()
            .is_some()
        {
            return Ok(());
        }
        drop(directory);
        let target = child(&self.record.target, &folder.entry.rel);
        if let Some(file) = removable(&original, &folder.entry)? {
            self.commit(file, &original, &target, &folder.mark)?;
        }
        Ok(())
    }

    fn file(&mut self, entry: Entry, mark: (String, String)) -> Result<(), String> {
        if self.folders.last().is_none_or(|d| d.source.is_none()) {
            return Ok(());
        }
        let source = self.record.original.join(&entry.rel);
        let target = self.record.target.join(&entry.rel);
        let Some(mut original) = removable(&source, &entry)? else {
            return Ok(());
        };
        let spec = entry.content.as_ref().ok_or_else(changed)?;
        let mut copy = tree::readable(&target, Location::BetterDrive)?;
        if copy.metadata().map_err(|e| io_error(&target, e))?.len() != spec.size {
            return Err(waiting(&target));
        }
        check_mark(self.job, &target, &mark)?;
        // Both handles deny writes and renames. Never trust a size, timestamp,
        // checksum from the server, or file ID on its own.
        let mut digest = Sha256::new();
        let mut left = spec.size;
        let mut same_bytes = true;
        let (a, b) = &mut self.buffers;
        while left > 0 {
            self.job.check_cancel()?;
            let n = left.min(a.len() as u64) as usize;
            original.read_exact(&mut a[..n]).map_err(|e| io_error(&source, e))?;
            copy.read_exact(&mut b[..n]).map_err(|e| io_error(&target, e))?;
            same_bytes &= a[..n] == b[..n];
            digest.update(&b[..n]);
            left -= n as u64;
        }
        if format!("{:x}", digest.finalize()) != spec.sha256 {
            return Err(waiting(&target));
        }
        if same_bytes && inventory::modified(&original).map_err(|e| io_error(&source, e))? == spec.modified {
            self.commit(original, &source, &target, &mark)?;
        }
        Ok(())
    }

    fn run(&mut self, reader: &mut Reader, marks: Vec<(String, String)>) -> Result<(), String> {
        for mark in marks {
            self.job.check_cancel()?;
            let entry = reader.next()?.ok_or_else(changed)?;
            if let Some(parent) = entry.rel.parent() {
                while self.folders.last().is_some_and(|d| d.entry.rel != parent) {
                    self.leave()?;
                }
                if self.folders.is_empty() {
                    return Err(changed());
                }
            }
            if entry.content.is_some() {
                self.file(entry, mark)?;
            } else {
                self.enter(entry, mark)?;
            }
        }
        while !self.folders.is_empty() {
            self.leave()?;
        }
        Ok(())
    }
}

fn ready(job: &Job<'_>, record: &Record, dir: &Path, journal: &Journal) -> Result<Prefs, String> {
    job.check_cancel()?;
    let env = job.system.inspect()?;
    env.check()?;
    if env.data_dir != dir || !record.movement.pending() {
        return Err(changed());
    }
    env.require_imported(record, journal, Original::MayRecreate)?;
    let prefs = Prefs::load_checked(dir).map_err(journal_error)?;
    if prefs.paused {
        return Err(t!("profile.paused").into_owned());
    }
    Ok(prefs)
}

impl Job<'_> {
    pub(super) fn finish_move(&self, record: &Record, remote: &dyn Remote) -> Result<Record, String> {
        let dir = self.engine.data_dir().ok_or_else(changed)?;
        let prefs = ready(self, record, dir, &Journal::open(dir).map_err(journal_error)?)?;
        let mut reader = Reader::open(dir, record)?;
        // Do not block a restore, pause, or account-level actions on network I/O.
        let verified = confirmation::verify(self, record, remote, &mut reader, &prefs)?;
        let mut journal = Journal::open(dir).map_err(journal_error)?;
        if prefs != ready(self, record, dir, &journal)? {
            return Err(changed());
        }
        let _parent = hold(record.original.parent().ok_or_else(changed)?, Location::Local)?;
        verified.watch.unchanged()?;
        self.check_cancel()?;
        let removing = match &record.movement {
            MoveState::Pending(seal) => journal
                .transition(record, MoveState::Removing(seal.clone()))
                .map_err(journal_error)?,
            MoveState::Removing(_) => record.clone(),
            _ => return Err(changed()),
        };
        drop(journal);
        Removal {
            job: self,
            record: &removing,
            folders: Vec::new(),
            buffers: (vec![0; 256 * 1024], vec![0; 256 * 1024]),
            prefs: &prefs,
            watch: &verified.watch,
            checked: std::time::Instant::now(),
        }
        .run(&mut reader, verified.marks)?;
        drop(reader);
        let mut journal = Journal::open(dir).map_err(journal_error)?;
        ready(self, &removing, dir, &journal)?;
        let leftovers = exists(&record.original)?;
        journal
            .transition(&removing, MoveState::Complete { leftovers })
            .map_err(journal_error)
    }
}
