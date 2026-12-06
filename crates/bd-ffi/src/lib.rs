//! C bridge of the engine, for system integrations. See `include/betterdrive.h`.
//!
//! Everything goes through [`Bridge::call`], in JSON: the C surface stays tiny
//! and the same bridge serves Swift (File Provider) and Windows (Cloud Files).
//!
//! Operations:
//! - `root`                          → root item
//! - `item`     {id}                 → item or null
//! - `children` {parent, cursor?, limit?} → {items, next}
//! - `anchor`                        → number of the last known change
//! - `changes`  {anchor, limit?}     → {updated, deleted, anchor, more}
//! - `status`                        → {signedIn, ready}
//! - `login_begin` {client_id}       → {uri, code, expiresIn}: code to type in the browser
//! - `login_finish`                  → waits for the confirmation (network, up to 15 min); {owner, kind}
//! - `progress`                      → {reading}: items received by the read in progress, 0 when idle
//! - `refresh`  {min_interval?}      → reads the delta feed (network); {pages, upserted, deleted, anchor},
//!   or {skipped: true} if a read happened less than `min_interval` seconds ago
//! - `fetch`    {id, dest}           → downloads the content into the file `dest` (network)
//!
//!
//! Writes (see `write.rs`): refused outside the write folder, and refused
//! everywhere as long as no write folder is chosen.
//! - `write_scope`                   → {id, path} or null
//! - `web_url`  {path}              → {url}: the item on the OneDrive website
//! - `download_update` {repo, name, url, digest} → {path}: a release file, checked against its published SHA-256
//! - `library_drive` {link}       → {driveId}: the drive of the library a SharePoint "Sync" link names
//! - `share_link` {path}            → {url, scope}: a view-only link (organization on a work account)
//! - `set_write_scope` {path?}       → chooses the write folder by its path; without a path, read-only
//! - `create_folder` {parent, name}  → created item
//! - `create_file`   {parent, name, src} → created item (never overwrites)
//! - `replace`       {id, src, base?}    → new content, if version `base` is still the current one
//! - `move`          {id, parent, name}  → renames or moves
//! - `delete`        {id}                → deletes (OneDrive recycle bin)
//! - `refusals`                      → the last 50 refused writes [{when, action, what, code, reason}]
//! - `clear_refusals`                → empties that journal

pub mod library;
pub mod prefs;
pub mod profiles;
pub mod write;

