//! Import a *local* user folder. The existing OneDrive-to-BetterDrive handoff
//! has different rules (placeholders, account matching, etc.) and stays separate.
//! Only the OS adapter can name the source, the mounted drive or a shell folder.
mod catalog;
mod confirmation;
mod inventory;
mod progressive;
mod retire;
mod space;
mod tree;
#[cfg(windows)]
mod win_io;

#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use bd_ffi::known_folders::{self, Folder, Journal, MoveState, Record};
use rust_i18n::t;

use crate::desktop_icons::Layout;
use crate::host::{available_disk_space_at, TaskProgress};
use crate::state::{human_size, EngineClient};
use catalog::{Catalog, CatalogRead};
pub(crate) use space::SpaceCheck;
use tree::{inspect_tree, stage_tree, Location, Summary};

#[derive(Clone)]
pub struct LiveFolder {
    pub folder: Folder,
    pub path: Option<PathBuf>,
    pub restriction: Option<String>,
}

#[derive(Clone)]
pub struct Environment {
    pub active: bool,
    pub data_dir: PathBuf,
    pub drive_id: String,
    pub root: PathBuf,
    pub home: PathBuf,
    pub folders: Vec<LiveFolder>,
    pub other_roots: Vec<PathBuf>,
}

/// A lost or rebuilt local database must not make emergency recovery depend
/// on logging in again. The journal identifies the old locations, but can
/// never authorize a new upload or a restore from a different provider.
#[cfg(any(windows, test))]
pub(crate) fn resolve_drive(
    configured: &Path,
    stored: Result<(String, String), String>,
    binding: Option<Record>,
) -> Result<(PathBuf, String, Option<String>), String> {
    if let Some(record) = binding {
        let parent = record.target.parent().ok_or_else(changed)?;
        let account = stored
            .ok()
            .and_then(|(id, user)| (id == record.drive_id && same(parent, configured)).then_some(user));
        return Ok((parent.to_owned(), record.drive_id, account));
    }
    let (id, user) = stored?;
    Ok((configured.to_owned(), id, Some(user)))
}

pub trait System: Send + Sync {
    fn available_space(&self, path: &Path) -> Option<u64> {
        available_disk_space_at(path)
    }

    /// Publish metadata only. The contents must already exist in OneDrive.
    fn publish_online(&self, _parent: &Path, _item: bd_ffi::known_folders::online::ProviderItem) -> Result<(), String> {
        Err(changed())
    }

    fn hold_online_file(&self, path: &Path) -> Result<std::fs::File, String> {
        #[cfg(windows)]
        {
            win_io::hold_placeholder(path)
        }
        #[cfg(not(windows))]
        {
            Err(tree::unsafe_entry(path))
        }
    }

