//! Keep partial trees out of the sync root. Work in a fresh sibling on the
//! destination volume, compare bytes and re-enumerate the source, then publish
//! with a single no-replace rename. In progressive mode only the sealed
//! inventory is staged. Neither path removes originals here.
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use bd_ffi::known_folders::Folder;
use bd_ffi::prefs::Prefs;
use bd_model::names;
use rust_i18n::t;
use sha2::{Digest, Sha256};
use tempfile::{NamedTempFile, TempDir};
use unicode_normalization::UnicodeNormalization as _;

use super::inventory::{self, Content, Inventory};
#[cfg(windows)]
use super::win_io::{self, Readiness};
use super::{changed, exists, io_error, journal_error, Job};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Location {
    Local,
    BetterDrive,
}

impl Location {
    fn source(rules: Rules<'_>) -> Self {
        match rules {
            Some(_) => Self::Local,
            None => Self::BetterDrive,
        }
    }
}

const MAX_FILE_BYTES: u64 = 250 * 1024 * 1024 * 1024;
const STAGE_PREFIX: &str = ".betterdrive-import-";
const RECEIPT_PREFIX: &str = ".profile-copy-";

/// Keep the path on disk during the copy, including when the staging volume
/// differs from LocalAppData. Normal drops remove this receipt. On a hard
/// crash offer to reveal the incomplete directory, never delete it blindly.
fn receipt(data_dir: &Path, stage: &Path) -> Result<NamedTempFile, String> {
    let mut file = tempfile::Builder::new()
        .prefix(RECEIPT_PREFIX)
        .suffix(".json")
        .tempfile_in(data_dir)
        .map_err(|e| io_error(data_dir, e))?;
    serde_json::to_writer(file.as_file_mut(), stage).map_err(|e| e.to_string())?;
    file.as_file().sync_all().map_err(|e| io_error(file.path(), e))?;
    Ok(file)
}

pub(super) fn incomplete_copies(env: &super::Environment, records: &[super::Record]) -> Result<Vec<PathBuf>, String> {
    let mut found = Vec::new();
    for entry in fs::read_dir(&env.data_dir).map_err(|e| io_error(&env.data_dir, e))? {
        let entry = entry.map_err(|e| io_error(&env.data_dir, e))?;
        if !entry.file_name().to_string_lossy().starts_with(RECEIPT_PREFIX)
            || !entry.file_type().is_ok_and(|t| t.is_file())
        {
            continue;
        }
        let Ok(file) = File::open(entry.path()) else { continue };
        let Ok(path) = serde_json::from_reader::<_, PathBuf>(file.take(128 * 1024)) else {
            continue;
        };
        let Some(parent) = path.parent() else { continue };
        let expected = parent == env.data_dir
            || Some(parent) == env.root.parent()
            || records
                .iter()
                .any(|r| r.belongs_to(&env.data_dir) && r.original.parent() == Some(parent));
        let in_use = env
            .folders
            .iter()
            .filter_map(|f| f.path.as_ref())
            .chain(&env.other_roots)
            .chain(std::iter::once(&env.root))
            .any(|location| super::overlaps(location, &path));
        if expected
            && !in_use
            && path
                .file_name()
                .is_some_and(|s| s.to_string_lossy().starts_with(STAGE_PREFIX))
            && check_location(&path, Location::Local).is_ok()
        {
            found.push(path);
        }
    }
    if !found.is_empty() {
        // Never invite a second instance to inspect a copy still in use.
        let _guard = super::Journal::open(&env.data_dir).map_err(super::journal_error)?;
    }
    Ok(found)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Summary {
    pub files: u64,
    pub bytes: u64,
    /// Includes folders. Even an online-only file needs a directory entry,
    /// a manifest record and a receipt for restart.
    pub entries: u64,
    pub path_bytes: u64,
    pub upload: u64,
    pub local_only: u64,
    pub system_links: u64,
    // Changes to names, structure, sizes and modification times invalidate
    // consent. File contents are compared byte-for-byte before publication.
    manifest: [u8; 32],
}

pub(super) fn unsafe_entry(path: &Path) -> String {
    t!("profile.unsafe_entry", path = path.display().to_string()).into_owned()
}

pub(super) fn check_location(path: &Path, location: Location) -> Result<(), String> {
    #[cfg(windows)]
    win_io::fixed_disk(path)?;
    // Check ancestors from the outside in, before following any of them.
    for ancestor in path.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let meta = ancestor.symlink_metadata().map_err(|e| io_error(ancestor, e))?;
        if !meta.is_dir() || meta.is_symlink() {
            return Err(unsafe_entry(ancestor));
        }
        #[cfg(windows)]
        win_io::check_entry(ancestor, &meta, location, Readiness::Metadata)?;
        #[cfg(not(windows))]
        let _ = location;
    }
    #[cfg(windows)]
    win_io::verify_resolved(path)?;
    Ok(())
}

