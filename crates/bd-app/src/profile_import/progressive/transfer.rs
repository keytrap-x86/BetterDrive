//! Each file has three independent checks: sealed source, a live versioned
//! read from OneDrive, and the in-sync Windows placeholder. Only a file that
//! passes all three can be disposed of through its original open handle.
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};

use bd_ffi::known_folders::online::{ProviderItem, UploadFailure};
use bd_model::RemoteItem;
use unicode_normalization::UnicodeNormalization;

use super::super::confirmation::{validate_item, waiting};
use super::super::inventory::Entry;
use super::*;

fn key(name: &str) -> String {
    name.nfc().flat_map(char::to_lowercase).collect()
}

fn name(path: &Path) -> Result<&str, String> {
    path.file_name().and_then(|s| s.to_str()).ok_or_else(changed)
}

fn mark(job: &Job<'_>, path: &Path, expected: &str, version: Option<&str>) -> Result<(), String> {
    let (id, current) = job.system.synced_identity(path).ok_or_else(|| waiting(path))?;
    if id != expected || version.is_some_and(|v| v.is_empty() || current != v) {
        return Err(waiting(path));
    }
    Ok(())
}

pub(super) fn check_root(job: &Job<'_>, record: &Record, item: &RemoteItem) -> Result<(), String> {
    validate_item(
        item,
        name(&record.target)?,
        &(record.remote_id.clone(), String::new()),
        true,
    )?;
    if item.parent_id.as_deref().is_none_or(str::is_empty) {
        return Err(changed());
    }
    mark(job, &record.target, &item.id, None)
}

fn check_child(item: &RemoteItem, parent: &str, entry: &Entry, id: &str) -> Result<(), String> {
    validate_item(
        item,
        name(&entry.rel)?,
        &(id.to_owned(), String::new()),
        entry.content.is_none(),
    )?;
    if item.parent_id.as_deref() != Some(parent) {
        return Err(conflict(&entry.rel));
    }
    if let Some(content) = &entry.content {
        if item.size != content.size
            || item.etag.as_deref().is_none_or(str::is_empty)
            || item
                .quick_xor_hash
                .as_ref()
                .is_some_and(|h| !h.is_empty() && *h != content.quick_xor)
        {
            return Err(conflict(&entry.rel));
        }
    }
    Ok(())
}

/// Never follow a link, hydrate a placeholder or replace an existing object
/// in order to manufacture a successful Windows acknowledgement.
fn publish(job: &Job<'_>, path: &Path, item: &ProviderItem) -> Result<File, String> {
    if !exists(path)? {
        job.system
            .publish_online(path.parent().ok_or_else(changed)?, item.clone())
            .map_err(|_| waiting(path))?;
    }
    let metadata = path.symlink_metadata().map_err(|e| io_error(path, e))?;
    if metadata.is_symlink()
        || (item.is_folder && !metadata.is_dir())
        || (!item.is_folder && (!metadata.is_file() || metadata.len() != item.size))
    {
        return Err(conflict(path));
    }
    let file = if item.is_folder {
        hold(path, Location::BetterDrive)?
    } else {
        job.system.hold_online_file(path)?
    };
    mark(
        job,
        path,
        &item.id,
        (!item.is_folder).then_some(item.content_version.as_str()),
    )?;
    Ok(file)
}

struct Directory {
    rel: PathBuf,
    id: String,
    children: Option<HashMap<String, RemoteItem>>,
    _source: File,
    _target: File,
}

// A writer locking one original must not prevent unrelated transfers.
// Account, ancestry, network and journal errors stop the pass immediately.
enum Issue {
    File(String),
    Stop(String),
}

impl From<String> for Issue {
    fn from(error: String) -> Self {
        Self::Stop(error)
    }
}

struct Run<'a, 'b> {
    job: &'a Job<'b>,
    record: &'a Record,
    remote: &'a dyn Transfer,
    receipts: &'a Receipts,
    prefs: &'a Prefs,
    folders: Vec<Directory>,
    done: u64,
}

impl Run<'_, '_> {
    /// Acquire the shared lock only around a local check or commit. Stop,
    /// pause and account operations can revoke the next step during network I/O.
    fn authorized(&self) -> Result<Journal, String> {
        self.job.check_cancel()?;
        let dir = self.job.engine.data_dir().ok_or_else(changed)?;
        let journal = Journal::open(dir).map_err(journal_error)?;
        if !journal.records().contains(self.record)
            || !self
                .job
                .system
                .still_redirected(self.record.folder, &self.record.original)
            || Prefs::load_checked(dir).map_err(journal_error)? != *self.prefs
        {
            return Err(changed());
        }
        Ok(journal)
    }

