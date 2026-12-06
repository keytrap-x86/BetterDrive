//! The Cloud Files side: registration, placeholders, downloads.

use std::collections::{HashMap, HashSet, VecDeque};
use std::os::windows::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use cloud_filter::error::{CResult, CloudErrorKind};
use cloud_filter::filter::{info, ticket, Request, StateWatchEvent, SyncFilter};
use cloud_filter::metadata::Metadata;
use cloud_filter::placeholder::{ConvertOptions, Placeholder, UpdateOptions};
use cloud_filter::placeholder_create_info::{BatchCreate as _, PlaceholderCreateInfo};
use cloud_filter::root::{
    Connection, HydrationType, PopulationType, SecurityId, Session, SyncRootId, SyncRootIdBuilder, SyncRootInfo,
};
use cloud_filter::utility::{FileTime, WriteAt as _};

use crate::{chunks, mark, read_mark, Entry, Presentation, Refreshed, Sent, Source, SETTLE};

/// Two refusals of the same change closer than this are one attempt.
const REPEAT: std::time::Duration = std::time::Duration::from_secs(2);
/// Set on a folder whose content Windows has not asked for yet.
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
/// `ERROR_FILE_EXISTS` and `ERROR_ALREADY_EXISTS`, as HRESULTs.
const ALREADY_THERE: [u32; 2] = [0x8007_0050, 0x8007_00B7];