    /// Resolve live shell paths, policy and the serving account again on each operation.
    fn inspect(&self) -> Result<Environment, String>;
    /// Also allow a SharePoint library for the read-only picker and quota check.
    fn inspect_for_space(&self) -> Result<Environment, String> {
        self.inspect()
    }
    fn capture_desktop(&self, _source: &Path) -> Option<Layout> {
        None
    }
    fn restore_desktop(&self, _target: &Path, _layout: Layout) {}
    /// Compare the live path with 'from' immediately before setting it, then read it back.
    fn redirect(&self, folder: Folder, from: &Path, to: &Path) -> Result<(), String>;
    fn hydrate(&self, path: &Path, cancel: &AtomicBool, progress: &TaskProgress) -> Result<(), String>;
    /// Only a synchronized, unmodified placeholder may authorize completion.
    fn synced_identity(&self, _path: &Path) -> Option<(String, String)> {
        None
    }
    /// Also checked just before each removal, in case another program has
    /// redirected the shell while a large file was being compared.
    fn still_redirected(&self, folder: Folder, target: &Path) -> bool {
        self.inspect().is_ok_and(|env| {
            env.active
                && env
                    .folders
                    .iter()
                    .any(|live| live.folder == folder && live.path.as_ref().is_some_and(|p| same(p, target)))
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Availability {
    Local,
    Blocked(String),
    Imported(Record),
    /// The shell still uses the source while files are transferred one by one.
    Moving(Record),
    /// The shell no longer points here (interrupted before switch, or changed externally).
    Detached(Record),
}

#[derive(Clone, Debug)]
pub(crate) struct Row {
    pub folder: Folder,
    pub path: Option<PathBuf>,
    pub availability: Availability,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Item {
    pub record: Record,
    pub summary: Summary,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ImportMode {
    Copy,
    Progressive,
}

#[derive(Clone, Debug)]
pub(crate) struct Preview {
    pub mode: ImportMode,
    pub account: String,
    pub items: Vec<Item>,
    pub files: u64,
    pub bytes: u64,
    pub cloud_free: Option<u64>,
    pub disk_free: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct Outcome {
    pub folder: Folder,
    pub mode: ImportMode,
    pub result: Result<(), String>,
}

#[derive(Clone, Debug)]
pub(crate) enum Request {
    List,
    Preview {
        selection: Vec<(Folder, PathBuf)>,
        upload: u64,
    },
    Import(Preview),
    Resume(Record),
    FinishBackup(Record),
    Restore(Record),
    UseOriginal(Record),
    Forget(Record),
}

#[derive(Debug)]
pub(crate) enum Response {
    List { rows: Vec<Row>, incomplete: Vec<PathBuf> },
    Inactive,
    Preview(Preview),
    Imported(Vec<Outcome>),
    Restored(Option<PathBuf>),
    UsedOriginal,
    Forgotten,
}

pub(crate) struct Job<'a> {
    pub system: &'a dyn System,
    pub engine: &'a dyn EngineClient,
    pub cancel: &'a AtomicBool,
    pub progress: &'a TaskProgress,
}

fn io_error(path: &Path, error: std::io::Error) -> String {
    format!("{} · {error}", path.display())
}

pub(crate) fn journal_error(error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::StorageFull {
        t!("profile.metadata_space").into_owned()
    } else if error.kind() == std::io::ErrorKind::WouldBlock {
        t!("profile.busy").into_owned()
    } else {
        t!("profile.journal", error = error.to_string()).into_owned()
    }
}

#[cfg(any(windows, test))]
pub(crate) fn disconnect_guard(data_dir: &Path) -> Result<Journal, String> {
    let journal = Journal::open(data_dir).map_err(journal_error)?;
    if journal.protects(data_dir) {
        return Err(t!("profile.disconnect").into_owned());
    }
    Ok(journal)
}

fn changed() -> String {
    t!("profile.changed").into_owned()
}

fn cancelled() -> String {
    t!("profile.cancelled").into_owned()
}

fn exists(path: &Path) -> Result<bool, String> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(io_error(path, e)),
    }
}

pub(crate) fn same(a: &Path, b: &Path) -> bool {
    fn key(component: std::path::Component<'_>) -> String {
        #[cfg(windows)]
        if let std::path::Component::Prefix(prefix) = component {
            use std::path::Prefix;
            if let Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) = prefix.kind() {
                return format!("{}:", letter.to_ascii_lowercase() as char);
            }
        }
        component.as_os_str().to_string_lossy().to_lowercase()
    }
    a.components().map(key).eq(b.components().map(key))
}

fn inside(path: &Path, root: &Path) -> bool {
    !root.as_os_str().is_empty() && path.ancestors().any(|ancestor| same(ancestor, root))
}

fn overlaps(a: &Path, b: &Path) -> bool {
    inside(a, b) || inside(b, a)
}

fn check_space(parent: &Path, bytes: u64) -> Result<u64, String> {
    let free = available_disk_space_at(parent).ok_or_else(|| t!("profile.space_unknown").into_owned())?;
    if bytes > free {
        return Err(t!("profile.space", need = human_size(bytes), free = human_size(free)).into_owned());
    }
    Ok(free)
}

#[derive(Clone, Copy)]
enum Original {
    Required,
    MayRecreate,
}

impl Environment {
    /// Prefer the private per-account directory on the destination volume.
    /// Otherwise use a sibling outside the watched tree, on that same volume.
    fn stage_parent<'a>(&'a self, destination: &'a Path) -> Result<&'a Path, String> {
        #[cfg(windows)]
        if self.data_dir.components().next() == destination.components().next() {
            return Ok(&self.data_dir);
        }
        destination.parent().ok_or_else(changed)
    }

    fn check(&self) -> Result<(), String> {
        if !self.active
            || self.drive_id.is_empty()
            || self.root.parent().is_none()
            || !self.root.is_absolute()
            || self.root.to_str().is_none()
            || self
                .root
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            || inside(&self.home, &self.root)
            || self
                .folders
                .iter()
                .filter_map(|f| f.path.as_ref())
                .any(|p| inside(&self.root, p))
            || overlaps(&self.root, &bd_ffi::profiles::shared_dir(&self.data_dir))
            || self.other_roots.iter().any(|r| overlaps(&self.root, r))
        {
            return Err(t!("profile.unavailable").into_owned());
        }
        tree::check_location(&self.root, Location::BetterDrive)
    }

    fn check_local(&self, id: Folder, path: &Path, original: Original) -> Result<(), String> {
        if path.to_string_lossy().encode_utf16().count() >= 260 {
            return Err(t!("profile.long_path", path = path.display().to_string()).into_owned());
        }
        if path.to_str().is_none()
            || !path.is_absolute()
            || path.parent().is_none()
            || path.components().any(|c| matches!(c, std::path::Component::ParentDir))
            || inside(&self.home, path)
            || overlaps(path, &bd_ffi::profiles::shared_dir(&self.data_dir))
            || overlaps(path, &self.root)
            || self
                .folders
                .iter()
                .any(|other| other.folder != id && other.path.as_ref().is_some_and(|p| overlaps(path, p)))
        {
            return Err(t!("profile.overlap").into_owned());
        }
        if self.other_roots.iter().any(|root| overlaps(path, root)) {
            return Err(t!("profile.provider").into_owned());
        }
        if matches!(original, Original::MayRecreate) {
            tree::check_location(path.parent().ok_or_else(changed)?, Location::Local)?;
            if !exists(path)? {
                return Ok(());
            }
        }
        tree::check_location(path, Location::Local)
    }

    fn row(&self, live: &LiveFolder, records: &[Record]) -> Row {
        let availability = match live.path.as_deref() {
            None => Availability::Blocked(t!("profile.no_location").into_owned()),
            Some(path) => self.availability(live, path, records),
        };
        Row {
            folder: live.folder,
            path: live.path.clone(),
            availability,
        }
    }

    fn availability(&self, live: &LiveFolder, path: &Path, records: &[Record]) -> Availability {
        if let Some(record) = records.iter().find(|r| r.folder == live.folder) {
            if !record.belongs_to(&self.data_dir)
                || record.drive_id != self.drive_id
                || !record.target.parent().is_some_and(|p| same(p, &self.root))
            {
                return Availability::Blocked(t!("profile.other_account").into_owned());
            }
            if same(path, &record.target) {
                return Availability::Imported(record.clone());
            }
            if record.movement.progressive() && same(path, &record.original) {
                return Availability::Moving(record.clone());
            }
            if !inside(path, &self.root) {
                return Availability::Detached(record.clone());
            }
        }
        if inside(path, &self.root) {
            return Availability::Blocked(t!("profile.already").into_owned());
        }
        if records
            .iter()
            .any(|r| overlaps(path, &r.original) || overlaps(path, &r.target))
        {
            return Availability::Blocked(t!("profile.overlap").into_owned());
        }
        if let Some(reason) = &live.restriction {
            return Availability::Blocked(reason.clone());
        }
        if !self.active {
            return Availability::Blocked(t!("profile.unavailable").into_owned());
        }
        match self.check_local(live.folder, path, Original::Required) {
            Ok(()) => Availability::Local,
            Err(e) => Availability::Blocked(e),
        }
    }

    fn require_imported(&self, record: &Record, journal: &Journal, original: Original) -> Result<(), String> {
        let entry = self
            .folders
            .iter()
            .find(|f| f.folder == record.folder)
            .ok_or_else(changed)?;
        if !matches!(self.row(entry, journal.records()).availability, Availability::Imported(r) if r == *record) {
            return Err(changed());
        }
        if let Some(reason) = &entry.restriction {
            return Err(reason.clone());
        }
        self.check_local(record.folder, &record.original, original)
    }

    fn require_local(&self, id: Folder, path: &Path, records: &[Record]) -> Result<(), String> {
        let live = self.folders.iter().find(|f| f.folder == id).ok_or_else(changed)?;
        if !live.path.as_deref().is_some_and(|p| same(p, path)) {
            return Err(changed());
        }
        match self.availability(live, path, records) {
            Availability::Local => Ok(()),
            Availability::Blocked(reason) => Err(reason),
            _ => Err(changed()),
        }
    }
}

impl Job<'_> {
    fn switch(&self, record: &Record, destination: Location, guards: &[tree::Guard]) -> Result<(), String> {
        let (from, to) = match destination {
            Location::Local => (&record.target, &record.original),
            Location::BetterDrive => (&record.original, &record.target),
        };
        // Progressive moves save positions before the first original disappears.
        // Restoring to a local folder always uses the user's current arrangement.
        let progressive = destination == Location::BetterDrive && record.movement.progressive();
        let layout = if record.folder == Folder::Desktop && !progressive {
            self.system.capture_desktop(from)
        } else {
            None
        };
        tree::check_location(to, destination)?;
        #[cfg(windows)]
        let _target = win_io::hold_directory(to, destination)?;
        for guard in guards {
            guard.unchanged()?;
        }
        self.system.redirect(record.folder, from, to)?;
        if let Some(layout) = layout {
            self.system.restore_desktop(to, layout);
        }
        Ok(())
    }

    fn check_cancel(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(cancelled());
        }
        Ok(())
    }

    pub(crate) fn run(&self, request: Request) -> Result<Response, String> {
        let env = if matches!(request, Request::List) {
            self.system.inspect_for_space()?
        } else {
            self.system.inspect()?
        };
        if self.engine.data_dir() != Some(env.data_dir.as_path()) {
            return Err(changed());
        }
        if matches!(
            request,
            Request::Preview { .. }
                | Request::Import(_)
                | Request::Restore(_)
                | Request::Resume(_)
                | Request::FinishBackup(_)
        ) {
            env.check()?;
        }
        self.check_cancel()?;
        match request {
            Request::List => {
                let records = known_folders::read(&env.data_dir).map_err(journal_error)?;
                if !env.active && !records.iter().any(|r| r.belongs_to(&env.data_dir)) {
                    return Ok(Response::Inactive);
                }
                let blocked = env.check().err();
                let rows = env
                    .folders
                    .iter()
                    .map(|folder| {
                        let mut row = env.row(folder, &records);
                        if let Some(reason) = blocked
                            .as_ref()
                            .filter(|_| matches!(row.availability, Availability::Local))
                        {
                            row.availability = Availability::Blocked(reason.clone());
                        }
                        row
                    })
                    .collect();
                let incomplete = tree::incomplete_copies(&env, &records)?;
                Ok(Response::List { rows, incomplete })
            }
            Request::Preview { selection, upload } => {
                let records = known_folders::read(&env.data_dir).map_err(journal_error)?;
                self.preview(&env, &records, &selection, upload).map(Response::Preview)
            }
            Request::Import(preview) => self.import(&env, preview),
            Request::Resume(record) => self.resume(&env, &record),
            Request::FinishBackup(record) => self.finish_backup(&env, &record),
            Request::Restore(record) => self.restore(&env, &record),
            Request::UseOriginal(record) => {
                // Emergency exit when the drive or its placeholders cannot be
                // read. Use only a still-present original, never a partial copy.
                if !record.movement.can_use_original() {
                    return Err(t!("profile.no_original").into_owned());
                }
                let mut journal = Journal::open(&env.data_dir).map_err(journal_error)?;
                let live = self.system.inspect()?;
                live.require_imported(&record, &journal, Original::Required)?;
                self.check_cancel()?;
                self.switch(&record, Location::Local, &[])?;
                journal.forget(&record).map_err(journal_error)?;
                Ok(Response::UsedOriginal)
            }
            Request::Forget(record) => {
                let mut journal = Journal::open(&env.data_dir).map_err(journal_error)?;
                let live = self.system.inspect()?;
                if !live.folders.iter().any(|f| {
                    matches!(live.row(f, journal.records()).availability,
                    Availability::Detached(r) | Availability::Moving(r) if r == record)
                }) {
                    return Err(changed());
                }
                let _lock = inventory::lock_to_forget(&env.data_dir, &record)?;
                journal.forget(&record).map_err(journal_error)?;
                Ok(Response::Forgotten)
            }
        }
    }

    fn preview(
        &self,
        env: &Environment,
        records: &[Record],
        selection: &[(Folder, PathBuf)],
        estimated_upload: u64,
    ) -> Result<Preview, String> {
        if selection.is_empty() || selection.len() > Folder::ALL.len() {
            return Err(changed());
        }
        let catalog = Catalog::load(self.engine, env, CatalogRead::Review(estimated_upload))?;
        let mut items: Vec<Item> = Vec::new();
        let mut files = 0u64;
        let mut bytes = 0u64;
        let mut upload = 0u64;
        // The small working set also needs space for file system entries,
        // the sealed manifest and journal. This is a mode-selection estimate
        // only. Never reserve or allocate a second payload in progressive mode.
        let mut overhead = 1024 * 1024u64;
        for (folder, source) in selection {
            self.check_cancel()?;
            if items.iter().any(|item| item.record.folder == *folder) {
                return Err(changed());
            }
            env.require_local(*folder, source, records)?;
            let target = catalog.destination(env, *folder)?;
            let summary = inspect_tree(self, source, Some((*folder, &target, &catalog.prefs)))?;
            files = files.saturating_add(summary.files);
            bytes = bytes.saturating_add(summary.bytes);
            upload = upload.saturating_add(summary.upload);
            overhead = overhead
                .saturating_add(summary.entries.saturating_mul(2048))
                .saturating_add(summary.path_bytes.saturating_mul(2));
            items.push(Item {
                record: Record {
                    folder: *folder,
                    movement: MoveState::Keep,
                    account: bd_ffi::profiles::number(&env.data_dir),
                    drive_id: env.drive_id.clone(),
                    remote_id: String::new(),
                    original: source.clone(),
                    target,
                },
                summary,
            });
        }
        let disk_free = self
            .system
            .available_space(&env.root)
            .ok_or_else(|| t!("profile.space_unknown").into_owned())?;
        if disk_free == 0 || self.system.available_space(&env.data_dir) == Some(0) {
            return Err(t!("profile.metadata_space").into_owned());
        }
        let mode = if bytes.saturating_add(overhead) > disk_free {
            ImportMode::Progressive
        } else {
            ImportMode::Copy
        };
        catalog.check_quota(upload)?;
        Ok(Preview {
            mode,
            account: catalog.account,
            items,
            files,
            bytes,
            cloud_free: catalog.cloud_free,
            disk_free,
        })
    }

    fn import(&self, env: &Environment, approved: Preview) -> Result<Response, String> {
        // The uninstaller holds this *separate* file exclusively until it
        // exits. Its own unmount helper still needs to take the journal lock.
        #[cfg(windows)]
        let _install_guard = bd_model::private_fs::open_private(
            &bd_ffi::profiles::shared_dir(&env.data_dir).join("profile-install.lock"),
        )
        .map_err(journal_error)?;
        let mut journal = Journal::open(&env.data_dir).map_err(journal_error)?;
        let selection = approved
            .items
            .iter()
            .map(|item| (item.record.folder, item.record.original.clone()))
            .collect::<Vec<_>>();
        let current = self.preview(env, journal.records(), &selection, approved.space_check().upload)?;
        if approved.items != current.items || approved.account != current.account {
            return Err(changed());
        }
        if approved.mode != current.mode {
            // A different publication/removal order requires fresh consent.
            return Ok(Response::Preview(current));
        }

        let mut results = Vec::new();
        for item in current.items {
            let result = self.check_cancel().and_then(|()| match current.mode {
                ImportMode::Copy => self.import_one(env, &mut journal, &item),
                ImportMode::Progressive => self.queue_progressive(env, &mut journal, &item),
            });
            results.push(Outcome {
                folder: item.record.folder,
                mode: current.mode,
                result,
            });
        }
        Ok(Response::Imported(results))
    }

    fn import_one(&self, env: &Environment, journal: &mut Journal, item: &Item) -> Result<(), String> {
        let record = &item.record;
        let staging_parent = env.stage_parent(&env.root)?;
        let prefs = Catalog::load(self.engine, env, CatalogRead::Cached)?.prefs;
        let mut stage = stage_tree(
            self,
            &record.original,
            staging_parent,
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
        if catalog.prefs != prefs || catalog.destination(&live, record.folder)? != record.target {
            return Err(changed());
        }
        self.check_cancel()?;
        stage.unchanged()?;
        let mut record = catalog.reserve(record)?;
        self.check_cancel()?;
        let (movement, mut inventory) = stage
            .inventory
            .take()
            .ok_or_else(changed)?
            .save(&env.data_dir, &record)?;
        record.movement = movement;
        // Past this point finish the one switch, even if cancellation arrives.
        // If the process dies, the live shell path decides whether to offer
        // Restore or just dismiss an interrupted attempt. Never delete user data.
        journal.remember(record.clone()).map_err(journal_error)?;
        inventory.disable_cleanup(true);
        let watch = match tree::publish(stage, &record.target) {
            Ok(watch) => watch,
            Err(e) => {
                journal.forget(&record).map_err(journal_error)?;
                return Err(e);
            }
        };
        self.switch(&record, Location::BetterDrive, &[watch]).map_err(|error| {
            t!(
                "profile.switch_failed",
                path = record.target.display().to_string(),
                error = error
            )
            .into_owned()
        })
    }

    fn resume(&self, env: &Environment, record: &Record) -> Result<Response, String> {
        if record.movement.progressive() {
            return Err(changed());
        }
        let journal = Journal::open(&env.data_dir).map_err(journal_error)?;
        let check_live = |live: &Environment| -> Result<(), String> {
            live.check()?;
            let entry = live
                .folders
                .iter()
                .find(|f| f.folder == record.folder)
                .ok_or_else(changed)?;
            if !matches!(live.row(entry, journal.records()).availability, Availability::Detached(r) if r == *record)
                || !entry.path.as_ref().is_some_and(|p| same(p, &record.original))
            {
                return Err(changed());
            }
            if let Some(reason) = &entry.restriction {
                return Err(reason.clone());
            }
            live.check_local(record.folder, &record.original, Original::Required)?;
            tree::check_location(&record.target, Location::BetterDrive)
        };
        check_live(env)?;
        let catalog = Catalog::load(self.engine, env, CatalogRead::Refresh)?;
        catalog.confirm(record)?;
        self.system.hydrate(&record.target, self.cancel, self.progress)?;
        self.check_cancel()?;
        let watches = tree::verify_published(self, record, &catalog.prefs, None)?;
        check_live(&self.system.inspect()?)?;
        let current = Catalog::load(self.engine, env, CatalogRead::BeforeSwitch)?;
        if current.prefs != catalog.prefs || current.root_id != catalog.root_id {
            return Err(changed());
        }
        current.confirm(record)?;
        self.check_cancel()?;
        self.switch(record, Location::BetterDrive, &watches)?;
        Ok(Response::Imported(vec![Outcome {
            folder: record.folder,
            mode: ImportMode::Copy,
            result: Ok(()),
        }]))
    }

    /// Old versions promised to keep a backup. Only after a separate explicit
    /// confirmation, verify both trees from scratch and enroll that backup.
    fn finish_backup(&self, env: &Environment, record: &Record) -> Result<Response, String> {
        if record.movement != MoveState::Keep {
            return Err(changed());
        }
        let mut journal = Journal::open(&env.data_dir).map_err(journal_error)?;
        env.require_imported(record, &journal, Original::Required)?;
        let catalog = Catalog::load(self.engine, env, CatalogRead::Refresh)?;
        catalog.confirm(record)?;
        self.system.hydrate(&record.target, self.cancel, self.progress)?;
        let mut inventory = inventory::Inventory::new(&env.data_dir)?;
        let watches = tree::verify_published(self, record, &catalog.prefs, Some(&mut inventory))?;
        let live = self.system.inspect()?;
        live.check()?;
        live.require_imported(record, &journal, Original::Required)?;
        self.check_cancel()?;
        for guard in &watches {
            guard.unchanged()?;
        }
        let (state, mut inventory) = inventory.save(&env.data_dir, record)?;
        journal.transition(record, state).map_err(journal_error)?;
        inventory.disable_cleanup(true);
        Ok(Response::Imported(vec![Outcome {
            folder: record.folder,
            mode: ImportMode::Copy,
            result: Ok(()),
        }]))
    }

    fn restore(&self, env: &Environment, record: &Record) -> Result<Response, String> {
        let mut journal = Journal::open(&env.data_dir).map_err(journal_error)?;
        let check_live = |live: &Environment| -> Result<(), String> {
            live.check()?;
            tree::check_location(&record.target, Location::BetterDrive)?;
            live.require_imported(record, &journal, Original::MayRecreate)
        };
        check_live(env)?;
        self.system.hydrate(&record.target, self.cancel, self.progress)?;
        self.check_cancel()?;
        let summary = inspect_tree(self, &record.target, None)?;
        let parent = record.original.parent().ok_or_else(changed)?;
        check_space(parent, summary.bytes)?;
        let stage = stage_tree(
            self,
            &record.target,
            env.stage_parent(&record.original)?,
            None,
            &summary,
        )?;
        check_live(&self.system.inspect()?)?;
        self.check_cancel()?;

        // Keep both versions even if an old app kept writing at the original
        // path, or a file was deleted from BetterDrive after the import.
        stage.unchanged()?;
        let archive = tree::archive_original(&record.original)?;
        let watch = match tree::publish(stage, &record.original) {
            Ok(watch) => watch,
            Err(e) => {
                if let Some(backup) = &archive {
                    tree::move_new(backup, &record.original)
                        .map_err(|error| format!("{e} · {error} · {} {}", t!("profile.archive"), backup.display()))?;
                }
                return Err(e);
            }
        };
        if let Err(e) = self.switch(record, Location::Local, &[watch]) {
            return Err(match archive {
                Some(saved) => format!("{e} · {} {}", t!("profile.archive"), saved.display()),
                None => e,
            });
        }
        journal.forget(record).map_err(journal_error)?;
        Ok(Response::Restored(archive))
    }
}

/// A separate, non-provider process can list partial directories and request
/// hydration. Unlike a best-effort bulk download, fail on *any* unreadable entry.
#[cfg(windows)]
pub(crate) fn hydrate_for_restore(
    root: &Path,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64, u64, &str),
) -> Result<u64, String> {
    use std::io::Read as _;

    let data = dirs::data_local_dir().ok_or_else(changed)?.join("BetterDrive");
    if !known_folders::read(&data)
        .map_err(journal_error)?
        .iter()
        .any(|r| same(&r.target, root))
    {
        return Err(changed());
    }
    tree::check_location(root, Location::BetterDrive)?;
    let mut stack = vec![root.to_path_buf()];
    let mut buffer = vec![0u8; 1024 * 1024];
    let (mut files, mut bytes) = (0, 0u64);
    while let Some(dir) = stack.pop() {
        let _dir = win_io::hold_directory(&dir, Location::BetterDrive)?;
        for entry in std::fs::read_dir(&dir).map_err(|e| io_error(&dir, e))? {
            if cancel.load(Ordering::Relaxed) {
                return Err(cancelled());
            }
            let path = entry.map_err(|e| io_error(&dir, e))?.path();
            let meta = path.symlink_metadata().map_err(|e| io_error(&path, e))?;
            win_io::check_entry(&path, &meta, Location::BetterDrive, win_io::Readiness::Metadata)?;
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() {
                let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(changed)?;
                progress(files, bytes, name);
                if !bd_cloudfiles::takeover::is_fully_hydrated_on_disk(&path) {
                    let mut file = std::fs::File::open(&path).map_err(|e| io_error(&path, e))?;
                    let mut read = 0u64;
                    loop {
                        if cancel.load(Ordering::Relaxed) {
                            return Err(cancelled());
                        }
                        let n = file.read(&mut buffer).map_err(|e| io_error(&path, e))?;
                        if n == 0 {
                            break;
                        }
                        read += n as u64;
                        progress(files, bytes.saturating_add(read), name);
                    }
                    if read != meta.len() {
                        return Err(changed());
                    }
                }
                bytes = bytes.saturating_add(meta.len());
                files += 1;
            } else {
                return Err(tree::unsafe_entry(&path));
            }
        }
    }
    Ok(bytes)
}

#[derive(Clone, Debug)]
pub(crate) struct MoveReport {
    pub record: Record,
    pub waiting: Option<String>,
}

impl Job<'_> {
    /// Called by the per-account background loop, including after a restart.
    /// No waiting folder may prevent an independent folder from completing.
    #[cfg(test)]
    pub(crate) fn check_moves(&self) -> Result<Vec<MoveReport>, String> {
        self.check_moves_with(&Default::default(), |_| {})
    }