    fn eligible(&self, path: &Path, id: &str) -> Result<(), String> {
        let root = self.record.target.parent().ok_or_else(changed)?;
        let rel = path
            .strip_prefix(root)
            .map_err(|_| changed())?
            .to_string_lossy()
            .replace('\\', "/");
        if self.prefs.excludes_path(&rel) || (!id.is_empty() && self.prefs.hides(id)) {
            return Err(t!("profile.excluded", path = path.display().to_string()).into_owned());
        }
        Ok(())
    }

    fn root(&mut self, entry: Entry) -> Result<(), String> {
        if !entry.rel.as_os_str().is_empty() || entry.content.is_some() {
            return Err(changed());
        }
        let source = hold(&self.record.original, Location::Local)?;
        if inventory::identity(&source).map_err(journal_error)? != entry.identity {
            return Err(changed());
        }
        let item = self.remote.reserved(self.record).map_err(offline)?;
        validate_item(
            &item,
            name(&self.record.target)?,
            &(self.record.remote_id.clone(), String::new()),
            true,
        )?;
        self.eligible(&self.record.target, &item.id)?;
        let provider = self.remote.known(self.record, &item).map_err(offline)?;
        let _journal = self.authorized()?;
        let target = publish(self.job, &self.record.target, &provider)?;
        check_root(self.job, self.record, &item)?;
        match self.receipts.get("")? {
            Receipt::New => {
                self.receipts.begin("")?;
                self.receipts.sent("", &item.id)?;
                self.receipts.finish("", &item.id, None)?;
            }
            Receipt::Started => {
                self.receipts.sent("", &item.id)?;
                self.receipts.finish("", &item.id, None)?;
            }
            Receipt::Sent(id) if id == item.id => self.receipts.finish("", &id, None)?,
            Receipt::Done(id, None) if id == item.id => {}
            _ => return Err(changed()),
        }
        self.folders.push(Directory {
            rel: entry.rel,
            id: item.id,
            children: None,
            _source: source,
            _target: target,
        });
        Ok(())
    }

    fn existing(&mut self, name: &str) -> Result<Option<RemoteItem>, String> {
        let dir = self.folders.last_mut().ok_or_else(changed)?;
        if dir.children.is_none() {
            let mut children = HashMap::new();
            for item in self.remote.children(&dir.id, self.job.cancel).map_err(offline)? {
                if item.parent_id.as_ref() != Some(&dir.id) || children.insert(key(&item.name), item).is_some() {
                    return Err(changed());
                }
            }
            dir.children = Some(children);
        }
        Ok(dir.children.as_mut().and_then(|c| c.remove(&key(name))))
    }

    /// Check the chain by ID. A folder moved to another parent or newly
    /// shared by another client cannot authorize a private file transfer.
    fn ancestry(&self) -> Result<(), String> {
        let root = self.remote.reserved(self.record).map_err(offline)?;
        check_root(self.job, self.record, &root)?;
        self.remote.known(self.record, &root).map_err(offline)?;
        let mut parent = root.id;
        for dir in self.folders.iter().skip(1) {
            self.job.check_cancel()?;
            let current = self.remote.fresh(&dir.id).map_err(offline)?;
            validate_item(&current, name(&dir.rel)?, &(dir.id.clone(), String::new()), true)?;
            if current.parent_id != Some(parent) {
                return Err(conflict(&dir.rel));
            }
            mark(self.job, &destination(self.record, &dir.rel)?, &current.id, None)?;
            self.remote.known(self.record, &current).map_err(offline)?;
            parent = current.id;
        }
        Ok(())
    }