#[derive(Debug)]
pub enum Error {
    /// Windows refused a step; the text says which one.
    System(String),
    /// The source could not answer.
    Source(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::System(text) | Error::Source(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for Error {}

fn system<E: std::fmt::Display>(step: &'static str) -> impl FnOnce(E) -> Error {
    move |e| Error::System(format!("{step}: {e}"))
}

/// A folder served by this process. Dropping it stops serving: the folder
/// and its placeholders stay, and files not yet downloaded cannot be opened
/// until the next [`mount`].
pub struct Mount {
    connection: Connection<Filter>,
    path: PathBuf,
    /// Tells the thread that fills folders ahead to stop.
    stop: Arc<AtomicBool>,
}

impl Drop for Mount {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Folders created by a refresh, waiting to be filled ahead.
type Unfilled = Arc<Mutex<VecDeque<(PathBuf, Entry)>>>;

/// Fills the folders before anyone opens them, as OneDrive does: File
/// Explorer decides when it opens a folder whether to show the cloud status
/// of its items, and shows none for a folder whose content only arrives
/// while it is being opened. Only names, sizes and dates are written, never
/// a file's content. Folders Windows asks for in the meantime are answered
/// as before. Runs on its own thread until the folder stops being served.
fn fill_ahead(root: PathBuf, root_id: String, source: Arc<dyn Source>, unfilled: Unfilled, stop: Arc<AtomicBool>) {
    let fill = |dir: &Path, id: &str, own: Option<&Entry>, queue: &mut VecDeque<(PathBuf, Entry)>| {
        let Ok(entries) = source.children(id) else { return };
        // An empty folder is one nobody opened yet. (This process serves the
        // folder: to it, a folder never tells whether Windows listed it, and
        // looking inside does not ask for its content.)
        let empty = std::fs::read_dir(dir).is_ok_and(|mut items| items.next().is_none());
        if empty && !entries.is_empty() {
            let mut batch: Vec<_> = entries.iter().map(placeholder).collect();
            let made = batch.create(dir);
            if std::env::var_os("BD_TRACE").is_some() {
                eprintln!(
                    "fill {dir:?}: listed {} -> {:?} {:?}",
                    listed(dir),
                    made.as_ref().map(|_| ()).map_err(|e| e.to_string()),
                    batch
                        .iter()
                        .map(|p| p.result().map_err(|e| e.to_string()))
                        .collect::<Vec<_>>()
                );
            }
            if made.is_err() {
                // Some were there already: the others one by one.
                for entry in &entries {
                    if std::fs::symlink_metadata(dir.join(&entry.name)).is_err() {
                        let _ = placeholder(entry).create(dir);
                    }
                }
            }
            // The folder is complete: Windows need not ask for its content.
            if let Some(own) = own {
                let _ = Placeholder::open(dir).and_then(|mut folder| {
                    let blob = mark(own);
                    let options = UpdateOptions::default().blob(&blob).mark_in_sync().has_no_children();
                    folder.update(options, None).map(|_| ())
                });
            }
        }
        for entry in entries.into_iter().filter(|entry| entry.is_folder) {
            queue.push_back((dir.join(&entry.name), entry));
        }
    };
    let mut queue = VecDeque::new();
    fill(&root, &root_id, None, &mut queue);
    loop {
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let next = queue.pop_front().or_else(|| unfilled.lock().unwrap().pop_front());
        match next {
            Some((dir, entry)) => {
                fill(&dir, &entry.id, Some(&entry), &mut queue);
                // Leaves the disk and the processor to whoever is working.
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            // Everything is filled: wait for folders a refresh brings.
            None => std::thread::sleep(std::time::Duration::from_secs(2)),
        }
    }
}

impl Mount {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Brings the folders Windows already listed in line with the source:
    /// new items appear, gone items disappear, renamed items are renamed and
    /// changed files will be downloaded again. Folders never opened are not
    /// touched: Windows asks for them when they are opened.
    pub fn refresh(&self) -> Result<Refreshed, Error> {
        let filter = self.connection.filter();
        filter.stale.store(false, Ordering::SeqCst);
        let mut done = Refreshed::default();
        reconcile(&self.path, &filter.root_id, filter, &mut done)?;
        Ok(done)
    }

    /// Sends to the source what was created or modified in the folder since
    /// the last call. Cheap when nothing happened: call it every few seconds.
    pub fn send_local_changes(&self) -> Sent {
        let filter = self.connection.filter();
        let mut touched: Vec<PathBuf> = filter.touched.lock().unwrap().drain().collect();
        // A folder before what it contains.
        touched.sort_by_key(|path| path.components().count());
        let mut sent = Sent::default();
        let mut queue: std::collections::VecDeque<PathBuf> = touched.into();
        while let Some(path) = queue.pop_front() {
            match filter.send_one(&path, &mut queue) {
                Outcome::Nothing => {}
                Outcome::Created => sent.created += 1,
                Outcome::Replaced => sent.replaced += 1,
                Outcome::Refused => sent.refused += 1,
                Outcome::Wait => {
                    sent.waiting += 1;
                    filter.touched.lock().unwrap().insert(path);
                }
            }
        }
        sent
    }

    /// True when a change applied locally failed in the source: the folder
    /// no longer matches it and a [`Mount::refresh`] is due.
    /// What could not be done since the last call, in words, for a journal.
    pub fn take_notes(&self) -> Vec<String> {
        std::mem::take(&mut *self.connection.filter().notes.lock().unwrap())
    }

    pub fn is_stale(&self) -> bool {
        self.connection.filter().stale.load(Ordering::SeqCst)
    }
}

fn identity(presentation: &Presentation) -> Result<SyncRootId, Error> {
    Ok(SyncRootIdBuilder::new(&presentation.provider)
        .user_security_id(SecurityId::current_user().map_err(system("current user"))?)
        .account_name(&presentation.account)
        .build())
}

/// Registers `path` (an existing folder on an NTFS volume, empty the first
/// time) as an on-demand folder and starts answering Windows for it.
/// `root_id` is the identifier of the source's root folder.
pub fn mount(path: &Path, presentation: &Presentation, root_id: &str, source: Arc<dyn Source>) -> Result<Mount, Error> {
    let id = identity(presentation)?;
    if !id.is_registered().map_err(system("reading the registration"))? {
        id.register(
            SyncRootInfo::default()
                .with_display_name(&presentation.display_name)
                .with_icon(&presentation.icon)
                .with_version(&presentation.version)
                // A file is downloaded whole the first time it is read.
                .with_hydration_type(HydrationType::Full)
                // A folder is listed the first time it is opened.
                .with_population_type(PopulationType::Full)
                .with_path(path)
                .map_err(system("folder path"))?,
        )
        .map_err(system("registering the folder"))?;
    }
    let unfilled = Unfilled::default();
    let stop = Arc::new(AtomicBool::new(false));
    let ahead = (
        path.to_owned(),
        root_id.to_owned(),
        source.clone(),
        unfilled.clone(),
        stop.clone(),
    );
    let filter = Filter {
        source,
        root_id: root_id.to_owned(),
        root: path.to_owned(),
        unfilled,
        own: Mutex::new(HashSet::new()),
        pending: Mutex::new(HashMap::new()),
        stale: AtomicBool::new(false),
        last_refusal: Mutex::new(None),
        notes: Mutex::new(Vec::new()),
        touched: Mutex::new(HashSet::new()),
    };
    let connection = Session::new()
        .connect(path, filter)
        .map_err(system("connecting to the folder"))?;
    std::thread::spawn(move || fill_ahead(ahead.0, ahead.1, ahead.2, ahead.3, ahead.4));
    Ok(Mount {
        connection,
        path: path.to_owned(),
        stop,
    })
}

/// Is the folder of this presentation registered with Windows?
pub fn is_registered(presentation: &Presentation) -> Result<bool, Error> {
    identity(presentation)?
        .is_registered()
        .map_err(system("reading the registration"))
}

/// Removes the registration. Files already downloaded become ordinary
/// files; the others disappear from the folder. Nothing changes in the source.
pub fn unregister(presentation: &Presentation) -> Result<(), Error> {
    let id = identity(presentation)?;
    if id.is_registered().map_err(system("reading the registration"))? {
        id.unregister().map_err(system("removing the registration"))?;
    }
    Ok(())
}

/// Has Windows already asked for this folder's content?
fn listed(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_OPEN == 0)
        .unwrap_or(false)
}

/// The mark of a placeholder, or `None` for anything that is not one of ours.
fn mark_at(path: &Path) -> Option<Vec<u8>> {
    let info = Placeholder::open(path).ok()?.info().ok()??;
    (!info.blob().is_empty()).then(|| info.blob().to_vec())
}

/// Turns an ordinary file into one of ours, known as sent: it carries the
/// mark and counts as in sync. Tries the ways Windows offers to open it, and
/// says what each one answered when none works.
fn mark_file(path: &Path, blob: Vec<u8>) -> Result<(), String> {
    let options = || ConvertOptions::default().blob(blob.clone()).mark_in_sync();
    let mut said = Vec::new();
    let ways: [(&str, Box<dyn Fn() -> Result<Placeholder, String>>); 3] = [
        (
            "write",
            Box::new(|| {
                Placeholder::options()
                    .write_access()
                    .open(path)
                    .map_err(|e| e.to_string())
            }),
        ),
        (
            "exclusive",
            Box::new(|| {
                Placeholder::options()
                    .exclusive()
                    .write_access()
                    .open(path)
                    .map_err(|e| e.to_string())
            }),
        ),
        (
            "file",
            Box::new(|| {
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
                    .map(Placeholder::from)
                    .map_err(|e| e.to_string())
            }),
        ),
    ];
    for (way, open) in ways {
        let converted = open().and_then(|mut placeholder| {
            placeholder
                .convert_to_placeholder(options(), None)
                .map(|_| ())
                .map_err(|e| e.to_string())
        });
        match converted {
            Ok(()) => return Ok(()),
            Err(e) => said.push(format!("{way}: {e}")),
        }
    }
    Err(said.join("; "))
}

/// Runs a change of mark on a file of ours. The handle Windows lends for this
/// stops being valid as soon as another program opens the file, so an
/// ordinary handle is tried when it does.
fn with_mark<F, E>(path: &Path, change: F) -> Result<(), String>
where
    F: Fn(&mut Placeholder) -> Result<(), E>,
    E: std::fmt::Display,
{
    let lent = Placeholder::options()
        .write_access()
        .open(path)
        .map_err(|e| e.to_string())
        .and_then(|mut placeholder| change(&mut placeholder).map_err(|e| e.to_string()));
    let first = match lent {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    let plain = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map(Placeholder::from)
        .map_err(|e| e.to_string())
        .and_then(|mut placeholder| change(&mut placeholder).map_err(|e| e.to_string()));
    plain.map_err(|second| format!("{first}; then {second}"))
}

/// Names are compared as Windows does: without regard to case.
fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// True when no byte of the file was written since it was downloaded.
fn unmodified(path: &Path) -> bool {
    Placeholder::open(path)
        .ok()
        .and_then(|p| p.info().ok().flatten())
        .is_some_and(|i| i.modified_data_size() == 0)
}

/// True for a placeholder of ours that holds no unsent local change.
fn in_sync(path: &Path) -> bool {
    Placeholder::open(path)
        .ok()
        .and_then(|p| p.info().ok().flatten())
        .is_some_and(|i| !i.blob().is_empty() && i.is_in_sync())
}

/// Frees the disk space of every file under `root` that is safely at the
/// source: its content is removed here and downloaded again when opened.
/// Files changed here and not sent, and files in use, are left alone.
/// Returns how many files were freed and their bytes.
pub fn free_space(root: &Path) -> (u64, u64) {
    // One file, from its menu.
    if root.is_file() {
        return free_file(root).map_or((0, 0), |bytes| (1, bytes));
    }
    let mut freed = (0, 0);
    let mut folders = vec![root.to_owned()];
    while let Some(dir) = folders.pop() {
        // A folder never opened holds nothing on disk.
        if !listed(&dir) {
            continue;
        }
        let Ok(children) = std::fs::read_dir(&dir) else {
            continue;
        };
        for child in children.flatten() {
            let path = child.path();
            if path.is_dir() {
                folders.push(path);
            } else if let Some(bytes) = free_file(&path) {
                freed.0 += 1;
                freed.1 += bytes;
            }
        }
    }
    freed
}

/// Removes the content of one file that is safely in the source. Returns the
/// bytes freed, `None` when the file was left as it is.
fn free_file(path: &Path) -> Option<u64> {
    let info = Placeholder::open(path).ok().and_then(|p| p.info().ok().flatten())?;
    let on_disk = info.on_disk_data_size().max(0) as u64;
    if info.blob().is_empty() || !info.is_in_sync() || on_disk == 0 {
        return None;
    }
    let blob = info.blob().to_vec();
    Placeholder::options()
        .exclusive()
        .write_access()
        .open(path)
        .and_then(|mut placeholder| {
            let options = UpdateOptions::default()
                .blob(&blob)
                .dehydrate()
                .mark_in_sync()
                .update_if_in_sync();
            placeholder.update(options, None).map(|_| ())
        })
        .ok()
        .map(|()| on_disk)
}

/// Removes an item that is gone from the source, keeping anything that only
/// exists here: new files, and files modified since they were downloaded.
/// True when nothing is left.
fn remove_synced(path: &Path) -> bool {
    if !path.is_dir() {
        return in_sync(path) && std::fs::remove_file(path).is_ok();
    }
    let mut empty = true;
    if let Ok(children) = std::fs::read_dir(path) {
        for child in children.flatten() {
            empty &= remove_synced(&child.path());
        }
    }
    empty && std::fs::remove_dir(path).is_ok()
}

fn reconcile(dir: &Path, folder_id: &str, filter: &Filter, done: &mut Refreshed) -> Result<(), Error> {
    if !listed(dir) {
        return Ok(());
    }
    let source = filter.source.as_ref();
    let wanted = source.children(folder_id).map_err(Error::Source)?;
    let by_id: HashMap<&str, &Entry> = wanted.iter().map(|e| (e.id.as_str(), e)).collect();
    let mut present = HashSet::new();
    for item in std::fs::read_dir(dir).map_err(system("reading the folder"))? {
        let item = item.map_err(system("reading the folder"))?;
        let mut path = item.path();
        // Anything without a mark was put there by someone else: leave it.
        let Some(found) = mark_at(&path) else { continue };
        let Some((id, version)) = read_mark(&found) else {
            continue;
        };
        let Some(entry) = by_id.get(id).copied() else {
            // Gone from the source. What was changed here and not sent stays.
            if filter.as_own(id, || remove_synced(&path)) {
                done.removed += 1;
            } else {
                filter.note(format!("kept {}: changed here and gone from OneDrive", path.display()));
                done.skipped += 1;
            }
            continue;
        };
        present.insert(id.to_owned());
        if item.file_name().to_string_lossy() != entry.name.as_str() {
            let target = dir.join(&entry.name);
            if let Err(e) = filter.as_own(id, || std::fs::rename(&path, &target)) {
                filter.note(format!("renaming {}: {e}", path.display()));
                done.skipped += 1;
                continue;
            }
            done.renamed += 1;
            path = target;
        }
        if entry.is_folder {
            reconcile(&path, &entry.id, filter, done)?;
        } else if version != entry.version {
            let new_mark = mark(entry);
            // Dropping the local copy needs the file for ourselves alone.
            let changed = Placeholder::options()
                .write_access()
                .exclusive()
                .open(&path)
                .and_then(|mut placeholder| {
                    let options =
                    // Never over a local change that was not sent.
                    UpdateOptions::default()
                        .metadata(metadata(entry))
                        .blob(&new_mark)
                        .dehydrate()
                        .mark_in_sync()
                        .update_if_in_sync();
                    placeholder.update(options, None).map(|_| ())
                });
            match changed {
                Ok(()) => done.updated += 1,
                Err(e) => {
                    filter.note(format!("updating {}: {e}", path.display()));
                    done.skipped += 1
                }
            }
        }
    }
    for entry in wanted.iter().filter(|e| !present.contains(&e.id)) {
        // A file sent from here whose mark could not be written: the same
        // name and size at the source make it that item.
        let local = dir.join(&entry.name);
        if !entry.is_folder && std::fs::metadata(&local).is_ok_and(|m| m.is_file() && m.len() == entry.size) {
            match mark_file(&local, mark(entry)) {
                Ok(()) => continue,
                Err(e) => {
                    filter.note(format!("marking {}: {e}", local.display()));
                    done.skipped += 1;
                    continue;
                }
            }
        }
        match placeholder(entry).create(dir) {
            Ok(_) => {
                done.created += 1;
                if entry.is_folder {
                    filter
                        .unfilled
                        .lock()
                        .unwrap()
                        .push_back((dir.join(&entry.name), entry.clone()));
                }
            }
            Err(e) => {
                filter.note(format!("creating {} in {}: {e}", entry.name, dir.display()));
                done.skipped += 1
            }
        }
    }
    Ok(())
}

/// Windows does not tell paths apart by case.
fn same_path(a: &Path, b: &Path) -> bool {
    a.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
}

/// A change Windows was allowed to make, to repeat in the source once done.
enum Pending {
    Delete,
    Move { parent_id: String, name: String },
}

struct Filter {
    source: Arc<dyn Source>,
    root_id: String,
    root: PathBuf,
    /// Folders a refresh created, for the thread that fills folders ahead.
    unfilled: Unfilled,
    /// Items a refresh is changing right now: those changes come from the
    /// source and must never be sent back to it.
    own: Mutex<HashSet<String>>,
    /// Changes allowed and not yet reported as done, by item.
    pending: Mutex<HashMap<String, Pending>>,
    stale: AtomicBool,
    last_refusal: Mutex<Option<(String, std::time::Instant)>>,
    notes: Mutex<Vec<String>>,
    /// Paths where something changed locally, to look at.
    touched: Mutex<HashSet<PathBuf>>,
}

/// What became of one local path.
enum Outcome {
    Nothing,
    Created,
    Replaced,
    Refused,
    Wait,
}

/// Is someone still writing this file? Opening it for ourselves alone fails
/// while another program holds it.
fn busy(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt as _;
    let recent = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_some_and(|age| age < SETTLE);
    recent || std::fs::OpenOptions::new().read(true).share_mode(0).open(path).is_err()
}

impl Filter {
    fn note(&self, text: String) {
        let mut notes = self.notes.lock().unwrap();
        // A journal, not a log: the oldest lines go first.
        if notes.len() >= 200 {
            notes.remove(0);
        }
        notes.push(text);
    }

    /// Looks at one local path and sends what is new or modified there.
    fn send_one(&self, path: &Path, queue: &mut std::collections::VecDeque<PathBuf>) -> Outcome {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return Outcome::Nothing;
        };
        if same_path(path, &self.root) {
            return Outcome::Nothing;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let found = mark_at(path);
        let known = found.as_deref().and_then(read_mark);
        if meta.is_dir() {
            if known.is_some() {
                return Outcome::Nothing;
            }
            let Some(parent_id) = path.parent().and_then(|p| self.folder_id(p)) else {
                return Outcome::Wait;
            };
            return match self.source.create_folder(&parent_id, &name) {
                Ok(entry) => {
                    let converted = Placeholder::open(path).and_then(|mut placeholder| {
                        placeholder
                            .convert_to_placeholder(ConvertOptions::default().blob(mark(&entry)).mark_in_sync(), None)
                            .map(|_| ())
                    });
                    if let Err(e) = converted {
                        self.note(format!("marking folder {}: {e}", path.display()));
                        self.stale.store(true, Ordering::SeqCst);
                    }
                    // What was put in it meanwhile is next.
                    if let Ok(children) = std::fs::read_dir(path) {
                        queue.extend(children.flatten().map(|child| child.path()));
                    }
                    Outcome::Created
                }
                Err(reason) => {
                    self.source.refused("create_folder", &name, &reason);
                    Outcome::Refused
                }
            };
        }
        match known {
            None => {
                if busy(path) {
                    return Outcome::Wait;
                }
                let Some(parent_id) = path.parent().and_then(|p| self.folder_id(p)) else {
                    return Outcome::Wait;
                };
                // Many programs save by writing a whole new file over the old
                // one, which drops Windows' mark: the item is still the same
                // for the source, so its content is replaced, not created twice.
                let same = self
                    .source
                    .children(&parent_id)
                    .ok()
                    .and_then(|list| list.into_iter().find(|e| !e.is_folder && same_name(&e.name, &name)));
                let (action, sent) = match same {
                    Some(old) => ("replace", self.source.replace(&old.id, &old.version, path)),
                    None => ("create_file", self.source.create_file(&parent_id, &name, path)),
                };
                match sent {
                    Ok(entry) => {
                        let converted = mark_file(path, mark(&entry));
                        if let Err(e) = converted {
                            self.note(format!("marking {}: {e}", path.display()));
                            self.stale.store(true, Ordering::SeqCst);
                        }
                        if action == "replace" {
                            Outcome::Replaced
                        } else {
                            Outcome::Created
                        }
                    }
                    Err(reason) => {
                        self.source.refused(action, &name, &reason);
                        Outcome::Refused
                    }
                }
            }
            Some((id, version)) => {
                let info = Placeholder::open(path).ok().and_then(|p| p.info().ok().flatten());
                let Some(info) = info else { return Outcome::Nothing };
                if info.is_in_sync() {
                    return Outcome::Nothing;
                }
                if info.modified_data_size() == 0 {
                    // Marked as changed by a rename or an attribute: no byte differs.
                    let _ = with_mark(path, |p| p.mark_in_sync(true, None).map(|_| ()));
                    return Outcome::Nothing;
                }
                if busy(path) {
                    return Outcome::Wait;
                }
                match self.source.replace(id, version, path) {
                    Ok(entry) => {
                        let new_mark = mark(&entry);
                        let updated = with_mark(path, |placeholder| {
                            placeholder
                                .update(UpdateOptions::default().blob(&new_mark).mark_in_sync(), None)
                                .map(|_| ())
                        });
                        if let Err(e) = updated {
                            self.note(format!("marking {} as sent: {e}", path.display()));
                            self.stale.store(true, Ordering::SeqCst);
                        }
                        Outcome::Replaced
                    }
                    Err(reason) => {
                        self.source.refused("replace", &name, &reason);
                        Outcome::Refused
                    }
                }
            }
        }
    }

    /// Runs a local change that mirrors the source.
    fn as_own<T>(&self, id: &str, change: impl FnOnce() -> T) -> T {
        self.own.lock().unwrap().insert(id.to_owned());
        let result = change();
        self.own.lock().unwrap().remove(id);
        result
    }

    fn is_own(&self, request: &Request, id: &str) -> bool {
        Self::ours(request) || self.own.lock().unwrap().contains(id)
    }

    fn name_of(request: &Request) -> String {
        request
            .path()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// Asks the source, remembers the answer for the completion callback.
    fn allow(
        &self,
        request: &Request,
        id: String,
        action: &str,
        asked: Result<(), String>,
        then: Pending,
    ) -> CResult<()> {
        match asked {
            Ok(()) => {
                self.pending.lock().unwrap().insert(id, then);
                Ok(())
            }
            Err(reason) => {
                // Windows often asks twice for one attempt: tell the source once.
                let what = Self::name_of(request);
                let key = format!("{action} {what}");
                let mut last = self.last_refusal.lock().unwrap();
                let repeated = last.as_ref().is_some_and(|(k, at)| *k == key && at.elapsed() < REPEAT);
                *last = Some((key, std::time::Instant::now()));
                drop(last);
                if !repeated {
                    self.source.refused(action, &what, &reason);
                }
                Err(CloudErrorKind::NotSupported)
            }
        }
    }

    /// Windows did what was allowed: repeat it in the source.
    fn finish(&self, request: &Request) {
        let Ok(id) = self.id_of(request) else { return };
        let Some(pending) = self.pending.lock().unwrap().remove(&id) else {
            return;
        };
        let (action, sent) = match pending {
            Pending::Delete => ("delete", self.source.delete(&id)),
            Pending::Move { parent_id, name } => ("move", self.source.move_item(&id, &parent_id, &name)),
        };
        match sent {
            // Windows marks a renamed item as changed; its content is not.
            Ok(()) if action == "move" => {
                let path = request.path();
                if !path.is_dir() && unmodified(&path) {
                    let _ = with_mark(&path, |p| p.mark_in_sync(true, None).map(|_| ()));
                }
            }
            Ok(()) => {}
            Err(reason) => {
                // The folder now differs from the source: the next refresh puts it back.
                self.stale.store(true, Ordering::SeqCst);
                self.source.refused(action, &Self::name_of(request), &reason);
            }
        }
    }

    /// The source's identifier of the folder at `path`.
    fn folder_id(&self, path: &Path) -> Option<String> {
        if same_path(path, &self.root) {
            return Some(self.root_id.clone());
        }
        let found = mark_at(path)?;
        read_mark(&found).map(|(id, _)| id.to_owned())
    }

    /// The source's identifier for the item a request is about.
    fn id_of(&self, request: &Request) -> CResult<String> {
        let blob = request.file_blob();
        if blob.is_empty() {
            // Only the root has no identifier of its own.
            return if same_path(&request.path(), &self.root) {
                Ok(self.root_id.clone())
            } else {
                Err(CloudErrorKind::InvalidRequest)
            };
        }
        read_mark(blob)
            .map(|(id, _)| id.to_owned())
            .ok_or(CloudErrorKind::MetadataCorrupt)
    }

    /// A change made by this process (a refresh) is always allowed.
    fn ours(request: &Request) -> bool {
        request
            .process()
            .is_some_and(|process| process.id() == std::process::id())
    }
}

fn metadata(entry: &Entry) -> Metadata {
    let mut metadata = if entry.is_folder {
        Metadata::directory()
    } else {
        Metadata::file().size(entry.size)
    };
    if let Some(time) = entry.modified.and_then(|secs| FileTime::from_unix_time_secs(secs).ok()) {
        metadata = metadata.written(time).changed(time).created(time);
    }
    metadata
}

fn placeholder(entry: &Entry) -> PlaceholderCreateInfo {
    PlaceholderCreateInfo::new(&entry.name)
        .metadata(metadata(entry))
        .blob(mark(entry))
        .mark_in_sync()
}

impl SyncFilter for Filter {
    fn fetch_placeholders(
        &self,
        request: Request,
        ticket: ticket::FetchPlaceholders,
        _info: info::FetchPlaceholders,
    ) -> CResult<()> {
        let id = self.id_of(&request)?;
        let entries = self
            .source
            .children(&id)
            .map_err(|_| CloudErrorKind::NetworkUnavailable)?;
        let mut placeholders: Vec<_> = entries.iter().map(placeholder).collect();
        if ticket.pass_with_placeholders(&mut placeholders).is_err() {
            // A refresh may have created some of them just before: that is fine.
            let real_failure = placeholders
                .iter()
                .any(|p| p.result().is_err_and(|e| !ALREADY_THERE.contains(&(e.code().0 as u32))));
            if real_failure {
                return Err(CloudErrorKind::Unsuccessful);
            }
        }
        Ok(())
    }

    fn fetch_data(&self, request: Request, ticket: ticket::FetchData, info: info::FetchData) -> CResult<()> {
        let id = self.id_of(&request)?;
        let range = info.required_file_range();
        let total = range.end - range.start;
        for (offset, len) in chunks(range.start, range.end) {
            let bytes = self
                .source
                .read(&id, offset, len)
                .map_err(|_| CloudErrorKind::NetworkUnavailable)?;
            if bytes.len() as u64 != len {
                // The file is not the size Windows was told: it changed in the source.
                return Err(CloudErrorKind::NotInSync);
            }
            ticket
                .write_at(&bytes, offset)
                .map_err(|_| CloudErrorKind::Unsuccessful)?;
            let _ = ticket.report_progress(total, offset + len - range.start);
        }
        Ok(())
    }

    fn delete(&self, request: Request, ticket: ticket::Delete, info: info::Delete) -> CResult<()> {
        let id = self.id_of(&request)?;
        if info.is_undelete() {
            // The deletion is called off: nothing to send any more.
            self.pending.lock().unwrap().remove(&id);
        } else if !self.is_own(&request, &id) {
            let asked = self.source.check_delete(&id);
            self.allow(&request, id, "delete", asked, Pending::Delete)?;
        }
        ticket.pass().map_err(|_| CloudErrorKind::Unsuccessful)
    }

    fn deleted(&self, request: Request, _info: info::Deleted) {
        self.finish(&request);
    }

    fn rename(&self, request: Request, ticket: ticket::Rename, info: info::Rename) -> CResult<()> {
        let id = self.id_of(&request)?;
        if !self.is_own(&request, &id) {
            if info.target_in_scope() {
                let target = info.target_path();
                let parent_id = target
                    .parent()
                    .and_then(|p| self.folder_id(p))
                    .ok_or(CloudErrorKind::InvalidRequest)?;
                let name = target
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let asked = self.source.check_move(&id, &parent_id, &name);
                self.allow(&request, id, "move", asked, Pending::Move { parent_id, name })?;
            } else {
                // Out of the folder (the recycle bin, for one): a deletion for the source.
                let asked = self.source.check_delete(&id);
                self.allow(&request, id, "delete", asked, Pending::Delete)?;
            }
        }
        ticket.pass().map_err(|_| CloudErrorKind::Unsuccessful)
    }

    fn renamed(&self, request: Request, _info: info::Renamed) {
        self.finish(&request);
    }

    fn state_changed(&self, event: StateWatchEvent) {
        match event {
            StateWatchEvent::Changed(paths) => self.touched.lock().unwrap().extend(paths),
            // The watcher is gone: local changes are no longer seen.
            StateWatchEvent::Stopped(_) => self.stale.store(true, Ordering::SeqCst),
        }
    }
}
