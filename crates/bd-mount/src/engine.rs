use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bd_auth::Authenticator;
#[cfg(windows)]
use bd_cloudfiles::Presentation;
use bd_cloudfiles::{Entry, Source, SourceError};
use bd_ffi::write::{self, Guard, Op, Plan, WriteError};
use bd_graph::{GraphClient, RemoteDrive};
use bd_provider::Provider;
use bd_store::Store;
use bd_sync::observe_remote;
use tokio::sync::{watch, Notify};

/// The adapter of this system, serving the folder.
#[cfg(windows)]
type Mounted = Arc<bd_cloudfiles::Mount>;
#[cfg(target_os = "linux")]
type Mounted = Arc<bd_fuse::Mount>;

/// What the thread hands back once the folder is served.
#[cfg(windows)]
type Started = ();
#[cfg(target_os = "linux")]
type Started = Arc<bd_fuse::Mount>;

fn is_passing_code(code: &str) -> bool {
    matches!(code, "network" | "not_signed_in" | "internal")
}

fn classify_write_error(e: WriteError) -> SourceError {
    let code = bd_ffi::write_code(&e);
    let message = e.to_string();
    SourceError::new(code, message, is_passing_code(code))
}

/// Children are read from the database this many at a time.
const PAGE: u32 = 500;
/// Local changes are looked at this often.
const TICK: Duration = Duration::from_secs(2);
/// OneDrive is asked for changes once in this many ticks (every 10 s).
const POLL_EVERY: u32 = 5;

/// Where changes made in the folder may be sent to OneDrive.
#[derive(Debug, Clone)]
pub enum WriteFolder {
    /// Full drive access (default — respects OneDrive/SharePoint permissions).
    All,
    /// Nowhere: everything is read-only.
    None,
    /// The folder at this path in OneDrive, fixed for the whole run.
    Path(String),
}