    fn send(&mut self, entry: &Entry, parent: &str, receipt: Receipt) -> Result<String, Issue> {
        let rel = entry.rel.to_str().ok_or_else(changed)?;
        let leaf = name(&entry.rel)?;
        let source = self.record.original.join(&entry.rel);
        let target = destination(self.record, &entry.rel)?;
        let existing = self.existing(leaf)?;
        match receipt {
            Receipt::New => {
                if existing.is_some() || exists(&target)? {
                    return Err(conflict(&target).into());
                }
            }
            Receipt::Started => {
                // A response may have been lost. Only a previously started
                // upload can recover an ID by name. Verify the entire file
                // remotely below. Never merge into a non-empty directory.
                if let Some(item) = existing {
                    check_child(&item, parent, entry, &item.id)?;
                    if item.is_folder
                        && !self
                            .remote
                            .children(&item.id, self.job.cancel)
                            .map_err(offline)?
                            .is_empty()
                    {
                        return Err(conflict(&target).into());
                    }
                    self.remote.known(self.record, &item).map_err(offline)?;
                    self.receipts.sent(rel, &item.id)?;
                    return Ok(item.id);
                }
                if exists(&target)? {
                    return Err(conflict(&target).into());
                }
            }
            _ => return Err(changed().into()),
        }
        let guard = if let Some(content) = &entry.content {
            let file = tree::readable(&source, Location::Local).map_err(Issue::File)?;
            if inventory::identity(&file).map_err(journal_error)? != entry.identity
                || file.metadata().map_err(journal_error)?.len() != content.size
                || tree::fingerprint(self.job, &source, &file, content.size, |_| {})? != *content
            {
                return Err(Issue::File(
                    t!("profile.source_changed", path = source.display().to_string()).into_owned(),
                ));
            }
            Some(file)
        } else {
            None
        };
        self.ancestry()?;
        {
            let _journal = self.authorized()?;
            if matches!(receipt, Receipt::New) {
                self.receipts.begin(rel)?;
            }
        }
        if let Err(reason) = self.job.check_cancel() {
            if matches!(receipt, Receipt::New) {
                self.receipts.rejected(rel)?;
            }
            return Err(Issue::Stop(reason));
        }
        let done = self.done;
        let progress = self.job.progress;
        let result = self.remote.create_new(
            parent,
            leaf,
            guard.as_ref().map(|_| source.as_path()),
            self.job.cancel,
            &|bytes, _| progress.update(done, bytes, leaf),
        );
        drop(guard);
        let id = match result {
            Ok(id) => id,
            Err(failure) => {
                if failure != UploadFailure::Unavailable {
                    self.receipts.rejected(rel)?;
                }
                return Err(match failure {
                    UploadFailure::Quota => Issue::Stop(t!("profile.quota_full").into_owned()),
                    UploadFailure::Conflict => Issue::Stop(conflict(&target)),
                    UploadFailure::Access => {
                        Issue::Stop(t!("profile.upload_access", path = target.display().to_string()).into_owned())
                    }
                    UploadFailure::Changed => {
                        Issue::File(t!("profile.source_changed", path = source.display().to_string()).into_owned())
                    }
                    UploadFailure::Unavailable => Issue::Stop(t!("profile.wait_server").into_owned()),
                });
            }
        };
        // Persist even if cancellation arrived after OneDrive accepted the write.
        self.receipts.sent(rel, &id)?;
        Ok(id)
    }

    fn file(&self, entry: &Entry, item: &RemoteItem, provider: &ProviderItem, target: &Path) -> Result<(), Issue> {
        let content = entry.content.as_ref().ok_or_else(changed)?;
        let source = self.record.original.join(&entry.rel);
        // This will become an online-only file. Re-read the exact eTag in
        // bounded ranges, even if Graph also supplied a matching QuickXor.
        if (provider.content_version != content.quick_xor && item.etag.as_ref() != Some(&provider.content_version))
            || self.remote.read_digest(item, self.job.cancel).map_err(offline)? != content.sha256
        {
            return Err(conflict(target).into());
        }
        let _target = {
            let _journal = self.authorized()?;
            publish(self.job, target, provider)?
        };
        self.ancestry()?;
        let mut candidate = removable(&source, entry).map_err(Issue::File)?;
        if let Some(file) = &candidate {
            if tree::fingerprint(self.job, &source, file, content.size, |_| {})? != *content {
                // A writer may have reset the timestamp. Never remove its edit.
                candidate = None;
            }
        }
        let latest = self.remote.fresh(&item.id).map_err(offline)?;
        if latest != *item {
            return Err(conflict(target).into());
        }
        let current_item = self.remote.known(self.record, &latest).map_err(offline)?;
        if current_item.content_version != provider.content_version {
            return Err(waiting(target).into());
        }
        let journal = self.authorized()?;
        let (current, shell) = ready(self.job, self.record, &journal)?;
        if shell != Shell::Source || current != *self.prefs {
            return Err(changed().into());
        }
        mark(self.job, target, &latest.id, Some(&current_item.content_version))?;
        self.job.check_cancel()?;
        if let Some(file) = candidate {
            dispose(file, &source, target).map_err(Issue::File)?;
        }
        // A missing file also covers a crash after a successful disposition.
        // Replacements and edited originals are intentionally left in place.
        self.receipts
            .finish(entry.rel.to_str().ok_or_else(changed)?, &item.id, item.etag.as_deref())?;
        Ok(())
    }