use std::cell::RefCell;
use std::ffi::{c_char, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bd_auth::{Authenticator, DeviceCode, DEFAULT_SCOPES};
use bd_graph::{GraphClient, RemoteDrive};
use bd_provider::{Item, Provider, ProviderError};
use bd_store::Store;
use serde::Deserialize;
use serde_json::{json, Value};

pub struct Bridge {
    inner: Mutex<Inner>,
    runtime: tokio::runtime::Runtime,
    /// One for the whole bridge: the access token is kept in memory and shared
    /// between transfers, instead of being requested again on every call.
    auth: Arc<Authenticator>,
    /// File holding the identifier of the write folder; absent = read-only.
    scope_path: PathBuf,
    /// Journal of refused writes, which the app shows to the person.
    refusals_path: PathBuf,
    /// Sign-in in progress: application ID and code issued by Microsoft.
    pending_login: Mutex<Option<(String, DeviceCode)>>,
    data_dir: PathBuf,
    /// Microsoft refused the stored sign-in: the person must sign in again.
    needs_sign_in: std::sync::atomic::AtomicBool,
    /// Items received so far by the read of OneDrive in progress; 0 when idle.
    reading: std::sync::atomic::AtomicU64,
}

/// The database is open; the account may not be known yet.
enum Inner {
    NoAccount(Store),
    Ready {
        provider: Provider,
        drive: i64,
    },
    /// Transient state while switching states; never observed.
    Moving,
}

impl Inner {
    fn provider(&self) -> Result<&Provider, Failure> {
        match self {
            Inner::Ready { provider, .. } => Ok(provider),
            _ => Err(Failure::new("not_signed_in", "no account signed in")),
        }
    }

    fn drive(&self) -> Result<i64, Failure> {
        match self {
            Inner::Ready { drive, .. } => Ok(*drive),
            _ => Err(Failure::new("not_signed_in", "no account signed in")),
        }
    }

    /// Another process (the app) may have recorded the account since we opened.
    fn adopt_account(&mut self) {
        let Inner::NoAccount(store) = self else { return };
        let Some(drive) = store.list_drives().ok().and_then(|d| d.first().map(|d| d.drive_id)) else {
            return;
        };
        if let Inner::NoAccount(store) = std::mem::replace(self, Inner::Moving) {
            *self = Inner::Ready {
                provider: Provider::new(store, drive),
                drive,
            };
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Request {
    Root,
    Item {
        id: String,
    },
    Children {
        parent: String,
        cursor: Option<i64>,
        limit: Option<u32>,
    },
    Anchor,
    Changes {
        anchor: i64,
        limit: Option<u32>,
    },
    Status,
    #[serde(rename = "login_begin")]
    LoginBegin {
        client_id: String,
    },
    #[serde(rename = "login_finish")]
    LoginFinish,
    /// How far the read in progress is. Answered without waiting for it.
    Progress,
    Refresh {
        /// Do nothing if a read (by this process or another) happened less than this many seconds ago.
        min_interval: Option<u64>,
    },
    Fetch {
        id: String,
        dest: PathBuf,
    },
    #[serde(rename = "write_scope")]
    WriteScope,
    #[serde(rename = "set_write_scope")]
    SetWriteScope {
        path: Option<String>,
    },
    #[serde(rename = "create_folder")]
    CreateFolder {
        parent: String,
        name: String,
    },
    #[serde(rename = "create_file")]
    CreateFile {
        parent: String,
        name: String,
        src: PathBuf,
    },
    Replace {
        id: String,
        src: PathBuf,
        base: Option<String>,
    },
    Move {
        id: String,
        parent: String,
        name: String,
    },
    Delete {
        id: String,
    },
    Refusals,
    #[serde(rename = "clear_refusals")]
    ClearRefusals,
    /// Owner and storage of the drive. Asks OneDrive unless `cached`.
    Account {
        #[serde(default)]
        cached: bool,
    },
    Prefs,
    #[serde(rename = "set_prefs")]
    SetPrefs {
        prefs: prefs::Prefs,
    },
    /// Address of an item on the OneDrive website, by its path.
    #[serde(rename = "web_url")]
    WebUrl {
        path: String,
    },
    /// Downloads a file of a release into the data folder and checks it
    /// against the SHA-256 the release publishes for it.
    #[serde(rename = "download_update")]
    DownloadUpdate {
        repo: String,
        name: String,
        url: String,
        digest: String,
    },
    /// The drive of the SharePoint library a "Sync" link names, as this account sees it.
    #[serde(rename = "library_drive")]
    LibraryDrive {
        link: String,
    },
    /// A view-only sharing link for an item, by its path.
    #[serde(rename = "share_link")]
    ShareLink {
        path: String,
    },
    /// Top-level folders, for choosing which ones this computer shows.
    #[serde(rename = "top_folders")]
    TopFolders,
    /// Latest published version of the app, from the releases of a GitHub repository.
    #[serde(rename = "latest_release")]
    LatestRelease {
        repo: String,
    },
    /// Unlinks this computer: forgets the sign-in and everything read from OneDrive.
    #[serde(rename = "sign_out")]
    SignOut,
}

struct Failure {
    code: &'static str,
    message: String,
}

impl Failure {
    fn new(code: &'static str, e: impl std::fmt::Display) -> Self {
        Self {
            code,
            message: e.to_string(),
        }
    }
}

type Reply = Result<Value, Failure>;

impl Bridge {
    /// `data_dir` holds `state.db` and `token.json`, as for the command-line tool.
    pub fn open(data_dir: &Path) -> Result<Self, String> {
        let store = Store::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
        let drive = store
            .list_drives()
            .map_err(|e| e.to_string())?
            .first()
            .map(|d| d.drive_id);
        // Several threads call the bridge (including a sign-in that waits a long time).
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let inner = match drive {
            Some(drive) => Inner::Ready {
                provider: Provider::new(store, drive),
                drive,
            },
            None => Inner::NoAccount(store),
        };
        // One journal for the app, whatever the number of accounts.
        bd_activity::open(&profiles::shared_dir(data_dir));
        Ok(Self {
            inner: Mutex::new(inner),
            runtime,
            auth: Arc::new(Authenticator::new(&data_dir.join("token.json"))),
            scope_path: data_dir.join(WRITE_SCOPE_FILE),
            refusals_path: data_dir.join(REFUSALS_FILE),
            pending_login: Mutex::new(None),
            data_dir: data_dir.to_owned(),
            needs_sign_in: std::sync::atomic::AtomicBool::new(false),
            reading: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// The data folder this bridge was opened on.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn call(&self, request: &str) -> String {
        let reply = match serde_json::from_str::<Request>(request) {
            Ok(req) => self.dispatch(req),
            Err(e) => Err(Failure::new("bad_request", e)),
        };
        match reply {
            Ok(v) => json!({ "ok": v }),
            Err(f) => json!({ "error": f.message, "code": f.code }),
        }
        .to_string()
    }

    fn dispatch(&self, req: Request) -> Reply {
        // The two sign-in steps do not hold the database lock: the second
        // can wait several minutes.
        // Writes hold the database lock only to check and then to record:
        // during the upload itself, other calls go through.
        let req = match req {
            Request::CreateFolder { parent, name } => return self.write(write::Op::CreateFolder { parent, name }),
            Request::CreateFile { parent, name, src } => {
                return self.write(write::Op::CreateFile { parent, name, src })
            }
            Request::Replace { id, src, base } => return self.write(write::Op::Replace { id, src, base }),
            Request::Move { id, parent, name } => return self.write(write::Op::Move { id, parent, name }),
            Request::Delete { id } => return self.write(write::Op::Delete { id }),
            other => other,
        };
        match req {
            Request::Refusals => return Ok(self.refusals()),
            Request::ClearRefusals => {
                let _ = std::fs::remove_file(&self.refusals_path);
                return Ok(Value::Null);
            }
            Request::LoginBegin { client_id } => return self.login_begin(client_id),
            Request::LoginFinish => return self.login_finish(),
            Request::Prefs => return Ok(json!(*prefs::sync(&self.data_dir))),
            Request::SetPrefs { prefs: mut wanted } => {
                wanted.exclude = wanted
                    .exclude
                    .iter()
                    .filter_map(|p| prefs::normalize_pattern(p))
                    .collect();
                wanted.exclude.dedup();
                let before = prefs::sync(&self.data_dir);
                let after = prefs::store(&self.data_dir, wanted).map_err(internal)?;
                // Folders shown or left out since: the system must list them again.
                if let Ok(inner) = self.inner.lock() {
                    if let (Ok(provider), Ok(drive)) = (inner.provider(), inner.drive()) {
                        let changed = before
                            .hidden_folders
                            .iter()
                            .filter(|id| !after.hides(id))
                            .chain(after.hidden_folders.iter().filter(|id| !before.hides(id)));
                        for id in changed {
                            let _ = provider.store().remote_touch_subtree(drive, id);
                        }
                    }
                }
                return Ok(json!(*after));
            }
            Request::Account { cached } => return self.account(cached),
            Request::Progress => {
                let reading = self.reading.load(std::sync::atomic::Ordering::Relaxed);
                return Ok(json!({ "reading": reading }));
            }
            Request::LatestRelease { repo } => return self.latest_release(&repo),
            Request::WebUrl { path } => {
                let id = self.locate(&path)?;
                let graph = self.graph()?;
                let url = self
                    .runtime
                    .block_on(graph.web_url(&id))
                    .map_err(|e| Failure::new("network", e))?;
                return Ok(json!({ "url": url }));
            }
            Request::DownloadUpdate {
                repo,
                name,
                url,
                digest,
            } => return self.download_update(&repo, &name, &url, &digest),
            Request::LibraryDrive { link } => {
                let link = library::parse(&link).ok_or_else(|| Failure::new("bad_request", "not a sync link"))?;
                // Asked as the account itself, whatever drive this folder serves.
                let graph = GraphClient::new(self.auth.clone()).map_err(|e| Failure::new("internal", e))?;
                if !self.auth.is_logged_in() {
                    return Err(Failure::new("not_signed_in", "no account signed in"));
                }
                let drive = self
                    .runtime
                    .block_on(graph.library_drive(&link.host, &link.site_id, &link.web_id, &link.list_id))
                    .map_err(|e| Failure::new("network", e))?;
                return Ok(json!({ "driveId": drive }));
            }
            Request::ShareLink { path } => {
                // View-only links may be made for any item (the person's choice):
                // they are created on a click, one item at a time.
                let id = self.locate(&path)?;
                let graph = self.graph()?;
                // A personal OneDrive has no organization to limit the link to.
                let personal = self
                    .account(true)
                    .ok()
                    .is_some_and(|account| account["driveType"] == "personal");
                let scope = if personal { "anonymous" } else { "organization" };
                let url = self
                    .runtime
                    .block_on(graph.view_link(&id, scope))
                    .map_err(|e| Failure::new("network", e))?;
                if url.is_empty() {
                    return Err(Failure::new("network", "OneDrive returned no link"));
                }
                return Ok(json!({ "url": url, "scope": scope }));
            }
            _ => {}
        }
        prefs::sync(&self.data_dir);
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))?;
        inner.adopt_account();
        match req {
            Request::LoginBegin { .. }
            | Request::LoginFinish
            | Request::Refusals
            | Request::ClearRefusals
            | Request::Prefs
            | Request::SetPrefs { .. }
            | Request::LatestRelease { .. }
            | Request::WebUrl { .. }
            | Request::ShareLink { .. }
            | Request::LibraryDrive { .. }
            | Request::DownloadUpdate { .. }
            | Request::Progress
            | Request::Account { .. } => {
                unreachable!("handled above")
            }
            Request::TopFolders => {
                let provider = inner.provider()?;
                let drive = inner.drive()?;
                let root = provider.root().map_err(provider_failure)?.id;
                let hidden = prefs::current();
                let mut folders = Vec::new();
                let mut after = 0;
                loop {
                    let page = provider
                        .store()
                        .remote_children_page(drive, &root, after, 500)
                        .map_err(internal)?;
                    let Some(last) = page.last() else { break };
                    after = last.local_id;
                    for row in page.iter().filter(|r| r.is_folder && !r.deleted && !r.package) {
                        folders.push(json!({ "id": row.id, "name": row.name, "shown": !hidden.hides(&row.id) }));
                    }
                }
                Ok(json!(folders))
            }
            Request::SignOut => {
                self.auth.logout().map_err(internal)?;
                self.runtime.block_on(bd_auth::TokenSource::invalidate(&*self.auth));
                for file in [WRITE_SCOPE_FILE, REFUSALS_FILE, ACCOUNT_FILE, "refresh.stamp"] {
                    let _ = std::fs::remove_file(self.data_dir.join(file));
                }
                let store = match std::mem::replace(&mut *inner, Inner::Moving) {
                    Inner::Ready { provider, .. } => provider.into_store(),
                    Inner::NoAccount(store) => store,
                    Inner::Moving => return Err(Failure::new("internal", "unexpected state")),
                };
                let forgotten = store.forget_everything();
                *inner = Inner::NoAccount(store);
                forgotten.map_err(internal)?;
                Ok(Value::Null)
            }
            Request::Status => Ok(json!({
                "signedIn": self.auth.is_logged_in()
                    && !self.needs_sign_in.load(std::sync::atomic::Ordering::Relaxed),
                "ready": matches!(*inner, Inner::Ready { .. }),
            })),
            Request::Root => Ok(self
                .rights(&inner)?
                .json(&inner.provider()?.root().map_err(provider_failure)?)),
            Request::Item { id } => {
                let rights = self.rights(&inner)?;
                Ok(inner
                    .provider()?
                    .item(&id)
                    .map_err(provider_failure)?
                    .as_ref()
                    .filter(|i| !self.hidden(&inner, &i.id))
                    .map(|i| rights.json(i))
                    .unwrap_or(Value::Null))
            }
            Request::Children { parent, cursor, limit } => {
                let page = inner
                    .provider()?
                    .children(&parent, cursor, limit.unwrap_or(500))
                    .map_err(provider_failure)?;
                let rights = self.rights(&inner)?;
                // Folders left out of this computer are top-level ones.
                let hidden = prefs::current();
                let items: Vec<_> = page
                    .items
                    .iter()
                    .filter(|i| !hidden.hides(&i.id))
                    .map(|i| rights.json(i))
                    .collect();
                Ok(json!({ "items": items, "next": page.next }))
            }
            Request::Anchor => Ok(json!(inner.provider()?.anchor().map_err(provider_failure)?)),
            Request::Changes { anchor, limit } => {
                let c = inner
                    .provider()?
                    .changes_since(anchor, limit.unwrap_or(500))
                    .map_err(provider_failure)?;
                let rights = self.rights(&inner)?;
                // What is inside a folder left out of this computer is gone for the system.
                let (gone, updated): (Vec<_>, Vec<_>) = c.updated.iter().partition(|i| self.hidden(&inner, &i.id));
                let mut deleted = c.deleted.clone();
                deleted.extend(gone.into_iter().map(|i| i.id.clone()));
                Ok(json!({
                    "updated": updated.into_iter().map(|i| rights.json(i)).collect::<Vec<_>>(),
                    "deleted": deleted,
                    "anchor": c.anchor,
                    "more": c.more,
                }))
            }
            Request::Refresh { min_interval } => {
                // The app and the extension both read OneDrive again: a shared
                // stamp keeps them from doing it back to back.
                // Paused: timed reads wait. A read someone asked for goes through.
                if min_interval.is_some() && prefs::current().paused {
                    return Ok(json!({ "skipped": true, "pages": 0, "upserted": 0, "deleted": 0 }));
                }
                let stamp = self.scope_path.with_file_name("refresh.stamp");
                if let Some(min) = min_interval {
                    let recent = std::fs::metadata(&stamp)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age.as_secs() < min);
                    if recent {
                        return Ok(json!({ "skipped": true, "pages": 0, "upserted": 0, "deleted": 0 }));
                    }
                }
                let _ = std::fs::write(&stamp, b"");
                let mut graph = self.graph()?;
                self.attach_account(&mut inner, &graph)?;
                let Inner::Ready { provider, drive } = &mut *inner else {
                    return Err(Failure::new("not_signed_in", "no account signed in"));
                };
                let before = provider.anchor().map_err(provider_failure)?;
                // Shown as soon as something comes; the timed reads that find
                // nothing stay out of the person's sight.
                let account = self.data_dir.to_string_lossy().into_owned();
                let mut doing: Option<bd_activity::Doing> = None;
                let scan = self.runtime.block_on(bd_sync::observe_remote(
                    &mut graph,
                    provider.store_mut(),
                    *drive,
                    |scan| {
                        let items = scan.upserted + scan.deleted;
                        self.reading.store(items, std::sync::atomic::Ordering::Relaxed);
                        if items > 0 {
                            doing
                                .get_or_insert_with(|| bd_activity::begin(&account, bd_activity::Kind::Read, "", 0))
                                .at(items);
                        }
                    },
                ));
                drop(doing);
                self.reading.store(0, std::sync::atomic::Ordering::Relaxed);
                if let Ok(scan) = &scan {
                    tell_remote_changes(&account, provider, *drive, before, scan.upserted + scan.deleted);
                }
                let scan = scan.map_err(|e| {
                    // A sign-in Microsoft no longer accepts is not a network problem.
                    if let bd_sync::SyncError::Graph(bd_graph::GraphError::Auth(
                        bd_auth::AuthError::Rejected { .. } | bd_auth::AuthError::NotLoggedIn,
                    )) = &e
                    {
                        self.needs_sign_in.store(true, std::sync::atomic::Ordering::Relaxed);
                        return Failure::new("not_signed_in", e);
                    }
                    Failure::new("network", e)
                })?;
                let anchor = provider.anchor().map_err(provider_failure)?;
                Ok(json!({ "pages": scan.pages, "upserted": scan.upserted, "deleted": scan.deleted, "anchor": anchor }))
            }
            Request::WriteScope => {
                let provider = inner.provider()?;
                Ok(match self.scope() {
                    Some(id) => match provider.store().remote_get(inner.drive()?, &id).map_err(internal)? {
                        Some(r) if !r.deleted => {
                            let path = provider.store().path_of(inner.drive()?, &id).map_err(internal)?;
                            json!({ "id": id, "path": path })
                        }
                        _ => Value::Null,
                    },
                    None => Value::Null,
                })
            }
            Request::SetWriteScope { path } => {
                let path = path.unwrap_or_default();
                let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
                let previous = self.scope();
                if let (Some(old), Ok(provider), Ok(drive)) = (&previous, inner.provider(), inner.drive()) {
                    // The rights of the previous folder change: the system must read them again.
                    provider.store().remote_touch_subtree(drive, old).map_err(internal)?;
                }
                if parts.is_empty() {
                    // The whole root is never a write folder: go back to read-only.
                    match std::fs::remove_file(&self.scope_path) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(internal(e)),
                        _ => return Ok(Value::Null),
                    }
                }
                let provider = inner.provider()?;
                let drive = inner.drive()?;
                let mut cur = provider.root().map_err(provider_failure)?.id;
                for part in &parts {
                    let child = provider.store().remote_child(drive, &cur, part).map_err(internal)?;
                    match child {
                        Some(c) if c.is_folder && !c.package => cur = c.id,
                        _ => {
                            return Err(Failure::new(
                                "not_found",
                                format!("folder not found on OneDrive: {path}"),
                            ))
                        }
                    }
                }
                std::fs::write(&self.scope_path, &cur).map_err(internal)?;
                provider.store().remote_touch_subtree(drive, &cur).map_err(internal)?;
                Ok(json!({ "id": cur, "path": parts.join("/") }))
            }
            Request::CreateFolder { .. }
            | Request::CreateFile { .. }
            | Request::Replace { .. }
            | Request::Move { .. }
            | Request::Delete { .. } => unreachable!("handled above"),
            Request::Fetch { id, dest } => {
                if inner.provider()?.item(&id).map_err(provider_failure)?.is_none() {
                    return Err(Failure::new("not_found", format!("unknown item: {id}")));
                }
                // The download does not touch the database: release the lock during the network call.
                drop(inner);
                let mut graph = self.graph()?;
                self.runtime.block_on(graph.download(&id, &dest)).map_err(|e| match e {
                    bd_graph::GraphError::NotFound => Failure::new("not_found", e),
                    other => Failure::new("network", other),
                })?;
                Ok(json!({ "dest": dest }))
            }
        }
    }

    /// Identifier of the write folder, read again every time: the app and the
    /// extension are two processes and share this setting through this file.
    /// The identifier of the item at `path` (segments separated by `/` or
    /// `\\`). The lock is released before any network call.
    fn locate(&self, path: &str) -> Result<String, Failure> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))?;
        inner.adopt_account();
        let provider = inner.provider()?;
        let drive = inner.drive()?;
        let mut current = provider.root().map_err(provider_failure)?.id;
        for part in path.split(['/', '\\']).filter(|part| !part.is_empty()) {
            match provider.store().remote_child(drive, &current, part).map_err(internal)? {
                Some(child) if !child.deleted => current = child.id,
                _ => return Err(Failure::new("not_found", format!("not found on OneDrive: {path}"))),
            }
        }
        Ok(current)
    }

    fn scope(&self) -> Option<String> {
        let id = std::fs::read_to_string(&self.scope_path).ok()?;
        let id = id.trim();
        (!id.is_empty()).then(|| id.to_owned())
    }

    /// Is the item one of the folders left out of this computer, or inside one?
    fn hidden(&self, inner: &Inner, id: &str) -> bool {
        let prefs = prefs::current();
        if prefs.hidden_folders.is_empty() {
            return false;
        }
        let (Ok(provider), Ok(drive)) = (inner.provider(), inner.drive()) else {
            return false;
        };
        let mut cur = id.to_owned();
        for _ in 0..4096 {
            if prefs.hides(&cur) {
                return true;
            }
            match provider.store().remote_get(drive, &cur) {
                Ok(Some(row)) => match row.parent_id {
                    Some(parent) => cur = parent,
                    None => return false,
                },
                _ => return false,
            }
        }
        false
    }

    fn rights<'a>(&self, inner: &'a Inner) -> Result<Rights<'a>, Failure> {
        Ok(Rights {
            store: inner.provider()?.store(),
            drive: inner.drive()?,
            scope: self.scope(),
            seen: RefCell::new(std::collections::HashMap::new()),
        })
    }

    fn locked(&self) -> Result<std::sync::MutexGuard<'_, Inner>, Failure> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))?;
        inner.adopt_account();
        Ok(inner)
    }

    fn write(&self, op: write::Op) -> Reply {
        let scope = self.scope();
        // What the person attempted, to tell them if it is refused.
        let (action, what) = {
            let inner = self.locked()?;
            let (provider, drive) = (inner.provider()?, inner.drive()?);
            let named = |id: &str| {
                provider
                    .store()
                    .remote_get(drive, id)
                    .ok()
                    .flatten()
                    .map(|r| r.name)
                    .unwrap_or_else(|| id.to_owned())
            };
            match &op {
                write::Op::CreateFolder { name, .. } => ("create_folder", name.clone()),
                write::Op::CreateFile { name, .. } => ("create_file", name.clone()),
                write::Op::Replace { id, .. } => ("replace", named(id)),
                write::Op::Move { id, name, .. } => ("move", format!("{} → {name}", named(id))),
                write::Op::Delete { id } => ("delete", named(id)),
            }
        };
        let done = self.write_inner(scope.as_deref(), op);
        if let Err(e) = &done {
            // Ignored files (.DS_Store…) do not deserve an alert.
            if !matches!(e, write::WriteError::Ignored(_)) {
                self.note_refusal(action, &what, write_code(e), &e.to_string());
            }
        }
        match done.map_err(write_failure)? {
            Some(item) => {
                let inner = self.locked()?;
                let rights = self.rights(&inner)?;
                let fresh = inner.provider()?.item(&item.id).map_err(provider_failure)?;
                Ok(fresh.as_ref().map(|i| rights.json(i)).unwrap_or(Value::Null))
            }
            None => Ok(Value::Null),
        }
    }

    fn write_inner(
        &self,
        scope: Option<&str>,
        op: write::Op,
    ) -> Result<Option<bd_model::RemoteItem>, write::WriteError> {
        use write::WriteError as W;
        let lock = || self.locked().map_err(|f| W::NotSignedIn(f.message));
        // 1. Check, lock held. No network call before this succeeds.
        let (plan, drive) = {
            let inner = lock()?;
            let provider = inner.provider().map_err(|f| W::NotSignedIn(f.message))?;
            let drive = inner.drive().map_err(|f| W::NotSignedIn(f.message))?;
            (
                write::Guard {
                    store: provider.store(),
                    drive,
                    scope,
                }
                .check(op)?,
                drive,
            )
        };
        // 2. Send, without the lock.
        let mut graph = self.graph().map_err(|f| W::NotSignedIn(f.message))?;
        let done = self.runtime.block_on(plan.run(&mut graph))?;
        // 3. Record, lock held.
        let inner = lock()?;
        let provider = inner.provider().map_err(|f| W::NotSignedIn(f.message))?;
        write::Guard {
            store: provider.store(),
            drive,
            scope,
        }
        .record(done)
    }

    /// Adds a refusal to the journal the app shows. Must never make the call fail.
    /// `action` and `code` are stable identifiers the app translates; `reason` is the
    /// engine's own message, kept as a fallback.
    fn note_refusal(&self, action: &str, what: &str, code: &str, reason: &str) {
        append_refusal(&self.refusals_path, action, what, code, reason);
    }

    /// The latest refusals, most recent first.
    fn refusals(&self) -> Value {
        let text = std::fs::read_to_string(&self.refusals_path).unwrap_or_default();
        let lines: Vec<Value> = text
            .lines()
            .rev()
            .take(50)
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();
        json!(lines)
    }

    fn login_begin(&self, client_id: String) -> Reply {
        let auth = &self.auth;
        let code = self
            .runtime
            .block_on(auth.begin_device_login(&client_id, DEFAULT_SCOPES))
            .map_err(|e| Failure::new("network", e))?;
        let reply = json!({ "uri": code.verification_uri, "code": code.user_code, "expiresIn": code.expires_in });
        *self
            .pending_login
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))? = Some((client_id, code));
        Ok(reply)
    }

    fn login_finish(&self) -> Reply {
        let pending = self
            .pending_login
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))?
            .take();
        let Some((client_id, code)) = pending else {
            return Err(Failure::new(
                "bad_request",
                "no sign-in in progress: call login_begin first",
            ));
        };
        let auth = &self.auth;
        self.runtime
            .block_on(auth.finish_device_login(&client_id, &code))
            .map_err(|e| Failure::new("sign_in_failed", e))?;
        self.needs_sign_in.store(false, std::sync::atomic::Ordering::Relaxed);
        // The access token kept in memory may have belonged to another account.
        self.runtime.block_on(bd_auth::TokenSource::invalidate(&*self.auth));
        let graph = self.graph()?;
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))?;
        let (owner, kind) = self.attach_account(&mut inner, &graph)?;
        Ok(json!({ "owner": owner, "kind": kind }))
    }

    /// Records the account and its drive in the database if they are not there yet.
    /// Returns the owner and the account kind when it has just read them.
    fn attach_account(
        &self,
        inner: &mut Inner,
        graph: &GraphClient,
    ) -> Result<(Option<String>, Option<&'static str>), Failure> {
        if matches!(inner, Inner::Ready { .. }) {
            return Ok((None, None));
        }
        let info = self
            .runtime
            .block_on(graph.drive_info())
            .map_err(|e| Failure::new("network", e))?;
        let Inner::NoAccount(store) = std::mem::replace(inner, Inner::Moving) else {
            return Err(Failure::new("internal", "unexpected state"));
        };
        let attached = store
            .upsert_account(info.kind, None, &info.owner)
            .and_then(|acc| store.upsert_drive(acc, &info.id));
        match attached {
            Ok(drive) => {
                *inner = Inner::Ready {
                    provider: Provider::new(store, drive),
                    drive,
                };
                Ok((Some(info.owner), Some(info.kind.as_str())))
            }
            Err(e) => {
                *inner = Inner::NoAccount(store);
                Err(Failure::new("internal", e))
            }
        }
    }

    /// Asks GitHub for the latest release: its version, its page and its
    /// files. Nothing about this computer or the account is sent.
    fn latest_release(&self, repo: &str) -> Reply {
        let url = format!("https://api.github.com/repos/{repo}/releases/latest");
        let fetched: Result<Value, reqwest::Error> = self.runtime.block_on(async {
            reqwest::Client::builder()
                .user_agent("BetterDrive")
                .timeout(std::time::Duration::from_secs(20))
                .build()?
                .get(&url)
                .header("Accept", "application/vnd.github+json")
                .send()
                .await?
                .error_for_status()?
                .json()
                .await
        });
        let release = fetched.map_err(|e| Failure::new("network", e))?;
        let assets: Vec<Value> = release["assets"]
            .as_array()
            .map(|list| {
                list.iter()
                    .map(|a| json!({ "name": a["name"], "url": a["browser_download_url"], "digest": a["digest"] }))
                    .collect()
            })
            .unwrap_or_default();
        Ok(json!({
            "version": release["tag_name"].as_str().unwrap_or_default().trim_start_matches('v'),
            "page": release["html_url"],
            "assets": assets,
        }))
    }

    /// Fetches one file of a release of `repo` into `updates/` of the app's
    /// data folder. Only a file of that repository's releases, and only if
    /// its content has the SHA-256 the release gives for it.
    fn download_update(&self, repo: &str, name: &str, url: &str, digest: &str) -> Reply {
        use sha2::Digest as _;
        let from_releases = url.to_lowercase().starts_with(&format!(
            "https://github.com/{}/releases/download/",
            repo.to_lowercase()
        ));
        let plain_name = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            && !name.starts_with('.');
        let wanted = digest.strip_prefix("sha256:").unwrap_or_default().to_lowercase();
        if !from_releases || !plain_name || wanted.len() != 64 {
            return Err(Failure::new("bad_request", "not a checkable file of the releases"));
        }
        let fetched: Result<Vec<u8>, reqwest::Error> = self.runtime.block_on(async {
            let bytes = reqwest::Client::builder()
                .user_agent("BetterDrive")
                .connect_timeout(std::time::Duration::from_secs(30))
                .timeout(std::time::Duration::from_secs(900))
                .build()?
                .get(url)
                .send()
                .await?
                .error_for_status()?
                .bytes()
                .await?;
            Ok(bytes.to_vec())
        });
        let bytes = fetched.map_err(|e| Failure::new("network", e))?;
        let found: String = sha2::Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if found != wanted {
            return Err(Failure::new(
                "internal",
                "the downloaded update is not the published file",
            ));
        }
        let dir = profiles::shared_dir(&self.data_dir).join("updates");
        // Earlier downloads are of no use any more.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| Failure::new("internal", e))?;
        let path = dir.join(name);
        std::fs::write(&path, &bytes).map_err(|e| Failure::new("internal", e))?;
        Ok(json!({ "path": path }))
    }

    /// Owner and storage. The last answer is kept in a file, shown while
    /// offline and by the other processes.
    fn account(&self, cached: bool) -> Reply {
        let path = self.data_dir.join(ACCOUNT_FILE);
        let stored = || -> Option<Value> { serde_json::from_slice(&std::fs::read(&path).ok()?).ok() };
        if cached {
            return Ok(stored().unwrap_or(Value::Null));
        }
        let graph = self.graph()?;
        match self.runtime.block_on(graph.account_info()) {
            Ok(info) => {
                // A library has no owner of its own: it is shown by its title
                // and the account it is read as.
                let library = library::load(&self.data_dir);
                let (name, email) = match library {
                    Some(library) => (library.title, library.email),
                    None => (info.name, info.email),
                };
                let value = json!({
                    "name": name,
                    "email": email,
                    "driveType": info.drive_type,
                    "quotaTotal": info.quota_total,
                    "quotaUsed": info.quota_used,
                    "quotaState": info.quota_state,
                });
                let _ = std::fs::write(&path, value.to_string());
                Ok(value)
            }
            Err(e) => stored().ok_or_else(|| Failure::new("network", e)),
        }
    }

    fn graph(&self) -> Result<GraphClient, Failure> {
        if !self.auth.is_logged_in() {
            return Err(Failure::new(
                "not_signed_in",
                "aucun jeton : lancer `betterdrive login`",
            ));
        }
        let graph = GraphClient::new(self.auth.clone()).map_err(|e| Failure::new("internal", e))?;
        Ok(match library::load(&self.data_dir) {
            Some(library) => graph.for_drive(library.drive_id),
            None => graph,
        })
    }
}