pub(super) fn move_new(source: &Path, target: &Path) -> Result<(), String> {
    if exists(target)? {
        return Err(changed());
    }
    #[cfg(windows)]
    let result = win_io::move_new(source, target);
    #[cfg(not(windows))]
    let result = fs::rename(source, target);
    result.map_err(|e| io_error(target, e))
}

/// Keep the root from being replaced, and keep watching while we make the
/// last account and shell checks. Releasing this after the byte comparison
/// alone would leave a window for edits during a slow network call.
pub(super) struct Guard {
    #[cfg(windows)]
    watch: win_io::ChangeWatch,
    #[cfg(windows)]
    _directory: File,
}

impl Guard {
    pub(super) fn start(path: &Path, location: Location) -> Result<Self, String> {
        check_location(path, location)?;
        #[cfg(windows)]
        let directory = win_io::hold_directory(path, location)?;
        Ok(Self {
            #[cfg(windows)]
            watch: win_io::ChangeWatch::start(path)?,
            #[cfg(windows)]
            _directory: directory,
        })
    }

    pub(super) fn unchanged(&self) -> Result<(), String> {
        #[cfg(windows)]
        self.watch.unchanged()?;
        Ok(())
    }
}

pub(super) struct Stage {
    // Drop the watches before TempDir cleans up a failed operation.
    source_watch: Guard,
    #[cfg(windows)]
    stage_watch: win_io::ChangeWatch,
    #[cfg(windows)]
    stage_handle: File,
    temp: TempDir,
    _receipt: NamedTempFile,
    pub inventory: Option<Inventory>,
}

impl Stage {
    pub(super) fn unchanged(&self) -> Result<(), String> {
        self.source_watch.unchanged()?;
        #[cfg(windows)]
        self.stage_watch.unchanged()?;
        check_location(self.temp.path(), Location::Local)
    }
}

pub(super) fn publish(stage: Stage, target: &Path) -> Result<Guard, String> {
    stage.unchanged()?;
    #[cfg(windows)]
    drop((stage.stage_watch, stage.stage_handle));
    let temp = stage.temp;
    move_new(temp.path(), target)?;
    // Do not let TempDir clean up a path which no longer belongs to us.
    drop(temp.keep());
    Ok(stage.source_watch)
}

pub(super) fn archive_original(original: &Path) -> Result<Option<PathBuf>, String> {
    if !exists(original)? {
        return Ok(None);
    }
    check_location(original, Location::Local)?;
    let name = original.file_name().and_then(|n| n.to_str()).ok_or_else(changed)?;
    for n in 1..=1000 {
        let suffix = if n == 1 { String::new() } else { format!(" {n}") };
        let archive = original.with_file_name(format!("{name} (BetterDrive backup{suffix})"));
        if !exists(&archive)? {
            move_new(original, &archive)?;
            return Ok(Some(archive));
        }
    }
    Err(t!("profile.no_name").into_owned())
}