    fn next(&mut self, entry: Entry) -> Result<(), Issue> {
        let parent_rel = entry.rel.parent().ok_or_else(changed)?;
        while self.folders.last().is_some_and(|d| d.rel != parent_rel) {
            self.folders.pop();
        }
        let parent = self.folders.last().ok_or_else(changed)?.id.clone();
        let rel = entry.rel.to_str().ok_or_else(changed)?;
        let leaf = name(&entry.rel)?;
        let target = destination(self.record, &entry.rel)?;
        let receipt = self.receipts.get(rel)?;
        let finished = matches!(receipt, Receipt::Done(..));
        if finished && entry.content.is_some() {
            // Never replay even if a new file now occupies this path.
            self.done += 1;
            return Ok(());
        }
        self.eligible(&target, "")?;
        self.job.progress.update(self.done, 0, leaf);
        let source_dir = if entry.content.is_none() {
            let held = hold(&self.record.original.join(&entry.rel), Location::Local)?;
            if inventory::identity(&held).map_err(journal_error)? != entry.identity {
                return Err(changed().into());
            }
            Some(held)
        } else {
            None
        };
        let id = match receipt {
            Receipt::Sent(id) | Receipt::Done(id, None) => id,
            other => self.send(&entry, &parent, other)?,
        };
        self.eligible(&target, &id)?;
        self.job.check_cancel()?;
        let item = self.remote.fresh(&id).map_err(offline)?;
        check_child(&item, &parent, &entry, &id)?;
        let provider = self.remote.known(self.record, &item).map_err(offline)?;
        if let Some(source) = source_dir {
            let _journal = self.authorized()?;
            let held = publish(self.job, &target, &provider)?;
            if !finished {
                self.receipts.finish(rel, &id, None)?;
            }
            self.folders.push(Directory {
                rel: entry.rel,
                id,
                children: None,
                _source: source,
                _target: held,
            });
        } else {
            self.file(&entry, &item, &provider, &target)?;
            self.done += 1;
            self.job.progress.update(self.done, 0, leaf);
        }
        Ok(())
    }
}

pub(super) fn run(
    job: &Job<'_>,
    record: &Record,
    remote: &dyn Transfer,
    receipts: &Receipts,
    reader: &mut Reader,
    prefs: &Prefs,
) -> Result<(File, File), String> {
    let total = match record.movement {
        MoveState::Progressive { files, .. } | MoveState::Switching { files, .. } => files,
        _ => return Err(changed()),
    };
    job.progress.set_totals(total, 0);
    job.progress.update(0, 0, record.folder.id());
    let mut run = Run {
        job,
        record,
        remote,
        receipts,
        prefs,
        folders: Vec::new(),
        done: 0,
    };
    run.root(reader.next()?.ok_or_else(changed)?)?;
    let mut deferred = None;
    while let Some(entry) = reader.next()? {
        job.check_cancel()?;
        match run.next(entry) {
            Ok(()) => (),
            Err(Issue::Stop(error)) => return Err(error),
            Err(Issue::File(error)) => {
                deferred.get_or_insert(error);
            }
        }
    }
    if let Some(error) = deferred {
        return Err(error);
    }
    if run.done != total {
        return Err(changed());
    }
    job.progress.update(total, 0, &t!("profile.final_check"));
    let root = run.folders.into_iter().next().ok_or_else(changed)?;
    Ok((root._source, root._target))
}

/// A transfer can span days. A completed file may have been moved or deleted
/// by another client before the final file arrives. Check the complete listing
/// and local marks before redirecting Windows, without hydrating any files.
pub(super) fn before_switch(
    job: &Job<'_>,
    record: &Record,
    remote: &dyn Transfer,
    receipts: &Receipts,
    reader: &mut Reader,
    prefs: &Prefs,
) -> Result<(RemoteItem, tree::Guard), String> {
    use super::super::confirmation::{local_mark, Listing};

    let watch = tree::Guard::start(&record.target, Location::BetterDrive)?;
    let root = remote.reserved(record).map_err(offline)?;
    check_root(job, record, &root)?;
    reader.rewind()?;
    let mut listing = Listing::default();
    while let Some(entry) = reader.next()? {
        job.check_cancel()?;
        let rel = entry.rel.to_str().ok_or_else(changed)?;
        let Receipt::Done(id, version) = receipts.get(rel)? else {
            return Err(changed());
        };
        let local = local_mark(job, record, &entry, prefs)?;
        if id != local.0 || entry.content.is_some() != version.is_some() {
            return Err(conflict(&entry.rel));
        }
        let Some(item) = listing.check(job, remote, &entry, &local)? else {
            if id != root.id {
                return Err(changed());
            }
            continue;
        };
        let provider = remote.known(record, &item).map_err(offline)?;
        if let Some(content) = entry.content {
            if item.size != content.size
                || local.1 != provider.content_version
                || item.etag.as_deref().is_none_or(str::is_empty)
                || item
                    .quick_xor_hash
                    .as_ref()
                    .is_some_and(|h| !h.is_empty() && *h != content.quick_xor)
            {
                return Err(conflict(&entry.rel));
            }
            // Reuse a receipt only for the exact version we already read.
            // A metadata-only edit can legitimately change an eTag.
            if version != item.etag && remote.read_digest(&item, job.cancel).map_err(offline)? != content.sha256 {
                return Err(conflict(&entry.rel));
            }
        }
    }
    watch.unchanged()?;
    Ok((root, watch))
}
