//! Low-space import. Upload from the original, publish a synchronized Cloud
//! Files placeholder, then retire only the confirmed file. The shell keeps
//! pointing at the source until the last receipt has been committed.
mod receipts;
mod transfer;

use std::path::Path;

use bd_ffi::known_folders::{online::Transfer, Folder};
use bd_ffi::prefs::Prefs;
use rust_i18n::t;

use super::catalog::{Catalog, CatalogRead};
use super::inventory::{self, Reader};
use super::retire::{child, dispose, hold, removable};
use super::tree::{self, Location};
use super::{
    changed, exists, io_error, journal_error, same, Availability, Environment, Item, Job, Journal, MoveState, Original,
    Record,
};
use receipts::{Receipt, Receipts};

#[derive(PartialEq, Eq)]
enum Shell {
    Source,
    Target,
}

fn ready(job: &Job<'_>, record: &Record, journal: &Journal) -> Result<(Prefs, Shell), String> {
    job.check_cancel()?;
    let env = job.system.inspect()?;
    env.check()?;
    if job.engine.data_dir() != Some(&env.data_dir) || !record.movement.progressive() {
        return Err(changed());
    }
    let live = env
        .folders
        .iter()
        .find(|f| f.folder == record.folder)
        .ok_or_else(changed)?;
    if let Some(reason) = &live.restriction {
        return Err(reason.clone());
    }
    let state = match env.row(live, journal.records()).availability {
        Availability::Moving(r) if r == *record => {
            env.check_local(record.folder, &record.original, Original::Required)?;
            Shell::Source
        }
        Availability::Imported(r) if r == *record && matches!(record.movement, MoveState::Switching { .. }) => {
            env.check_local(record.folder, &record.original, Original::MayRecreate)?;
            Shell::Target
        }
        _ => return Err(changed()),
    };
    let prefs = Prefs::load_checked(&env.data_dir).map_err(journal_error)?;
    if prefs.paused {
        return Err(t!("profile.paused").into_owned());
    }
    Ok((prefs, state))
}

fn offline(_: String) -> String {
    t!("profile.wait_server").into_owned()
}

/// Graph writes use NFC. Retain the exact source spelling in the sealed
/// inventory and receipt keys, and normalize only the destination suffix.
pub(super) fn destination(record: &Record, rel: &Path) -> Result<std::path::PathBuf, String> {
    use unicode_normalization::UnicodeNormalization;
    let suffix: String = rel.to_str().ok_or_else(changed)?.nfc().collect();
    Ok(child(&record.target, Path::new(&suffix)))
}

fn conflict(path: &Path) -> String {
    t!("profile.progressive_conflict", path = path.display().to_string()).into_owned()
}