pub(super) fn readable(path: &Path, location: Location) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        // Refuse files currently being written, renamed or deleted.
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ};
        options.share_mode(FILE_SHARE_READ);
        if location == Location::Local {
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
    }
    let file = options.open(path).map_err(|e| io_error(path, e))?;
    let meta = file.metadata().map_err(|e| io_error(path, e))?;
    if !meta.is_file() {
        return Err(unsafe_entry(path));
    }
    #[cfg(windows)]
    win_io::check_entry(path, &meta, location, Readiness::Contents)?;
    #[cfg(not(windows))]
    let _ = location;
    Ok(file)
}

enum Pass<'a> {
    Inspect,
    Snapshot,
    Copy(&'a Path),
    Verify(&'a Path, Location),
}

type Rules<'a> = Option<(Folder, &'a Path, &'a Prefs)>;

pub(super) fn inspect_tree(job: &Job<'_>, source: &Path, rules: Rules<'_>) -> Result<Summary, String> {
    walk(job, source, rules, Pass::Inspect, None)
}

/// Progressive mode records the bytes the user approved without staging a
/// second file. An upload must read that same object and match these hashes.
pub(super) fn snapshot(
    job: &Job<'_>,
    source: &Path,
    rules: Rules<'_>,
    expected: &Summary,
) -> Result<(Inventory, Guard), String> {
    let guard = Guard::start(source, Location::Local)?;
    let mut inventory = Inventory::new(job.engine.data_dir().ok_or_else(changed)?)?;
    job.progress.set_totals(expected.files, expected.bytes);
    if walk(job, source, rules, Pass::Snapshot, Some(&mut inventory))? != *expected {
        return Err(changed());
    }
    guard.unchanged()?;
    Ok((inventory, guard))
}

pub(super) fn fingerprint(
    job: &Job<'_>,
    path: &Path,
    mut file: &File,
    size: u64,
    mut progress: impl FnMut(u64),
) -> Result<Content, String> {
    let modified = inventory::modified(file).map_err(journal_error)?;
    let (mut sha, mut quick) = (Sha256::new(), bd_hash::QuickXor::new());
    let mut buffer = vec![0; size.min(256 * 1024) as usize];
    let mut offset = 0;
    while offset < size {
        job.check_cancel()?;
        let n = (size - offset).min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..n]).map_err(|e| io_error(path, e))?;
        sha.update(&buffer[..n]);
        quick.update(&buffer[..n]);
        offset += n as u64;
        progress(offset);
    }
    if file.metadata().map_err(journal_error)?.len() != size
        || inventory::modified(file).map_err(journal_error)? != modified
    {
        return Err(changed());
    }
    Ok(Content {
        size,
        modified,
        sha256: format!("{:x}", sha.finalize()),
        quick_xor: quick.finalize_base64(),
    })
}

pub(super) fn stage_tree(
    job: &Job<'_>,
    source: &Path,
    parent: &Path,
    rules: Rules<'_>,
    expected: &Summary,
) -> Result<Stage, String> {
    job.check_cancel()?;
    let source_watch = Guard::start(source, Location::source(rules))?;
    check_location(parent, Location::Local)?;
    let stage = tempfile::Builder::new()
        .prefix(STAGE_PREFIX)
        .tempdir_in(parent)
        .map_err(|e| io_error(parent, e))?;
    #[cfg(windows)]
    let stage_handle =
        bd_cloudfiles::protect_profile_staging_dir(stage.path()).map_err(|e| io_error(stage.path(), e))?;
    let tracker = receipt(job.engine.data_dir().ok_or_else(changed)?, stage.path())?;
    job.progress
        .set_totals(expected.files.saturating_mul(2), expected.bytes.saturating_mul(2));
    if walk(job, source, rules, Pass::Copy(stage.path()), None)? != *expected {
        return Err(changed());
    }
    #[cfg(windows)]
    let stage_watch = win_io::ChangeWatch::start(stage.path())?;
    let mut inventory = if rules.is_some() {
        Some(Inventory::new(job.engine.data_dir().ok_or_else(changed)?)?)
    } else {
        None
    };
    if walk(
        job,
        source,
        rules,
        Pass::Verify(stage.path(), Location::Local),
        inventory.as_mut(),
    )? != *expected
    {
        return Err(changed());
    }
    let result = Stage {
        source_watch,
        #[cfg(windows)]
        stage_watch,
        #[cfg(windows)]
        stage_handle,
        temp: stage,
        _receipt: tracker,
        inventory,
    };
    result.unchanged()?;
    Ok(result)
}