/// What the engine reports while it runs.
#[derive(Debug, Clone)]
pub enum Event {
    /// A change made in the folder reached OneDrive.
    Sent { action: &'static str, what: String },
    /// A change made in the folder was not sent.
    Refused {
        action: String,
        what: String,
        reason: String,
    },
    /// The folder was brought in line with OneDrive.
    Refreshed(bd_cloudfiles::Refreshed),
    /// OneDrive could not be read or the folder could not be refreshed.
    Trouble(String),
}

pub struct Config {
    /// Holds `state.db` and `token.json`.
    pub data_dir: PathBuf,
    /// The folder shown in the file manager (empty the first time; on Linux
    /// it is a mount point and stays empty on disk).
    pub folder: PathBuf,
    pub write_folder: WriteFolder,
    /// Read OneDrive's changes every 10 s. `false` when someone else keeps
    /// the database up to date and calls [`Engine::signal`] after each read.
    pub poll: bool,
    /// Windows: the icon of the folder, for example `C:\\path\\app.exe,0`.
    pub icon: String,
    pub on_event: Arc<dyn Fn(Event) + Send + Sync>,
}

/// The folder being served. Dropping it (or [`Engine::stop`]) stops serving;
/// the folder and its registration stay.
pub struct Engine {
    stop: watch::Sender<bool>,
    nudge: Arc<Notify>,
    thread: Option<std::thread::JoinHandle<()>>,
    folder: PathBuf,
    #[cfg_attr(windows, allow(dead_code))]
    started: Started,
}

impl Engine {
    /// Registers the folder if needed and starts serving it. Returns once
    /// File Explorer can use it.
    pub fn start(config: Config) -> Result<Self, String> {
        let (ready, started) = std::sync::mpsc::channel();
        let (stop, stop_rx) = watch::channel(false);
        let nudge = Arc::new(Notify::new());
        let folder = config.folder.clone();
        let nudge_in = nudge.clone();
        let thread = std::thread::Builder::new()
            .name("betterdrive-mount".into())
            .spawn(move || {
                let runtime = match bd_ffi::shared_runtime() {
                    Ok(runtime) => runtime,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                runtime.block_on(serve(config, ready, stop_rx, nudge_in));
            })
            .map_err(|e| e.to_string())?;
        match started.recv() {
            Ok(Ok(started)) => Ok(Self {
                stop,
                nudge,
                thread: Some(thread),
                folder,
                started,
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("the folder service stopped while starting".into()),
        }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The database has news from OneDrive: bring the folder in line now.
    pub fn signal(&self) {
        self.nudge.notify_one();
    }

    /// Linux: frees the disk space of the contents that are safely on
    /// OneDrive. Returns files and bytes freed.
    #[cfg(target_os = "linux")]
    pub fn free_space(&self) -> (u64, u64) {
        self.started.free_space()
    }

    pub fn stop(mut self) {
        self.halt();
    }

    fn halt(&mut self) {
        let _ = self.stop.send(true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.halt();
    }
}

struct Drive {
    provider: Mutex<Provider>,
    graph: GraphClient,
    runtime: tokio::runtime::Handle,
    drive_id: i64,
    root_id: String,
    write_folder: WriteFolder,
    /// Identifier of the write folder when it is fixed for the run.
    fixed: Option<String>,
    data_dir: PathBuf,
    on_event: Arc<dyn Fn(Event) + Send + Sync>,
    /// The file whose content was last asked for: identifier, path, size, etag.
    downloading: Mutex<(String, String, u64, Option<String>)>,
    /// The account's data folder, as the activity list names accounts.
    account: String,
}

impl Drive {
    fn locked(&self) -> Result<std::sync::MutexGuard<'_, Provider>, String> {
        self.provider.lock().map_err(|_| "engine unavailable".to_string())
    }

    fn scope(&self) -> write::WriteScope<'_> {
        match self.write_folder {
            WriteFolder::All => write::WriteScope::All,
            WriteFolder::None => write::WriteScope::ReadOnly,
            WriteFolder::Path(_) => match self.fixed.as_deref() {
                Some(id) => write::WriteScope::Folder(id),
                None => write::WriteScope::ReadOnly,
            },
        }
    }

    fn fail(&self, e: WriteError) -> SourceError {
        classify_write_error(e)
    }

    /// Checks a change against permissions and any configured write scope, without any network call.
    fn check(&self, op: Op) -> Result<Plan, SourceError> {
        let provider = self
            .locked()
            .map_err(|m| SourceError::new("internal", m, true))?;
        let guard = Guard {
            store: provider.store(),
            drive: self.drive_id,
            scope: self.scope(),
        };
        guard.check(op).map_err(|e| self.fail(e))
    }

    /// Path, size, and eTag of a file being downloaded. Its pieces are asked one
    /// by one: the answer is kept for the next piece.
    fn file(&self, id: &str) -> (String, u64, Option<String>) {
        let mut last = self.downloading.lock().unwrap_or_else(|p| p.into_inner());
        if last.0 != id {
            let (size, etag) = self
                .locked()
                .ok()
                .and_then(|p| p.store().remote_get(self.drive_id, id).ok().flatten())
                .map_or((0, None), |row| (row.size, row.etag));
            *last = (id.to_owned(), self.path_of(id), size, etag);
        }
        (last.1.clone(), last.2, last.3.clone())
    }

    /// The path of an item in OneDrive, for the person to read.
    fn path_of(&self, id: &str) -> String {
        let path = self
            .locked()
            .ok()
            .and_then(|p| p.store().path_of(self.drive_id, id).ok().flatten());
        path.unwrap_or_else(|| id.to_owned())
    }

    fn path_in(&self, parent: &str, name: &str) -> String {
        if parent == self.root_id {
            return name.to_owned();
        }
        format!("{}/{name}", self.path_of(parent))
    }

    /// What a change is, in the words of the activity list: kind, path,
    /// size, and the file whose bytes are sent.
    fn describe(&self, op: &Op) -> (bd_activity::Kind, String, u64, String) {
        use bd_activity::Kind;
        let size = |src: &Path| std::fs::metadata(src).map_or(0, |m| m.len());
        let key = |src: &Path| src.to_string_lossy().into_owned();
        match op {
            Op::CreateFolder { parent, name } => (Kind::CreateFolder, self.path_in(parent, name), 0, String::new()),
            Op::CreateFile { parent, name, src } => (Kind::Upload, self.path_in(parent, name), size(src), key(src)),
            Op::Replace { id, src, .. } => (Kind::Upload, self.path_of(id), size(src), key(src)),
            Op::Move { parent, name, .. } => (Kind::Move, self.path_in(parent, name), 0, String::new()),
            Op::Delete { id, .. } => (Kind::Delete, self.path_of(id), 0, String::new()),
        }
    }

    /// Checks, sends to OneDrive, records what OneDrive did.
    fn send(&self, op: Op) -> Result<Option<Entry>, SourceError> {
        if bd_ffi::prefs::sync(&self.data_dir).paused {
            return Err(SourceError::new("network", "sync is paused", true));
        }
        let (kind, what, total, key) = self.describe(&op);
        let reactive_perm_target = match &op {
            Op::CreateFolder { parent, .. } | Op::CreateFile { parent, .. } => {
                Some((parent.clone(), bd_model::ItemPermissions::ADD))
            }
            Op::Replace { id, .. } => Some((id.clone(), bd_model::ItemPermissions::EDIT)),
            Op::Delete { id, .. } => Some((id.clone(), bd_model::ItemPermissions::DELETE)),
            Op::Move { id, parent, .. } => {
                let same_parent = self
                    .locked()
                    .ok()
                    .and_then(|p| p.store().remote_get(self.drive_id, id).ok().flatten())
                    .is_some_and(|r| r.parent_id.as_deref() == Some(parent.as_str()));
                same_parent.then(|| (id.clone(), bd_model::ItemPermissions::EDIT))
            }
        };
        let lock_target = match &op {
            Op::Replace { id, .. } | Op::Delete { id, .. } | Op::Move { id, .. } => Some(id.clone()),
            _ => None,
        };
        let replace_ctx = match &op {
            Op::Replace { id, src, base } => {
                let old_size = self
                    .locked()
                    .ok()
                    .and_then(|p| p.store().remote_get(self.drive_id, id).ok().flatten())
                    .map(|r| r.size);
                Some((id.clone(), src.clone(), base.clone(), old_size))
            }
            _ => None,
        };
        let plan = self.check(op)?;
        let doing = bd_activity::begin(&self.account, kind, &what, total).keyed(&key);
        // The lock is not held during the network call.
        let mut run_result = self.runtime.block_on(plan.run(&mut self.graph.clone()));
        // SharePoint frequently bumps a file's metadata `eTag` right after creation or
        // property indexing without modifying its content bytes. If `upload_replace` hits
        // `412 Precondition Failed` (`WriteError::Changed`), re-check the live server item:
        // only retry once with the fresh `eTag` if the server's content hash (or 0-byte size)
        // is still unchanged, so genuine concurrent edits are never overwritten.
        if let (Err(WriteError::Changed), Some((id, src, base, old_size))) = (&run_result, replace_ctx) {
            let mut graph = self.graph.clone();
            if let Ok(latest) = self.runtime.block_on(graph.get_item(&id)) {
                let content_unchanged = (old_size == Some(0) && latest.size == 0)
                    || (base.is_some() && latest.quick_xor_hash.as_deref() == base.as_deref());
                if content_unchanged {
                    if let Some(fresh_etag) = latest.etag.as_deref().filter(|e| !e.is_empty()) {
                        if let Ok(item) = self
                            .runtime
                            .block_on(graph.upload_replace(&id, fresh_etag, &src))
                        {
                            run_result = Ok(bd_ffi::write::Done::Wrote(item));
                        }
                    }
                }
            }
        }
        let done = match run_result {
            Ok(done) => done,
            Err(e) => {
                if matches!(e, WriteError::AccessDenied(_)) {
                    if let (Some((target, bit)), Ok(provider)) = (reactive_perm_target, self.locked()) {
                        let _ = provider.store().remote_clear_perm_bit(self.drive_id, &target, bit);
                    }
                } else if matches!(e, WriteError::Locked(_)) {
                    if let (Some(target), Ok(provider)) = (lock_target, self.locked()) {
                        let _ = provider.store().remote_set_perm_bit(
                            self.drive_id,
                            &target,
                            bd_model::ItemPermissions::CHECKED_OUT_OTHER,
                        );
                    }
                }
                let err = self.fail(e);
                doing.failed(&err.message);
                return Err(err);
            }
        };
        doing.done();
        let provider = self
            .locked()
            .map_err(|m| SourceError::new("internal", m, true))?;
        let guard = Guard {
            store: provider.store(),
            drive: self.drive_id,
            scope: self.scope(),
        };
        let Some(item) = guard.record(done).map_err(|e| self.fail(e))? else {
            return Ok(None);
        };
        let item = provider
            .item(&item.id)
            .map_err(|e| SourceError::new("internal", e.to_string(), true))?;
        Ok(item.map(entry_of))
    }

    fn write(&self, action: &'static str, op: Op) -> Result<Entry, SourceError> {
        let entry = self
            .send(op)?
            .ok_or_else(|| SourceError::new("internal", "the item is not visible", true))?;
        (self.on_event)(Event::Sent {
            action,
            what: entry.name.clone(),
        });
        Ok(entry)
    }

    fn name_of(&self, id: &str) -> String {
        let name = self
            .locked()
            .ok()
            .and_then(|p| p.item(id).ok().flatten())
            .map(|item| item.name);
        name.unwrap_or_else(|| id.to_owned())
    }
}

impl Source for Drive {
    fn root_entry(&self) -> Option<Entry> {
        let provider = self.locked().ok()?;
        let item = provider.root().ok()?;
        Some(entry_of(item))
    }

    fn children(&self, folder_id: &str) -> Result<Vec<Entry>, String> {
        let provider = self.locked()?;
        let is_root = folder_id == self.root_id;
        let prefs = is_root.then(bd_ffi::prefs::current);
        let mut entries = Vec::new();
        let mut cursor = None;
        loop {
            let page = provider.children(folder_id, cursor, PAGE).map_err(|e| e.to_string())?;
            entries.extend(page.items.into_iter().filter_map(|item| {
                if let Some(p) = &prefs {
                    if item.is_folder && p.hides(&item.id) {
                        return None;
                    }
                }
                Some(entry_of(item))
            }));
            match page.next {
                Some(next) => cursor = Some(next),
                None => return Ok(entries),
            }
        }
    }

    fn read(&self, file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
        // Called from one of Windows' threads, never from the runtime's.
        let (what, size, etag) = self.file(file_id);
        let first = self
            .runtime
            .block_on(self.graph.download_range_matching(file_id, offset, len, etag.as_deref()));
        // If SharePoint bumped the eTag right after creation or an Office AutoSave
        // before our next delta poll, a fresh read starting at offset 0 can safely
        // retry without the stale `If-Match` (cross-version splicing only applies at offset > 0).
        let result = match first {
            Err(bd_graph::GraphError::PreconditionFailed) if offset == 0 => {
                self.runtime.block_on(self.graph.download_range(file_id, offset, len))
            }
            other => other,
        };
        match result {
            Ok(bytes) => {
                bd_activity::downloaded(&self.account, file_id, &what, bytes.len() as u64, size);
                Ok(bytes)
            }
            Err(e) => {
                let reason = e.to_string();
                bd_activity::note(
                    &self.account,
                    bd_activity::Kind::Download,
                    &what,
                    bd_activity::Outcome::Failed,
                    0,
                    &reason,
                );
                Err(reason)
            }
        }
    }

    fn check_delete(&self, id: &str) -> Result<(), SourceError> {
        self.check(Op::Delete {
            id: id.to_owned(),
            base: None,
            recursive: true,
        })
        .map(|_| ())
    }

    fn delete(&self, id: &str) -> Result<(), SourceError> {
        let what = self.name_of(id);
        match self.send(Op::Delete {
            id: id.to_owned(),
            base: None,
            recursive: true,
        }) {
            Ok(_) => {
                (self.on_event)(Event::Sent { action: "delete", what });
                Ok(())
            }
            // Already deleted on OneDrive (e.g. its parent folder was just deleted recursively).
            Err(e) if e.code == "not_found" => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn check_move(&self, id: &str, parent_id: &str, name: &str) -> Result<(), SourceError> {
        self.check(Op::Move {
            id: id.to_owned(),
            parent: parent_id.to_owned(),
            name: name.to_owned(),
        })
        .map(|_| ())
    }

    fn move_item(&self, id: &str, parent_id: &str, name: &str) -> Result<(), SourceError> {
        self.send(Op::Move {
            id: id.to_owned(),
            parent: parent_id.to_owned(),
            name: name.to_owned(),
        })?;
        (self.on_event)(Event::Sent {
            action: "move",
            what: name.to_owned(),
        });
        Ok(())
    }

    fn create_folder(&self, parent_id: &str, name: &str) -> Result<Entry, SourceError> {
        self.write(
            "create_folder",
            Op::CreateFolder {
                parent: parent_id.to_owned(),
                name: name.to_owned(),
            },
        )
    }

    fn create_file(&self, parent_id: &str, name: &str, content: &Path) -> Result<Entry, SourceError> {
        let op = Op::CreateFile {
            parent: parent_id.to_owned(),
            name: name.to_owned(),
            src: content.to_owned(),
        };
        self.write("create_file", op)
    }

    fn replace(&self, id: &str, version: &str, content: &Path) -> Result<Entry, SourceError> {
        // Require the version the local folder was based on to still match OneDrive
        // so concurrent remote edits are never silently overwritten.
        self.write(
            "replace",
            Op::Replace {
                id: id.to_owned(),
                src: content.to_owned(),
                base: (!version.is_empty()).then(|| version.to_owned()),
            },
        )
    }

    fn check_create(&self, parent_id: &str, name: &str) -> Result<(), SourceError> {
        self.check(Op::CreateFolder {
            parent: parent_id.to_owned(),
            name: name.to_owned(),
        })
        .map(|_| ())
    }

    fn check_replace(&self, id: &str) -> Result<(), SourceError> {
        let op = Op::Replace {
            id: id.to_owned(),
            src: PathBuf::new(),
            base: None,
        };
        self.check(op).map(|_| ())
    }

    fn stays_local(&self, name: &str) -> bool {
        bd_ffi::write::stays_local(name)
    }

    fn refused(&self, action: &str, what: &str, err: &SourceError) {
        let code = if err.code.is_empty() { "internal" } else { err.code };
        let reason = err.message.as_str();
        // System and temporary files do not deserve an alert.
        if code != "ignored" {
            let kind = match action {
                "delete" => bd_activity::Kind::Delete,
                "move" | "rename" => bd_activity::Kind::Move,
                "create_folder" => bd_activity::Kind::CreateFolder,
                _ => bd_activity::Kind::Upload,
            };
            // Changes that only wait (no network…) were already told as failed.
            if !is_passing_code(code) {
                bd_activity::note(&self.account, kind, what, bd_activity::Outcome::Refused, 0, reason);
            }
            bd_ffi::append_refusal(&self.data_dir.join(bd_ffi::REFUSALS_FILE), action, what, code, reason);
        }
        (self.on_event)(Event::Refused {
            action: action.to_owned(),
            what: what.to_owned(),
            reason: err.message.clone(),
        });
    }
}

fn entry_of(item: bd_provider::Item) -> Entry {
    Entry {
        modified: item.modified.as_deref().and_then(unix_seconds),
        id: item.id,
        name: item.name,
        is_folder: item.is_folder,
        size: item.size,
        version: item.content_version,
        shared: item.shared,
        read_only: item.read_only || item.perms.is_read_only(item.is_folder),
        locked: item.perms.is_locked(),
        can_add: item.perms.can_add(),
        can_edit: item.perms.can_edit(),
        can_delete: item.perms.can_delete(),
    }
}

fn unix_seconds(iso: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(iso).ok().map(|t| t.timestamp())
}

/// What tells this folder's registration from the others of the same
/// person: the account, and for a SharePoint library the library too (it is
/// read as an account that has its own folder already).
#[cfg(windows)]
fn registration_account(data_dir: &Path, account: &str) -> String {
    match bd_ffi::library::load(data_dir) {
        Some(library) => format!("{account} {}", library.list_id),
        None => account.to_owned(),
    }
}

/// How the folder is registered: one registration per signed-in account.
#[cfg(windows)]
fn presentation(account: &str, icon: &str, name: &str) -> Presentation {
    let shared_icon = icon
        .rsplit_once(',')
        .map(|(exe, _)| format!("{exe},-2"))
        .unwrap_or_else(|| r"%SystemRoot%\system32\shell32.dll,29".into());
    let readonly_icon = icon
        .rsplit_once(',')
        .map(|(exe, _)| format!("{exe},-9"))
        .unwrap_or_else(|| r"%SystemRoot%\system32\shell32.dll,47".into());
    Presentation {
        provider: "BetterDrive".into(),
        // `!` separates the parts of a registration's identity.
        account: account.replace('!', "_"),
        // What the file manager shows: the name the person gave to the folder.
        display_name: name.to_owned(),
        icon: icon.to_owned(),
        shared_icon,
        shared_label: "Shared".into(),
        readonly_icon,
        readonly_label: "Read-only".into(),
        version: env!("CARGO_PKG_VERSION").into(),
    }
}

/// The identifier of the folder at `path` (segments separated by `/` or `\`) in OneDrive.
fn folder_at(provider: &Provider, drive_id: i64, root_id: &str, path: &str) -> Result<String, String> {
    let mut id = root_id.to_owned();
    for segment in path.split(['/', '\\']).filter(|s| !s.is_empty()) {
        let child = provider
            .store()
            .remote_child(drive_id, &id, segment)
            .map_err(|e| e.to_string())?;
        let child = child.filter(|c| c.is_folder && !c.deleted && !c.package);
        id = child
            .ok_or_else(|| format!("the folder “{path}” does not exist in OneDrive"))?
            .id;
    }
    if id == root_id {
        return Err("the write folder cannot be the whole OneDrive".into());
    }
    Ok(id)
}

/// The signed-in drive of the database: its number and the account's name.
fn signed_in(store: &Store) -> Result<(i64, String), String> {
    let drives = store.list_drives().map_err(|e| e.to_string())?;
    let drive = drives.first().ok_or("no account is signed in")?;
    Ok((drive.drive_id, drive.username.clone()))
}

struct Prepared {
    drive: Arc<Drive>,
    mounted: Mounted,
    updates: Option<Store>,
    delta: GraphClient,
    auth: Arc<Authenticator>,
    drive_id: i64,
}

/// Everything that can fail before the folder is served.
fn prepare(config: &Config, local_nudge: Arc<Notify>) -> Result<Prepared, String> {
    let db = config.data_dir.join("state.db");
    let store = Store::open(&db).map_err(|e| e.to_string())?;
    let (drive_id, account) = signed_in(&store)?;
    #[cfg(not(windows))]
    let _ = account;
    let provider = Provider::new(store, drive_id);
    let root = provider
        .root()
        .map_err(|_| "the OneDrive has not been read yet".to_string())?;
    let fixed = match &config.write_folder {
        WriteFolder::Path(path) => Some(folder_at(&provider, drive_id, &root.id, path)?),
        _ => None,
    };
    let mut auth = Authenticator::new(bd_ffi::library::token_path(&config.data_dir));
    if bd_ffi::library::needs_sharepoint_scopes(&config.data_dir) {
        auth = auth.with_required_scopes(bd_ffi::SHAREPOINT_SCOPES);
    }
    let auth = Arc::new(auth);
    let graph = GraphClient::new(auth.clone()).map_err(|e| e.to_string())?;
    // A SharePoint library is another drive than the account's own.
    let graph = match bd_ffi::library::load(&config.data_dir) {
        Some(library) => graph.for_drive(library.drive_id),
        None => graph,
    };
    // On Linux, `bd_fuse::mount` recovers stale `ENOTCONN` mountpoints BEFORE
    // creating the directory (calling `create_dir_all` first fails with EEXIST).
    #[cfg(windows)]
    std::fs::create_dir_all(&config.folder).map_err(|e| format!("creating {}: {e}", config.folder.display()))?;
    let drive = Arc::new(Drive {
        provider: Mutex::new(provider),
        graph: graph.clone(),
        runtime: tokio::runtime::Handle::current(),
        drive_id,
        root_id: root.id.clone(),
        write_folder: config.write_folder.clone(),
        fixed,
        data_dir: config.data_dir.clone(),
        on_event: config.on_event.clone(),
        downloading: Mutex::new(Default::default()),
        account: config.data_dir.to_string_lossy().into_owned(),
    });
    let wakeup: bd_cloudfiles::Wakeup = Arc::new(move || local_nudge.notify_one());
    #[cfg(windows)]
    let mounted = {
        let mounted = Arc::new(
            bd_cloudfiles::mount(
                &config.folder,
                &presentation(
                    &registration_account(&config.data_dir, &account),
                    &config.icon,
                    &config
                        .folder
                        .file_name()
                        .map_or(crate::DEFAULT_FOLDER_NAME.into(), |name| name.to_string_lossy()),
                ),
                &root.id,
                drive.clone(),
                Some(wakeup),
            )
            .map_err(|e| e.to_string())?,
        );
        // Register native Microsoft Office co-authoring & AutoSave hook.
        // If an existing profile pre-dates `webUrl` caching in `account.json`,
        // fetch `drive_info()` once in the background and register right after.
        let office_dir = config.data_dir.clone();
        let office_folder = config.folder.clone();
        match bd_ffi::office_integration::windows::register_betterdrive_root(&office_dir, &office_folder) {
            Ok(true) => {}
            Ok(false) => {
                let graph_bg = graph.clone();
                tokio::spawn(async move {
                    if let Ok(info) = graph_bg.drive_info().await {
                        bd_ffi::cache_drive_metadata(&office_dir, &info);
                        let _ = bd_ffi::office_integration::windows::register_betterdrive_root(
                            &office_dir,
                            &office_folder,
                        );
                    }
                });
            }
            Err(e) => {
                bd_activity::log_warn(
                    "folder",
                    &config.folder.display().to_string(),
                    format!("Office co-authoring registration skipped: {e}"),
                );
            }
        }
        mounted
    };
    #[cfg(target_os = "linux")]
    let mounted = {
        let options = bd_fuse::Options {
            folder: config.folder.clone(),
            data: config.data_dir.join("folder"),
            root_id: root.id.clone(),
        };
        let mounted = Arc::new(bd_fuse::mount(&options, drive.clone(), Some(wakeup))?);
        // Remembered only AFTER mounting succeeds so `is_registered` never lies.
        let _ = std::fs::write(
            config.data_dir.join(FOLDER_FILE),
            config.folder.to_string_lossy().as_bytes(),
        );
        mounted
    };
    // Only open a second SQLite connection when this engine polls OneDrive itself;
    // when the host app owns delta polling (`poll: false`), `drive.provider` suffices.
    let updates = if config.poll {
        Some(Store::open(&db).map_err(|e| e.to_string())?)
    } else {
        None
    };
    Ok(Prepared {
        drive,
        mounted,
        updates,
        delta: graph,
        auth,
        drive_id,
    })
}

/// Drives local-change dispatch on immediate wakeups, exact settle deadlines,
/// and a fallback periodic tick, completely decoupled from remote polling/refresh.
async fn run_local_loop<P, F, Fut>(
    mut stop_rx: watch::Receiver<bool>,
    local_nudge: Arc<Notify>,
    fallback_tick: Duration,
    mut is_paused: P,
    mut dispatch: F,
) where
    P: FnMut() -> bool,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bd_cloudfiles::Sent>,
{
    let mut ticks = tokio::time::interval(fallback_tick);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut settle_deadline: Option<tokio::time::Instant> = None;

    loop {
        if *stop_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            res = stop_rx.changed() => {
                if res.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            _ = local_nudge.notified() => {}
            _ = async {
                if let Some(deadline) = settle_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
            _ = ticks.tick() => {}
        }
        if *stop_rx.borrow() {
            break;
        }
        if is_paused() {
            settle_deadline = None;
            continue;
        }
        let sent = dispatch().await;
        settle_deadline = sent.next_ready_in.map(|d| tokio::time::Instant::now() + d);
    }
}

async fn serve(
    config: Config,
    ready: std::sync::mpsc::Sender<Result<Started, String>>,
    stop_rx: watch::Receiver<bool>,
    nudge: Arc<Notify>,
) {
    let folder_label = config
        .folder
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| config.folder.display().to_string());
    let local_nudge = Arc::new(Notify::new());
    let Prepared {
        drive,
        mounted,
        mut updates,
        mut delta,
        auth,
        drive_id,
    } = match prepare(&config, local_nudge.clone()) {
        Ok(parts) => parts,
        Err(e) => {
            bd_activity::log_error("folder", &folder_label, format!("Could not start folder engine: {e}"));
            let _ = ready.send(Err(e));
            return;
        }
    };
    bd_activity::log_info("folder", &folder_label, format!("Folder engine started ({})", config.folder.display()));
    #[cfg(windows)]
    let _ = ready.send(Ok(()));
    #[cfg(target_os = "linux")]
    let _ = ready.send(Ok(mounted.clone()));

    let local_data_dir = config.data_dir.clone();
    let local_mounted = mounted.clone();
    let local_stop = stop_rx.clone();
    let local_nudge_for_task = local_nudge.clone();
    let local_task = tokio::spawn(async move {
        run_local_loop(
            local_stop,
            local_nudge_for_task,
            TICK,
            || bd_ffi::prefs::sync(&local_data_dir).paused,
            || {
                let m = local_mounted.clone();
                async move {
                    tokio::task::spawn_blocking(move || m.dispatch_local_changes())
                        .await
                        .unwrap_or_default()
                }
            },
        )
        .await;
    });

    let remote_mounted = mounted.clone();
    let remote_data_dir = config.data_dir.clone();
    #[cfg(windows)]
    let remote_folder = config.folder.clone();
    let remote_label = folder_label.clone();
    let remote_poll = config.poll;
    let report = config.on_event.clone();
    let mut remote_stop = stop_rx;
    // The folder may be behind if OneDrive changed while nothing was serving it.
    let mut refresh = true;
    #[cfg(windows)]
    let mut force_refresh = true;
    #[cfg(windows)]
    let mut last_reconciled_anchor: Option<i64> = None;
    #[cfg(windows)]
    let mut retry_skipped_at: Option<u32> = None;
    let mut ticks = tokio::time::interval(TICK);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut tick = 0u32;
    let mut prefs = bd_ffi::prefs::sync(&remote_data_dir);
    loop {
        if *remote_stop.borrow() {
            break;
        }
        tokio::select! {
            biased;
            res = remote_stop.changed() => {
                if res.is_err() || *remote_stop.borrow() {
                    break;
                }
            }
            _ = nudge.notified() => {
                refresh = true;
            }
            _ = ticks.tick() => {}
        }
        if *remote_stop.borrow() {
            break;
        }
        let now = bd_ffi::prefs::sync(&remote_data_dir);
        let unpaused = prefs.paused && !now.paused;
        if now.hidden_folders != prefs.hidden_folders || now.paused != prefs.paused {
            refresh = true;
            #[cfg(windows)]
            {
                force_refresh = true;
            }
        }
        prefs = now;
        if unpaused {
            local_nudge.notify_one();
        }
        if prefs.paused {
            continue;
        }
        tick += 1;
        if remote_poll && tick % POLL_EVERY == 1 {
            if let Some(updates) = updates.as_mut() {
                match observe_remote(&mut delta, updates, drive_id, |_| {}).await {
                    Ok(scan) => {
                        refresh |= scan.upserted + scan.deleted > 0;
                        if bd_ffi::library::load(&remote_data_dir).is_some() {
                            if let Ok(changed) = bd_ffi::library::sync_permissions(
                                &remote_data_dir,
                                &auth,
                                updates,
                                drive_id,
                                scan.upserted > 0,
                            )
                            .await
                            {
                                refresh |= changed > 0;
                            }
                        }
                    }
                    Err(e) => {
                        bd_activity::log_error("sync", &remote_label, format!("OneDrive could not be read: {e}"));
                        report(Event::Trouble(format!("OneDrive could not be read: {e}")));
                    }
                }
            }
        }
        #[cfg(windows)]
        {
            let skipped_due = retry_skipped_at.is_some_and(|at| tick >= at);
            let stale = remote_mounted.is_stale();
            if !refresh && !stale && !skipped_due && !force_refresh {
                continue;
            }
            let current_anchor = match updates.as_ref() {
                Some(updates) => updates.change_anchor(drive_id).ok(),
                None => drive.locked().ok().and_then(|p| p.store().change_anchor(drive_id).ok()),
            };
            // Skip redundant full folder walks when a nudge fired with no new remote changes.
            if !force_refresh
                && !stale
                && !skipped_due
                && current_anchor.is_some()
                && current_anchor == last_reconciled_anchor
            {
                refresh = false;
                continue;
            }
            refresh = false;
            force_refresh = false;
            retry_skipped_at = None;
            // The refresh walks the folder: keep it off the async threads.
            let m = remote_mounted.clone();
            let refresh_result = match tokio::task::spawn_blocking(move || m.refresh()).await {
                Ok(res) => res,
                Err(e) => Err(bd_cloudfiles::Error::System(format!("refresh task failed: {e}"))),
            };
            if let Ok(provider) = drive.locked() {
                provider.store().shrink_memory();
            }
            match refresh_result {
                Ok(done) => {
                    let pending_pins = crate::take_pending_pins(&remote_data_dir);
                    if !pending_pins.is_empty() {
                        let pin_folder = remote_folder.clone();
                        let (restored, skipped) = tokio::task::spawn_blocking(move || {
                            bd_cloudfiles::takeover::restore_pin_states(&pin_folder, &pending_pins)
                        })
                        .await
                        .unwrap_or((0, 0));
                        bd_activity::log_info(
                            "folder",
                            &remote_label,
                            format!("Restored offline pin state on {restored} item(s) after takeover ({skipped} skipped)"),
                        );
                    }
                    if done.skipped > 0 {
                        // Retry skipped (e.g. temporarily in-use) items in ~30 s.
                        retry_skipped_at = Some(tick + 15);
                    } else if current_anchor.is_some() {
                        last_reconciled_anchor = current_anchor;
                    }
                    if done != Default::default() {
                        report(Event::Refreshed(done));
                    }
                }
                Err(e) => {
                    bd_activity::log_error("folder", &remote_label, format!("Folder refresh failed: {e}"));
                    report(Event::Trouble(format!("the folder could not be refreshed: {e}")));
                }
            }
        }
        #[cfg(target_os = "linux")]
        if std::mem::take(&mut refresh) {
            // Folders are listed from the database: forgetting what was listed is enough.
            remote_mounted.refresh();
            if let Ok(provider) = drive.locked() {
                provider.store().shrink_memory();
            }
        }
    }

    let _ = local_task.await;
    bd_activity::log_info("folder", &folder_label, "Folder engine stopped");
    drop(remote_mounted);
    drop(mounted);
}

/// Is a folder registered with Windows for the signed-in account?
#[cfg(windows)]
pub fn is_registered(data_dir: &Path) -> bool {
    let Ok(store) = Store::open(&data_dir.join("state.db")) else {
        return false;
    };
    let Ok((_, account)) = signed_in(&store) else {
        return false;
    };
    let account = registration_account(data_dir, &account);
    bd_cloudfiles::is_registered(&presentation(&account, "", crate::DEFAULT_FOLDER_NAME)).unwrap_or(false)
}

/// Removes the folder's registration with Windows. Files already downloaded
/// become ordinary files, the others leave the folder. Nothing changes on OneDrive.
#[cfg(windows)]
pub fn unregister(data_dir: &Path) -> Result<(), String> {
    let _ = bd_ffi::office_integration::windows::unregister_betterdrive_root(data_dir);
    let store = Store::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let (_, account) = signed_in(&store)?;
    let account = registration_account(data_dir, &account);
    bd_cloudfiles::unregister(&presentation(&account, "", crate::DEFAULT_FOLDER_NAME)).map_err(|e| e.to_string())
}

/// Holds the path of the folder last served.
#[cfg(target_os = "linux")]
const FOLDER_FILE: &str = "folder-path";

/// Was a folder served from this data folder?
#[cfg(target_os = "linux")]
pub fn is_registered(data_dir: &Path) -> bool {
    data_dir.join(FOLDER_FILE).exists()
}

/// Takes the folder away if a stopped program left it mounted, and forgets
/// it. What was read and what waits to be sent stay in the data folder.
/// Nothing changes on OneDrive.
#[cfg(target_os = "linux")]
pub fn unregister(data_dir: &Path) -> Result<(), String> {
    let note = data_dir.join(FOLDER_FILE);
    let folder = std::fs::read_to_string(&note).map_err(|_| "no folder is served from here".to_string())?;
    bd_fuse::release(Path::new(folder.trim()));
    std::fs::remove_file(note).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use bd_cloudfiles::Sent;
    use bd_ffi::write::WriteError;
    use tokio::sync::{watch, Notify};

    #[test]
    fn graph_dates_become_unix_seconds() {
        assert_eq!(super::unix_seconds("2023-11-14T22:13:20Z"), Some(1_700_000_000));
        assert_eq!(super::unix_seconds("2023-11-14T22:13:20.123Z"), Some(1_700_000_000));
        assert_eq!(super::unix_seconds("yesterday"), None);
    }

    #[test]
    fn classify_write_error_separates_passing_and_refused_concurrently() {
        let handles: Vec<_> = (0..8)
            .map(|i| {
                std::thread::spawn(move || {
                    for _ in 0..50 {
                        if i % 2 == 0 {
                            let err = super::classify_write_error(WriteError::NotSignedIn("expired".into()));
                            assert_eq!(err.code, "not_signed_in");
                            assert!(err.passing);
                        } else {
                            let err = super::classify_write_error(WriteError::AccessDenied("forbidden".into()));
                            assert_eq!(err.code, "access_denied");
                            assert!(!err.passing);
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let not_found = super::classify_write_error(WriteError::NotFound("item-1".into()));
        assert_eq!(not_found.code, "not_found");
        assert!(!not_found.passing);
        let changed = super::classify_write_error(WriteError::Changed);
        assert_eq!(changed.code, "changed");
        assert!(!changed.passing);
    }

    #[test]
    fn local_loop_wakes_on_nudge_and_exact_settle_deadline() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (stop_tx, stop_rx) = watch::channel(false);
            let local_nudge = Arc::new(Notify::new());
            let calls = Arc::new(AtomicUsize::new(0));
            let done = Arc::new(Notify::new());

            let calls_in = calls.clone();
            let done_in = done.clone();
            let nudge_in = local_nudge.clone();

            let task = tokio::spawn(async move {
                super::run_local_loop(
                    stop_rx,
                    nudge_in,
                    // Long fallback tick ensures wakeups come from nudge + exact settle deadline.
                    Duration::from_secs(60),
                    || false,
                    move || {
                        let calls = calls_in.clone();
                        let done = done_in.clone();
                        async move {
                            let n = calls.fetch_add(1, Ordering::SeqCst);
                            match n {
                                // Initial immediate tick from interval(60s): nothing pending yet.
                                0 => Sent::default(),
                                // Woken by local_nudge: file still settling for 80 ms.
                                1 => Sent {
                                    waiting: 1,
                                    next_ready_in: Some(Duration::from_millis(80)),
                                    ..Sent::default()
                                },
                                // Woken by exact settle deadline: upload dispatched & completed.
                                _ => {
                                    done.notify_one();
                                    Sent {
                                        created: 1,
                                        ..Sent::default()
                                    }
                                }
                            }
                        }
                    },
                )
                .await;
            });

            // Wait briefly for the initial tick (call 0) to complete.
            tokio::time::sleep(Duration::from_millis(30)).await;
            assert_eq!(calls.load(Ordering::SeqCst), 1);

            let started = Instant::now();
            local_nudge.notify_one();
            tokio::time::timeout(Duration::from_secs(2), done.notified())
                .await
                .expect("settle deadline should wake local loop without waiting for 60s tick");
            let elapsed = started.elapsed();
            assert!(
                elapsed >= Duration::from_millis(60) && elapsed < Duration::from_millis(1500),
                "expected wakeup near 80ms settle deadline, got {elapsed:?}"
            );
            assert!(calls.load(Ordering::SeqCst) >= 3);

            let _ = stop_tx.send(true);
            tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .expect("local loop should exit cleanly on stop")
                .unwrap();
        });
    }

    #[test]
    fn slow_local_dispatch_does_not_block_independent_remote_wakeup() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (stop_tx, stop_rx) = watch::channel(false);
            let local_nudge = Arc::new(Notify::new());
            let remote_nudge = Arc::new(Notify::new());
            let release_local = Arc::new(Notify::new());
            let local_entered = Arc::new(Notify::new());
            let remote_ran = Arc::new(AtomicUsize::new(0));

            let release_in = release_local.clone();
            let entered_in = local_entered.clone();
            let local_nudge_in = local_nudge.clone();
            let local_stop = stop_rx.clone();
            let local_task = tokio::spawn(async move {
                let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
                super::run_local_loop(
                    local_stop,
                    local_nudge_in,
                    Duration::from_secs(60),
                    || false,
                    move || {
                        let first = first.clone();
                        let release = release_in.clone();
                        let entered = entered_in.clone();
                        async move {
                            if first.swap(false, Ordering::SeqCst) {
                                entered.notify_one();
                                release.notified().await;
                            }
                            Sent::default()
                        }
                    },
                )
                .await;
            });

            // Wait until local loop is blocked inside its dispatch.
            tokio::time::timeout(Duration::from_secs(2), local_entered.notified())
                .await
                .unwrap();

            // Independent remote wakeup must proceed immediately without waiting on local_task.
            let mut remote_stop = stop_rx;
            let remote_ran_in = remote_ran.clone();
            let remote_done = Arc::new(Notify::new());
            let remote_done_in = remote_done.clone();
            let remote_nudge_in = remote_nudge.clone();
            let remote_task = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        biased;
                        res = remote_stop.changed() => {
                            if res.is_err() || *remote_stop.borrow() {
                                break;
                            }
                        }
                        _ = remote_nudge_in.notified() => {
                            remote_ran_in.fetch_add(1, Ordering::SeqCst);
                            remote_done_in.notify_one();
                        }
                    }
                }
            });

            remote_nudge.notify_one();
            tokio::time::timeout(Duration::from_millis(500), remote_done.notified())
                .await
                .expect("remote loop should not be blocked by local dispatch");
            assert_eq!(remote_ran.load(Ordering::SeqCst), 1);

            let _ = stop_tx.send(true);
            release_local.notify_one();
            tokio::time::timeout(Duration::from_secs(2), async {
                let _ = tokio::join!(local_task, remote_task);
            })
            .await
            .expect("both loops should stop cleanly");
        });
    }
}
