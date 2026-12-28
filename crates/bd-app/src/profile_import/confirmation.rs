//! Wait for every upload in the selected folder, including nested and empty
//! directories. Never infer completion from an idle engine, SQLite or a name.
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use bd_ffi::known_folders::online::Remote;
use bd_ffi::prefs::Prefs;
use bd_model::RemoteItem;
use rust_i18n::t;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use super::inventory::{Entry, Reader};
use super::tree::{self, Location};
use super::{changed, io_error, Job, Record};

type Mark = (String, String);

pub(super) fn waiting(path: &Path) -> String {
    t!("profile.wait_upload", path = path.display().to_string()).into_owned()
}

fn online_error(_: String) -> String {
    t!("profile.wait_server").into_owned()
}

pub(super) fn validate_item(item: &RemoteItem, name: &str, mark: &Mark, is_folder: bool) -> Result<(), String> {
    if item.id.is_empty()
        || item.id.starts_with("local:")
        || item.id != mark.0
        || !item.name.nfc().eq(name.nfc())
        || item.is_folder != is_folder
        || item.package
        || item.remote_drive_id.is_some()
        || item.remote_item_id.is_some()
        || item.shared
        || item.checked_out_by.is_some()
    {
        return Err(t!("profile.remote_changed", path = name.to_owned()).into_owned());
    }
    Ok(())
}

pub(super) fn check_mark(job: &Job<'_>, file: &Path, expected: &Mark) -> Result<(), String> {
    if job.system.synced_identity(file).as_ref() != Some(expected) {
        return Err(waiting(file));
    }
    Ok(())
}

/// Validate the placeholder without requesting any local file data.
pub(super) fn local_mark(job: &Job<'_>, record: &Record, entry: &Entry, prefs: &Prefs) -> Result<Mark, String> {
    let root = record.target.parent().ok_or_else(changed)?;
    let path = if record.movement.progressive() {
        super::progressive::destination(record, &entry.rel)?
    } else {
        super::retire::child(&record.target, &entry.rel)
    };
    let meta = path.symlink_metadata().map_err(|e| io_error(&path, e))?;
    #[cfg(windows)]
    super::win_io::check_entry(&path, &meta, Location::BetterDrive, super::win_io::Readiness::Metadata)?;
    if meta.is_symlink()
        || meta.is_dir() != entry.content.is_none()
        || entry
            .content
            .as_ref()
            .is_some_and(|c| !meta.is_file() || meta.len() != c.size)
    {
        return Err(waiting(&path));
    }
    let mark = job.system.synced_identity(&path).ok_or_else(|| waiting(&path))?;
    let relative = path
        .strip_prefix(root)
        .map_err(|_| changed())?
        .to_string_lossy()
        .replace('\\', "/");
    if prefs.excludes_path(&relative) || prefs.hides(&mark.0) {
        return Err(t!("profile.excluded", path = path.display().to_string()).into_owned());
    }
    if mark.0.is_empty() || mark.0.starts_with("local:") || entry.content.is_some() && mark.1.is_empty() {
        return Err(waiting(&path));
    }
    Ok(mark)
}

/// Do the local, non-hydrating readiness pass first so retries during a long
/// upload do not keep asking Microsoft for the same folder listing.
fn local_marks(job: &Job<'_>, record: &Record, reader: &mut Reader, prefs: &Prefs) -> Result<Vec<Mark>, String> {
    let mut marks = Vec::new();
    while let Some(entry) = reader.next()? {
        job.check_cancel()?;
        let mark = local_mark(job, record, &entry, prefs)?;
        if marks.is_empty() != entry.rel.as_os_str().is_empty() {
            return Err(changed());
        }
        marks.push(mark);
    }
    reader.rewind()?;
    Ok(marks)
}

struct Directory {
    rel: PathBuf,
    id: String,
    /// Fetch only directories with tracked children, once per traversal.
    children: Option<HashMap<String, RemoteItem>>,
}

impl Directory {
    fn lookup(&mut self, job: &Job<'_>, remote: &dyn Remote, id: &str, path: &Path) -> Result<RemoteItem, String> {
        if self.children.is_none() {
            let mut by_id = HashMap::new();
            for item in remote.children(&self.id, job.cancel).map_err(online_error)? {
                if item.parent_id.as_ref() != Some(&self.id)
                    || item.id.is_empty()
                    || by_id.insert(item.id.clone(), item).is_some()
                {
                    return Err(changed());
                }
            }
            self.children = Some(by_id);
        }
        self.children
            .as_mut()
            .and_then(|items| items.remove(id))
            .ok_or_else(|| waiting(path))
    }
}

/// Follow the inventory in preorder. Each directory is listed at most once
/// per pass. Match every child by server ID and verify its name and parent.
#[derive(Default)]
pub(super) struct Listing(Vec<Directory>);