/// Is version `candidate` newer than `current`? Compares the numbers of
/// `1.2.3`; anything after them (`(dev)`, a build number) is ignored.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    let numbers = |text: &str| -> Vec<u64> {
        text.split(|c: char| !c.is_ascii_digit() && c != '.')
            .next()
            .unwrap_or_default()
            .split('.')
            .filter_map(|part| part.parse().ok())
            .collect()
    };
    let (candidate, current) = (numbers(candidate), numbers(current));
    !candidate.is_empty() && candidate > current
}

fn internal(e: impl std::fmt::Display) -> Failure {
    Failure::new("internal", e)
}

fn write_failure(e: write::WriteError) -> Failure {
    Failure::new(write_code(&e), e)
}

/// Stable code of a write failure, for callers that translate or react to it.
/// Name of the file that keeps the last known owner and storage of the drive.
pub const ACCOUNT_FILE: &str = "account.json";
/// Name of the refusal journal in the data folder.
pub const REFUSALS_FILE: &str = "refusals.jsonl";
/// Name of the file that holds the write folder's identifier in the data folder.
pub const WRITE_SCOPE_FILE: &str = "write-scope";

/// Adds a line to the journal of changes that were not sent, which the app shows.
pub fn append_refusal(journal: &Path, action: &str, what: &str, code: &str, reason: &str) {
    use std::io::Write;
    let when = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = json!({ "when": when, "action": action, "what": what, "code": code, "reason": reason }).to_string();
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(journal) {
        let _ = writeln!(f, "{line}");
    }
}