/// Resume only the shell switch after a crash. Both scans are read-only,
/// and extra files on either side prevent a silent switch to a different tree.
pub(super) fn verify_published(
    job: &Job<'_>,
    record: &super::Record,
    prefs: &Prefs,
    inventory: Option<&mut Inventory>,
) -> Result<[Guard; 2], String> {
    let source = &record.original;
    let target = &record.target;
    let rules = Some((record.folder, target.as_path(), prefs));
    let watches = [
        Guard::start(source, Location::Local)?,
        Guard::start(target, Location::BetterDrive)?,
    ];
    let expected = inspect_tree(job, source, rules)?;
    let actual = inspect_tree(job, target, None)?;
    if expected.files != actual.files || expected.bytes != actual.bytes {
        return Err(changed());
    }
    job.progress
        .set_totals(expected.files.saturating_mul(2), expected.bytes.saturating_mul(2));
    if walk(
        job,
        source,
        rules,
        Pass::Verify(target, Location::BetterDrive),
        inventory,
    )? != expected
    {
        return Err(changed());
    }
    Ok(watches)
}

struct Walker<'a, 'b> {
    job: &'a Job<'b>,
    source: &'a Path,
    rules: Rules<'a>,
    pass: Pass<'a>,
    inventory: Option<&'a mut Inventory>,
    summary: Summary,
    manifest: Sha256,
    base: (u64, u64),
}

fn walk(
    job: &Job<'_>,
    source: &Path,
    rules: Rules<'_>,
    pass: Pass<'_>,
    inventory: Option<&mut Inventory>,
) -> Result<Summary, String> {
    let base = if matches!(pass, Pass::Verify(..)) {
        let progress = job.progress.snapshot();
        (progress.total_files / 2, progress.total_bytes / 2)
    } else {
        if matches!(pass, Pass::Inspect) {
            job.progress.set_totals(0, 0);
        }
        (0, 0)
    };
    let mut walker = Walker {
        job,
        source,
        rules,
        pass,
        inventory,
        summary: Summary::default(),
        manifest: Sha256::new(),
        base,
    };
    check_location(source, Location::source(rules))?;
    walker.entry(Path::new(""), 0)?;
    walker.summary.manifest = walker.manifest.finalize().into();
    Ok(walker.summary)
}