impl Job<'_> {
    pub(super) fn queue_progressive(
        &self,
        env: &Environment,
        journal: &mut Journal,
        item: &Item,
    ) -> Result<(), String> {
        let record = &item.record;
        let prefs = Catalog::load(self.engine, env, CatalogRead::Cached)?.prefs;
        let (snapshot, guard) = tree::snapshot(
            self,
            &record.original,
            Some((record.folder, &record.target, &prefs)),
            &item.summary,
        )?;
        let live = self.system.inspect()?;
        live.check()?;
        if live.drive_id != record.drive_id || live.data_dir != env.data_dir || !same(&env.root, &live.root) {
            return Err(changed());
        }
        live.require_local(record.folder, &record.original, journal.records())?;
        let catalog = Catalog::load(self.engine, &live, CatalogRead::BeforeSwitch)?;
        catalog.check_quota(item.summary.upload)?;
        if prefs != catalog.prefs || catalog.destination(&live, record.folder)? != record.target {
            return Err(changed());
        }
        self.check_cancel()?;
        guard.unchanged()?;
        let mut record = catalog.reserve(record)?;
        let layout = if record.folder == Folder::Desktop {
            self.system.capture_desktop(&record.original)
        } else {
            None
        };
        self.check_cancel()?;
        guard.unchanged()?;
        let (snapshot, mut inventory) = snapshot.save(&env.data_dir, &record)?;
        record.movement = MoveState::Progressive {
            seal: snapshot.seal().ok_or_else(changed)?.to_owned(),
            files: item.summary.files.saturating_sub(item.summary.local_only),
        };
        // Neither the remote writer nor the removal worker can run until the
        // inventory, receipt database and association are all durable.
        let mut receipts = Receipts::create(&env.data_dir, &record.movement, layout)?;
        journal.remember(record).map_err(journal_error)?;
        inventory.disable_cleanup(true);
        receipts.disable_cleanup(true);
        Ok(())
    }

    pub(super) fn progress_move(&self, record: &Record, remote: &dyn Transfer) -> Result<Record, String> {
        let dir = self.engine.data_dir().ok_or_else(changed)?;
        let (prefs, location) = ready(self, record, &Journal::open(dir).map_err(journal_error)?)?;
        let mut reader = Reader::open(dir, record)?;
        let receipts = Receipts::open(dir, &record.movement)?;
        let _source_parent = hold(record.original.parent().ok_or_else(changed)?, Location::Local)?;
        let _drive = hold(record.target.parent().ok_or_else(changed)?, Location::BetterDrive)?;
        // Retain the checked source and destination roots through the switch.
        // On restart after a successful switch the source may already be gone.
        let roots = if location == Shell::Source {
            Some(transfer::run(self, record, remote, &receipts, &mut reader, &prefs)?)
        } else {
            None
        };
        self.check_cancel()?;
        let before = if location == Shell::Source {
            Some(transfer::before_switch(
                self,
                record,
                remote,
                &receipts,
                &mut reader,
                &prefs,
            )?)
        } else {
            None
        };
        let root = remote.reserved(record).map_err(offline)?;
        if before.as_ref().is_some_and(|(first, _)| *first != root) {
            return Err(conflict(&record.target));
        }
        transfer::check_root(self, record, &root)?;
        remote.known(record, &root).map_err(offline)?;
        let _target = hold(&record.target, Location::BetterDrive)?;
        let mut journal = Journal::open(dir).map_err(journal_error)?;
        let (current, state) = ready(self, record, &journal)?;
        if current != prefs || location != state {
            return Err(changed());
        }
        let switching = match &record.movement {
            MoveState::Progressive { seal, files } => journal
                .transition(
                    record,
                    MoveState::Switching {
                        seal: seal.clone(),
                        files: *files,
                    },
                )
                .map_err(journal_error)?,
            MoveState::Switching { .. } => record.clone(),
            _ => return Err(changed()),
        };
        if let Some((_, watch)) = before {
            self.check_cancel()?;
            self.switch(&switching, Location::BetterDrive, &[watch])?;
        }
        // Also handles a restart after Windows switched but before we restored
        // the icons. Consume once so cleanup retries preserve later user edits.
        if record.folder == Folder::Desktop {
            match receipts.take_desktop() {
                Ok(Some(layout)) => self.system.restore_desktop(&record.target, layout),
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "could not load desktop icon positions"),
            }
        }
        drop((journal, roots));
        reader.rewind()?;
        cleanup_empty(self, &switching, &mut reader, &receipts)?;
        drop((receipts, reader));
        let mut journal = Journal::open(dir).map_err(journal_error)?;
        if ready(self, &switching, &journal)?.1 != Shell::Target {
            return Err(changed());
        }
        let leftovers = exists(&record.original)?;
        journal
            .transition(&switching, MoveState::Complete { leftovers })
            .map_err(journal_error)
    }
}

/// Remove only empty source directories whose original identity still
/// matches. Do this after the shell switch, separately from file retirement.
fn cleanup_empty(job: &Job<'_>, record: &Record, reader: &mut Reader, receipts: &Receipts) -> Result<(), String> {
    let dir = job.engine.data_dir().ok_or_else(changed)?;
    let mut stack: Vec<(inventory::Entry, Option<std::fs::File>)> = Vec::new();
    loop {
        job.check_cancel()?;
        let next = reader.next()?;
        if next.as_ref().is_some_and(|e| e.content.is_some()) {
            continue;
        }
        let parent = next.as_ref().and_then(|e| e.rel.parent());
        while stack
            .last()
            .is_some_and(|(entry, _)| Some(entry.rel.as_path()) != parent)
        {
            let (entry, guard) = stack.pop().ok_or_else(changed)?;
            let Some(guard) = guard else { continue };
            let source = child(&record.original, &entry.rel);
            let target = destination(record, &entry.rel)?;
            if std::fs::read_dir(&source)
                .map_err(|e| io_error(&source, e))?
                .next()
                .is_some()
            {
                continue;
            }
            let Receipt::Done(id, None) = receipts.get(entry.rel.to_str().ok_or_else(changed)?)? else {
                return Err(changed());
            };
            let _target = hold(&target, Location::BetterDrive)?;
            drop(guard);
            let Some(file) = removable(&source, &entry)? else {
                continue;
            };
            let journal = Journal::open(dir).map_err(journal_error)?;
            if !journal.records().contains(record)
                || !job.system.still_redirected(record.folder, &record.target)
                || job.system.synced_identity(&target).is_none_or(|m| m.0 != id)
                || Prefs::load_checked(dir).map_err(journal_error)?.paused
            {
                return Err(changed());
            }
            job.check_cancel()?;
            dispose(file, &source, &target)?;
        }
        if parent.is_some() && stack.is_empty() {
            return Err(changed());
        }
        let Some(entry) = next else { break };
        let source = child(&record.original, &entry.rel);
        let mut guard = None;
        if stack.last().is_none_or(|(_, held)| held.is_some()) && exists(&source)? {
            let held = hold(&source, Location::Local)?;
            if inventory::identity(&held).map_err(journal_error)? == entry.identity {
                guard = Some(held);
            }
        }
        stack.push((entry, guard));
    }
    Ok(())
}