/// The stable code of a refused write, which the app translates.
pub fn write_code(e: &write::WriteError) -> &'static str {
    use write::WriteError as W;
    match e {
        W::ReadOnly => "read_only",
        W::OutOfScope(_) => "out_of_scope",
        W::BadName(_) => "bad_name",
        W::NotFound(_) => "not_found",
        W::NameTaken => "name_taken",
        W::Changed => "changed",
        W::NotAFolder(_) | W::Cycle => "bad_request",
        W::Ignored(_) => "ignored",
        W::NotSignedIn(_) => "not_signed_in",
        // Unreachable: retrying later makes sense. Refused by the server: it does not.
        W::Remote(bd_graph::GraphError::Http(_) | bd_graph::GraphError::Throttled { .. }) => "network",
        W::Remote(bd_graph::GraphError::Auth(_)) => "not_signed_in",
        W::Remote(_) => "rejected",
        W::Store(_) => "internal",
    }
}

fn provider_failure(e: ProviderError) -> Failure {
    match e {
        ProviderError::NotEnumerated => Failure::new("not_enumerated", e),
        other => Failure::new("internal", other),
    }
}

/// Says in the activity list what a read of OneDrive brought: each item by
/// its path, or their number when there are many (the first read above all).
fn tell_remote_changes(account: &str, provider: &Provider, drive: i64, before: i64, items: u64) {
    use bd_activity::{Kind, Outcome};
    const NAMED: u32 = 40;
    if items == 0 {
        return;
    }
    let changes = match provider.changes_since(before, NAMED + 1) {
        Ok(changes) if before > 0 && !changes.more => changes,
        _ => return bd_activity::note(account, Kind::Read, "", Outcome::Done, items, ""),
    };
    let path = |id: &str| provider.store().path_of(drive, id).ok().flatten();
    for item in &changes.updated {
        if let Some(path) = path(&item.id).filter(|p| !p.is_empty()) {
            bd_activity::remote(account, &path, false);
        }
    }
    for id in &changes.deleted {
        if let Some(path) = path(id).filter(|p| !p.is_empty()) {
            bd_activity::remote(account, &path, true);
        }
    }
}