impl Walker<'_, '_> {
    fn entry(&mut self, rel: &Path, depth: usize) -> Result<(), String> {
        self.job.check_cancel()?;
        let path = if depth == 0 {
            self.source.to_owned()
        } else {
            self.source.join(rel)
        };
        let meta = path.symlink_metadata().map_err(|e| io_error(&path, e))?;
        #[cfg(windows)]
        {
            if depth == 1
                && matches!(self.rules, Some((Folder::Documents, ..)))
                && win_io::is_compatibility_link(&path, &meta)
            {
                self.summary.system_links += 1;
                return Ok(());
            }
            win_io::check_entry(&path, &meta, Location::source(self.rules), Readiness::Contents)?;
        }
        if meta.is_symlink() || (!meta.is_dir() && !meta.is_file()) || depth > 200 {
            return Err(unsafe_entry(&path));
        }
        let relative = rel.to_str().ok_or_else(|| unsafe_entry(&path))?;
        self.summary.entries = self.summary.entries.saturating_add(1);
        self.summary.path_bytes = self.summary.path_bytes.saturating_add(relative.len() as u64);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| unsafe_entry(&path))?;
        self.manifest.update((relative.len() as u64).to_le_bytes());
        self.manifest.update(relative.as_bytes());
        self.manifest.update([u8::from(meta.is_dir())]);
        let modified = meta.modified().map_err(|e| io_error(&path, e))?;
        let timestamp = match modified.duration_since(std::time::UNIX_EPOCH) {
            Ok(delta) => delta.as_nanos() as i128,
            Err(before) => -(before.duration().as_nanos() as i128),
        };
        self.manifest.update(timestamp.to_le_bytes());
        if meta.is_file() {
            self.manifest.update(meta.len().to_le_bytes());
        }
        let local = self.validate_name(&path, relative, name, &meta)?;
        if meta.is_dir() {
            self.directory(&path, rel, depth)?;
            if path
                .symlink_metadata()
                .and_then(|m| m.modified())
                .map_err(|e| io_error(&path, e))?
                != modified
            {
                return Err(changed());
            }
            return Ok(());
        }
        self.file(&path, rel, name, meta.len())?;
        self.summary.files += 1;
        self.summary.bytes = self.summary.bytes.saturating_add(meta.len());
        if local {
            self.summary.local_only += 1;
        } else {
            self.summary.upload = self.summary.upload.saturating_add(meta.len());
        }
        self.progress(name, 0);
        Ok(())
    }

    fn validate_name(&self, path: &Path, relative: &str, name: &str, meta: &Metadata) -> Result<bool, String> {
        let Some((_, target, prefs)) = self.rules else {
            return Ok(false);
        };
        if relative.is_empty() {
            return Ok(false);
        }
        let top = target.file_name().and_then(|n| n.to_str()).ok_or_else(changed)?;
        let rel = format!("{top}/{}", relative.replace('\\', "/"));
        let display = path.display().to_string();
        if names::check_name(name).is_some()
            || names::check_path(&[&rel]).is_some()
            || (meta.is_file() && meta.len() > MAX_FILE_BYTES)
        {
            return Err(t!("profile.invalid_name", path = display).into_owned());
        }
        if prefs.excludes_path(&rel)
            || (!unicode_normalization::is_nfc(&rel) && prefs.excludes_path(&rel.nfc().collect::<String>()))
            || (meta.is_dir() && names::is_local_only(name))
        {
            return Err(t!("profile.excluded", path = display).into_owned());
        }
        Ok(names::is_local_only(name))
    }

    fn directory(&mut self, path: &Path, rel: &Path, depth: usize) -> Result<(), String> {
        #[cfg(windows)]
        let _dir = win_io::hold_directory(path, Location::source(self.rules))?;
        if let Some(inventory) = &mut self.inventory {
            #[cfg(unix)]
            let _dir = File::open(path).map_err(|e| io_error(path, e))?;
            inventory.push(rel, &_dir, None)?;
        }
        if let Pass::Copy(stage) = self.pass {
            if depth != 0 {
                let to = stage.join(rel);
                fs::create_dir(&to).map_err(|e| io_error(&to, e))?;
            }
        }
        // Sorting one directory at a time gives deterministic manifests without
        // retaining an entire user profile in memory.
        let mut names = fs::read_dir(path)
            .map_err(|e| io_error(path, e))?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| io_error(path, e))?;
        let key = |name: &std::ffi::OsString| {
            name.to_string_lossy()
                .nfc()
                .flat_map(char::to_lowercase)
                .collect::<String>()
        };
        names.sort_by_cached_key(&key);
        let expected_count = names.len() as u64;
        let skipped = self.summary.system_links;
        let target = match self.pass {
            Pass::Inspect | Pass::Snapshot => None,
            Pass::Copy(dir) | Pass::Verify(dir, _) => Some(if depth == 0 { dir.to_owned() } else { dir.join(rel) }),
        };
        #[cfg(windows)]
        let _target_dir = target
            .as_deref()
            .map(|dir| {
                win_io::hold_directory(
                    dir,
                    match self.pass {
                        Pass::Verify(_, location) => location,
                        _ => Location::Local,
                    },
                )
            })
            .transpose()?;
        let mut previous = None;
        for name in names {
            let key = key(&name);
            if previous.as_ref() == Some(&key) {
                return Err(t!("profile.collision", path = path.join(name).display().to_string()).into_owned());
            }
            previous = Some(key);
            self.entry(&rel.join(name), depth + 1)?;
        }
        if let Some(target) = target {
            #[cfg(windows)]
            if matches!(self.pass, Pass::Copy(_)) {
                win_io::copy_directory_attributes(path, &target)?;
            }
            if matches!(self.pass, Pass::Verify(..)) {
                let actual = fs::read_dir(&target)
                    .map_err(|e| io_error(&target, e))?
                    .try_fold(0u64, |n, entry| entry.map(|_| n + 1))
                    .map_err(|e| io_error(&target, e))?;
                if actual + (self.summary.system_links - skipped) != expected_count {
                    return Err(changed());
                }
            }
        }
        Ok(())
    }

    fn progress(&self, name: &str, offset: u64) {
        self.job.progress.update(
            self.base.0 + self.summary.files,
            self.base.1.saturating_add(self.summary.bytes).saturating_add(offset),
            name,
        );
    }

    fn file(&mut self, path: &Path, rel: &Path, name: &str, len: u64) -> Result<(), String> {
        let source = readable(path, Location::source(self.rules))?;
        match self.pass {
            Pass::Inspect => Ok(()),
            Pass::Snapshot => {
                if names::is_local_only(name) {
                    return Ok(());
                }
                let content = fingerprint(self.job, path, &source, len, |n| self.progress(name, n))?;
                self.inventory
                    .as_mut()
                    .ok_or_else(changed)?
                    .push(rel, &source, Some(content))
            }
            Pass::Copy(stage) => {
                let to = stage.join(rel);
                self.progress(name, 0);
                #[cfg(windows)]
                {
                    // Hold the non-write-sharing source handle throughout CopyFileEx.
                    let result = win_io::copy_new(
                        path,
                        &to,
                        self.job.cancel,
                        self.job.progress,
                        self.summary.bytes,
                        self.summary.files,
                    );
                    drop(source);
                    self.job.check_cancel()?;
                    result.map_err(|e| io_error(path, e))
                }
                #[cfg(not(windows))]
                {
                    let mut out = OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(&to)
                        .map_err(|e| io_error(&to, e))?;
                    std::io::copy(&mut BufReader::new(source), &mut out)
                        .and_then(|_| out.sync_all())
                        .map_err(|e| io_error(&to, e))?;
                    Ok(())
                }
            }
            Pass::Verify(stage, location) => {
                let target = stage.join(rel);
                let meta = target.symlink_metadata().map_err(|e| io_error(&target, e))?;
                if !meta.is_file() || meta.is_symlink() || meta.len() != len {
                    return Err(changed());
                }
                let mut src = BufReader::new(source);
                let mut dst = BufReader::new(readable(&target, location)?);
                let mut checksums = (self.inventory.is_some() && !names::is_local_only(name))
                    .then(|| (Sha256::new(), bd_hash::QuickXor::new()));
                let mut offset = 0u64;
                let mut a = vec![0; len.min(256 * 1024) as usize];
                let mut b = vec![0; a.len()];
                while offset < len {
                    self.job.check_cancel()?;
                    let n = (len - offset).min(a.len() as u64) as usize;
                    src.read_exact(&mut a[..n]).map_err(|e| io_error(path, e))?;
                    dst.read_exact(&mut b[..n]).map_err(|e| io_error(&target, e))?;
                    if a[..n] != b[..n] {
                        return Err(t!("profile.verify", path = path.display().to_string()).into_owned());
                    }
                    if let Some((sha, quick)) = &mut checksums {
                        sha.update(&a[..n]);
                        quick.update(&a[..n]);
                    }
                    offset += n as u64;
                    self.progress(name, offset);
                }
                if let (Some(writer), Some((sha, quick))) = (&mut self.inventory, checksums) {
                    writer.push(
                        rel,
                        src.get_ref(),
                        Some(Content {
                            size: len,
                            modified: inventory::modified(src.get_ref()).map_err(journal_error)?,
                            sha256: format!("{:x}", sha.finalize()),
                            quick_xor: quick.finalize_base64(),
                        }),
                    )?;
                }
                Ok(())
            }
        }
    }
}