impl Listing {
    pub(super) fn check(
        &mut self,
        job: &Job<'_>,
        remote: &dyn Remote,
        entry: &Entry,
        mark: &Mark,
    ) -> Result<Option<RemoteItem>, String> {
        let child = if let Some(parent) = entry.rel.parent() {
            while self.0.last().is_some_and(|dir| dir.rel != parent) {
                self.0.pop();
            }
            let directory = self.0.last_mut().ok_or_else(changed)?;
            let child = directory.lookup(job, remote, &mark.0, &entry.rel)?;
            let name = entry.rel.file_name().and_then(|s| s.to_str()).ok_or_else(changed)?;
            validate_item(&child, name, mark, entry.content.is_none())?;
            Some(child)
        } else if self.0.is_empty() && entry.rel.as_os_str().is_empty() && entry.content.is_none() {
            None
        } else {
            return Err(changed());
        };
        if entry.content.is_none() {
            self.0.push(Directory {
                rel: entry.rel.clone(),
                id: mark.0.clone(),
                children: None,
            });
        }
        Ok(child)
    }
}

fn root(remote: &dyn Remote, record: &Record, mark: &Mark) -> Result<RemoteItem, String> {
    let root = remote.reserved(record).map_err(online_error)?;
    let name = record.target.file_name().and_then(|s| s.to_str()).ok_or_else(changed)?;
    if root.id != record.remote_id || root.parent_id.as_deref().is_none_or(str::is_empty) {
        return Err(changed());
    }
    validate_item(&root, name, mark, true)?;
    Ok(root)
}

fn check_file(
    job: &Job<'_>,
    remote: &dyn Remote,
    entry: &Entry,
    item: &RemoteItem,
    version: &str,
) -> Result<(), String> {
    let content = entry.content.as_ref().ok_or_else(changed)?;
    if item.size != content.size {
        return Err(waiting(&entry.rel));
    }
    let confirmed = match item.quick_xor_hash.as_deref().filter(|s| !s.is_empty()) {
        Some(hash) => hash == content.quick_xor && (version == hash || item.etag.as_deref() == Some(version)),
        None => {
            item.etag.as_deref() == Some(version)
                && remote.read_digest(item, job.cancel).map_err(online_error)? == content.sha256
        }
    };
    if !confirmed {
        return Err(t!("profile.remote_changed", path = entry.rel.display().to_string()).into_owned());
    }
    Ok(())
}

/// A clean placeholder can still point at unexpected local bytes (e.g. after
/// a failed disk write). Check the *entire* destination before retiring the
/// first source. This pass only runs once all remote items are accounted for.
fn verify_contents(job: &Job<'_>, record: &Record, reader: &mut Reader, marks: &[Mark]) -> Result<(), String> {
    let mut buffer = vec![0; 256 * 1024];
    for mark in marks {
        job.check_cancel()?;
        let entry = reader.next()?.ok_or_else(changed)?;
        let Some(content) = entry.content else { continue };
        let path = record.target.join(&entry.rel);
        let mut file = tree::readable(&path, Location::BetterDrive)?;
        check_mark(job, &path, mark)?;
        let mut sha = Sha256::new();
        let mut size = 0u64;
        loop {
            job.check_cancel()?;
            let n = file.read(&mut buffer).map_err(|e| io_error(&path, e))?;
            if n == 0 {
                break;
            }
            sha.update(&buffer[..n]);
            size += n as u64;
        }
        if size != content.size || format!("{:x}", sha.finalize()) != content.sha256 {
            return Err(t!("profile.verify", path = path.display().to_string()).into_owned());
        }
    }
    reader.rewind()
}

pub(super) struct Verified {
    pub marks: Vec<Mark>,
    pub watch: tree::Guard,
}

/// Only the provider's short item identifiers and versions are retained per
/// item. Paths, source identities and local checksums stay in the sidecar.
pub(super) fn verify(
    job: &Job<'_>,
    record: &Record,
    remote: &dyn Remote,
    reader: &mut Reader,
    prefs: &Prefs,
) -> Result<Verified, String> {
    let watch = tree::Guard::start(&record.target, Location::BetterDrive)?;
    let marks = local_marks(job, record, reader, prefs)?;
    let first = marks.first().ok_or_else(changed)?;
    let before = root(remote, record, first)?;
    let mut listing = Listing::default();
    for mark in &marks {
        job.check_cancel()?;
        let entry = reader.next()?.ok_or_else(changed)?;
        if let Some(child) = listing.check(job, remote, &entry, mark)? {
            if entry.content.is_some() {
                check_file(job, remote, &entry, &child, &mark.1)?;
            }
        }
    }
    if reader.next()?.is_some() {
        return Err(changed());
    }
    reader.rewind()?;
    watch.unchanged()?;
    verify_contents(job, record, reader, &marks)?;
    // The account, server reservation and local root must still be the same
    // after pagination, network retries and any fallback downloads.
    // Include both eTag and cTag when available. Do not mix pages from
    // different folder revisions, even if all expected IDs were present.
    if root(remote, record, first)? != before {
        return Err(waiting(&record.target));
    }
    check_mark(job, &record.target, first)?;
    watch.unchanged()?;
    Ok(Verified { marks, watch })
}