/// Write rights of an item: `can_write` (rename, move or delete it, change
/// its content) and `can_add` (create items in it).
struct Rights<'a> {
    store: &'a Store,
    drive: i64,
    scope: Option<String>,
    /// Is this folder the write folder, or inside it?
    seen: RefCell<std::collections::HashMap<String, bool>>,
}

impl Rights<'_> {
    fn within(&self, id: &str) -> bool {
        let Some(scope) = self.scope.as_deref() else {
            return false;
        };
        let mut chain = Vec::new();
        let mut cur = Some(id.to_owned());
        let mut found = false;
        while let Some(c) = cur {
            if c == scope {
                found = true;
                break;
            }
            if let Some(&known) = self.seen.borrow().get(&c) {
                found = known;
                break;
            }
            if chain.len() > 4096 {
                break;
            }
            cur = self
                .store
                .remote_get(self.drive, &c)
                .ok()
                .flatten()
                .filter(|r| !r.deleted)
                .and_then(|r| r.parent_id);
            chain.push(c);
        }
        self.seen.borrow_mut().extend(chain.into_iter().map(|c| (c, found)));
        found
    }

    fn json(&self, i: &Item) -> Value {
        let parent_in = i.parent_id.as_deref().is_some_and(|p| self.within(p));
        json!({
            "id": i.id,
            "parent": i.parent_id,
            "name": i.name,
            "folder": i.is_folder,
            "size": i.size,
            "modified": i.modified,
            "version": i.version,
            "contentVersion": i.content_version,
            "canWrite": parent_in,
            "canAdd": i.is_folder && (parent_in || self.scope.as_deref() == Some(i.id.as_str())),
        })
    }
}