    pub(crate) fn check_moves_with(
        &self,
        network: &bd_ffi::known_folders::online::CancelToken,
        mut started: impl FnMut(Option<Folder>),
    ) -> Result<Vec<MoveReport>, String> {
        use bd_ffi::known_folders::online::Online;
        let dir = self.engine.data_dir().ok_or_else(changed)?;
        let records = known_folders::read(dir).map_err(journal_error)?;
        let pending = records.iter().filter(|r| r.belongs_to(dir) && r.movement.pending());
        let mut reports = Vec::new();
        for record in pending {
            if self.cancel.load(Ordering::Acquire) {
                // Preserve completed reports when interrupted between folders.
                break;
            }
            let env = self.system.inspect()?;
            if !env.folders.iter().any(|f| {
                f.folder == record.folder
                    && f.path.as_ref().is_some_and(|p| {
                        same(p, &record.target) || (record.movement.progressive() && same(p, &record.original))
                    })
            }) {
                // A failed shell switch requires explicit recovery first.
                continue;
            }
            let bridge = self.engine.as_bridge().ok_or_else(changed)?;
            started(record.movement.progressive().then_some(record.folder));
            let result = Online::new(bridge, network)
                .map_err(|_| t!("profile.wait_server").into_owned())
                .and_then(|client| {
                    if record.movement.progressive() {
                        self.progress_move(record, &client)
                    } else {
                        self.finish_move(record, &client)
                    }
                });
            match result {
                Ok(updated) => reports.push(MoveReport {
                    record: updated,
                    waiting: None,
                }),
                Err(reason) => {
                    // Failure may have happened after the durable transition to
                    // Removing. Never display the old full-backup option then.
                    if let Some(current) = known_folders::read(dir)
                        .map_err(journal_error)?
                        .into_iter()
                        .find(|r| r.folder == record.folder && r.belongs_to(dir) && r.remote_id == record.remote_id)
                    {
                        reports.push(MoveReport {
                            record: current,
                            waiting: (!self.cancel.load(Ordering::Acquire)).then_some(reason),
                        });
                    }
                }
            }
        }
        Ok(reports)
    }
}