// ----- C surface -----

pub struct BdHandle(Bridge);

thread_local! {
    static LAST_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn to_c(s: String) -> *mut c_char {
    // A NUL byte in the middle is impossible in our JSON; remove it to be safe.
    CString::new(s.replace('\0', ""))
        .map(CString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// `data_dir` must be a valid, NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn bd_open(data_dir: *const c_char) -> *mut BdHandle {
    if data_dir.is_null() {
        LAST_ERROR.with(|e| *e.borrow_mut() = Some("data_dir nul".into()));
        return std::ptr::null_mut();
    }
    let dir = CStr::from_ptr(data_dir).to_string_lossy().into_owned();
    match Bridge::open(Path::new(&dir)) {
        Ok(b) => Box::into_raw(Box::new(BdHandle(b))),
        Err(msg) => {
            LAST_ERROR.with(|e| *e.borrow_mut() = Some(msg));
            std::ptr::null_mut()
        }
    }
}

/// # Safety
/// `handle` must come from `bd_open` and not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn bd_close(handle: *mut BdHandle) {
    if !handle.is_null() {
        drop(Box::from_raw(handle));
    }
}

/// # Safety
/// `handle` must come from `bd_open`; `request_json` must be a valid C string.
#[no_mangle]
pub unsafe extern "C" fn bd_call(handle: *mut BdHandle, request_json: *const c_char) -> *mut c_char {
    if handle.is_null() || request_json.is_null() {
        return to_c(json!({ "error": "argument nul", "code": "bad_request" }).to_string());
    }
    let request = CStr::from_ptr(request_json).to_string_lossy();
    // A panic must never cross the C boundary.
    let bridge = &(*handle).0;
    let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| bridge.call(&request)))
        .unwrap_or_else(|_| json!({ "error": "panic in the engine", "code": "internal" }).to_string());
    to_c(reply)
}

/// # Safety
/// `s` must come from `bd_call` or `bd_last_error`, and be released only once.
#[no_mangle]
pub unsafe extern "C" fn bd_string_free(s: *mut c_char) {
    if !s.is_null() {
        drop(CString::from_raw(s));
    }
}

#[no_mangle]
pub extern "C" fn bd_last_error() -> *mut c_char {
    to_c(LAST_ERROR.with(|e| e.borrow().clone()).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bd_model::{AccountKind, RemoteChange, RemoteItem};

    fn item(id: &str, parent: Option<&str>, name: &str, folder: bool) -> RemoteChange {
        RemoteChange::Upsert(RemoteItem {
            id: id.into(),
            parent_id: parent.map(Into::into),
            name: name.into(),
            is_folder: folder,
            size: 7,
            etag: Some(format!("e-{id}")),
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
        })
    }

    fn data_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("state.db")).unwrap();
        let acc = store
            .upsert_account(AccountKind::Personal, None, "test@example.invalid")
            .unwrap();
        let drive = store.upsert_drive(acc, "d").unwrap();
        store
            .apply_delta_page(
                drive,
                &[
                    item("R", None, "root", true),
                    item("D", Some("R"), "Docs", true),
                    item("A", Some("D"), "a.txt", false),
                ],
                None,
                Some("fin"),
            )
            .unwrap();
        dir
    }

    fn ask(b: &Bridge, req: Value) -> Value {
        serde_json::from_str(&b.call(&req.to_string())).unwrap()
    }

    #[test]
    fn answers_listing_requests_in_json() {
        let dir = data_dir();
        let b = Bridge::open(dir.path()).unwrap();
        assert_eq!(ask(&b, json!({"op": "root"}))["ok"]["id"], "R");
        let page = ask(&b, json!({"op": "children", "parent": "D"}));
        assert_eq!(page["ok"]["items"][0]["name"], "a.txt");
        assert_eq!(page["ok"]["items"][0]["folder"], false);
        assert!(page["ok"]["next"].is_null());
        assert!(ask(&b, json!({"op": "item", "id": "inconnu"}))["ok"].is_null());
        let anchor = ask(&b, json!({"op": "anchor"}))["ok"].as_i64().unwrap();
        assert_eq!(anchor, 3);
        let changes = ask(&b, json!({"op": "changes", "anchor": 1}));
        assert_eq!(changes["ok"]["updated"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn errors_are_reported_not_thrown() {
        let dir = data_dir();
        let b = Bridge::open(dir.path()).unwrap();
        assert_eq!(ask(&b, json!({"op": "inexistant"}))["code"], "bad_request");
        assert_eq!(ask(&b, json!({"op": "refresh"}))["code"], "not_signed_in");
        // No read in progress.
        assert_eq!(ask(&b, json!({"op": "progress"}))["ok"]["reading"], 0);
        // A very recent read (even a failed one): the next is skipped if asked.
        assert_eq!(
            ask(&b, json!({"op": "refresh", "min_interval": 60}))["ok"]["skipped"],
            true
        );
        assert_eq!(
            ask(&b, json!({"op": "fetch", "id": "nope", "dest": "/tmp/x"}))["code"],
            "not_found"
        );
        // Without an account: the bridge still opens, so that one can sign in.
        let empty = tempfile::tempdir().unwrap();
        let b = Bridge::open(empty.path()).unwrap();
        assert_eq!(
            ask(&b, json!({"op": "status"}))["ok"],
            json!({"signedIn": false, "ready": false})
        );
        assert_eq!(ask(&b, json!({"op": "root"}))["code"], "not_signed_in");
        assert_eq!(ask(&b, json!({"op": "login_finish"}))["code"], "bad_request");
    }

    #[test]
    fn writes_are_refused_before_any_network_without_a_write_folder() {
        let dir = data_dir();
        let b = Bridge::open(dir.path()).unwrap();
        assert!(ask(&b, json!({"op": "write_scope"}))["ok"].is_null());
        assert_eq!(
            ask(&b, json!({"op": "share_link", "path": "Nowhere/x"}))["code"],
            "not_found"
        );
        // No token in this folder: a "read_only" refusal proves nothing was attempted.
        assert_eq!(ask(&b, json!({"op": "delete", "id": "F"}))["code"], "read_only");
        assert_eq!(
            ask(&b, json!({"op": "create_folder", "parent": "D", "name": "x"}))["code"],
            "read_only"
        );
        assert_eq!(
            ask(&b, json!({"op": "set_write_scope", "path": "Inconnu"}))["code"],
            "not_found"
        );
        assert_eq!(
            ask(&b, json!({"op": "set_write_scope", "path": "Docs"}))["ok"]["id"],
            "D"
        );
        assert_eq!(ask(&b, json!({"op": "write_scope"}))["ok"]["id"], "D");
        // The item is found; there is no token here to go further.
        assert_eq!(
            ask(&b, json!({"op": "share_link", "path": "Docs/a.txt"}))["code"],
            "not_signed_in"
        );
        assert_eq!(
            ask(&b, json!({"op": "web_url", "path": "Docs"}))["code"],
            "not_signed_in"
        );
        // Rights: one can create in the write folder, not rename it; its content can be modified.
        let docs = ask(&b, json!({"op": "item", "id": "D"}))["ok"].clone();
        assert_eq!(
            (docs["canAdd"].clone(), docs["canWrite"].clone()),
            (json!(true), json!(false))
        );
        assert_eq!(ask(&b, json!({"op": "item", "id": "A"}))["ok"]["canWrite"], true);
        assert_eq!(ask(&b, json!({"op": "root"}))["ok"]["canAdd"], false);
        // The change of rights is announced to the system.
        let changes = ask(&b, json!({"op": "changes", "anchor": 3}));
        assert_eq!(changes["ok"]["updated"].as_array().unwrap().len(), 2);
        // The setting is shared through the file: another bridge (the extension) sees it.
        let other = Bridge::open(dir.path()).unwrap();
        assert_eq!(ask(&other, json!({"op": "write_scope"}))["ok"]["id"], "D");
        assert!(ask(&b, json!({"op": "set_write_scope"}))["ok"].is_null());
        assert_eq!(ask(&other, json!({"op": "delete", "id": "F"}))["code"], "read_only");
        // Refusals are noted to be shown to the person.
        let refused = ask(&b, json!({"op": "refusals"}))["ok"].clone();
        assert_eq!(refused.as_array().unwrap().len(), 3);
        assert_eq!(refused[2]["action"], "delete");
        ask(&b, json!({"op": "clear_refusals"}));
        assert_eq!(ask(&other, json!({"op": "refusals"}))["ok"], json!([]));
    }

    #[test]
    fn c_surface_round_trips() {
        let dir = data_dir();
        let path = CString::new(dir.path().to_str().unwrap()).unwrap();
        unsafe {
            let h = bd_open(path.as_ptr());
            assert!(!h.is_null());
            let req = CString::new(r#"{"op":"root"}"#).unwrap();
            let out = bd_call(h, req.as_ptr());
            let text = CStr::from_ptr(out).to_str().unwrap().to_owned();
            bd_string_free(out);
            bd_close(h);
            assert!(text.contains(r#""id":"R""#), "{text}");
        }
    }
}
