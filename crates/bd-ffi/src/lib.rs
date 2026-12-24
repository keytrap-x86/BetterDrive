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
//! - `login_begin` {client_id, scopes?, mode?} → {uri, code, expiresIn, mode}: PKCE browser URL (or device code fallback)
//! - `login_finish`                  → waits for the confirmation (network, up to 10-15 min); {owner, kind}
//! - `progress`                      → {reading}: items received by the read in progress, 0 when idle
//! - `refresh`  {min_interval?}      → reads the delta feed (network); {pages, upserted, deleted, anchor},
//!   or {skipped: true} if a read happened less than `min_interval` seconds ago
//! - `fetch`    {id, dest}           → downloads the content into the file `dest` (network)
//!
//!
//! Writes (see `write.rs`): allowed across the drive according to the user's
//! OneDrive and SharePoint permissions.
//! - `web_url`  {path}              → {url}: the item on the OneDrive website
//! - `download_update` {repo, name, url, digest, sig_url} → {path}: a release file, checked against its published SHA-256 and pinned Ed25519 signature
//! - `library_drive` {link}       → {driveId}: the drive of the library a SharePoint "Sync" link names
//! - `share_link` {path}            → {url, scope}: a view-only link (organization on a work account)
//! - `create_folder` {parent, name}  → created item
//! - `create_file`   {parent, name, src} → created item (never overwrites)
//! - `replace`       {id, src, base?}    → new content, if version `base` is still the current one
//! - `move`          {id, parent, name, base?} → renames or moves
//! - `delete`        {id}                → deletes (OneDrive recycle bin)
//! - `refusals`                      → the last 50 refused writes [{when, action, what, code, reason}]
//! - `clear_refusals`                → empties that journal

pub mod library;
pub mod office_integration;
pub mod outbox;
pub mod prefs;
pub mod profiles;
pub mod write;

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

pub use bd_auth::SHAREPOINT_SCOPES;
use bd_auth::{Authenticator, BrowserLogin, DeviceCode, DEFAULT_SCOPES};
use bd_graph::{CancelToken, GraphClient};
use bd_provider::{Item, Provider, ProviderError};
use bd_store::Store;
pub use bd_store::{find_scope_for_folder, inspect_onedrive_db_scopes, OneDriveDbScope};
pub use bd_sync::push::{PushConfig, WaitOutcome, FALLBACK_POLL_INTERVAL, SAFETY_POLL_INTERVAL};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use unicode_normalization::UnicodeNormalization;

/// Number of Tokio worker threads for the shared bridge runtime.
const TOKIO_WORKER_THREADS: usize = 4;
/// Maximum number of concurrent read-only SQLite WAL connections per `Bridge`.
const MAX_READER_CONNECTIONS: usize = 6;
/// Monotonic throttle interval (ms) for `Inner::adopt_account()` drive checks.
const ACCOUNT_CHECK_INTERVAL_MS: u64 = 500;

/// Progress callback invoked during cancellable file transfers `(completed_bytes, total_bytes)`.
pub type TransferProgress<'a> = &'a (dyn Fn(u64, u64) + Send + Sync);

fn monotonic_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let start = *EPOCH.get_or_init(Instant::now);
    (Instant::now().saturating_duration_since(start).as_millis() as u64).saturating_add(1)
}

struct ReaderPoolState {
    idle: Vec<(i64, Provider)>,
    in_use: usize,
    generation: u64,
}

/// Bounded pool of read-only SQLite WAL `Provider` connections so concurrent
/// metadata lookups (`root`, `item`, `child`, `children`, `anchor`, `changes`)
/// run in parallel without serializing behind `Mutex<Inner>`.
struct ReaderPool {
    db_path: PathBuf,
    max_size: usize,
    state: Mutex<ReaderPoolState>,
    available: Condvar,
}

impl ReaderPool {
    fn new(db_path: PathBuf, max_size: usize) -> Self {
        Self {
            db_path,
            max_size: max_size.max(1),
            state: Mutex::new(ReaderPoolState {
                idle: Vec::new(),
                in_use: 0,
                generation: 0,
            }),
            available: Condvar::new(),
        }
    }

    fn checkout(&self, drive: i64) -> Result<ReaderGuard<'_>, Failure> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned reader pool lock"))?;
        loop {
            if let Some((cached_drive, provider)) = state.idle.pop() {
                state.in_use += 1;
                let generation = state.generation;
                drop(state);
                let provider = if cached_drive == drive {
                    provider
                } else {
                    Provider::new(provider.into_store(), drive)
                };
                return Ok(ReaderGuard {
                    pool: self,
                    drive,
                    generation,
                    provider: Some(provider),
                });
            }
            if state.in_use < self.max_size {
                state.in_use += 1;
                let generation = state.generation;
                drop(state);
                match Store::open_read_only(&self.db_path) {
                    Ok(store) => {
                        return Ok(ReaderGuard {
                            pool: self,
                            drive,
                            generation,
                            provider: Some(Provider::new(store, drive)),
                        });
                    }
                    Err(e) => {
                        if let Ok(mut s) = self.state.lock() {
                            s.in_use = s.in_use.saturating_sub(1);
                            self.available.notify_one();
                        }
                        return Err(internal(e));
                    }
                }
            }
            let wait_started = std::time::Instant::now();
            state = self
                .available
                .wait(state)
                .map_err(|_| Failure::new("internal", "poisoned reader pool lock"))?;
            let wait_ms = wait_started.elapsed().as_millis() as u64;
            if wait_ms >= 25 {
                tracing::warn!(
                    target: "bd_ffi::pool",
                    op = "reader_pool_wait",
                    drive_id = drive,
                    lock_wait_ms = wait_ms,
                    "SQLite reader pool contention"
                );
            }
        }
    }

    fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.generation = state.generation.wrapping_add(1);
            state.idle.clear();
        }
    }
}

struct ReaderGuard<'a> {
    pool: &'a ReaderPool,
    drive: i64,
    generation: u64,
    provider: Option<Provider>,
}

impl Deref for ReaderGuard<'_> {
    type Target = Provider;

    fn deref(&self) -> &Self::Target {
        self.provider.as_ref().expect("reader present until drop")
    }
}

impl Drop for ReaderGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.pool.state.lock() {
            state.in_use = state.in_use.saturating_sub(1);
            if state.generation == self.generation {
                if let Some(provider) = self.provider.take() {
                    if state.idle.len() < self.pool.max_size {
                        state.idle.push((self.drive, provider));
                    }
                }
            }
            self.pool.available.notify_one();
        }
    }
}

enum PendingLoginFlow {
    Browser(BrowserLogin),
    Device(DeviceCode),
}

struct PendingLogin {
    client_id: String,
    flow: PendingLoginFlow,
    cancel: Arc<AtomicBool>,
}

struct PendingConsent {
    client_id: String,
    scope: String,
    login: BrowserLogin,
    cancel: Arc<AtomicBool>,
}

/// Process-wide shared Tokio runtime reused across all `Bridge` accounts and
/// Windows/Linux mount engines, avoiding per-account worker threads + I/O drivers.
pub fn shared_runtime() -> Result<&'static tokio::runtime::Runtime, String> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    if let Some(rt) = RUNTIME.get() {
        return Ok(rt);
    }
    let built = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(TOKIO_WORKER_THREADS)
        .thread_name("bd-async")
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    Ok(RUNTIME.get_or_init(|| built))
}

/// Lazily initialized HTTPS-only client shared by release checks and update downloads.
fn shared_update_http() -> Result<reqwest::Client, reqwest::Error> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let built = reqwest::Client::builder()
        .user_agent("BetterDrive")
        .https_only(true)
        .pool_max_idle_per_host(2)
        .pool_idle_timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(30))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()?;
    Ok(CLIENT.get_or_init(|| built).clone())
}

pub struct Bridge {
    inner: Mutex<Inner>,
    /// Bounded pool of read-only SQLite WAL connections for lock-free concurrent reads.
    readers: ReaderPool,
    /// Cached active `drive_id` (`0` = no account signed in), updated by throttled `adopt_account()`.
    active_drive: AtomicI64,
    /// Monotonic timestamp (ms since process epoch) of the last `adopt_account()` check; `0` = invalidated.
    account_checked_at_ms: AtomicU64,
    #[cfg(test)]
    adopt_checks: AtomicU64,
    runtime: &'static tokio::runtime::Runtime,
    /// Enterprise policy (client_id, tenant_id, OAuth authority, Graph base URL).
    policy: bd_auth::policy::EnterprisePolicy,
    /// One for the whole bridge: the access token is kept in memory and shared
    /// between transfers, instead of being requested again on every call.
    auth: Arc<Authenticator>,
    /// Cached HTTP/TLS Graph client (shared connection pool, rate-limit semaphore & Retry-After state).
    graph: Mutex<Option<GraphClient>>,
    /// Dedicated WAL connection reused by `refresh()` so periodic delta polls neither
    /// block `self.inner` nor churn SQLite connections/caches every 10 seconds.
    refresh_provider: Mutex<Option<(i64, Provider)>>,
    /// Journal of refused writes, which the app shows to the person.
    refusals_path: PathBuf,
    /// Sign-in in progress: application ID, code issued by Microsoft, and cancel token.
    pending_login: Mutex<Option<PendingLogin>>,
    /// Cancel handle for an in-flight `login_finish` poll.
    active_login_cancel: Mutex<Option<Arc<AtomicBool>>>,
    /// Secondary-scope dynamic consent in progress (isolated from interactive sign-in).
    pending_consent: Mutex<Option<PendingConsent>>,
    /// Cancel handle for an in-flight `consent_scope_finish` poll.
    active_consent_cancel: Mutex<Option<Arc<AtomicBool>>>,
    data_dir: PathBuf,
    /// Microsoft refused the stored sign-in: the person must sign in again.
    needs_sign_in: AtomicBool,
    /// Fingerprint of `token.json` when `needs_sign_in` was raised, so sibling
    /// spaces automatically recover once the shared `token.json` is re-authenticated.
    failed_token_fp: Mutex<Option<Option<[u8; 32]>>>,
    /// Items received so far by the read of OneDrive in progress; 0 when idle.
    reading: AtomicU64,
    /// Expected total items for the read in progress (from SharePoint `ItemCount`
    /// or previous drive count on full resync); 0 when unknown or incremental.
    reading_total: AtomicU64,
    /// Cooperative cancellation flag for an in-flight `refresh()` (e.g. cancelling migration Phase 2).
    refresh_cancel: AtomicBool,
    /// In-flight on-demand folder fetches deduplicated by `folder_id`.
    loading_folders: Mutex<HashMap<String, tokio::sync::watch::Receiver<bool>>>,
    /// Optional Socket.IO push-notification watcher for near-instant remote wake-ups.
    push: Mutex<Option<bd_sync::push::PushHandle>>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop_push();
    }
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

    /// Another process (the app) may have signed in, signed out, or switched
    /// accounts since we opened: keep `Inner` aligned with `drives` in `state.db`.
    fn adopt_account(&mut self) {
        match self {
            Inner::NoAccount(store) => {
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
            Inner::Ready { provider, drive } => {
                let current_drive = provider
                    .store()
                    .list_drives()
                    .ok()
                    .and_then(|d| d.first().map(|d| d.drive_id));
                if current_drive != Some(*drive) {
                    if let Inner::Ready { provider, .. } = std::mem::replace(self, Inner::Moving) {
                        let store = provider.into_store();
                        *self = match current_drive {
                            Some(new_drive) => Inner::Ready {
                                provider: Provider::new(store, new_drive),
                                drive: new_drive,
                            },
                            None => Inner::NoAccount(store),
                        };
                    }
                }
            }
            Inner::Moving => {}
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Request {
    Root,
    Item {
        id: String,
    },
    /// Looks up a live child of `parent` by name (case-insensitive, like OneDrive).
    Child {
        parent: String,
        name: String,
    },
    /// Looks up a live child of `parent` by name and verifies whether it matches
    /// a local item being retried (`.mayAlreadyExist`) by kind, size, and QuickXorHash.
    #[serde(rename = "match_child")]
    MatchChild {
        parent: String,
        name: String,
        folder: bool,
        #[serde(default)]
        src: Option<PathBuf>,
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
        #[serde(default)]
        parent: Option<String>,
    },
    Status,
    #[serde(rename = "login_begin")]
    LoginBegin {
        client_id: String,
        #[serde(default)]
        scopes: Option<String>,
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        login_hint: Option<String>,
    },
    #[serde(rename = "login_finish")]
    LoginFinish,
    #[serde(rename = "login_cancel")]
    LoginCancel,
    #[serde(rename = "consent_scope_begin")]
    ConsentScopeBegin {
        client_id: String,
        scope: String,
        #[serde(default)]
        login_hint: Option<String>,
    },
    #[serde(rename = "consent_scope_finish")]
    ConsentScopeFinish,
    /// How far the read in progress is. Answered without waiting for it.
    Progress,
    Refresh {
        /// Do nothing if a read (by this process or another) happened less than this many seconds ago.
        min_interval: Option<u64>,
        /// Skip inline SharePoint REST permission sync (used during migration pre-indexing;
        /// `bd-mount` runs permission sync asynchronously once mounted).
        #[serde(default)]
        skip_perms: bool,
        /// Use instant lazy bootstrap (`delta?token=latest` + root children + hydrated chains)
        /// on initial sync instead of blocking on a full `/delta` enumeration.
        #[serde(default)]
        lazy: bool,
        /// Relative directory chains (e.g. `[["Projects", "2026"]]`) containing locally
        /// hydrated files whose parent folders must be pre-loaded during lazy bootstrap.
        #[serde(default)]
        preload_dirs: Vec<Vec<String>>,
        /// Optional local Microsoft OneDrive `SyncEngineDatabase.db` path to bulk-import
        /// metadata offline on initial sync (2 HTTP calls total instead of full enumeration).
        #[serde(default)]
        onedrive_db: Option<PathBuf>,
        /// Local OneDrive/SharePoint mount folder path used to match the scope in `SyncEngineDatabase.db`.
        #[serde(default)]
        onedrive_folder: Option<PathBuf>,
        /// SharePoint ListId GUID used to match the scope in `SyncEngineDatabase.db`.
        #[serde(default)]
        onedrive_list_id: Option<String>,
        /// SharePoint/OneDrive webUrl used as fallback scope matcher in `SyncEngineDatabase.db`.
        #[serde(default)]
        onedrive_web_url: Option<String>,
    },
    /// Cooperatively cancels any in-flight `refresh()` between delta pages, preserving
    /// already-committed SQLite pages and `resume_link` for instant resume.
    #[serde(rename = "cancel_refresh")]
    CancelRefresh,
    /// Re-queries SharePoint `ItemCount` while an initial `refresh()` is in flight (e.g.
    /// right after dynamic `AllSites.Read` consent completes) so UI progress turns determinate.
    #[serde(rename = "refresh_reading_total")]
    RefreshReadingTotal,
    /// Blocks until a push notification arrives or the adaptive safety/fallback poll timer elapses.
    #[serde(rename = "wait_push")]
    WaitPush {
        #[serde(default)]
        connected_ms: Option<u64>,
        #[serde(default)]
        fallback_ms: Option<u64>,
    },
    /// Stops the background push-notification watcher cleanly.
    #[serde(rename = "stop_push")]
    StopPush,
    Fetch {
        id: String,
        dest: PathBuf,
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
        #[serde(default)]
        base: Option<String>,
    },
    Delete {
        id: String,
        #[serde(default)]
        base: Option<String>,
        #[serde(default = "default_true")]
        recursive: bool,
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
    /// Address of an item on the OneDrive website, by its path or remote id.
    #[serde(rename = "web_url")]
    WebUrl {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        id: Option<String>,
    },
    /// Native OneDrive / SharePoint action URLs (viewOnline, share, manageAccess, versionHistory),
    /// looked up by relative `path` or remote `id`.
    #[serde(rename = "item_actions")]
    ItemActions {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        id: Option<String>,
    },
    /// Downloads a file of a release into the data folder and checks it
    /// against both its published SHA-256 and a detached Ed25519 signature
    /// verified with compile-time pinned public key(s).
    #[serde(rename = "download_update")]
    DownloadUpdate {
        repo: String,
        name: String,
        url: String,
        digest: String,
        sig_url: String,
    },
    /// The drive of the SharePoint library a "Sync" link names, as this account sees it.
    #[serde(rename = "library_drive")]
    LibraryDrive {
        link: String,
    },
    #[serde(rename = "resolve_library")]
    ResolveLibrary {
        #[serde(default)]
        drive_id: Option<String>,
        #[serde(default)]
        host: Option<String>,
        #[serde(default)]
        site_id: Option<String>,
        #[serde(default)]
        web_id: Option<String>,
        #[serde(default)]
        list_id: Option<String>,
        #[serde(default)]
        web_url: Option<String>,
        #[serde(default)]
        site_title: Option<String>,
        #[serde(default)]
        library_title: Option<String>,
    },
    /// A view-only sharing link for an item, by its path or remote id.
    #[serde(rename = "share_link")]
    ShareLink {
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        id: Option<String>,
    },
    /// Top-level folders, for choosing which ones this computer shows.
    #[serde(rename = "top_folders")]
    TopFolders,
    /// Visible file/folder counts and total remote bytes (respecting hidden folders).
    #[serde(rename = "drive_stats")]
    DriveStats,
    /// Latest published version of the app, from the releases of a GitHub repository.
    #[serde(rename = "latest_release")]
    LatestRelease {
        repo: String,
    },
    /// Unlinks this computer: forgets the sign-in and everything read from OneDrive.
    #[serde(rename = "sign_out")]
    SignOut,
}

#[derive(Debug)]
struct Failure {
    code: &'static str,
    message: String,
}

struct RefreshOneDriveDb<'a> {
    db_path: &'a Path,
    criteria: bd_store::OneDriveDbMatch<'a>,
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
        let policy = bd_auth::policy::EnterprisePolicy::load().map_err(|e| e.to_string())?;
        Self::open_with_policy(data_dir, policy)
    }

    /// Opens a bridge with an explicit [`bd_auth::policy::EnterprisePolicy`].
    pub fn open_with_policy(data_dir: &Path, policy: bd_auth::policy::EnterprisePolicy) -> Result<Self, String> {
        let db_path = data_dir.join("state.db");
        let store = match Store::open(&db_path) {
            Ok(store) => store,
            Err(err) if err.is_corrupt() => {
                tracing::warn!(
                    target: "bd_ffi::store",
                    db = %db_path.display(),
                    err = %err,
                    "state.db corrupted at open; quarantining and recreating clean database"
                );
                Store::quarantine_and_recreate(&db_path).map_err(|e| e.to_string())?
            }
            Err(err) => return Err(err.to_string()),
        };
        let mut drive = store
            .list_drives()
            .map_err(|e| e.to_string())?
            .first()
            .map(|d| d.drive_id);
        let token_path = library::token_path(data_dir);
        // Auto-heal a SharePoint library whose `state.db` lost its drive row (e.g.
        // from an interrupted setup or the previous reconnect bug) while its shared
        // owning account token is still present.
        if drive.is_none() && token_path.exists() {
            if let Some(lib) = library::load(data_dir) {
                if let Ok(account) = store.upsert_account(bd_model::AccountKind::Business, None, &lib.email) {
                    if let Ok(reattached) = store.upsert_drive(account, &lib.drive_id) {
                        drive = Some(reattached);
                        let account_file = data_dir.join(ACCOUNT_FILE);
                        if !account_file.exists() {
                            let shown = json!({
                                "driveId": lib.drive_id,
                                "name": lib.title,
                                "email": lib.email,
                                "driveType": "documentLibrary",
                                "webUrl": lib.web_url,
                            });
                            let _ = write_atomic_file(&account_file, shown.to_string().as_bytes());
                        }
                    }
                }
            }
        }
        // Reuse one process-wide Tokio runtime across all accounts and mounts.
        let runtime = shared_runtime()?;
        let inner = match drive {
            Some(drive) => Inner::Ready {
                provider: Provider::new(store, drive),
                drive,
            },
            None => Inner::NoAccount(store),
        };
        // One journal and shared diagnostic log folder for the app, whatever the number of accounts.
        let shared_dir = profiles::shared_dir(data_dir);
        bd_activity::open(&shared_dir);
        let default_spec = std::env::var("BETTERDRIVE_LOG").unwrap_or_else(|_| "info".to_owned());
        let process_role = if cfg!(target_os = "macos") {
            "fileprovider"
        } else {
            "engine"
        };
        bd_log::init(bd_log::LogConfig {
            logs_dir: shared_dir.join("logs"),
            process: process_role,
            version: env!("CARGO_PKG_VERSION"),
            default_spec,
            stderr: false,
        });
        // Clean up any legacy write-scope file left over from earlier read-only-by-default versions.
        let _ = std::fs::remove_file(data_dir.join(WRITE_SCOPE_FILE));
        let mut auth = Authenticator::from_policy(token_path, &policy);
        if library::needs_sharepoint_scopes(data_dir) {
            auth = auth.with_required_scopes(SHAREPOINT_SCOPES);
        }
        let active_drive = drive.unwrap_or(0);
        Ok(Self {
            inner: Mutex::new(inner),
            readers: ReaderPool::new(db_path, MAX_READER_CONNECTIONS),
            active_drive: AtomicI64::new(active_drive),
            account_checked_at_ms: AtomicU64::new(monotonic_ms()),
            #[cfg(test)]
            adopt_checks: AtomicU64::new(0),
            runtime,
            policy,
            auth: Arc::new(auth),
            graph: Mutex::new(None),
            refresh_provider: Mutex::new(None),
            refusals_path: data_dir.join(REFUSALS_FILE),
            pending_login: Mutex::new(None),
            active_login_cancel: Mutex::new(None),
            pending_consent: Mutex::new(None),
            active_consent_cancel: Mutex::new(None),
            data_dir: data_dir.to_owned(),
            needs_sign_in: AtomicBool::new(false),
            failed_token_fp: Mutex::new(None),
            reading: AtomicU64::new(0),
            reading_total: AtomicU64::new(0),
            refresh_cancel: AtomicBool::new(false),
            loading_folders: Mutex::new(HashMap::new()),
            push: Mutex::new(None),
        })
    }

    fn mark_needs_sign_in(&self) {
        let fp = self.auth.token_fingerprint();
        if let Ok(mut slot) = self.failed_token_fp.lock() {
            *slot = Some(fp);
        }
        self.needs_sign_in.store(true, Ordering::Relaxed);
    }

    fn clear_needs_sign_in(&self) {
        self.needs_sign_in.store(false, Ordering::Relaxed);
        if let Ok(mut slot) = self.failed_token_fp.lock() {
            *slot = None;
        }
    }

    /// Returns `true` if this bridge's sign-in is still rejected. Automatically
    /// clears the rejection and evicts any stale cached token once another space
    /// or process writes fresh credentials to the shared `token.json`.
    fn needs_sign_in_active(&self) -> bool {
        if !self.needs_sign_in.load(Ordering::Relaxed) {
            return false;
        }
        let current_fp = self.auth.token_fingerprint();
        let changed = self
            .failed_token_fp
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .is_some_and(|recorded| current_fp.is_some() && current_fp != recorded);
        if changed {
            self.auth.evict_cached();
            self.clear_needs_sign_in();
            return false;
        }
        true
    }

    /// The data folder this bridge was opened on.
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The resolved enterprise policy used by this bridge.
    pub fn policy(&self) -> &bd_auth::policy::EnterprisePolicy {
        &self.policy
    }

    /// Releases cached SQLite pages and idle auxiliary connections held by this bridge.
    pub fn shrink_memory(&self) {
        if let Ok(inner) = self.inner.lock() {
            match &*inner {
                Inner::NoAccount(store) => store.shrink_memory(),
                Inner::Ready { provider, .. } => provider.store().shrink_memory(),
                Inner::Moving => {}
            }
        }
        self.readers.clear();
        if let Ok(mut refresh) = self.refresh_provider.lock() {
            *refresh = None;
        }
    }

    fn quarantine_corrupt_store(&self) {
        self.readers.clear();
        if let Ok(mut refresh) = self.refresh_provider.lock() {
            *refresh = None;
        }
        let db_path = self.data_dir.join("state.db");
        if let Ok(mut inner) = self.inner.lock() {
            // Drop the live SQLite connection before renaming state.db / WAL / SHM sidecars.
            *inner = Inner::Moving;
            match Store::quarantine_and_recreate(&db_path) {
                Ok(fresh) => {
                    *inner = Inner::NoAccount(fresh);
                    self.active_drive.store(0, Ordering::Release);
                    self.account_checked_at_ms.store(0, Ordering::Release);
                    self.invalidate_account_cache();
                    tracing::warn!(
                        target: "bd_ffi::store",
                        db = %db_path.display(),
                        "quarantined unrecoverable state.db; next refresh will re-bootstrap from cloud"
                    );
                }
                Err(err) => {
                    tracing::error!(
                        target: "bd_ffi::store",
                        db = %db_path.display(),
                        err = %err,
                        "failed to quarantine and recreate corrupt state.db"
                    );
                }
            }
        }
    }

    pub fn call(&self, request: &str) -> String {
        self.call_transfer(request, None, None)
    }

    /// Runs a JSON operation with optional cooperative cancellation and byte progress callbacks
    /// for transfer operations (`fetch`, `create_file`, `replace`).
    pub fn call_transfer(
        &self,
        request: &str,
        cancel: Option<&CancelToken>,
        on_progress: Option<TransferProgress<'_>>,
    ) -> String {
        let started = std::time::Instant::now();
        let (peek_op, peek_op_id) = serde_json::from_str::<Value>(request)
            .ok()
            .map(|v| {
                (
                    v.get("op").and_then(Value::as_str).unwrap_or("unknown").to_owned(),
                    v.get("op_id").and_then(Value::as_str).map(str::to_owned),
                )
            })
            .unwrap_or_else(|| ("invalid_json".to_owned(), None));
        let op_id = peek_op_id.unwrap_or_else(|| bd_log::next_op_id("ffi"));
        let profile = profiles::number(&self.data_dir);
        let drive_id = self.active_drive.load(Ordering::Relaxed);
        let span = tracing::info_span!(
            "ffi.call",
            op = %peek_op,
            op_id = %op_id,
            profile,
            drive_id
        );
        let _entered = span.enter();

        let reply = match serde_json::from_str::<Request>(request) {
            Ok(req) => self.dispatch_with_control(req, cancel, on_progress),
            Err(e) => Err(Failure::new("bad_request", e)),
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        match reply {
            Ok(v) => {
                let is_long_op = matches!(
                    peek_op.as_str(),
                    "login_finish" | "consent_scope_finish" | "fetch" | "create_file" | "replace" | "refresh"
                );
                if duration_ms >= 200 && !is_long_op {
                    tracing::warn!(target: "bd_ffi::rpc", duration_ms, outcome = "ok", "slow FFI call");
                }
                json!({ "ok": v })
            }
            Err(f) => {
                if matches!(f.code, "not_signed_in" | "cancelled") {
                    tracing::debug!(
                        target: "bd_ffi::rpc",
                        duration_ms,
                        outcome = "error",
                        err_kind = "ffi",
                        err_code = f.code,
                        err_msg = %f.message,
                        "FFI call returned non-fatal status"
                    );
                } else {
                    tracing::warn!(
                        target: "bd_ffi::rpc",
                        duration_ms,
                        outcome = "error",
                        err_kind = "ffi",
                        err_code = f.code,
                        err_msg = %f.message,
                        "FFI call failed"
                    );
                }
                json!({ "error": f.message, "code": f.code })
            }
        }
        .to_string()
    }

    fn dispatch_with_control(
        &self,
        req: Request,
        cancel: Option<&CancelToken>,
        on_progress: Option<TransferProgress<'_>>,
    ) -> Reply {
        // The two sign-in steps do not hold the database lock: the second
        // can wait several minutes.
        // Writes hold the database lock only to check and then to record:
        // during the upload itself, other calls go through.
        let req = match req {
            Request::CreateFolder { parent, name } => {
                let name = normalize_nfc(name);
                return self.write_with_control(write::Op::CreateFolder { parent, name }, cancel, on_progress);
            }
            Request::CreateFile { parent, name, src } => {
                let name = normalize_nfc(name);
                return self.write_with_control(write::Op::CreateFile { parent, name, src }, cancel, on_progress);
            }
            Request::Replace { id, src, base } => {
                return self.write_with_control(write::Op::Replace { id, src, base }, cancel, on_progress)
            }
            Request::Move { id, parent, name, base } => {
                let name = normalize_nfc(name);
                return self.write_with_control(write::Op::Move { id, parent, name, base }, cancel, on_progress);
            }
            Request::MatchChild {
                parent,
                name,
                folder,
                src,
            } => {
                let name = normalize_nfc(name);
                return self.match_child(&parent, &name, folder, src.as_deref());
            }
            Request::Delete { id, base, recursive } => {
                return self.write_with_control(write::Op::Delete { id, base, recursive }, cancel, on_progress)
            }
            Request::Refresh {
                min_interval,
                skip_perms,
                lazy,
                preload_dirs,
                onedrive_db,
                onedrive_folder,
                onedrive_list_id,
                onedrive_web_url,
            } => {
                let od_hint = onedrive_db.as_deref().map(|db_path| RefreshOneDriveDb {
                    db_path,
                    criteria: bd_store::OneDriveDbMatch {
                        folder: onedrive_folder.as_deref(),
                        list_id: onedrive_list_id.as_deref(),
                        web_url: onedrive_web_url.as_deref(),
                    },
                });
                return self.refresh(min_interval, skip_perms, lazy, &preload_dirs, od_hint);
            }
            Request::CancelRefresh => {
                self.refresh_cancel.store(true, Ordering::Relaxed);
                return Ok(Value::Null);
            }
            Request::RefreshReadingTotal => {
                if self.reading_total.load(Ordering::Relaxed) == 0 {
                    if let Some(total) = self
                        .runtime
                        .block_on(library::fetch_remote_item_count(&self.data_dir, &self.auth))
                    {
                        self.reading_total.store(total, Ordering::Relaxed);
                        return Ok(json!({ "total": total }));
                    }
                }
                return Ok(json!({ "total": self.reading_total.load(Ordering::Relaxed) }));
            }
            Request::Fetch { id, dest } => return self.fetch(&id, &dest, cancel, on_progress),
            Request::WaitPush {
                connected_ms,
                fallback_ms,
            } => {
                let connected = connected_ms
                    .map(std::time::Duration::from_millis)
                    .unwrap_or(SAFETY_POLL_INTERVAL);
                let fallback = fallback_ms
                    .map(std::time::Duration::from_millis)
                    .unwrap_or(FALLBACK_POLL_INTERVAL);
                let outcome = self.wait_push(connected, fallback);
                let reason = match outcome {
                    WaitOutcome::Push => "push",
                    WaitOutcome::Poll => "poll",
                    WaitOutcome::Stopped => "stopped",
                };
                return Ok(json!({
                    "reason": reason,
                    "pushConnected": self.push_connected(),
                }));
            }
            Request::StopPush => {
                self.stop_push();
                return Ok(Value::Null);
            }
            other => other,
        };
        // Read-only metadata operations use the bounded SQLite WAL reader pool without
        // locking `Mutex<Inner>`, and rely on throttled `prefs::sync` + `current_drive()`.
        let req = match req {
            Request::Root => {
                prefs::sync(&self.data_dir);
                let drive = self.current_drive()?;
                let reader = self.readers.checkout(drive)?;
                return Ok(item_json(&reader.root().map_err(provider_failure)?));
            }
            Request::Item { id } => {
                prefs::sync(&self.data_dir);
                let drive = self.current_drive()?;
                let reader = self.readers.checkout(drive)?;
                let mut cache = HashMap::new();
                return Ok(reader
                    .item(&id)
                    .map_err(provider_failure)?
                    .as_ref()
                    .filter(|i| !hidden_cached(&reader, drive, &i.id, &mut cache))
                    .map(item_json)
                    .unwrap_or(Value::Null));
            }
            Request::Child { parent, name } => {
                let name = normalize_nfc(name);
                prefs::sync(&self.data_dir);
                let drive = self.current_drive()?;
                let needs_load = {
                    let reader = self.readers.checkout(drive)?;
                    !reader.store().is_folder_loaded(drive, &parent).unwrap_or(true)
                };
                if needs_load {
                    self.ensure_folder_loaded(drive, &parent)?;
                }
                let reader = self.readers.checkout(drive)?;
                let mut cache = HashMap::new();
                let found = reader
                    .store()
                    .effective_child(drive, &parent, &name)
                    .map_err(internal)?
                    .and_then(|row| reader.item(&row.id).ok().flatten())
                    .filter(|i| !hidden_cached(&reader, drive, &i.id, &mut cache))
                    .map(|i| item_json(&i))
                    .unwrap_or(Value::Null);
                return Ok(found);
            }
            Request::Children { parent, cursor, limit } => {
                prefs::sync(&self.data_dir);
                let drive = self.current_drive()?;
                let needs_load = {
                    let reader = self.readers.checkout(drive)?;
                    let mut cache = HashMap::new();
                    if hidden_cached(&reader, drive, &parent, &mut cache) {
                        return Ok(json!({ "items": [], "next": Value::Null }));
                    }
                    !reader.store().is_folder_loaded(drive, &parent).unwrap_or(true)
                };
                if needs_load {
                    self.ensure_folder_loaded(drive, &parent)?;
                }
                let reader = self.readers.checkout(drive)?;
                let mut cache = HashMap::new();
                if hidden_cached(&reader, drive, &parent, &mut cache) {
                    return Ok(json!({ "items": [], "next": Value::Null }));
                }
                let hidden = prefs::current();
                let limit = limit.unwrap_or(500);
                let mut cur = cursor;
                loop {
                    let page = reader.children(&parent, cur, limit).map_err(provider_failure)?;
                    let items: Vec<_> = page
                        .items
                        .iter()
                        .filter(|i| !hidden.hides(&i.id))
                        .map(item_json)
                        .collect();
                    if !items.is_empty() || page.next.is_none() {
                        return Ok(json!({ "items": items, "next": page.next }));
                    }
                    cur = page.next;
                }
            }
            Request::Anchor => {
                prefs::sync(&self.data_dir);
                let drive = self.current_drive()?;
                let reader = self.readers.checkout(drive)?;
                return Ok(json!(reader.anchor().map_err(provider_failure)?));
            }
            Request::Changes { anchor, limit, parent } => {
                prefs::sync(&self.data_dir);
                let drive = self.current_drive()?;
                let reader = self.readers.checkout(drive)?;
                let c = reader
                    .changes_since(anchor, limit.unwrap_or(500), parent.as_deref())
                    .map_err(provider_failure)?;
                let mut cache = HashMap::new();
                // What is inside a folder left out of this computer is gone for the system.
                let (gone, updated): (Vec<_>, Vec<_>) = c
                    .updated
                    .iter()
                    .partition(|i| hidden_cached(&reader, drive, &i.id, &mut cache));
                let mut deleted = c.deleted.clone();
                deleted.extend(gone.into_iter().map(|i| i.id.clone()));
                return Ok(json!({
                    "updated": updated.into_iter().map(item_json).collect::<Vec<_>>(),
                    "deleted": deleted,
                    "anchor": c.anchor,
                    "more": c.more,
                }));
            }
            other => other,
        };
        let req = match req {
            Request::Refusals => return Ok(self.refusals()),
            Request::ClearRefusals => {
                let _ = std::fs::remove_file(&self.refusals_path);
                return Ok(Value::Null);
            }
            Request::LoginBegin {
                client_id,
                scopes,
                mode,
                login_hint,
            } => return self.login_begin(client_id, scopes, mode, login_hint),
            Request::LoginFinish => return self.login_finish(),
            Request::LoginCancel => return self.login_cancel(),
            Request::ConsentScopeBegin {
                client_id,
                scope,
                login_hint,
            } => return self.consent_scope_begin(client_id, scope, login_hint),
            Request::ConsentScopeFinish => return self.consent_scope_finish(),
            Request::Prefs => return Ok(json!(*prefs::sync(&self.data_dir))),
            Request::SetPrefs { prefs: mut wanted } => {
                let mut seen_patterns = std::collections::HashSet::new();
                wanted.exclude = wanted
                    .exclude
                    .iter()
                    .filter_map(|p| prefs::normalize_pattern(p))
                    .filter(|p| seen_patterns.insert(p.to_lowercase()))
                    .collect();
                let mut seen_paths = std::collections::HashSet::new();
                wanted.exclude_paths = wanted
                    .exclude_paths
                    .iter()
                    .filter_map(|p| prefs::normalize_path_pattern(p))
                    .filter(|p| seen_paths.insert(p.to_lowercase()))
                    .collect();
                let before = prefs::sync(&self.data_dir);
                let after = prefs::store(&self.data_dir, wanted).map_err(internal)?;
                self.invalidate_account_cache();
                if before.paused && !after.paused {
                    if let Ok(slot) = self.push.lock() {
                        if let Some(handle) = slot.as_ref() {
                            handle.nudge();
                        }
                    }
                }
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
                let total = self.reading_total.load(std::sync::atomic::Ordering::Relaxed);
                return Ok(json!({ "reading": reading, "total": total }));
            }
            Request::LatestRelease { repo } => return self.latest_release(&repo),
            Request::WebUrl { path, id } => {
                let id = match (id.filter(|s| !s.is_empty()), path) {
                    (Some(id), _) => id,
                    (None, Some(path)) => self.locate(&path)?,
                    (None, None) => return Err(Failure::new("bad_request", "missing path or id")),
                };
                let graph = self.graph()?;
                let url = self
                    .runtime
                    .block_on(graph.web_url(&id))
                    .map_err(|e| self.graph_failure(e))?;
                return Ok(json!({ "url": url }));
            }
            Request::ItemActions { path, id } => {
                let id = match (id.filter(|s| !s.is_empty()), path) {
                    (Some(id), _) => id,
                    (None, Some(path)) => self.locate(&path)?,
                    (None, None) => return Err(Failure::new("bad_request", "missing path or id")),
                };
                let graph = self.graph()?;
                let actions = self
                    .runtime
                    .block_on(graph.item_web_actions(&id))
                    .map_err(|e| self.graph_failure(e))?;
                return Ok(json!({
                    "viewOnline": actions.view_online,
                    "share": actions.share,
                    "manageAccess": actions.manage_access,
                    "versionHistory": actions.version_history,
                }));
            }
            Request::DownloadUpdate {
                repo,
                name,
                url,
                digest,
                sig_url,
            } => return self.download_update(&repo, &name, &url, &digest, &sig_url),
            Request::LibraryDrive { link } => {
                let link = library::parse(&link).ok_or_else(|| Failure::new("bad_request", "not a sync link"))?;
                // Asked as the account itself, whatever drive this folder serves.
                let graph = self.base_graph()?;
                // Upgrade the work account token silently to include Sites.ReadWrite.All if possible.
                if let Err(e) = self.runtime.block_on(self.auth.ensure_scopes(SHAREPOINT_SCOPES)) {
                    if e.is_permanent_rejection() {
                        return Err(Failure::new("needs_sharepoint_consent", e));
                    }
                    return Err(Failure::new("network", e));
                }
                let drive = self
                    .runtime
                    .block_on(graph.library_drive(&link.host, &link.site_id, &link.web_id, &link.list_id))
                    .map_err(|e| self.graph_failure(e))?;
                let sp_scope = bd_graph::sharepoint::sharepoint_scope_for_url(&link.web_url);
                let needs_sp_rest_consent = match sp_scope.as_deref() {
                    Some(scope) => match self.runtime.block_on(self.auth.access_token_for_scope(scope)) {
                        Ok(_) => false,
                        Err(e) if e.is_permanent_rejection() => true,
                        Err(_) => false,
                    },
                    None => false,
                };
                return Ok(json!({
                    "driveId": drive,
                    "sharepointScope": sp_scope,
                    "needsSharepointRestConsent": needs_sp_rest_consent,
                }));
            }
            Request::ResolveLibrary {
                drive_id,
                host,
                site_id,
                web_id,
                list_id,
                web_url,
                site_title,
                library_title,
            } => {
                let graph = self.base_graph()?;
                if let Err(e) = self.runtime.block_on(self.auth.ensure_scopes(SHAREPOINT_SCOPES)) {
                    if e.is_permanent_rejection() {
                        return Err(Failure::new("needs_sharepoint_consent", e));
                    }
                    return Err(Failure::new("network", e));
                }
                let clean = |opt: Option<String>| opt.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
                let canonicalize_guid = |opt: Option<String>| -> Option<String> {
                    opt.map(|s| {
                        let trimmed = s
                            .trim()
                            .trim_start_matches('{')
                            .trim_end_matches('}')
                            .to_ascii_lowercase();
                        if trimmed.len() == 32 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
                            format!(
                                "{}-{}-{}-{}-{}",
                                &trimmed[0..8],
                                &trimmed[8..12],
                                &trimmed[12..16],
                                &trimmed[16..20],
                                &trimmed[20..32]
                            )
                        } else {
                            trimmed
                        }
                    })
                    .filter(|s| !s.is_empty())
                };
                let drive_id_input = clean(drive_id);
                let host = clean(host).or_else(|| {
                    web_url
                        .as_deref()
                        .and_then(|u| url::Url::parse(u.trim()).ok())
                        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
                });
                let site_id = clean(site_id);
                let web_id = clean(web_id);
                let list_id = canonicalize_guid(clean(list_id));
                let web_url = clean(web_url);
                let site_title = clean(site_title);
                let library_title = clean(library_title);

                let mut resolved_drive: Option<String> = None;
                let mut resolved_list_id: Option<String> = list_id.clone();
                let mut resolved_url: Option<String> = web_url.clone();
                let mut resolved_title: Option<String> = match (&site_title, &library_title) {
                    (Some(s), Some(l)) => Some(format!("{s} - {l}")),
                    (Some(s), None) => Some(s.clone()),
                    (None, Some(l)) => Some(l.clone()),
                    (None, None) => None,
                };
                // 1. Direct drive_id lookup (e.g. Linux onedrive config / items.sqlite3).
                if let Some(id) = drive_id_input.as_deref() {
                    match self.runtime.block_on(graph.library_drive_by_id(id)) {
                        Ok(res) => {
                            resolved_drive = Some(res.drive_id);
                            if resolved_list_id.is_none() {
                                resolved_list_id = res.list_id;
                            }
                            if !res.web_url.is_empty() {
                                resolved_url = Some(res.web_url);
                            }
                            if resolved_title.is_none() && !res.title.is_empty() {
                                resolved_title = Some(res.title);
                            }
                        }
                        Err(bd_graph::GraphError::NotFound) => {}
                        Err(e) => return Err(self.graph_failure(e)),
                    }
                }
                // 2. Direct GUID lookup when SiteId, WebId, ListId, and Host are available.
                if resolved_drive.is_none() {
                    if let (Some(h), Some(s), Some(w), Some(l)) = (&host, &site_id, &web_id, &list_id) {
                        match self.runtime.block_on(graph.library_drive(h, s, w, l)) {
                            Ok(id) => resolved_drive = Some(id),
                            Err(bd_graph::GraphError::NotFound) => {}
                            Err(e) => return Err(self.graph_failure(e)),
                        }
                    }
                }
                // 3. Fallback: Graph site-by-URL lookup.
                if resolved_drive.is_none() {
                    if let Some(url_str) = web_url.as_deref() {
                        match self
                            .runtime
                            .block_on(graph.library_drive_by_url(url_str, library_title.as_deref()))
                        {
                            Ok(res) => {
                                resolved_drive = Some(res.drive_id);
                                if resolved_list_id.is_none() {
                                    resolved_list_id = res.list_id;
                                }
                                if resolved_url.is_none() || !res.web_url.is_empty() {
                                    resolved_url = Some(res.web_url);
                                }
                                if resolved_title.is_none() && !res.title.is_empty() {
                                    resolved_title = Some(res.title);
                                }
                            }
                            Err(bd_graph::GraphError::NotFound) => {}
                            Err(e) => return Err(self.graph_failure(e)),
                        }
                    }
                }
                // 3. Fallback: Graph site search by name (e.g. macOS OneDrive-SharedLibraries-*).
                if resolved_drive.is_none() {
                    if let Some(query) = site_title.as_deref().or(library_title.as_deref()) {
                        let res = self
                            .runtime
                            .block_on(graph.find_sharepoint_drive_by_name(query, library_title.as_deref()))
                            .map_err(|e| self.graph_failure(e))?;
                        resolved_drive = Some(res.drive_id);
                        if resolved_list_id.is_none() {
                            resolved_list_id = res.list_id;
                        }
                        if resolved_url.is_none() && !res.web_url.is_empty() {
                            resolved_url = Some(res.web_url);
                        }
                        if resolved_title.is_none() && !res.title.is_empty() {
                            resolved_title = Some(res.title);
                        }
                    }
                }
                let drive_id = resolved_drive
                    .ok_or_else(|| Failure::new("not_found", "SharePoint library could not be resolved"))?;
                let final_url = resolved_url.unwrap_or_default();
                let sp_scope = (!final_url.is_empty())
                    .then(|| bd_graph::sharepoint::sharepoint_scope_for_url(&final_url))
                    .flatten();
                let needs_sp_rest_consent = match sp_scope.as_deref() {
                    Some(scope) => match self.runtime.block_on(self.auth.access_token_for_scope(scope)) {
                        Ok(_) => false,
                        Err(e) if e.is_permanent_rejection() => true,
                        Err(_) => false,
                    },
                    None => false,
                };
                return Ok(json!({
                    "driveId": drive_id,
                    "listId": canonicalize_guid(resolved_list_id).unwrap_or_else(|| drive_id.clone()),
                    "title": resolved_title.unwrap_or_else(|| "SharePoint".to_owned()),
                    "webUrl": final_url,
                    "sharepointScope": sp_scope,
                    "needsSharepointRestConsent": needs_sp_rest_consent,
                }));
            }
            Request::ShareLink { path, id } => {
                // View-only links may be made for any item (the person's choice):
                // they are created on a click, one item at a time.
                let id = match (id.filter(|s| !s.is_empty()), path) {
                    (Some(id), _) => id,
                    (None, Some(path)) => self.locate(&path)?,
                    (None, None) => return Err(Failure::new("bad_request", "missing path or id")),
                };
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
                    .map_err(|e| self.graph_failure(e))?;
                if url.is_empty() {
                    return Err(Failure::new("network", "OneDrive returned no link"));
                }
                return Ok(json!({ "url": url, "scope": scope }));
            }
            other => other,
        };
        prefs::sync(&self.data_dir);
        let mut inner = self.locked()?;
        match req {
            Request::LoginBegin { .. }
            | Request::WaitPush { .. }
            | Request::StopPush
            | Request::LoginFinish
            | Request::LoginCancel
            | Request::CancelRefresh
            | Request::RefreshReadingTotal
            | Request::ConsentScopeBegin { .. }
            | Request::ConsentScopeFinish
            | Request::Refusals
            | Request::ClearRefusals
            | Request::Prefs
            | Request::SetPrefs { .. }
            | Request::LatestRelease { .. }
            | Request::WebUrl { .. }
            | Request::ItemActions { .. }
            | Request::ShareLink { .. }
            | Request::LibraryDrive { .. }
            | Request::ResolveLibrary { .. }
            | Request::DownloadUpdate { .. }
            | Request::Progress
            | Request::Account { .. }
            | Request::Root
            | Request::Item { .. }
            | Request::Child { .. }
            | Request::Children { .. }
            | Request::Anchor
            | Request::Changes { .. }
            | Request::Fetch { .. }
            | Request::Refresh { .. }
            | Request::CreateFolder { .. }
            | Request::CreateFile { .. }
            | Request::Replace { .. }
            | Request::Move { .. }
            | Request::MatchChild { .. }
            | Request::Delete { .. } => {
                unreachable!("handled above")
            }
            Request::TopFolders => {
                let provider = inner.provider()?;
                let drive = inner.drive()?;
                let root = provider.root().map_err(provider_failure)?.id;
                let hidden = prefs::current();
                let folders: Vec<Value> = provider
                    .store()
                    .remote_child_folders(drive, &root)
                    .map_err(internal)?
                    .into_iter()
                    .map(|row| json!({ "id": row.id, "name": row.name, "shown": !hidden.hides(&row.id) }))
                    .collect();
                Ok(json!(folders))
            }
            Request::DriveStats => {
                let prefs = prefs::current();
                let counts = match &*inner {
                    Inner::Ready { provider, drive } => provider
                        .store()
                        .visible_counts(*drive, &prefs.hidden_folders)
                        .map_err(internal)?,
                    _ => bd_store::DriveCounts::default(),
                };
                Ok(json!({
                    "files": counts.files,
                    "folders": counts.folders,
                    "bytes": counts.bytes,
                }))
            }
            Request::SignOut => {
                prefs::invalidate();
                // A SharePoint library shares its owning work account's token.json:
                // unlinking the library must not sign out the owning OneDrive account.
                if library::load(&self.data_dir).is_none() {
                    self.auth.logout().map_err(internal)?;
                    self.runtime.block_on(bd_auth::TokenSource::invalidate(&*self.auth));
                }
                if let Ok(mut pending) = self.pending_login.lock() {
                    if let Some(p) = pending.take() {
                        p.cancel.store(true, Ordering::Relaxed);
                    }
                }
                if let Ok(mut active) = self.active_login_cancel.lock() {
                    if let Some(flag) = active.take() {
                        flag.store(true, Ordering::Relaxed);
                    }
                }
                self.clear_needs_sign_in();
                self.stop_push();
                if let Ok(mut cached) = self.graph.lock() {
                    *cached = None;
                }
                if let Ok(mut cached) = self.refresh_provider.lock() {
                    *cached = None;
                }
                self.readers.clear();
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
                self.active_drive.store(0, Ordering::Release);
                self.invalidate_account_cache();
                forgotten.map_err(internal)?;
                Ok(Value::Null)
            }
            Request::Status => Ok(json!({
                "signedIn": self.auth.is_logged_in() && !self.needs_sign_in_active(),
                "ready": matches!(*inner, Inner::Ready { .. }),
            })),
        }
    }

    fn fetch(
        &self,
        id: &str,
        dest: &Path,
        cancel: Option<&CancelToken>,
        on_progress: Option<TransferProgress<'_>>,
    ) -> Reply {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(Failure::new("cancelled", "transfer cancelled"));
        }
        let current_prefs = prefs::sync(&self.data_dir);
        let drive = self.current_drive()?;
        let (rel_path, size, expected, remote_target) = {
            let reader = self.readers.checkout(drive)?;
            let mut cache = HashMap::new();
            if hidden_cached(&reader, drive, id, &mut cache) {
                return Err(Failure::new("not_found", format!("unknown item: {id}")));
            }
            let Some(item) = reader.item(id).map_err(provider_failure)? else {
                return Err(Failure::new("not_found", format!("unknown item: {id}")));
            };
            if current_prefs.paused {
                return Err(Failure::new("paused", "sync is paused"));
            }
            let rel_path = reader
                .store()
                .path_of(drive, id)
                .ok()
                .flatten()
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| item.name.clone());
            let remote_target = item.remote_drive_id.clone().zip(item.remote_item_id.clone());
            let remote_row = reader.store().remote_get(drive, id).ok().flatten();
            let size = remote_row.as_ref().map_or(item.size, |r| r.size);
            let is_file_shortcut = remote_row
                .as_ref()
                .is_some_and(|r| r.mount_id.is_none() && r.remote_drive_id.is_some());
            let expected = bd_graph::DownloadExpectation {
                size: Some(size),
                quick_xor_hash: remote_row.as_ref().and_then(|r| r.hash.clone()),
                if_match: if is_file_shortcut {
                    None
                } else {
                    remote_row.as_ref().and_then(|r| r.etag.clone())
                },
            };
            (rel_path, size, expected, remote_target)
        };
        static FETCH_SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let serial = FETCH_SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file_name = dest
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "fetch".to_owned());
        let tmp = dest.with_file_name(format!(".{file_name}.tmp-{}-{serial}", std::process::id()));
        let graph = self.graph()?;
        let account = self.data_dir.to_string_lossy().into_owned();
        let doing = bd_activity::begin(&account, bd_activity::Kind::Download, &rel_path, size);
        let download = match remote_target {
            Some((rd, ri)) => {
                let target_graph = graph.for_drive(rd);
                self.runtime
                    .block_on(target_graph.download_cancellable(&ri, &tmp, &expected, cancel, on_progress))
            }
            None => self
                .runtime
                .block_on(graph.download_cancellable(id, &tmp, &expected, cancel, on_progress)),
        };
        match download {
            Ok(_receipt) => {
                if let Err(e) = std::fs::rename(&tmp, dest) {
                    let _ = std::fs::remove_file(&tmp);
                    doing.failed(&e.to_string());
                    return Err(Failure::new("internal", e));
                }
                doing.done();
                Ok(json!({ "dest": dest }))
            }
            Err(bd_graph::GraphError::Cancelled) => {
                let _ = std::fs::remove_file(&tmp);
                doing.failed("cancelled");
                Err(Failure::new("cancelled", "transfer cancelled"))
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                doing.failed(&e.to_string());
                Err(match e {
                    bd_graph::GraphError::NotFound => Failure::new("not_found", e),
                    other => self.graph_failure(other),
                })
            }
        }
    }

    fn graph_failure(&self, e: bd_graph::GraphError) -> Failure {
        if matches!(e, bd_graph::GraphError::Cancelled) {
            return Failure::new("cancelled", e);
        }
        if let bd_graph::GraphError::Auth(auth_err) = &e {
            if auth_err.is_permanent_rejection() {
                self.mark_needs_sign_in();
                return Failure::new("not_signed_in", e);
            }
        }
        Failure::new("network", e)
    }

    /// Returns the current SQLite change anchor without holding locks across network I/O.
    fn current_anchor(&self) -> Option<i64> {
        let mut inner = self.inner.lock().ok()?;
        inner.adopt_account();
        inner.provider().ok()?.anchor().ok()
    }

    /// Returns `true` when the Socket.IO push stream for this drive is connected.
    pub fn push_connected(&self) -> bool {
        self.push
            .lock()
            .ok()
            .and_then(|slot| slot.as_ref().map(|h| h.is_connected()))
            .unwrap_or(false)
    }

    /// Starts the background Socket.IO push watcher if signed in and not already running.
    fn ensure_push_started(&self) -> Option<bd_sync::push::PushHandle> {
        if !self.auth.is_logged_in() || self.needs_sign_in_active() {
            return None;
        }
        if let Ok(slot) = self.push.lock() {
            if let Some(existing) = slot.as_ref() {
                return Some(existing.clone());
            }
        }
        let graph = self.graph().ok()?;
        let data_dir = self.data_dir.clone();
        let _guard = self.runtime.enter();
        let handle = bd_sync::push::PushWatcher::spawn(
            Arc::new(graph),
            Arc::new(move || prefs::sync(&data_dir).paused),
            PushConfig::default(),
        );
        if let Ok(mut slot) = self.push.lock() {
            if let Some(existing) = slot.as_ref() {
                handle.stop();
                return Some(existing.clone());
            }
            *slot = Some(handle.clone());
        }
        Some(handle)
    }

    /// Waits for either a debounced Socket.IO push notification or the adaptive
    /// safety/fallback poll timer (60 s while connected, 10 s when disconnected).
    pub fn wait_push(
        &self,
        poll_when_connected: std::time::Duration,
        poll_when_disconnected: std::time::Duration,
    ) -> WaitOutcome {
        if let Some(handle) = self.ensure_push_started() {
            self.runtime
                .block_on(handle.wait_for_sync(poll_when_connected, poll_when_disconnected))
        } else {
            self.runtime.block_on(tokio::time::sleep(poll_when_disconnected));
            WaitOutcome::Poll
        }
    }

    /// Stops the background push watcher, if running.
    pub fn stop_push(&self) {
        if let Ok(mut slot) = self.push.lock() {
            if let Some(handle) = slot.take() {
                handle.stop();
            }
        }
    }

    /// Ensures a lazily-indexed folder's direct children have been fetched from Graph
    /// and committed into SQLite before serving `children` / `child` (e.g. macOS Finder).
    fn ensure_folder_loaded(&self, drive: i64, folder_id: &str) -> Result<(), Failure> {
        if bd_store::is_provisional_id(folder_id) {
            return Ok(());
        }
        {
            let reader = self.readers.checkout(drive)?;
            if reader.store().is_folder_loaded(drive, folder_id).unwrap_or(true) {
                return Ok(());
            }
            if let Ok(Some(row)) = reader.store().remote_get(drive, folder_id) {
                if row.remote_drive_id.is_some() {
                    return Ok(());
                }
            }
        }

        struct BridgeLoadGuard<'a> {
            map: &'a Mutex<HashMap<String, tokio::sync::watch::Receiver<bool>>>,
            key: String,
            tx: Option<tokio::sync::watch::Sender<bool>>,
        }
        impl Drop for BridgeLoadGuard<'_> {
            fn drop(&mut self) {
                if let Ok(mut map) = self.map.lock() {
                    map.remove(&self.key);
                }
                if let Some(tx) = self.tx.take() {
                    let _ = tx.send(true);
                }
            }
        }

        loop {
            let existing_rx = {
                let mut map = self
                    .loading_folders
                    .lock()
                    .map_err(|_| Failure::new("internal", "poisoned lock"))?;
                if let Some(rx) = map.get(folder_id) {
                    Some(rx.clone())
                } else {
                    let (tx, rx) = tokio::sync::watch::channel(false);
                    map.insert(folder_id.to_owned(), rx);
                    let _guard = BridgeLoadGuard {
                        map: &self.loading_folders,
                        key: folder_id.to_owned(),
                        tx: Some(tx),
                    };
                    drop(map);
                    let graph = self.graph()?;
                    match self.runtime.block_on(graph.list_all_children(folder_id)) {
                        Ok(children) => {
                            let mut store = Store::open(&self.data_dir.join("state.db")).map_err(internal)?;
                            store
                                .apply_folder_children(drive, folder_id, &children, true)
                                .map_err(internal)?;
                            return Ok(());
                        }
                        Err(bd_graph::GraphError::NotFound) => {
                            if let Ok(store) = Store::open(&self.data_dir.join("state.db")) {
                                let _ = store.mark_folder_loaded(drive, folder_id);
                            }
                            return Ok(());
                        }
                        Err(e) => return Err(self.graph_failure(e)),
                    }
                }
            };
            if let Some(mut rx) = existing_rx {
                self.runtime.block_on(async {
                    while !*rx.borrow() {
                        if rx.changed().await.is_err() {
                            break;
                        }
                    }
                });
                let reader = self.readers.checkout(drive)?;
                if reader.store().is_folder_loaded(drive, folder_id).unwrap_or(true) {
                    return Ok(());
                }
            }
        }
    }

    /// Runs a delta refresh on a dedicated SQLite WAL connection so `self.inner`
    /// is never held across network I/O (concurrent Finder/Explorer queries stay responsive).
    /// Serialized across processes with `refresh.lock` to prevent concurrent delta stampedes.
    fn refresh(
        &self,
        min_interval: Option<u64>,
        skip_perms: bool,
        lazy: bool,
        preload_dirs: &[Vec<String>],
        onedrive_db_hint: Option<RefreshOneDriveDb<'_>>,
    ) -> Reply {
        const LAZY_BOOTSTRAP_THRESHOLD: u64 = 10_000;
        let refresh_started = std::time::Instant::now();
        self.refresh_cancel.store(false, Ordering::Relaxed);
        prefs::invalidate();
        self.invalidate_account_cache();
        prefs::sync(&self.data_dir);
        if min_interval.is_some() && prefs::current().paused {
            return Ok(json!({
                "skipped": true,
                "pages": 0,
                "upserted": 0,
                "deleted": 0,
                "anchor": self.current_anchor(),
                "pushConnected": self.push_connected(),
            }));
        }
        let lock_path = self.data_dir.join("refresh.lock");
        let lock_file = bd_model::private_fs::open_private(&lock_path).ok();
        if let Some(ref f) = lock_file {
            if min_interval.is_some() {
                // Background / periodic refresh: skip immediately if another refresh is already in flight.
                if matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
                    return Ok(json!({
                        "skipped": true,
                        "pages": 0,
                        "upserted": 0,
                        "deleted": 0,
                        "anchor": self.current_anchor(),
                        "pushConnected": self.push_connected(),
                    }));
                }
            } else {
                // Explicit user refresh: wait for any in-flight refresh to finish cleanly.
                let _ = f.lock();
            }
        }
        let stamp = self.data_dir.join("refresh.stamp");
        if let Some(min) = min_interval {
            let recent = std::fs::metadata(&stamp)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_secs() < min);
            if recent {
                return Ok(json!({
                    "skipped": true,
                    "pages": 0,
                    "upserted": 0,
                    "deleted": 0,
                    "anchor": self.current_anchor(),
                    "pushConnected": self.push_connected(),
                }));
            }
        }
        let _ = bd_model::private_fs::write_private_atomic(&stamp, b"");
        let mut graph = self.graph()?;
        let (drive, before) = self.ensure_attached(&graph)?;
        // Dedicated WAL connection reused across refreshes so listing/item/anchor calls
        // never block on the delta feed and periodic polls never churn SQLite caches.
        let mut cached_provider = self
            .refresh_provider
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))?;
        if cached_provider.as_ref().is_none_or(|(d, _)| *d != drive) {
            let store = Store::open(&self.data_dir.join("state.db")).map_err(internal)?;
            *cached_provider = Some((drive, Provider::new(store, drive)));
        }
        let (_, scan_provider) = cached_provider.as_mut().expect("initialized above");
        let account = self.data_dir.to_string_lossy().into_owned();
        if !prefs::current().paused {
            let replay = self.runtime.block_on(outbox::replay_due(
                scan_provider.store(),
                drive,
                &mut graph,
                outbox::ReplayContext {
                    data_dir: Some(&self.data_dir),
                    account: Some(&account),
                },
            ));
            if replay.changed() || replay.deferred > 0 {
                tracing::info!(
                    target: "bd_ffi::outbox",
                    op = "outbox_replay",
                    replayed = replay.replayed,
                    remapped = replay.remapped,
                    coalesced = replay.coalesced,
                    refused = replay.refused,
                    deferred = replay.deferred,
                    skipped_locked = replay.skipped_locked,
                    "outbox replay pass finished"
                );
            }
        }
        let is_initial_sync = !scan_provider.store().has_completed_initial_sync(drive).unwrap_or(false);
        let is_sharepoint = library::load(&self.data_dir).is_some();
        let base_items = scan_provider
            .store()
            .counts(drive)
            .map(|c| c.files + c.folders)
            .unwrap_or(0);
        let mut imported_from_onedrive_db = false;
        let mut remaining_unloaded = 0u64;
        let mut doing: Option<bd_activity::Doing> = None;
        let mut pre_scan: Option<Result<bd_sync::RemoteScan, bd_sync::SyncError>> = None;

        // Fast path: when migrating from an existing OneDrive Business / SharePoint install
        // with a local `SyncEngineDatabase.db`, import the full tree offline in seconds using
        // only 2 Graph HTTP calls (`GET /root` + `GET /root/delta?token=latest`).
        if is_initial_sync && base_items == 0 {
            if let Some(od_hint) = onedrive_db_hint {
                doing = Some(bd_activity::begin(&account, bd_activity::Kind::Read, "", 0));
                match self.runtime.block_on(bd_sync::bootstrap_from_onedrive_db(
                    &graph,
                    scan_provider.store_mut(),
                    drive,
                    od_hint.db_path,
                    &od_hint.criteria,
                    Some(&self.refresh_cancel),
                    |done, total| {
                        self.reading.store(done, Ordering::Relaxed);
                        if total > 0 {
                            self.reading_total.store(total, Ordering::Relaxed);
                        }
                        let _ = bd_model::private_fs::write_private_atomic(&stamp, b"");
                        if let Some(task) = doing.as_ref() {
                            if total > 0 {
                                task.set_total(total);
                            }
                            task.at(done);
                        }
                    },
                )) {
                    Ok(Some(report)) => {
                        imported_from_onedrive_db = true;
                        bd_activity::log_info(
                            "sync",
                            &account,
                            format!(
                                "Imported {} items ({} folders, {} files) directly from OneDrive local database",
                                report.total, report.folders, report.files
                            ),
                        );
                        pre_scan = Some(Ok(bd_sync::RemoteScan {
                            pages: 1,
                            upserted: report.total + 1,
                            deleted: 0,
                            resynced: false,
                        }));
                    }
                    Ok(None) => {
                        // Unsupported format, missing/locked DB, or unmatched scope — fall back cleanly.
                        drop(doing.take());
                        self.reading.store(0, Ordering::Relaxed);
                        self.reading_total.store(0, Ordering::Relaxed);
                    }
                    Err(e) => {
                        pre_scan = Some(Err(e));
                    }
                }
            }
        }

        let mut use_lazy = false;
        let mut scan = match pre_scan {
            Some(already) => already,
            None => {
                let mut expected_total = if is_initial_sync {
                    self.runtime
                        .block_on(library::fetch_remote_item_count(&self.data_dir, &self.auth))
                        .unwrap_or(0)
                } else {
                    0
                };
                use_lazy = is_initial_sync
                    && (expected_total >= LAZY_BOOTSTRAP_THRESHOLD || ((lazy || is_sharepoint) && expected_total == 0));
                self.reading_total.store(expected_total, Ordering::Relaxed);
                if is_initial_sync && base_items > 0 {
                    self.reading.store(base_items, Ordering::Relaxed);
                }
                doing = (min_interval.is_none() || is_initial_sync).then(|| {
                    let task = bd_activity::begin(&account, bd_activity::Kind::Read, "", expected_total);
                    if is_initial_sync && base_items > 0 {
                        task.at(base_items);
                    }
                    task
                });
                if use_lazy {
                    self.runtime
                        .block_on(bd_sync::bootstrap_lazy_drive(
                            &graph,
                            scan_provider.store_mut(),
                            drive,
                            preload_dirs,
                            Some(&self.refresh_cancel),
                            |upserted| {
                                self.reading.store(upserted, Ordering::Relaxed);
                                let _ = bd_model::private_fs::write_private_atomic(&stamp, b"");
                                if let Some(task) = doing.as_ref() {
                                    task.at(upserted);
                                }
                            },
                        ))
                        .map(|report| {
                            remaining_unloaded = report.remaining_unloaded_folders;
                            bd_sync::RemoteScan {
                                pages: report.preloaded_folders,
                                upserted: report.upserted,
                                deleted: 0,
                                resynced: false,
                            }
                        })
                } else {
                    self.runtime.block_on(bd_sync::observe_remote_cancellable(
                        &mut graph,
                        scan_provider.store_mut(),
                        drive,
                        Some(&self.refresh_cancel),
                        |scan| {
                            if expected_total == 0 {
                                let live_total = self.reading_total.load(Ordering::Relaxed);
                                if live_total > 0 {
                                    expected_total = live_total;
                                    if let Some(task) = doing.as_ref() {
                                        task.set_total(expected_total);
                                    }
                                } else if scan.resynced && base_items > 0 {
                                    expected_total = base_items;
                                    self.reading_total.store(expected_total, Ordering::Relaxed);
                                    if let Some(task) = doing.as_ref() {
                                        task.set_total(expected_total);
                                    }
                                }
                            }
                            let page_items = scan.upserted + scan.deleted;
                            let display_items = if is_initial_sync && !scan.resynced {
                                base_items.saturating_add(page_items)
                            } else {
                                page_items
                            };
                            self.reading.store(display_items, Ordering::Relaxed);
                            let _ = bd_model::private_fs::write_private_atomic(&stamp, b"");
                            if display_items > 0 {
                                let task = doing.get_or_insert_with(|| {
                                    bd_activity::begin(&account, bd_activity::Kind::Read, "", expected_total)
                                });
                                task.at(display_items);
                            }
                        },
                    ))
                }
            }
        };
        if let Ok(primary_scan) = &mut scan {
            if !self.refresh_cancel.load(Ordering::Relaxed) {
                match self.runtime.block_on(bd_sync::observe_mounts(
                    &mut graph,
                    scan_provider.store_mut(),
                    drive,
                    |_| {},
                )) {
                    Ok(mount_scan) => {
                        primary_scan.pages += mount_scan.pages;
                        primary_scan.upserted += mount_scan.upserted;
                        primary_scan.deleted += mount_scan.deleted;
                    }
                    Err(e) => {
                        tracing::warn!(
                            target: "bd_ffi::refresh",
                            op = "observe_mounts",
                            err_msg = %bd_log::redact::sanitize_text(&e.to_string()),
                            "mounted shared-folder refresh failed"
                        );
                    }
                }
                // On macOS (no `bd-mount` daemon), warm only top-level unloaded folders (depth 1)
                // during periodic refreshes so top-level folders open instantly while deeper
                // subfolders load on demand in ~200 ms without crawling 800k+ item trees.
                #[cfg(target_os = "macos")]
                if !is_initial_sync && !prefs::current().paused {
                    if let Ok(root) = scan_provider.root() {
                        if scan_provider
                            .store()
                            .unloaded_child_folder_count(drive, &root.id)
                            .unwrap_or(0)
                            > 0
                        {
                            if let Ok(batch) = self.runtime.block_on(bd_sync::fill_unloaded_children_of_batch(
                                &graph,
                                scan_provider.store_mut(),
                                drive,
                                &root.id,
                                32,
                                6,
                                Some(&self.refresh_cancel),
                            )) {
                                primary_scan.pages += batch.folders_filled;
                                primary_scan.upserted += batch.items_upserted;
                                remaining_unloaded = batch.remaining_unloaded_folders;
                            }
                        }
                    }
                }
            }
        }
        drop(doing);
        self.reading.store(0, Ordering::Relaxed);
        self.reading_total.store(0, Ordering::Relaxed);
        let _ = bd_model::private_fs::write_private_atomic(&stamp, b"");
        let mut perms_updated = 0usize;
        if let Ok(scan) = &scan {
            self.clear_needs_sign_in();
            if !skip_perms && is_sharepoint {
                if min_interval.is_none() {
                    self.auth.clear_scope_cooldowns();
                }
                let force_perms = min_interval.is_none();
                let outcome = match self.runtime.block_on(library::sync_permissions_or_schedule(
                    &self.data_dir,
                    &self.auth,
                    scan_provider.store(),
                    drive,
                    force_perms,
                    None,
                )) {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        tracing::warn!(
                            target: "bd_ffi::perms",
                            op = "sync_permissions",
                            err_msg = %bd_log::redact::sanitize_text(&err),
                            "SharePoint permission sync failed"
                        );
                        library::PermsSyncOutcome::Completed { changed: 0 }
                    }
                };
                if let library::PermsSyncOutcome::Completed { changed } = outcome {
                    perms_updated = changed;
                    // If SharePoint REST permissions have never succeeded (e.g. tenant lacks AllSites.Read),
                    // allow explicit refresh to clear stale reactive 403 flags.
                    if min_interval.is_none() && scan_provider.store().drive_perms_synced_at(drive).unwrap_or(0) == 0 {
                        perms_updated += scan_provider.store().remote_clear_read_only(drive).unwrap_or(0);
                    }
                }
            } else if min_interval.is_none() {
                // Non-SharePoint drive: explicit user refresh clears cached reactive read-only flags.
                perms_updated += scan_provider.store().remote_clear_read_only(drive).unwrap_or(0);
            }
            tell_remote_changes(&account, scan_provider, drive, before, scan.upserted, scan.deleted);
        }
        scan_provider.store().shrink_memory();
        let anchor_result = scan.is_ok().then(|| scan_provider.anchor());
        let is_store_corrupt = matches!(&scan, Err(bd_sync::SyncError::Store(err)) if err.is_corrupt());
        if is_store_corrupt {
            *cached_provider = None;
            drop(cached_provider);
            self.quarantine_corrupt_store();
        }
        let scan = scan.map_err(|e| {
            if matches!(e, bd_sync::SyncError::Cancelled) {
                return Failure::new("cancelled", "cancelled");
            }
            if let bd_sync::SyncError::Graph(bd_graph::GraphError::Auth(auth_err)) = &e {
                if auth_err.is_permanent_rejection() {
                    self.mark_needs_sign_in();
                    return Failure::new("not_signed_in", e);
                }
            }
            Failure::new("network", e)
        })?;
        let anchor = anchor_result
            .expect("anchor queried whenever scan succeeds")
            .map_err(provider_failure)?;
        let refresh_ms = refresh_started.elapsed().as_millis() as u64;
        if scan.upserted > 0
            || scan.deleted > 0
            || perms_updated > 0
            || scan.resynced
            || use_lazy
            || imported_from_onedrive_db
            || refresh_ms >= 500
        {
            tracing::info!(
                target: "bd_ffi::refresh",
                op = "refresh",
                pages = scan.pages,
                upserted = scan.upserted,
                deleted = scan.deleted,
                perms_updated,
                resynced = scan.resynced,
                lazy = use_lazy,
                imported_from_onedrive_db,
                unloaded_folders = remaining_unloaded,
                anchor,
                duration_ms = refresh_ms,
                "refresh completed"
            );
        } else {
            tracing::debug!(
                target: "bd_ffi::refresh",
                op = "refresh",
                pages = scan.pages,
                anchor,
                duration_ms = refresh_ms,
                "refresh completed with no changes"
            );
        }
        Ok(json!({
            "lazy": use_lazy,
            "importedFromOneDriveDb": imported_from_onedrive_db,
            "unloadedFolders": remaining_unloaded,
            "pages": scan.pages,
            "upserted": scan.upserted,
            "deleted": scan.deleted,
            "permsUpdated": perms_updated,
            "anchor": anchor,
            "pushConnected": self.push_connected(),
        }))
    }

    /// Ensures the account/drive is attached in `self.inner` without holding the
    /// lock across the `drive_info()` network call. Returns `(drive_id, current_anchor)`.
    fn ensure_attached(&self, graph: &GraphClient) -> Result<(i64, i64), Failure> {
        {
            let inner = self.locked()?;
            if let Inner::Ready { provider, drive } = &*inner {
                let before = provider.anchor().map_err(provider_failure)?;
                return Ok((*drive, before));
            }
        }
        let info = self
            .runtime
            .block_on(graph.drive_info())
            .map_err(|e| self.graph_failure(e))?;
        cache_drive_metadata(&self.data_dir, &info);
        let mut inner = self.locked()?;
        let _ = attach_info(&mut inner, info)?;
        let Inner::Ready { provider, drive } = &*inner else {
            return Err(Failure::new("not_signed_in", "no account signed in"));
        };
        self.active_drive.store(*drive, Ordering::Release);
        self.account_checked_at_ms.store(monotonic_ms(), Ordering::Release);
        let before = provider.anchor().map_err(provider_failure)?;
        Ok((*drive, before))
    }

    /// The identifier of the item at `path` (segments separated by `/` or
    /// `\\`). The lock is released before any network call.
    fn locate(&self, path: &str) -> Result<String, Failure> {
        let inner = self.locked()?;
        let provider = inner.provider()?;
        let drive = inner.drive()?;
        let mut current = provider.root().map_err(provider_failure)?.id;
        for part in path.split(['/', '\\']).filter(|part| !part.is_empty()) {
            match provider
                .store()
                .effective_child(drive, &current, part)
                .map_err(internal)?
            {
                Some(child) if !child.deleted => current = child.id,
                _ => return Err(Failure::new("not_found", format!("not found on OneDrive: {path}"))),
            }
        }
        Ok(current)
    }

    fn invalidate_account_cache(&self) {
        self.account_checked_at_ms.store(0, Ordering::Release);
    }

    fn account_check_due(&self) -> bool {
        let last = self.account_checked_at_ms.load(Ordering::Acquire);
        last == 0 || monotonic_ms().saturating_sub(last) >= ACCOUNT_CHECK_INTERVAL_MS
    }

    fn sync_account_state(&self, inner: &mut Inner) {
        inner.adopt_account();
        #[cfg(test)]
        self.adopt_checks.fetch_add(1, Ordering::Relaxed);
        let drive = inner.drive().unwrap_or(0);
        self.active_drive.store(drive, Ordering::Release);
        self.account_checked_at_ms.store(monotonic_ms(), Ordering::Release);
    }

    /// Returns the active `drive_id` without acquiring `Mutex<Inner>` when the
    /// monotonic `adopt_account()` throttle window has not elapsed.
    fn current_drive(&self) -> Result<i64, Failure> {
        if !self.account_check_due() {
            let drive = self.active_drive.load(Ordering::Acquire);
            return if drive > 0 {
                Ok(drive)
            } else {
                Err(Failure::new("not_signed_in", "no account signed in"))
            };
        }
        let inner = self.locked()?;
        inner.drive()
    }

    fn locked(&self) -> Result<std::sync::MutexGuard<'_, Inner>, Failure> {
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))?;
        if self.account_check_due() {
            self.sync_account_state(&mut inner);
        }
        Ok(inner)
    }

    fn match_child(&self, parent: &str, name: &str, folder: bool, src: Option<&Path>) -> Reply {
        prefs::sync(&self.data_dir);
        let drive = self.current_drive()?;
        let candidate = {
            let reader = self.readers.checkout(drive)?;
            let mut cache = HashMap::new();
            let row = reader.store().effective_child(drive, parent, name).map_err(internal)?;
            match row {
                Some(row) => match reader.item(&row.id).map_err(provider_failure)? {
                    Some(item) if !hidden_cached(&reader, drive, &item.id, &mut cache) => Some((row, item_json(&item))),
                    _ => None,
                },
                None => None,
            }
        };
        let Some((row, item)) = candidate else {
            return Ok(Value::Null);
        };
        let matches = remote_row_matches_local(&row, folder, src).map_err(internal)?;
        Ok(json!({
            "item": item,
            "matches": matches,
        }))
    }

    fn write_with_control(
        &self,
        mut op: write::Op,
        cancel: Option<&CancelToken>,
        on_progress: Option<TransferProgress<'_>>,
    ) -> Reply {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(Failure::new("cancelled", "transfer cancelled"));
        }
        // Reload shared preferences (exclusions, bandwidth limits, paused) before every write.
        let current_prefs = prefs::sync(&self.data_dir);
        if let write::Op::CreateFolder { name, .. } | write::Op::CreateFile { name, .. } = &op {
            if write::stays_local(name) {
                return Err(write_failure(write::WriteError::Ignored(name.clone())));
            }
        }
        let paused = current_prefs.paused;
        if paused && !op.is_structural() {
            return Err(Failure::new("paused", "sync is paused"));
        }
        // Resolve any already-remapped provisional IDs before checks and reporting.
        if let Ok(inner) = self.locked() {
            if let (Ok(provider), Ok(drive)) = (inner.provider(), inner.drive()) {
                let _ = op.resolve_ids(provider.store(), drive);
            }
        }
        let reactive_perm_target = match &op {
            write::Op::CreateFolder { parent, .. } | write::Op::CreateFile { parent, .. } => {
                Some((parent.clone(), bd_model::ItemPermissions::ADD))
            }
            write::Op::Replace { id, .. } => Some((id.clone(), bd_model::ItemPermissions::EDIT)),
            write::Op::Delete { id, .. } => Some((id.clone(), bd_model::ItemPermissions::DELETE)),
            write::Op::Move { id, parent, .. } => {
                // Only attribute a 403 on a same-folder rename unambiguously to the item's EDIT right.
                let same_parent = self
                    .locked()
                    .ok()
                    .and_then(|inner| {
                        let p = inner.provider().ok()?;
                        let d = inner.drive().ok()?;
                        p.store().effective_get(d, id).ok().flatten()
                    })
                    .is_some_and(|r| r.parent_id.as_deref() == Some(parent.as_str()));
                same_parent.then(|| (id.clone(), bd_model::ItemPermissions::EDIT))
            }
        };
        // What the person attempted (full relative path where known), for refusals & Activity.
        let (action, what, kind, activity_size, keyed_src) = {
            let inner = self.locked()?;
            let (provider, drive) = (inner.provider()?, inner.drive()?);
            let rel_of = |id: &str| {
                provider
                    .store()
                    .effective_path_of(drive, id)
                    .ok()
                    .flatten()
                    .filter(|p| !p.is_empty())
                    .or_else(|| provider.store().effective_get(drive, id).ok().flatten().map(|r| r.name))
                    .unwrap_or_else(|| id.to_owned())
            };
            let child_path =
                |parent: &str, name: &str| match provider.store().effective_path_of(drive, parent).ok().flatten() {
                    Some(p) if !p.is_empty() => format!("{p}/{name}"),
                    _ => name.to_owned(),
                };
            match &op {
                write::Op::CreateFolder { parent, name } => (
                    "create_folder",
                    child_path(parent, name),
                    bd_activity::Kind::CreateFolder,
                    0,
                    None,
                ),
                write::Op::CreateFile { parent, name, src } => (
                    "create_file",
                    child_path(parent, name),
                    bd_activity::Kind::Upload,
                    std::fs::metadata(src).map_or(0, |m| m.len()),
                    Some(src.to_string_lossy().into_owned()),
                ),
                write::Op::Replace { id, src, .. } => (
                    "replace",
                    rel_of(id),
                    bd_activity::Kind::Upload,
                    std::fs::metadata(src).map_or(0, |m| m.len()),
                    Some(src.to_string_lossy().into_owned()),
                ),
                write::Op::Move { id, name, .. } => (
                    "move",
                    format!("{} → {name}", rel_of(id)),
                    bd_activity::Kind::Move,
                    0,
                    None,
                ),
                write::Op::Delete { id, .. } => ("delete", rel_of(id), bd_activity::Kind::Delete, 0, None),
            }
        };
        let done = self.write_inner(
            op,
            paused,
            kind,
            &what,
            activity_size,
            keyed_src.as_deref(),
            cancel,
            on_progress,
        );
        if let Err(e) = &done {
            if matches!(e, write::WriteError::AccessDenied(_)) {
                if let (Some((target, bit)), Ok(inner)) = (reactive_perm_target, self.locked()) {
                    if let (Ok(provider), Ok(drive)) = (inner.provider(), inner.drive()) {
                        let _ = provider.store().remote_clear_perm_bit(drive, &target, bit);
                        if let Ok(Some(row)) = provider.store().remote_get(drive, &target) {
                            if let Some(mid) = row.mount_id {
                                let _ = provider.store().mark_mount_read_only(drive, mid);
                            } else if let Ok(Some(m)) = provider.store().get_mount_by_anchor(drive, &target) {
                                let _ = provider.store().mark_mount_read_only(drive, m.mount_id);
                            }
                        }
                    }
                }
            }
            // Note: do NOT persist transient HTTP 423 / `resourceLocked` errors into
            // `CHECKED_OUT_OTHER`: co-authoring / open-file locks expire on OneDrive without
            // a delta unlock event, so caching them in SQLite would permanently block future
            // edits/deletes. Authoritative SharePoint checkouts come from delta / REST sync.
            if let write::WriteError::Remote(bd_graph::GraphError::Auth(auth_err)) = e {
                if auth_err.is_permanent_rejection() {
                    self.mark_needs_sign_in();
                }
            }
            // Ignored files (.DS_Store…) and user cancellations do not deserve a refusal alert.
            if !matches!(e, write::WriteError::Ignored(_) | write::WriteError::Cancelled) {
                let code = write_code(e);
                self.note_refusal(action, &what, code, &e.to_string());
                if !matches!(code, "network" | "not_signed_in" | "internal" | "local_file_changed") {
                    let account = self.data_dir.to_string_lossy().into_owned();
                    bd_activity::note(&account, kind, &what, bd_activity::Outcome::Refused, 0, &e.to_string());
                }
            }
        }
        match done.map_err(write_failure)? {
            write::Recorded::Wrote(item) => {
                let inner = self.locked()?;
                let fresh = inner.provider()?.item(&item.id).map_err(provider_failure)?;
                Ok(fresh.as_ref().map(item_json).unwrap_or(Value::Null))
            }
            write::Recorded::Conflicted { server, conflict } => {
                let account = self.data_dir.to_string_lossy().into_owned();
                bd_activity::log_info(
                    "sync",
                    &account,
                    format!("Saved conflict copy “{}” alongside “{}”", conflict.name, server.name),
                );
                let inner = self.locked()?;
                let provider = inner.provider()?;
                let fresh_server = provider.item(&server.id).map_err(provider_failure)?;
                let fresh_conflict = provider.item(&conflict.id).map_err(provider_failure)?;
                let mut reply = fresh_server.as_ref().map(item_json).unwrap_or(Value::Null);
                if let (Some(obj), Some(conflict_item)) = (reply.as_object_mut(), fresh_conflict.as_ref()) {
                    obj.insert("conflict".into(), item_json(conflict_item));
                }
                Ok(reply)
            }
            write::Recorded::Deleted => Ok(Value::Null),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_inner(
        &self,
        op: write::Op,
        paused: bool,
        kind: bd_activity::Kind,
        what: &str,
        size: u64,
        keyed_src: Option<&str>,
        cancel: Option<&CancelToken>,
        on_progress: Option<TransferProgress<'_>>,
    ) -> Result<write::Recorded, write::WriteError> {
        use write::WriteError as W;
        let lock = || self.locked().map_err(|f| W::NotSignedIn(f.message));
        let structural = op.is_structural();
        let account = self.data_dir.to_string_lossy().into_owned();
        if structural {
            // 1. Check, lock held. No network call before this succeeds.
            let (plan, drive) = {
                let inner = lock()?;
                let provider = inner.provider().map_err(|f| W::NotSignedIn(f.message))?;
                let drive = inner.drive().map_err(|f| W::NotSignedIn(f.message))?;
                let plan = write::Guard {
                    store: provider.store(),
                    drive,
                    scope: write::WriteScope::All,
                }
                .check(op)?;
                if paused || outbox::must_queue_structural(provider.store(), drive, plan.op())? {
                    let queued = outbox::enqueue_structural(provider.store(), drive, &plan)?;
                    return Ok(match queued {
                        Some(item) => write::Recorded::Wrote(item),
                        None => write::Recorded::Deleted,
                    });
                }
                (plan, drive)
            };
            // 2. Send, without the lock. Record in Activity so macOS Finder writes appear in the app.
            let mut graph = self.graph().map_err(|f| W::NotSignedIn(f.message))?;
            let mut doing = bd_activity::begin(&account, kind, what, size);
            if let Some(key) = keyed_src {
                doing = doing.keyed(key);
            }
            let fallback_op = plan.op().clone();
            let done = match self
                .runtime
                .block_on(plan.run_cancellable(&mut graph, cancel, on_progress))
            {
                Ok(done) => {
                    doing.done();
                    done
                }
                Err(e) => {
                    if write::is_transient_write_error(&e) {
                        let inner = lock()?;
                        let provider = inner.provider().map_err(|f| W::NotSignedIn(f.message))?;
                        let fb_plan = write::Guard {
                            store: provider.store(),
                            drive,
                            scope: write::WriteScope::All,
                        }
                        .check(fallback_op)?;
                        let queued = outbox::enqueue_structural(provider.store(), drive, &fb_plan)?;
                        doing.done();
                        return Ok(match queued {
                            Some(item) => write::Recorded::Wrote(item),
                            None => write::Recorded::Deleted,
                        });
                    }
                    doing.failed(&e.to_string());
                    return Err(e);
                }
            };
            let inner = lock()?;
            let provider = inner.provider().map_err(|f| W::NotSignedIn(f.message))?;
            return write::Guard {
                store: provider.store(),
                drive,
                scope: write::WriteScope::All,
            }
            .record(done);
        }

        // Reject content uploads targeting an unremapped provisional folder with a transient
        // error so the OS retries once the folder is created on OneDrive.
        let waits_for_provisional = match &op {
            write::Op::CreateFile { parent, .. } => bd_store::is_provisional_id(parent),
            write::Op::Replace { id, .. } => bd_store::is_provisional_id(id),
            _ => false,
        };
        if waits_for_provisional {
            return Err(W::Remote(bd_graph::GraphError::Io(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "parent folder pending sync",
            ))));
        }

        struct BridgeGuard<'a>(&'a Bridge);
        impl write::GuardAccess for BridgeGuard<'_> {
            fn with_guard<T>(
                &mut self,
                f: impl FnOnce(&write::Guard<'_>) -> Result<T, write::WriteError>,
            ) -> Result<T, write::WriteError> {
                let inner = self.0.locked().map_err(|e| W::NotSignedIn(e.message))?;
                let provider = inner.provider().map_err(|e| W::NotSignedIn(e.message))?;
                let drive = inner.drive().map_err(|e| W::NotSignedIn(e.message))?;
                let guard = write::Guard {
                    store: provider.store(),
                    drive,
                    scope: write::WriteScope::All,
                };
                f(&guard)
            }
        }
        let conflict_label = bd_model::names::computer_name();
        let mut access = BridgeGuard(self);
        let mut doing = None;
        let result = self.runtime.block_on(write::execute_cancellable(
            &mut access,
            || self.graph().map_err(|f| W::NotSignedIn(f.message)),
            op,
            &conflict_label,
            cancel,
            on_progress,
            || {
                let mut t = bd_activity::begin(&account, kind, what, size);
                if let Some(key) = keyed_src {
                    t = t.keyed(key);
                }
                doing = Some(t);
            },
        ));
        match result {
            Ok(recorded) => {
                if let Some(t) = doing {
                    t.done();
                }
                Ok(recorded)
            }
            Err(e) => {
                if let Some(t) = doing {
                    t.failed(&e.to_string());
                }
                Err(e)
            }
        }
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

    fn login_begin(
        &self,
        client_id: String,
        scopes: Option<String>,
        mode: Option<String>,
        login_hint: Option<String>,
    ) -> Reply {
        let client_id = if client_id.trim().is_empty() {
            self.policy.client_id.clone()
        } else {
            client_id
        };
        let auth = &self.auth;
        let default_scopes = if library::needs_sharepoint_scopes(&self.data_dir) {
            SHAREPOINT_SCOPES
        } else {
            DEFAULT_SCOPES
        };
        let requested = scopes.as_deref().unwrap_or(default_scopes);
        let force_device = mode.as_deref() == Some("device_code");
        let (flow, reply) = if !force_device {
            match self
                .runtime
                .block_on(auth.begin_browser_login(&client_id, requested, login_hint.as_deref()))
            {
                Ok(login) => {
                    let reply = json!({
                        "uri": login.authorize_url,
                        "code": "",
                        "expiresIn": login.expires_in,
                        "mode": "pkce",
                    });
                    (PendingLoginFlow::Browser(login), reply)
                }
                Err(_e) => {
                    let code = self
                        .runtime
                        .block_on(auth.begin_device_login(&client_id, requested))
                        .map_err(auth_failure)?;
                    let reply = json!({
                        "uri": code.verification_uri,
                        "code": code.user_code,
                        "expiresIn": code.expires_in,
                        "mode": "device_code",
                    });
                    (PendingLoginFlow::Device(code), reply)
                }
            }
        } else {
            let code = self
                .runtime
                .block_on(auth.begin_device_login(&client_id, requested))
                .map_err(auth_failure)?;
            let reply = json!({
                "uri": code.verification_uri,
                "code": code.user_code,
                "expiresIn": code.expires_in,
                "mode": "device_code",
            });
            (PendingLoginFlow::Device(code), reply)
        };
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut active) = self.active_login_cancel.lock() {
            if let Some(prev) = active.take() {
                prev.store(true, Ordering::Relaxed);
            }
        }
        let mut pending = self
            .pending_login
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))?;
        if let Some(prev) = pending.replace(PendingLogin {
            client_id,
            flow,
            cancel,
        }) {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        Ok(reply)
    }

    fn login_cancel(&self) -> Reply {
        if let Ok(mut pending) = self.pending_login.lock() {
            if let Some(p) = pending.take() {
                p.cancel.store(true, Ordering::Relaxed);
            }
        }
        if let Ok(mut active) = self.active_login_cancel.lock() {
            if let Some(flag) = active.take() {
                flag.store(true, Ordering::Relaxed);
            }
        }
        Ok(Value::Null)
    }

    fn login_finish(&self) -> Reply {
        let pending = self
            .pending_login
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))?
            .take();
        let Some(PendingLogin {
            client_id,
            flow,
            cancel,
        }) = pending
        else {
            return Err(Failure::new(
                "bad_request",
                "no sign-in in progress: call login_begin first",
            ));
        };
        if let Ok(mut active) = self.active_login_cancel.lock() {
            *active = Some(cancel.clone());
        }
        let auth = &self.auth;
        let finished = match flow {
            PendingLoginFlow::Browser(login) => self
                .runtime
                .block_on(auth.finish_browser_login_cancellable(&client_id, login, &cancel)),
            PendingLoginFlow::Device(code) => self
                .runtime
                .block_on(auth.finish_device_login_cancellable(&client_id, &code, &cancel)),
        };
        if let Ok(mut active) = self.active_login_cancel.lock() {
            *active = None;
        }
        finished.map_err(auth_failure)?;
        self.clear_needs_sign_in();
        let graph = self.graph()?;
        // Check existing account before attaching: if re-authenticating an already linked
        // profile, reject if the user signed into a different Microsoft account so state.db
        // is never cross-contaminated.
        let existing_username: Option<String> = {
            let inner = self.locked()?;
            match &*inner {
                Inner::Ready { provider, .. } => provider
                    .store()
                    .list_drives()
                    .ok()
                    .and_then(|d| d.into_iter().next())
                    .map(|d| d.username),
                _ => None,
            }
        };
        let info = self
            .runtime
            .block_on(graph.drive_info())
            .map_err(|e| self.graph_failure(e))?;
        cache_drive_metadata(&self.data_dir, &info);
        let lib = library::load(&self.data_dir);
        if let Some(expected) = existing_username {
            if lib.is_none() && !expected.eq_ignore_ascii_case(&info.owner) {
                let _ = self.auth.logout();
                self.mark_needs_sign_in();
                return Err(Failure::new(
                    "wrong_account",
                    format!("signed in as {}, expected {expected}", info.owner),
                ));
            }
            return Ok(json!({ "owner": info.owner, "kind": info.kind.as_str() }));
        }
        let info = match lib {
            Some(lib) => bd_graph::DriveInfo {
                id: lib.drive_id,
                kind: bd_model::AccountKind::Business,
                owner: lib.email,
                web_url: if info.web_url.is_empty() {
                    lib.web_url
                } else {
                    info.web_url
                },
            },
            None => info,
        };
        let mut inner = self.locked()?;
        let (owner, kind) = attach_info(&mut inner, info)?;
        if let Ok(drive) = inner.drive() {
            self.active_drive.store(drive, Ordering::Release);
            self.account_checked_at_ms.store(monotonic_ms(), Ordering::Release);
        }
        Ok(json!({ "owner": owner, "kind": kind }))
    }

    fn consent_scope_begin(&self, client_id: String, scope: String, login_hint: Option<String>) -> Reply {
        if client_id.trim().is_empty() || scope.trim().is_empty() {
            return Err(Failure::new("bad_request", "missing client_id or scope"));
        }
        let login = self
            .runtime
            .block_on(self.auth.begin_scope_consent(&client_id, &scope, login_hint.as_deref()))
            .map_err(|e| Failure::new("network", e))?;
        let reply = json!({
            "uri": login.authorize_url,
            "expiresIn": login.expires_in,
        });
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut active) = self.active_consent_cancel.lock() {
            if let Some(prev) = active.take() {
                prev.store(true, Ordering::Relaxed);
            }
        }
        let mut pending = self
            .pending_consent
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))?;
        if let Some(prev) = pending.replace(PendingConsent {
            client_id,
            scope,
            login,
            cancel,
        }) {
            prev.cancel.store(true, Ordering::Relaxed);
        }
        Ok(reply)
    }

    fn consent_scope_finish(&self) -> Reply {
        let pending = self
            .pending_consent
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))?
            .take();
        let Some(PendingConsent {
            client_id,
            scope,
            login,
            cancel,
        }) = pending
        else {
            return Err(Failure::new(
                "bad_request",
                "no scope consent in progress: call consent_scope_begin first",
            ));
        };
        if let Ok(mut active) = self.active_consent_cancel.lock() {
            *active = Some(cancel.clone());
        }
        let finished = self.runtime.block_on(
            self.auth
                .finish_scope_consent_cancellable(&client_id, &scope, login, &cancel),
        );
        if let Ok(mut active) = self.active_consent_cancel.lock() {
            *active = None;
        }
        finished.map_err(|e| match e {
            bd_auth::AuthError::Cancelled => Failure::new("cancelled", e),
            other => Failure::new("consent_failed", other),
        })?;
        Ok(json!({ "ok": true }))
    }

    /// Asks GitHub for the latest release: its version, its page and its
    /// files. Fetches the static `latest.json` release asset first (with ETag
    /// caching) to avoid GitHub REST API rate limits, falling back to the REST
    /// API only when `latest.json` returns HTTP 404 for older releases.
    /// Nothing about this computer or the account is sent.
    fn latest_release(&self, repo: &str) -> Reply {
        if !valid_repo(repo) {
            return Err(Failure::new("bad_request", "invalid repository name"));
        }
        let client = shared_update_http().map_err(|e| Failure::new("network", e))?;
        let manifest_url = format!("https://github.com/{repo}/releases/latest/download/latest.json");
        let api_url = format!("https://api.github.com/repos/{repo}/releases/latest");
        let cache_path = profiles::shared_dir(&self.data_dir)
            .join("updates")
            .join(LATEST_RELEASE_CACHE_FILE);
        self.runtime.block_on(fetch_latest_release(
            &client,
            repo,
            &manifest_url,
            &api_url,
            &cache_path,
        ))
    }

    /// Fetches one file of a release of `repo` into `updates/` of the app's
    /// data folder. Enforces HTTPS-only, verifies both the published SHA-256
    /// digest and the detached Ed25519 signature against compile-time pinned
    /// public key(s), and renames atomically only after verification passes.
    fn download_update(&self, repo: &str, name: &str, url: &str, digest: &str, sig_url: &str) -> Reply {
        use sha2::Digest as _;
        use tokio::io::AsyncWriteExt as _;
        const MAX_UPDATE_BYTES: u64 = 512 * 1024 * 1024;

        let wanted = validate_download_update_request(repo, name, url, digest, sig_url)?;

        // Fetch and parse the detached Ed25519 signature before downloading
        // the full artifact so unsigned/malformed releases fail fast.
        let sig_bytes: Vec<u8> = self.runtime.block_on(async {
            let mut resp = shared_update_http()
                .map_err(|e| Failure::new("network", e))?
                .get(sig_url)
                .send()
                .await
                .map_err(|e| Failure::new("network", e))?
                .error_for_status()
                .map_err(|e| Failure::new("bad_signature", format!("missing update signature: {e}")))?;
            let mut buf = Vec::new();
            while let Some(chunk) = resp.chunk().await.map_err(|e| Failure::new("network", e))? {
                if buf.len().saturating_add(chunk.len()) > MAX_SIGNATURE_BYTES {
                    return Err(Failure::new(
                        "bad_signature",
                        "update signature exceeds maximum allowed size",
                    ));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(buf)
        })?;
        // Validate signature framing before writing anything to disk.
        let _ = decode_ed25519_signature(&sig_bytes)?;

        let dir = profiles::shared_dir(&self.data_dir).join("updates");
        bd_model::private_fs::create_private_dir_all(&dir).map_err(|e| Failure::new("internal", e))?;
        let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));

        let stream_res: Result<String, Failure> = self.runtime.block_on(async {
            let mut resp = shared_update_http()
                .map_err(|e| Failure::new("network", e))?
                .get(url)
                .send()
                .await
                .map_err(|e| Failure::new("network", e))?
                .error_for_status()
                .map_err(|e| Failure::new("network", e))?;
            let std_file =
                bd_model::private_fs::open_private_truncate(&tmp).map_err(|e| Failure::new("internal", e))?;
            let mut file = tokio::fs::File::from_std(std_file);
            let mut hasher = sha2::Sha256::new();
            let mut total = 0u64;
            while let Some(chunk) = resp.chunk().await.map_err(|e| Failure::new("network", e))? {
                total = total.saturating_add(chunk.len() as u64);
                if total > MAX_UPDATE_BYTES {
                    return Err(Failure::new("network", "update file exceeds maximum allowed size"));
                }
                hasher.update(&chunk);
                file.write_all(&chunk).await.map_err(|e| Failure::new("internal", e))?;
            }
            file.sync_all().await.map_err(|e| Failure::new("internal", e))?;
            let found: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
            Ok(found)
        });
        let found = match stream_res {
            Ok(hash) => hash,
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(e);
            }
        };
        let path = dir.join(name);
        verify_and_commit_update_file(&tmp, &path, &wanted, &found, &sig_bytes, UPDATE_PUBLIC_KEYS)?;
        // Clean up any older update files and unpacked folders in the same directory.
        cleanup_updates_dir(&dir, &path);
        Ok(json!({ "path": path }))
    }

    /// Owner and storage. The last answer is kept in a file, shown while
    /// offline and by the other processes.
    fn account(&self, cached: bool) -> Reply {
        let path = self.data_dir.join(ACCOUNT_FILE);
        let stored = || -> Option<Value> {
            let mut val: Value = serde_json::from_slice(&std::fs::read(&path).ok()?).ok()?;
            if let Some(obj) = val.as_object_mut() {
                let missing_tid = obj
                    .get("tenantId")
                    .and_then(|v| v.as_str())
                    .is_none_or(|s| s.trim().is_empty());
                if missing_tid {
                    let library = library::load(&self.data_dir);
                    if let Some(tid) =
                        office_integration::core::extract_jwt_tid_for_data_dir(&self.data_dir, library.as_ref())
                    {
                        obj.insert("tenantId".into(), Value::String(tid));
                    }
                }
            }
            Some(val)
        };
        if cached {
            return Ok(stored().unwrap_or(Value::Null));
        }
        let graph = self.graph()?;
        match self.runtime.block_on(graph.account_info()) {
            Ok(info) => {
                // A library has no owner of its own: it is shown by its title
                // and the account it is read as.
                let library = library::load(&self.data_dir);
                let tenant_id =
                    office_integration::core::extract_jwt_tid_for_data_dir(&self.data_dir, library.as_ref());
                let (name, email) = match library {
                    Some(library) => (library.title, library.email),
                    None => (info.name, info.email),
                };
                let value = json!({
                    "driveId": info.id,
                    "name": name,
                    "email": email,
                    "driveType": info.drive_type,
                    "webUrl": info.web_url,
                    "tenantId": tenant_id,
                    "quotaTotal": info.quota_total,
                    "quotaUsed": info.quota_used,
                    "quotaState": info.quota_state,
                });
                let _ = write_atomic_file(&path, value.to_string().as_bytes());
                Ok(value)
            }
            Err(e) => stored().ok_or_else(|| self.graph_failure(e)),
        }
    }

    fn base_graph(&self) -> Result<GraphClient, Failure> {
        if !self.auth.is_logged_in() {
            return Err(Failure::new("not_signed_in", "no account signed in"));
        }
        let mut cached = self
            .graph
            .lock()
            .map_err(|_| Failure::new("internal", "poisoned lock"))?;
        if let Some(existing) = cached.as_ref() {
            return Ok(existing.clone());
        }
        let client =
            GraphClient::from_policy(self.auth.clone(), &self.policy).map_err(|e| Failure::new("internal", e))?;
        *cached = Some(client.clone());
        Ok(client)
    }

    fn graph(&self) -> Result<GraphClient, Failure> {
        let graph = self.base_graph()?;
        Ok(match library::load(&self.data_dir) {
            Some(library) => graph.for_drive(library.drive_id),
            None => graph,
        })
    }
}

/// Is the item one of the folders left out of this computer, or inside one?
/// Memoizes ancestor lookups in `cache` so batch change/listing filters stay O(N).
fn hidden_cached(provider: &Provider, drive: i64, id: &str, cache: &mut HashMap<String, bool>) -> bool {
    let prefs = prefs::current();
    if prefs.hidden_folders.is_empty() {
        return false;
    }
    let mut chain = Vec::new();
    let mut cur = id.to_owned();
    let mut found = false;
    for _ in 0..4096 {
        if let Some(&known) = cache.get(&cur) {
            found = known;
            break;
        }
        if prefs.hides(&cur) {
            found = true;
            break;
        }
        chain.push(cur.clone());
        match provider.store().effective_get(drive, &cur) {
            Ok(Some(row)) => match row.parent_id {
                Some(parent) => cur = parent,
                None => break,
            },
            _ => break,
        }
    }
    for node in chain {
        cache.insert(node, found);
    }
    found
}

/// Persists `driveId` and `webUrl` into `account.json` (merging with any existing fields)
/// so Office co-authoring can resolve `UrlNamespace` offline even before `account()` runs.
pub fn cache_drive_metadata(data_dir: &Path, info: &bd_graph::DriveInfo) {
    let path = data_dir.join(ACCOUNT_FILE);
    let mut obj = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    if !info.id.is_empty() {
        obj.insert("driveId".into(), Value::String(info.id.clone()));
    }
    if !info.web_url.is_empty() {
        obj.insert("webUrl".into(), Value::String(info.web_url.clone()));
    }
    obj.entry("driveType".to_owned())
        .or_insert_with(|| Value::String(info.kind.as_str().to_owned()));
    let _ = write_atomic_file(&path, Value::Object(obj).to_string().as_bytes());
}

fn attach_info(
    inner: &mut Inner,
    info: bd_graph::DriveInfo,
) -> Result<(Option<String>, Option<&'static str>), Failure> {
    if matches!(inner, Inner::Ready { .. }) {
        return Ok((None, None));
    }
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

/// Compile-time pinned Ed25519 public keys (standard base64, 32-byte raw
/// public keys) trusted to sign Linux and Windows release artifacts.
/// Mirrors `BD_UPDATE_PUBLIC_KEY` (`SUPublicEDKey`) in `mac/Config.xcconfig`.
/// Add a new key to this slice before rotating the release signing key, and
/// keep the previous key until older releases are retired.
const UPDATE_PUBLIC_KEYS: &[&str] = &[
    // Primary release signing key (matches mac/Config.xcconfig BD_UPDATE_PUBLIC_KEY).
    "N2bFewekB853ARNVnQiN/5sEsWAwAnf1cAeUNrByFhU=",
];

/// Upper bound for a detached `.sig` asset (64 raw bytes or ~88 base64 bytes plus whitespace).
const MAX_SIGNATURE_BYTES: usize = 1024;

fn validate_download_update_request(
    repo: &str,
    name: &str,
    url: &str,
    digest: &str,
    sig_url: &str,
) -> Result<String, Failure> {
    let plain_name = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        && !name.starts_with('.');
    let wanted = digest.strip_prefix("sha256:").unwrap_or_default().to_lowercase();
    let valid_digest = wanted.len() == 64 && wanted.bytes().all(|b| b.is_ascii_hexdigit());
    let from_releases = valid_repo(repo) && valid_release_asset_url(repo, url);
    let expected_sig_suffix = format!("/{}.sig", name.to_lowercase());
    let sig_from_releases = valid_repo(repo)
        && valid_release_asset_url(repo, sig_url)
        && sig_url.to_lowercase().ends_with(&expected_sig_suffix);
    if !from_releases || !sig_from_releases || !plain_name || !valid_digest {
        return Err(Failure::new(
            "bad_request",
            "not a checkable signed file of the releases",
        ));
    }
    Ok(wanted)
}

/// Decodes a detached Ed25519 signature supplied either as raw 64 bytes
/// (e.g. `openssl pkeyutl -sign -rawin`) or as standard base64 text with
/// optional surrounding whitespace (e.g. Sparkle's `sign_update -p`).
fn decode_ed25519_signature(raw: &[u8]) -> Result<[u8; 64], Failure> {
    use base64::Engine as _;

    if raw.is_empty() {
        return Err(Failure::new("bad_signature", "update signature is empty"));
    }
    if raw.len() > MAX_SIGNATURE_BYTES {
        return Err(Failure::new(
            "bad_signature",
            "update signature exceeds maximum allowed size",
        ));
    }
    if raw.len() == 64 {
        let mut sig = [0u8; 64];
        sig.copy_from_slice(raw);
        return Ok(sig);
    }
    let text = std::str::from_utf8(raw)
        .map_err(|_| {
            Failure::new(
                "bad_signature",
                "update signature is not valid UTF-8 or 64-byte raw Ed25519",
            )
        })?
        .trim();
    if text.is_empty() {
        return Err(Failure::new("bad_signature", "update signature is empty"));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(text)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(text))
        .map_err(|_| Failure::new("bad_signature", "update signature is not valid base64"))?;
    decoded
        .try_into()
        .map_err(|_| Failure::new("bad_signature", "update signature must decode to 64 bytes"))
}

/// Verifies `signature_bytes` over `payload` against a rotation list of
/// standard-base64-encoded 32-byte Ed25519 public keys. Fails closed unless
/// at least one pinned key verifies the signature.
fn verify_update_signature_with_keys(
    payload: &[u8],
    signature_bytes: &[u8],
    public_keys_b64: &[&str],
) -> Result<(), Failure> {
    use base64::Engine as _;

    let sig = decode_ed25519_signature(signature_bytes)?;
    let mut valid_keys = 0usize;
    for key_b64 in public_keys_b64 {
        let Ok(key_bytes) = base64::engine::general_purpose::STANDARD.decode(key_b64.trim()) else {
            continue;
        };
        if key_bytes.len() != 32 {
            continue;
        }
        valid_keys += 1;
        let verifier = ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &key_bytes);
        if verifier.verify(payload, &sig).is_ok() {
            return Ok(());
        }
    }
    if valid_keys == 0 {
        return Err(Failure::new("bad_signature", "no valid update signing keys configured"));
    }
    Err(Failure::new(
        "bad_signature",
        "the downloaded update failed Ed25519 signature verification",
    ))
}

/// Verifies the downloaded `.tmp` file against both its expected SHA-256 digest
/// and the pinned Ed25519 public key(s) before atomically renaming it to `dest`.
/// Always removes `tmp` on any failure (fail closed).
fn verify_and_commit_update_file(
    tmp: &Path,
    dest: &Path,
    wanted_sha256: &str,
    found_sha256: &str,
    signature_bytes: &[u8],
    public_keys_b64: &[&str],
) -> Result<(), Failure> {
    if found_sha256 != wanted_sha256 {
        let _ = std::fs::remove_file(tmp);
        return Err(Failure::new(
            "internal",
            "the downloaded update is not the published file",
        ));
    }
    let payload = match std::fs::read(tmp) {
        Ok(bytes) => bytes,
        Err(e) => {
            let _ = std::fs::remove_file(tmp);
            return Err(Failure::new("internal", e));
        }
    };
    if let Err(e) = verify_update_signature_with_keys(&payload, signature_bytes, public_keys_b64) {
        let _ = std::fs::remove_file(tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(tmp, dest) {
        let _ = std::fs::remove_file(tmp);
        return Err(Failure::new("internal", e));
    }
    Ok(())
}

const LATEST_RELEASE_CACHE_FILE: &str = "latest_release_cache.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LatestReleaseCache {
    repo: String,
    source: String,
    etag: Option<String>,
    payload: Value,
}

fn valid_release_asset_url(repo: &str, url: &str) -> bool {
    let expected_prefix = format!("https://github.com/{}/releases/download/", repo.to_lowercase());
    url.to_lowercase().starts_with(&expected_prefix) && !url.contains("..")
}

fn read_latest_release_cache(path: &Path, repo: &str, source: &str) -> Option<LatestReleaseCache> {
    let bytes = std::fs::read(path).ok()?;
    let cached: LatestReleaseCache = serde_json::from_slice(&bytes).ok()?;
    if cached.repo.eq_ignore_ascii_case(repo) && cached.source == source {
        Some(cached)
    } else {
        None
    }
}

fn write_latest_release_cache(path: &Path, entry: &LatestReleaseCache) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(entry) {
        let _ = write_atomic_file(path, &bytes);
    }
}

fn parse_manifest_release(repo: &str, body: &Value) -> Result<Value, Failure> {
    let version = body["version"].as_str().unwrap_or_default().trim_start_matches('v');
    let raw_assets = match body.get("assets") {
        Some(Value::Array(list)) => list.as_slice(),
        Some(Value::Null) | None => &[],
        Some(_) => return Err(Failure::new("network", "invalid release manifest assets")),
    };
    let mut assets = Vec::with_capacity(raw_assets.len());
    for asset in raw_assets {
        let url = asset["url"]
            .as_str()
            .ok_or_else(|| Failure::new("network", "release manifest asset missing url"))?;
        if !valid_release_asset_url(repo, url) {
            return Err(Failure::new("network", "invalid release manifest asset url"));
        }
        assets.push(json!({
            "name": asset["name"],
            "url": url,
            "digest": asset["digest"],
        }));
    }
    let page = validated_release_page(body["page"].as_str());
    Ok(json!({
        "version": version,
        "page": page,
        "assets": assets,
    }))
}

fn parse_api_release(release: &Value) -> Value {
    let assets: Vec<Value> = release["assets"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|a| json!({ "name": a["name"], "url": a["browser_download_url"], "digest": a["digest"] }))
                .collect()
        })
        .unwrap_or_default();
    let page = validated_release_page(release["html_url"].as_str());
    json!({
        "version": release["tag_name"].as_str().unwrap_or_default().trim_start_matches('v'),
        "page": page,
        "assets": assets,
    })
}

async fn fetch_latest_release(
    client: &reqwest::Client,
    repo: &str,
    manifest_url: &str,
    api_url: &str,
    cache_path: &Path,
) -> Reply {
    let manifest_cache = read_latest_release_cache(cache_path, repo, "manifest");
    let mut req = client.get(manifest_url).timeout(std::time::Duration::from_secs(20));
    if let Some(etag) = manifest_cache.as_ref().and_then(|c| c.etag.as_deref()) {
        req = req.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let resp = req.send().await.map_err(|e| Failure::new("network", e))?;
    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        if let Some(cached) = manifest_cache {
            return parse_manifest_release(repo, &cached.payload);
        }
        return Err(Failure::new(
            "network",
            "unexpected 304 without cached release manifest",
        ));
    }
    if resp.status() != reqwest::StatusCode::NOT_FOUND {
        let resp = resp.error_for_status().map_err(|e| Failure::new("network", e))?;
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let body: Value = resp.json().await.map_err(|e| Failure::new("network", e))?;
        let payload = parse_manifest_release(repo, &body)?;
        write_latest_release_cache(
            cache_path,
            &LatestReleaseCache {
                repo: repo.to_owned(),
                source: "manifest".to_owned(),
                etag,
                payload: payload.clone(),
            },
        );
        return Ok(payload);
    }

    // Older releases published before `latest.json` return HTTP 404: fall back
    // to the GitHub REST API with conditional ETag caching.
    let api_cache = read_latest_release_cache(cache_path, repo, "api");
    let mut api_req = client
        .get(api_url)
        .timeout(std::time::Duration::from_secs(20))
        .header("Accept", "application/vnd.github+json");
    if let Some(etag) = api_cache.as_ref().and_then(|c| c.etag.as_deref()) {
        api_req = api_req.header(reqwest::header::IF_NONE_MATCH, etag);
    }
    let api_resp = api_req.send().await.map_err(|e| Failure::new("network", e))?;
    if api_resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        if let Some(cached) = api_cache {
            return Ok(cached.payload);
        }
        return Err(Failure::new(
            "network",
            "unexpected 304 without cached release response",
        ));
    }
    let api_resp = api_resp.error_for_status().map_err(|e| Failure::new("network", e))?;
    let etag = api_resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let release: Value = api_resp.json().await.map_err(|e| Failure::new("network", e))?;
    let payload = parse_api_release(&release);
    write_latest_release_cache(
        cache_path,
        &LatestReleaseCache {
            repo: repo.to_owned(),
            source: "api".to_owned(),
            etag,
            payload: payload.clone(),
        },
    );
    Ok(payload)
}

fn cleanup_updates_dir(dir: &Path, keep: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let entry_path = entry.path();
        if entry_path == keep || entry.file_name() == LATEST_RELEASE_CACHE_FILE {
            continue;
        }
        // `DirEntry::file_type()` does not follow symlinks, so a symlink to a
        // directory is unlinked with `remove_file` instead of recursively deleted.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            let _ = std::fs::remove_dir_all(&entry_path);
        } else {
            let _ = std::fs::remove_file(&entry_path);
        }
    }
}

fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    let ok_part = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    };
    ok_part(owner) && ok_part(name)
}

fn write_atomic_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    bd_model::private_fs::write_private_atomic(path, bytes)
}

/// Returns true if `raw` parses as an `https` URL with a non-empty host.
pub fn is_valid_https_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return false;
    }
    let Some(rest) = trimmed
        .get(..8)
        .filter(|prefix| prefix.eq_ignore_ascii_case("https://"))
        .map(|_| &trimmed[8..])
    else {
        return false;
    };
    if rest.is_empty() || rest.starts_with(['/', '\\', '?', '#']) {
        return false;
    }
    url::Url::parse(trimmed)
        .ok()
        .is_some_and(|u| u.scheme() == "https" && u.host_str().is_some_and(|h| !h.is_empty()))
}

fn validated_release_page(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if !is_valid_https_url(trimmed) {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if parsed.scheme() == "https" && parsed.host_str().is_some_and(|h| h.eq_ignore_ascii_case("github.com")) {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

/// Is version `candidate` newer than `current`? Compares the numbers of
/// `1.2.3`; anything after them (`(dev)`, a build number) is ignored, and
/// trailing zeros are normalized (`1.0.0` == `1.0`).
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
    if candidate.is_empty() {
        return false;
    }
    let len = candidate.len().max(current.len());
    for i in 0..len {
        let a = candidate.get(i).copied().unwrap_or(0);
        let b = current.get(i).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    false
}

fn internal(e: impl std::fmt::Display) -> Failure {
    Failure::new("internal", e)
}

fn write_failure(e: write::WriteError) -> Failure {
    Failure::new(write_code(&e), e)
}

/// Name of the file that keeps the last known owner and storage of the drive.
pub const ACCOUNT_FILE: &str = "account.json";
/// Name of the refusal journal in the data folder.
pub const REFUSALS_FILE: &str = "refusals.jsonl";
/// Name of the file that holds the write folder's identifier in the data folder.
pub const WRITE_SCOPE_FILE: &str = "write-scope";

/// Adds a line to the journal of changes that were not sent, which the app shows.
/// Serialized cross-process with a lock file and bounded to the last 200 entries.
pub fn append_refusal(journal: &Path, action: &str, what: &str, code: &str, reason: &str) {
    use std::io::Write;
    const MAX_LINES: usize = 200;
    const KEEP_LINES: usize = 50;
    if let Some(parent) = journal.parent() {
        let _ = bd_model::private_fs::create_private_dir_all(parent);
    }
    let lock_path = journal.with_extension("jsonl.lock");
    let _lock = bd_model::private_fs::open_private(&lock_path)
        .ok()
        .and_then(|f| f.lock().ok().map(|()| f));
    let when = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = json!({ "when": when, "action": action, "what": what, "code": code, "reason": reason }).to_string();
    if let Ok(mut f) = bd_model::private_fs::open_private_append(journal) {
        let _ = writeln!(f, "{line}");
    }
    if let Ok(text) = std::fs::read_to_string(journal) {
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() > MAX_LINES {
            let kept = &lines[lines.len() - KEEP_LINES..];
            let mut body = kept.join("\n");
            body.push('\n');
            let _ = write_atomic_file(journal, body.as_bytes());
        }
    }
}

/// The stable code of a refused write, which the app translates.
pub fn write_code(e: &write::WriteError) -> &'static str {
    use write::WriteError as W;
    match e {
        W::ReadOnly => "read_only",
        W::OutOfScope(_) => "out_of_scope",
        W::AccessDenied(_) => "access_denied",
        W::Locked(_) => "locked",
        W::QuotaExceeded(_) => "quota_exceeded",
        W::BadName(_) => "bad_name",
        W::NotFound(_) => "not_found",
        W::NameTaken => "name_taken",
        W::Changed => "changed",
        W::LocalFileChanged => "local_file_changed",
        W::NotAFolder(_) | W::Cycle => "bad_request",
        W::NotEmpty => "not_empty",
        W::Cancelled => "cancelled",
        W::Ignored(_) => "ignored",
        W::NotSignedIn(_) => "not_signed_in",
        // Unreachable: retrying later makes sense. Refused by the server: it does not.
        W::Remote(bd_graph::GraphError::Http(_) | bd_graph::GraphError::Throttled { .. }) => "network",
        W::Remote(bd_graph::GraphError::Auth(auth_err)) if !auth_err.is_permanent_rejection() => "network",
        W::Remote(bd_graph::GraphError::Auth(_)) => "not_signed_in",
        W::Remote(_) => "rejected",
        W::Store(_) => "internal",
    }
}

fn auth_failure(e: bd_auth::AuthError) -> Failure {
    use bd_auth::AuthRejectionKind as K;
    let code = match &e {
        bd_auth::AuthError::Cancelled => "cancelled",
        bd_auth::AuthError::Http(_) | bd_auth::AuthError::Transient { .. } => "network",
        other => match other.rejection_kind() {
            Some(K::AdminConsentRequired) => "auth_admin_consent",
            Some(K::ConditionalAccess) => "auth_conditional_access",
            Some(K::UnauthorizedClient) => "auth_unauthorized_client",
            Some(K::AccessDenied) => "auth_access_denied",
            Some(K::Expired) => "auth_expired",
            Some(K::Other) => "auth_rejected",
            None => "sign_in_failed",
        },
    };
    Failure::new(code, e)
}

fn provider_failure(e: ProviderError) -> Failure {
    match e {
        ProviderError::NotEnumerated => Failure::new("not_enumerated", e),
        other => Failure::new("internal", other),
    }
}

/// Says in the activity list what a read of OneDrive brought: each item by
/// its path, or their number when there are many (the first read above all).
fn tell_remote_changes(account: &str, provider: &Provider, drive: i64, before: i64, upserted: u64, deleted: u64) {
    use bd_activity::{Kind, Outcome};
    const NAMED: u32 = 40;
    let items = upserted + deleted;
    if items == 0 {
        return;
    }
    let changes = match provider.changes_since(before, NAMED + 1, None) {
        Ok(changes) if before > 0 && !changes.more => changes,
        _ => {
            if upserted == 0 && deleted > 0 {
                return bd_activity::note(
                    account,
                    Kind::RemoteDeleted,
                    &format!("{deleted} items"),
                    Outcome::Done,
                    deleted,
                    "",
                );
            }
            return bd_activity::note(account, Kind::Read, "", Outcome::Done, items, "");
        }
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

/// Normalizes a filename to Unicode NFC (OneDrive's canonical form),
/// returning `name` unchanged without reallocating when already NFC.
fn normalize_nfc(name: String) -> String {
    if unicode_normalization::is_nfc(&name) {
        name
    } else {
        name.nfc().collect()
    }
}

/// Verifies whether an existing remote child matches a local item being retried
/// (`.mayAlreadyExist`) by kind, size, and `QuickXorHash`.
fn remote_row_matches_local(row: &bd_store::RemoteRow, folder: bool, src: Option<&Path>) -> std::io::Result<bool> {
    if row.is_folder != folder {
        return Ok(false);
    }
    if folder {
        return Ok(true);
    }
    match src {
        None => {
            if row.size != 0 {
                return Ok(false);
            }
            Ok(row.hash.as_deref().is_none_or(|h| h == bd_hash::hash_bytes(&[])))
        }
        Some(path) => {
            let local_size = std::fs::metadata(path)?.len();
            if row.size != local_size {
                return Ok(false);
            }
            if local_size == 0 {
                return Ok(row.hash.as_deref().is_none_or(|h| h == bd_hash::hash_bytes(&[])));
            }
            let Some(remote_hash) = row.hash.as_deref() else {
                return Ok(false);
            };
            let local_hash = bd_hash::hash_file(path)?;
            Ok(remote_hash == local_hash)
        }
    }
}

/// Serializes an item with its effective granular write rights (`canWrite`,
/// `canAdd`, `canDelete`, `readOnly`, `locked`), reflecting the user's real
/// OneDrive/SharePoint permissions.
fn item_json(i: &Item) -> Value {
    let not_root = i.parent_id.is_some();
    json!({
        "id": i.id,
        "parent": i.parent_id,
        "name": i.name,
        "folder": i.is_folder,
        "size": i.size,
        "modified": i.modified,
        "version": i.version,
        "contentVersion": i.content_version,
        "canWrite": i.perms.can_edit() && not_root,
        "canAdd": i.is_folder && i.perms.can_add(),
        "canDelete": i.perms.can_delete() && not_root,
        "readOnly": i.perms.is_read_only(i.is_folder),
        "locked": i.perms.is_locked(),
        "shared": i.shared,
    })
}

// ----- C surface -----

pub struct BdHandle(Bridge);
pub struct BdCancelToken(CancelToken);

/// Progress callback invoked from a worker thread during a transfer.
/// Never invoked while holding internal Rust locks, and never after `bd_call_transfer` returns.
pub type BdProgressCallback = Option<unsafe extern "C" fn(u64, u64, *mut c_void)>;

thread_local! {
    static LAST_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn to_c(s: String) -> *mut c_char {
    // Fast path: avoid copying when no interior NUL exists (the common case for JSON).
    let clean = if s.as_bytes().contains(&0) {
        s.replace('\0', "")
    } else {
        s
    };
    CString::new(clean)
        .map(CString::into_raw)
        .unwrap_or(std::ptr::null_mut())
}

fn set_last_error(msg: Option<String>) {
    let _ = LAST_ERROR.try_with(|e| *e.borrow_mut() = msg);
}

/// # Safety
/// `data_dir` must be a valid, NUL-terminated C string.
#[no_mangle]
pub unsafe extern "C" fn bd_open(data_dir: *const c_char) -> *mut BdHandle {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if data_dir.is_null() {
            set_last_error(Some("null data_dir".into()));
            return std::ptr::null_mut();
        }
        let dir = CStr::from_ptr(data_dir).to_string_lossy().into_owned();
        match Bridge::open(Path::new(&dir)) {
            Ok(b) => {
                set_last_error(None);
                Box::into_raw(Box::new(BdHandle(b)))
            }
            Err(msg) => {
                set_last_error(Some(msg));
                std::ptr::null_mut()
            }
        }
    }))
    .unwrap_or_else(|payload| {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_open", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
        set_last_error(Some("panic in bd_open".into()));
        std::ptr::null_mut()
    })
}

/// # Safety
/// `handle` must come from `bd_open` and not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn bd_close(handle: *mut BdHandle) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !handle.is_null() {
            drop(Box::from_raw(handle));
        }
    })) {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_close", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
    }
}

/// # Safety
/// `handle` must come from `bd_open`; `request_json` must be a valid C string.
#[no_mangle]
pub unsafe extern "C" fn bd_call(handle: *mut BdHandle, request_json: *const c_char) -> *mut c_char {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if handle.is_null() || request_json.is_null() {
            return to_c(json!({ "error": "null argument", "code": "bad_request" }).to_string());
        }
        let Ok(request) = CStr::from_ptr(request_json).to_str() else {
            return to_c(json!({ "error": "request is not valid UTF-8", "code": "bad_request" }).to_string());
        };
        let bridge = &(*handle).0;
        to_c(bridge.call(request))
    }))
    .unwrap_or_else(|payload| {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_call", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
        to_c(r#"{"error":"panic in the engine","code":"internal"}"#.to_owned())
    })
}

/// Creates a thread-safe cancellation token for [`bd_call_transfer`].
/// Must be freed with [`bd_cancel_token_free`].
#[no_mangle]
pub extern "C" fn bd_cancel_token_new() -> *mut BdCancelToken {
    std::panic::catch_unwind(|| Box::into_raw(Box::new(BdCancelToken(CancelToken::new())))).unwrap_or_else(|payload| {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_cancel_token_new", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
        std::ptr::null_mut()
    })
}

/// Signals cancellation on `token`. Safe to call from any thread.
///
/// # Safety
/// `token` must be null or a valid pointer returned by [`bd_cancel_token_new`] that has not been freed.
#[no_mangle]
pub unsafe extern "C" fn bd_cancel(token: *mut BdCancelToken) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !token.is_null() {
            (*token).0.cancel();
        }
    })) {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_cancel", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
    }
}

/// Releases a cancellation token created by [`bd_cancel_token_new`].
///
/// # Safety
/// `token` must be null or a pointer returned by [`bd_cancel_token_new`] and freed only once,
/// after all calls to [`bd_cancel`] on it have completed.
#[no_mangle]
pub unsafe extern "C" fn bd_cancel_token_free(token: *mut BdCancelToken) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !token.is_null() {
            drop(Box::from_raw(token));
        }
    })) {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_cancel_token_free", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
    }
}

/// Runs a transfer operation (`fetch`, `create_file`, `replace`, or any other op)
/// with an optional cancellation token and byte progress callback.
///
/// # Safety
/// `handle` must come from [`bd_open`]; `request_json` must be a valid C string;
/// `cancel_token` must be null or a valid [`BdCancelToken`] pointer;
/// `progress_ctx` must remain valid for the duration of this call if `progress_cb` is non-null.
#[no_mangle]
pub unsafe extern "C" fn bd_call_transfer(
    handle: *mut BdHandle,
    request_json: *const c_char,
    cancel_token: *mut BdCancelToken,
    progress_cb: BdProgressCallback,
    progress_ctx: *mut c_void,
) -> *mut c_char {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if handle.is_null() || request_json.is_null() {
            return to_c(json!({ "error": "null argument", "code": "bad_request" }).to_string());
        }
        let Ok(request) = CStr::from_ptr(request_json).to_str() else {
            return to_c(json!({ "error": "request is not valid UTF-8", "code": "bad_request" }).to_string());
        };
        let bridge = &(*handle).0;
        let cancel = if cancel_token.is_null() {
            None
        } else {
            Some((*cancel_token).0.clone())
        };
        let ctx_addr = progress_ctx as usize;
        let cb_closure = progress_cb.map(|cb| {
            move |completed: u64, total: u64| {
                // SAFETY: caller guarantees `progress_ctx` is valid until `bd_call_transfer` returns,
                // and `call_transfer` blocks until the async transfer finishes before returning.
                unsafe {
                    cb(completed, total, ctx_addr as *mut c_void);
                }
            }
        });
        let progress_ref = cb_closure.as_ref().map(|f| f as TransferProgress<'_>);
        to_c(bridge.call_transfer(request, cancel.as_ref(), progress_ref))
    }))
    .unwrap_or_else(|payload| {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_call_transfer", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
        to_c(r#"{"error":"panic in the engine","code":"internal"}"#.to_owned())
    })
}

/// # Safety
/// `s` must come from `bd_call` or `bd_last_error`, and be released only once.
#[no_mangle]
pub unsafe extern "C" fn bd_string_free(s: *mut c_char) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if !s.is_null() {
            drop(CString::from_raw(s));
        }
    })) {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_string_free", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
    }
}

#[no_mangle]
pub extern "C" fn bd_last_error() -> *mut c_char {
    std::panic::catch_unwind(|| {
        let msg = LAST_ERROR
            .try_with(|e| e.borrow().clone())
            .ok()
            .flatten()
            .unwrap_or_default();
        to_c(msg)
    })
    .unwrap_or_else(|payload| {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_last_error", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
        std::ptr::null_mut()
    })
}

/// Returns the primary File Provider domain ID (`"onedrive"`). Must be freed with `bd_string_free`.
#[no_mangle]
pub extern "C" fn bd_primary_domain_id() -> *mut c_char {
    std::panic::catch_unwind(|| to_c(profiles::PRIMARY_DOMAIN_ID.to_owned())).unwrap_or_else(|payload| {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_primary_domain_id", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
        std::ptr::null_mut()
    })
}

/// # Safety
/// `data_dir` must be a valid NUL-terminated C string (or null).
#[no_mangle]
pub unsafe extern "C" fn bd_domain_id_for_profile(data_dir: *const c_char) -> *mut c_char {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if data_dir.is_null() {
            return to_c(profiles::PRIMARY_DOMAIN_ID.to_owned());
        }
        let dir = CStr::from_ptr(data_dir).to_string_lossy();
        to_c(profiles::domain_id(Path::new(dir.as_ref())))
    }))
    .unwrap_or_else(|payload| {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_domain_id_for_profile", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
        std::ptr::null_mut()
    })
}

/// # Safety
/// `root_dir` and `domain_id` must be valid NUL-terminated C strings (or null).
#[no_mangle]
pub unsafe extern "C" fn bd_profile_dir_for_domain(root_dir: *const c_char, domain_id: *const c_char) -> *mut c_char {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if root_dir.is_null() {
            return std::ptr::null_mut();
        }
        let root = CStr::from_ptr(root_dir).to_string_lossy();
        let domain = if domain_id.is_null() {
            std::borrow::Cow::Borrowed(profiles::PRIMARY_DOMAIN_ID)
        } else {
            CStr::from_ptr(domain_id).to_string_lossy()
        };
        let path = profiles::dir_for_domain(Path::new(root.as_ref()), domain.as_ref());
        to_c(path.to_string_lossy().into_owned())
    }))
    .unwrap_or_else(|payload| {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_profile_dir_for_domain", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
        std::ptr::null_mut()
    })
}

/// # Safety
/// `domain_id` must be a valid NUL-terminated C string (or null).
#[no_mangle]
pub unsafe extern "C" fn bd_domain_default_display_name(domain_id: *const c_char) -> *mut c_char {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let domain = if domain_id.is_null() {
            std::borrow::Cow::Borrowed(profiles::PRIMARY_DOMAIN_ID)
        } else {
            CStr::from_ptr(domain_id).to_string_lossy()
        };
        to_c(profiles::default_domain_display_name(domain.as_ref()))
    }))
    .unwrap_or_else(|payload| {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        tracing::error!(target: "bd_ffi::panic", fn_name = "bd_domain_default_display_name", panic = %msg, "panic caught at FFI boundary");
        bd_log::flush();
        std::ptr::null_mut()
    })
}

/// Initializes unified diagnostic logging for external runtimes (such as Swift on macOS).
/// Idempotent: subsequent calls in the same process are no-ops.
///
/// # Safety
/// `shared_data_dir` and `process_role` must be valid NUL-terminated UTF-8 C strings (or NULL).
#[no_mangle]
pub unsafe extern "C" fn bd_log_init(shared_data_dir: *const c_char, process_role: *const c_char) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if shared_data_dir.is_null() {
            return;
        }
        // SAFETY: Caller guarantees non-null pointers are valid NUL-terminated UTF-8 strings.
        let Ok(dir) = unsafe { CStr::from_ptr(shared_data_dir) }.to_str() else {
            return;
        };
        let role = if process_role.is_null() {
            "external"
        } else {
            // SAFETY: Caller guarantees non-null pointers are valid NUL-terminated UTF-8 strings.
            match unsafe { CStr::from_ptr(process_role) }.to_str() {
                Ok("app_daemon") => "app_daemon",
                Ok("app_ui") => "app_ui",
                Ok("fileprovider") => "fileprovider",
                Ok("engine") => "engine",
                Ok("helper") => "helper",
                Ok("cli") => "cli",
                _ => "external",
            }
        };
        let default_spec = std::env::var("BETTERDRIVE_LOG").unwrap_or_else(|_| "info".to_owned());
        bd_log::init(bd_log::LogConfig {
            logs_dir: profiles::shared_dir(Path::new(dir)).join("logs"),
            process: role,
            version: env!("CARGO_PKG_VERSION"),
            default_spec,
            stderr: false,
        });
    })) {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        eprintln!("BetterDrive: panic in bd_log_init: {msg}");
    }
}

/// Emits one structured diagnostic event from an external runtime into BetterDrive's
/// rotating JSONL and human `.log` files.
///
/// `level`: `0 = trace`, `1 = debug`, `2 = info`, `3 = warn`, `4 = error`.
///
/// # Safety
/// All non-null string pointers must be valid NUL-terminated UTF-8 C strings.
#[no_mangle]
pub unsafe extern "C" fn bd_log_event(
    level: u8,
    target: *const c_char,
    domain_id: *const c_char,
    op_id: *const c_char,
    message: *const c_char,
    fields_json: *const c_char,
) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let opt_str = |ptr: *const c_char| -> Option<&str> {
            if ptr.is_null() {
                None
            } else {
                // SAFETY: Caller guarantees non-null pointers are valid NUL-terminated UTF-8 strings.
                unsafe { CStr::from_ptr(ptr) }.to_str().ok()
            }
        };
        let target = opt_str(target).unwrap_or("external");
        let domain = opt_str(domain_id);
        let op_id = opt_str(op_id);
        let msg = opt_str(message).unwrap_or("");
        let fields = opt_str(fields_json);
        bd_log::emit_external(level, target, domain, op_id, msg, fields);
    })) {
        let msg = bd_log::crash::format_panic_payload(&*payload);
        eprintln!("BetterDrive: panic in bd_log_event: {msg}");
    }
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
            shared: false,
            checked_out_by: None,
            remote_drive_id: None,
            remote_item_id: None,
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

        // PKCE browser login begins with least-privilege Files.ReadWrite (not .All) and can be cancelled.
        let begin = ask(&b, json!({"op": "login_begin", "client_id": "cid-demo"}))["ok"].clone();
        assert_eq!(begin["mode"], "pkce");
        assert_eq!(begin["code"], "");
        let uri = begin["uri"].as_str().unwrap();
        assert!(uri.contains("code_challenge_method=S256"), "{uri}");
        assert!(
            uri.contains("Files.ReadWrite+User.Read+offline_access")
                || uri.contains("Files.ReadWrite%20User.Read%20offline_access"),
            "{uri}"
        );
        assert!(!uri.contains("Files.ReadWrite.All"), "{uri}");
        assert_eq!(ask(&b, json!({"op": "login_cancel"}))["ok"], Value::Null);
        assert_eq!(ask(&b, json!({"op": "login_finish"}))["code"], "bad_request");
    }

    #[test]
    fn writes_are_enabled_by_default_and_respect_item_permissions() {
        let dir = data_dir();
        let b = Bridge::open(dir.path()).unwrap();
        assert_eq!(
            ask(&b, json!({"op": "share_link", "path": "Nowhere/x"}))["code"],
            "not_found"
        );
        // Rights by default: the drive root allows adding items (not deleting root);
        // normal folders allow both adding and editing/renaming/deleting.
        let root = ask(&b, json!({"op": "root"}))["ok"].clone();
        assert_eq!(
            (root["canAdd"].clone(), root["canWrite"].clone()),
            (json!(true), json!(false))
        );
        let docs = ask(&b, json!({"op": "item", "id": "D"}))["ok"].clone();
        assert_eq!(
            (docs["canAdd"].clone(), docs["canWrite"].clone()),
            (json!(true), json!(true))
        );
        assert_eq!(ask(&b, json!({"op": "item", "id": "A"}))["ok"]["canWrite"], true);

        // No token in this folder: valid writes proceed past local guard and fail with "not_signed_in",
        // while unknown items fail with "not_found" and invalid names fail with "bad_name".
        assert_eq!(ask(&b, json!({"op": "delete", "id": "F"}))["code"], "not_found");
        assert_eq!(
            ask(&b, json!({"op": "create_folder", "parent": "D", "name": "bad:name"}))["code"],
            "bad_name"
        );
        assert_eq!(
            ask(&b, json!({"op": "create_folder", "parent": "D", "name": "Valid"}))["code"],
            "not_signed_in"
        );
        assert_eq!(
            ask(&b, json!({"op": "share_link", "path": "Docs/a.txt"}))["code"],
            "not_signed_in"
        );
        assert_eq!(
            ask(&b, json!({"op": "web_url", "path": "Docs"}))["code"],
            "not_signed_in"
        );
        assert_eq!(ask(&b, json!({"op": "web_url", "id": "D"}))["code"], "not_signed_in");
        assert_eq!(ask(&b, json!({"op": "web_url"}))["code"], "bad_request");

        // Marking an item/folder read-only (as learned from Graph 403) updates capabilities
        // and blocks writes locally with "access_denied".
        {
            let store = Store::open(&dir.path().join("state.db")).unwrap();
            let drive = store.list_drives().unwrap()[0].drive_id;
            store.remote_set_read_only(drive, "D", true).unwrap();
        }
        let docs_ro = ask(&b, json!({"op": "item", "id": "D"}))["ok"].clone();
        assert_eq!(
            (docs_ro["canAdd"].clone(), docs_ro["canWrite"].clone()),
            (json!(false), json!(false))
        );
        assert_eq!(
            ask(&b, json!({"op": "create_folder", "parent": "D", "name": "Blocked"}))["code"],
            "access_denied"
        );
        // Refusals are noted to be shown to the person.
        let refused = ask(&b, json!({"op": "refusals"}))["ok"].clone();
        assert!(!refused.as_array().unwrap().is_empty());
        assert_eq!(refused[0]["code"], "access_denied");
        ask(&b, json!({"op": "clear_refusals"}));
        let other = Bridge::open(dir.path()).unwrap();
        assert_eq!(ask(&other, json!({"op": "refusals"}))["ok"], json!([]));
    }

    #[test]
    fn c_surface_round_trips() {
        let dir = data_dir();
        let path = CString::new(dir.path().to_str().unwrap()).unwrap();
        unsafe {
            assert!(bd_open(std::ptr::null()).is_null());
            let err = bd_last_error();
            assert!(!err.is_null());
            bd_string_free(err);

            let h = bd_open(path.as_ptr());
            assert!(!h.is_null());
            // LAST_ERROR should be cleared on success.
            let cleared = bd_last_error();
            assert_eq!(CStr::from_ptr(cleared).to_str().unwrap(), "");
            bd_string_free(cleared);

            let null_call = bd_call(h, std::ptr::null());
            let null_text = CStr::from_ptr(null_call).to_str().unwrap().to_owned();
            bd_string_free(null_call);
            assert!(null_text.contains("bad_request"), "{null_text}");

            let req = CString::new(r#"{"op":"root"}"#).unwrap();
            let out = bd_call(h, req.as_ptr());
            let text = CStr::from_ptr(out).to_str().unwrap().to_owned();
            bd_string_free(out);
            bd_close(h);
            assert!(text.contains(r#""id":"R""#), "{text}");
        }
    }

    #[test]
    fn is_newer_normalizes_trailing_zeros() {
        assert!(!is_newer("1.0.0", "1.0"));
        assert!(!is_newer("1.0", "1.0.0"));
        assert!(is_newer("1.0.1", "1.0"));
        assert!(is_newer("0.2.0", "0.1.6 (dev)"));
        assert!(!is_newer("", "0.1.6"));
    }

    #[test]
    fn non_recursive_delete_rejects_non_empty_folder() {
        let dir = data_dir();
        // Add a subfolder under Docs (D) that contains a file, then allow writes on Docs (D).
        {
            let mut store = Store::open(&dir.path().join("state.db")).unwrap();
            let drive = store.list_drives().unwrap()[0].drive_id;
            store
                .apply_delta_page(
                    drive,
                    &[
                        item("SUB", Some("D"), "Sub", true),
                        item("F", Some("SUB"), "inside.txt", false),
                    ],
                    None,
                    Some("fin2"),
                )
                .unwrap();
        }
        let b = Bridge::open(dir.path()).unwrap();
        // Non-recursive delete on non-empty SUB must fail with not_empty before any network call.
        assert_eq!(
            ask(&b, json!({"op": "delete", "id": "SUB", "recursive": false}))["code"],
            "not_empty"
        );
    }

    #[test]
    fn ignored_files_do_not_trigger_read_only_refusals_and_pause_blocks_writes() {
        let dir = data_dir();
        let b = Bridge::open(dir.path()).unwrap();
        // Even in read-only mode, OS junk files (.DS_Store) return "ignored" without logging a refusal.
        let src = dir.path().join("ds_store_tmp");
        std::fs::write(&src, b"junk").unwrap();
        assert_eq!(
            ask(
                &b,
                json!({"op": "create_file", "parent": "D", "name": ".DS_Store", "src": src})
            )["code"],
            "ignored"
        );
        assert_eq!(ask(&b, json!({"op": "refusals"}))["ok"], json!([]));

        // Child lookup returns existing entry or null.
        assert_eq!(
            ask(&b, json!({"op": "child", "parent": "D", "name": "a.txt"}))["ok"]["id"],
            "A"
        );
        assert!(ask(&b, json!({"op": "child", "parent": "D", "name": "missing.txt"}))["ok"].is_null());

        // When paused, structural mutations queue in `pending_ops` with provisional IDs,
        // while content uploads and fetches fail with "paused" before touching the network.
        assert_eq!(
            ask(&b, json!({"op": "set_prefs", "prefs": {"paused": true}}))["ok"]["paused"],
            true
        );
        let queued = ask(&b, json!({"op": "create_folder", "parent": "D", "name": "New"}));
        assert!(
            queued["ok"]["id"].as_str().is_some_and(|id| id.starts_with("local:")),
            "expected queued provisional folder ID, got: {queued}"
        );
        let upload_src = dir.path().join("paused_upload.txt");
        std::fs::write(&upload_src, b"hello").unwrap();
        assert_eq!(
            ask(
                &b,
                json!({"op": "create_file", "parent": "D", "name": "paused.txt", "src": upload_src})
            )["code"],
            "paused"
        );
        let dest = dir.path().join("fetched.txt");
        assert_eq!(
            ask(&b, json!({"op": "fetch", "id": "A", "dest": dest}))["code"],
            "paused"
        );
    }

    #[test]
    fn sharepoint_library_requests_sp_scopes_auto_heals_db_and_recovers_on_shared_token_update() {
        let root = tempfile::tempdir().unwrap();
        let root_path = root.path();
        let token_v1 = json!({
            "client_id": "cid-demo",
            "refresh_token": "ref-v1",
            "scopes": SHAREPOINT_SCOPES,
            "access_token": "acc-v1",
            "access_expires_at": 4_000_000_000u64,
        });
        std::fs::write(root_path.join("token.json"), token_v1.to_string()).unwrap();

        let lib = library::Library {
            drive_id: "b!sp-drive".into(),
            list_id: "99999999-8888-7777-6666-555555555555".into(),
            title: "Codex Cloud - Documents".into(),
            web_url: "https://contoso.sharepoint.com/sites/codex".into(),
            email: "eball@codextime.com".into(),
            account_profile: None,
        };
        let lib_dir = library::create(root_path, root_path, &lib).unwrap();

        // Both the SharePoint library and its owning account request SHAREPOINT_SCOPES on login_begin.
        let parent_bridge = Bridge::open(root_path).unwrap();
        let lib_bridge = Bridge::open(&lib_dir).unwrap();
        for b in [&parent_bridge, &lib_bridge] {
            let begin = ask(b, json!({"op": "login_begin", "client_id": "cid-demo"}))["ok"].clone();
            let uri = begin["uri"].as_str().unwrap();
            assert!(uri.contains("Sites.ReadWrite.All"), "{uri}");
            assert!(uri.contains("Files.ReadWrite.All"), "{uri}");
            let _ = ask(b, json!({"op": "login_cancel"}));
        }

        // Simulate a library whose state.db & account.json were wiped by the old duplicate-account sign_out bug.
        assert_eq!(ask(&lib_bridge, json!({"op": "sign_out"}))["ok"], Value::Null);
        assert_eq!(ask(&lib_bridge, json!({"op": "status"}))["ok"]["ready"], false);
        drop(lib_bridge);

        // Reopening Bridge auto-heals the library's state.db and account.json from library.json.
        let healed = Bridge::open(&lib_dir).unwrap();
        assert_eq!(
            ask(&healed, json!({"op": "status"}))["ok"],
            json!({"signedIn": true, "ready": true})
        );
        assert!(lib_dir.join(ACCOUNT_FILE).exists());

        // When needs_sign_in is raised on the library, updating the shared token.json on disk
        // (as when the user re-authenticates the owning OneDrive account) automatically recovers it.
        healed.mark_needs_sign_in();
        assert_eq!(ask(&healed, json!({"op": "status"}))["ok"]["signedIn"], false);

        let token_v2 = json!({
            "client_id": "cid-demo",
            "refresh_token": "ref-v2",
            "scopes": SHAREPOINT_SCOPES,
            "access_token": "acc-v2",
            "access_expires_at": 4_000_000_000u64,
        });
        std::fs::write(root_path.join("token.json"), token_v2.to_string()).unwrap();
        assert_eq!(ask(&healed, json!({"op": "status"}))["ok"]["signedIn"], true);
    }

    fn test_ed25519_keypair(seed_byte: u8) -> (ring::signature::Ed25519KeyPair, String) {
        use base64::Engine as _;
        use ring::signature::KeyPair as _;

        let seed = [seed_byte; 32];
        let kp = ring::signature::Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
        let pub_b64 = base64::engine::general_purpose::STANDARD.encode(kp.public_key().as_ref());
        (kp, pub_b64)
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        use sha2::Digest as _;
        sha2::Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn pinned_update_public_keys_are_valid_ed25519_keys() {
        use base64::Engine as _;

        assert!(!UPDATE_PUBLIC_KEYS.is_empty());
        for key in UPDATE_PUBLIC_KEYS {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(key.trim())
                .expect("pinned update key must be valid standard base64");
            assert_eq!(decoded.len(), 32, "Ed25519 public key must be 32 bytes");
        }
    }

    #[test]
    fn update_signature_accepts_valid_base64_and_raw_signatures() {
        use base64::Engine as _;

        let (kp, pub_b64) = test_ed25519_keypair(0x11);
        let payload = b"BetterDrive release payload v0.3.33";
        let sig = kp.sign(payload);

        // Raw 64-byte signature
        assert!(verify_update_signature_with_keys(payload, sig.as_ref(), &[&pub_b64]).is_ok());

        // Base64-encoded signature with trailing newline (as emitted by `sign_update -p`)
        let sig_b64 = format!("{}\n", base64::engine::general_purpose::STANDARD.encode(sig.as_ref()));
        assert!(verify_update_signature_with_keys(payload, sig_b64.as_bytes(), &[&pub_b64]).is_ok());

        // Full verify_and_commit_update_file commits tmp -> dest on valid signature + digest
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join(".BetterDrive-0.3.33-linux-x86_64.tar.gz.tmp");
        let dest = dir.path().join("BetterDrive-0.3.33-linux-x86_64.tar.gz");
        std::fs::write(&tmp, payload).unwrap();
        let digest = sha256_hex(payload);
        verify_and_commit_update_file(&tmp, &dest, &digest, &digest, sig_b64.as_bytes(), &[&pub_b64]).unwrap();
        assert!(!tmp.exists());
        assert_eq!(std::fs::read(&dest).unwrap(), payload);
    }

    #[test]
    fn update_signature_supports_key_rotation_list() {
        use base64::Engine as _;

        let (old_kp, old_pub) = test_ed25519_keypair(0x21);
        let (new_kp, new_pub) = test_ed25519_keypair(0x22);
        let keys = [old_pub.as_str(), new_pub.as_str()];
        let payload = b"rotated release artifact";

        let sig_old = base64::engine::general_purpose::STANDARD.encode(old_kp.sign(payload).as_ref());
        let sig_new = base64::engine::general_purpose::STANDARD.encode(new_kp.sign(payload).as_ref());

        assert!(verify_update_signature_with_keys(payload, sig_old.as_bytes(), &keys).is_ok());
        assert!(verify_update_signature_with_keys(payload, sig_new.as_bytes(), &keys).is_ok());
    }

    #[test]
    fn update_signature_rejects_tampered_payload_and_deletes_tmp() {
        use base64::Engine as _;

        let (kp, pub_b64) = test_ed25519_keypair(0x31);
        let original = b"legitimate installer bytes";
        let tampered = b"legitimate installer byte!";
        let sig_b64 = base64::engine::general_purpose::STANDARD.encode(kp.sign(original).as_ref());

        let err = verify_update_signature_with_keys(tampered, sig_b64.as_bytes(), &[&pub_b64]).unwrap_err();
        assert_eq!(err.code, "bad_signature");

        // Even if an attacker controls the API digest to match the tampered file,
        // signature verification fails closed and deletes the `.tmp` file.
        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join(".update.tmp");
        let dest = dir.path().join("update.exe");
        std::fs::write(&tmp, tampered).unwrap();
        let attacker_digest = sha256_hex(tampered);
        let err = verify_and_commit_update_file(
            &tmp,
            &dest,
            &attacker_digest,
            &attacker_digest,
            sig_b64.as_bytes(),
            &[&pub_b64],
        )
        .unwrap_err();
        assert_eq!(err.code, "bad_signature");
        assert!(!tmp.exists(), ".tmp file must be deleted on signature failure");
        assert!(!dest.exists(), "unverified file must never be renamed into updates/");
    }

    #[test]
    fn update_signature_rejects_wrong_key_and_deletes_tmp() {
        use base64::Engine as _;

        let (_pinned_kp, pinned_pub) = test_ed25519_keypair(0x41);
        let (attacker_kp, _attacker_pub) = test_ed25519_keypair(0x42);
        let payload = b"attacker-signed payload";
        let attacker_sig = base64::engine::general_purpose::STANDARD.encode(attacker_kp.sign(payload).as_ref());

        let dir = tempfile::tempdir().unwrap();
        let tmp = dir.path().join(".update.tmp");
        let dest = dir.path().join("update.tar.gz");
        std::fs::write(&tmp, payload).unwrap();
        let digest = sha256_hex(payload);

        let err = verify_and_commit_update_file(&tmp, &dest, &digest, &digest, attacker_sig.as_bytes(), &[&pinned_pub])
            .unwrap_err();
        assert_eq!(err.code, "bad_signature");
        assert!(!tmp.exists());
        assert!(!dest.exists());
    }

    #[test]
    fn update_signature_rejects_missing_malformed_and_oversized_signatures() {
        let (_kp, pub_b64) = test_ed25519_keypair(0x51);
        let payload = b"release bytes";

        // Empty / whitespace-only
        assert_eq!(
            verify_update_signature_with_keys(payload, b"", &[&pub_b64])
                .unwrap_err()
                .code,
            "bad_signature"
        );
        assert_eq!(
            verify_update_signature_with_keys(payload, b"   \n\t ", &[&pub_b64])
                .unwrap_err()
                .code,
            "bad_signature"
        );
        // Invalid base64
        assert_eq!(
            verify_update_signature_with_keys(payload, b"!!!not-base64!!!", &[&pub_b64])
                .unwrap_err()
                .code,
            "bad_signature"
        );
        // Valid base64 but wrong decoded length (32 bytes instead of 64)
        assert_eq!(
            verify_update_signature_with_keys(payload, pub_b64.as_bytes(), &[&pub_b64])
                .unwrap_err()
                .code,
            "bad_signature"
        );
        // Oversized signature payload
        let huge = vec![b'A'; MAX_SIGNATURE_BYTES + 1];
        assert_eq!(
            verify_update_signature_with_keys(payload, &huge, &[&pub_b64])
                .unwrap_err()
                .code,
            "bad_signature"
        );
        // Empty key list fails closed
        let (kp, _) = test_ed25519_keypair(0x52);
        let sig = kp.sign(payload);
        assert_eq!(
            verify_update_signature_with_keys(payload, sig.as_ref(), &[])
                .unwrap_err()
                .code,
            "bad_signature"
        );
    }

    #[test]
    fn download_update_request_requires_matching_release_sig_url() {
        let dir = data_dir();
        let b = Bridge::open(dir.path()).unwrap();
        let digest = format!("sha256:{}", "a".repeat(64));
        let url = "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/BetterDrive-0.3.33-linux-x86_64.tar.gz";

        // Omitting sig_url must fail deserialization with bad_request.
        assert_eq!(
            ask(
                &b,
                json!({
                    "op": "download_update",
                    "repo": "keytrap-x86/BetterDrive",
                    "name": "BetterDrive-0.3.33-linux-x86_64.tar.gz",
                    "url": url,
                    "digest": digest,
                })
            )["code"],
            "bad_request"
        );

        // Non-matching or non-HTTPS sig_url must be rejected before any network call.
        for bad_sig_url in [
            "",
            "http://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/BetterDrive-0.3.33-linux-x86_64.tar.gz.sig",
            "https://evil.example/BetterDrive-0.3.33-linux-x86_64.tar.gz.sig",
            "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/other.tar.gz.sig",
            "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/../BetterDrive-0.3.33-linux-x86_64.tar.gz.sig",
        ] {
            assert_eq!(
                ask(
                    &b,
                    json!({
                        "op": "download_update",
                        "repo": "keytrap-x86/BetterDrive",
                        "name": "BetterDrive-0.3.33-linux-x86_64.tar.gz",
                        "url": url,
                        "digest": digest,
                        "sig_url": bad_sig_url,
                    })
                )["code"],
                "bad_request",
                "expected bad_request for sig_url={bad_sig_url:?}"
            );
        }

        // Valid matching sig_url passes request validation.
        let good_sig_url = format!("{url}.sig");
        assert!(validate_download_update_request(
            "keytrap-x86/BetterDrive",
            "BetterDrive-0.3.33-linux-x86_64.tar.gz",
            url,
            &digest,
            &good_sig_url,
        )
        .is_ok());
    }

    async fn spawn_mock_http<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
    where
        F: Fn(String, String) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
    {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/")
                        .to_owned();
                    let (status, headers, body) = handler(path, req);
                    let reason = match status {
                        200 => "OK",
                        304 => "Not Modified",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        _ => "Status",
                    };
                    let mut resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
                        body.len()
                    );
                    for (k, v) in headers {
                        resp.push_str(&format!("{k}: {v}\r\n"));
                    }
                    resp.push_str("\r\n");
                    resp.push_str(&body);
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn latest_release_parses_static_manifest_and_reuses_etag_304() {
        let rt = shared_runtime().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let cache_path = tmp.path().join("updates").join(LATEST_RELEASE_CACHE_FILE);
        let repo = "keytrap-x86/BetterDrive";
        let manifest_body = json!({
            "version": "0.4.0",
            "page": "https://github.com/keytrap-x86/BetterDrive/releases/tag/v0.4.0",
            "assets": [{
                "name": "BetterDrive-0.4.0-linux-x86_64.tar.gz",
                "url": "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.4.0/BetterDrive-0.4.0-linux-x86_64.tar.gz",
                "digest": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            }]
        })
        .to_string();
        let hits = Arc::new(AtomicU64::new(0));
        let hits_srv = hits.clone();
        let body_srv = manifest_body.clone();

        rt.block_on(async {
            let (base, server) = spawn_mock_http(move |path, req| {
                assert_eq!(path, "/latest.json");
                let call_no = hits_srv.fetch_add(1, Ordering::SeqCst);
                let has_if_none_match = req
                    .lines()
                    .any(|l| l.to_ascii_lowercase().starts_with("if-none-match:") && l.contains("\"v0.4.0-etag\""));
                if call_no == 0 {
                    assert!(!has_if_none_match);
                    (
                        200,
                        vec![
                            ("Content-Type".into(), "application/json".into()),
                            ("ETag".into(), "\"v0.4.0-etag\"".into()),
                        ],
                        body_srv.clone(),
                    )
                } else {
                    assert!(has_if_none_match, "expected If-None-Match header, got:\n{req}");
                    (304, vec![], String::new())
                }
            })
            .await;

            let client = reqwest::Client::new();
            let manifest_url = format!("{base}/latest.json");
            let api_url = format!("{base}/api/latest");

            let first = fetch_latest_release(&client, repo, &manifest_url, &api_url, &cache_path)
                .await
                .unwrap();
            assert_eq!(first["version"], "0.4.0");
            assert_eq!(first["assets"][0]["name"], "BetterDrive-0.4.0-linux-x86_64.tar.gz");
            assert!(cache_path.is_file());

            let second = fetch_latest_release(&client, repo, &manifest_url, &api_url, &cache_path)
                .await
                .unwrap();
            assert_eq!(second, first);
            assert_eq!(hits.load(Ordering::SeqCst), 2);
            server.abort();
        });
    }

    #[test]
    fn latest_release_rejects_invalid_manifest_asset_urls() {
        let repo = "keytrap-x86/BetterDrive";
        let valid = json!({
            "version": "0.4.0",
            "page": "https://github.com/keytrap-x86/BetterDrive/releases/tag/v0.4.0",
            "assets": [{
                "name": "BetterDrive-0.4.0-setup.exe",
                "url": "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.4.0/BetterDrive-0.4.0-setup.exe",
                "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            }]
        });
        assert!(parse_manifest_release(repo, &valid).is_ok());

        for bad_url in [
            "https://evil.example.com/BetterDrive-0.4.0-setup.exe",
            "https://github.com/other-owner/BetterDrive/releases/download/v0.4.0/setup.exe",
            "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.4.0/../../evil.exe",
            "http://github.com/keytrap-x86/BetterDrive/releases/download/v0.4.0/setup.exe",
        ] {
            let bad = json!({
                "version": "0.4.0",
                "page": "https://github.com/keytrap-x86/BetterDrive/releases/tag/v0.4.0",
                "assets": [{
                    "name": "setup.exe",
                    "url": bad_url,
                    "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                }]
            });
            assert!(
                parse_manifest_release(repo, &bad).is_err(),
                "expected rejection for {bad_url}"
            );
        }
    }

    #[test]
    fn latest_release_falls_back_to_api_on_404_and_reuses_api_etag_304() {
        let rt = shared_runtime().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let cache_path = tmp.path().join("updates").join(LATEST_RELEASE_CACHE_FILE);
        let repo = "keytrap-x86/BetterDrive";
        let api_body = json!({
            "tag_name": "v0.3.30",
            "html_url": "https://github.com/keytrap-x86/BetterDrive/releases/tag/v0.3.30",
            "assets": [{
                "name": "BetterDrive-0.3.30-linux-x86_64.tar.gz",
                "browser_download_url": "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.30/BetterDrive-0.3.30-linux-x86_64.tar.gz",
                "digest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
            }]
        })
        .to_string();
        let api_hits = Arc::new(AtomicU64::new(0));
        let api_hits_srv = api_hits.clone();

        rt.block_on(async {
            let (base, server) = spawn_mock_http(move |path, req| match path.as_str() {
                "/latest.json" => {
                    // API ETag must not be sent to the manifest endpoint.
                    assert!(
                        !req.to_ascii_lowercase().contains("if-none-match:"),
                        "unexpected If-None-Match on manifest:\n{req}"
                    );
                    (404, vec![], "Not Found".into())
                }
                "/api/latest" => {
                    let n = api_hits_srv.fetch_add(1, Ordering::SeqCst);
                    let has_etag = req
                        .lines()
                        .any(|l| l.to_ascii_lowercase().starts_with("if-none-match:") && l.contains("\"api-etag-1\""));
                    if n == 0 {
                        assert!(!has_etag);
                        (
                            200,
                            vec![
                                ("Content-Type".into(), "application/json".into()),
                                ("ETag".into(), "\"api-etag-1\"".into()),
                            ],
                            api_body.clone(),
                        )
                    } else {
                        assert!(has_etag, "expected API If-None-Match header:\n{req}");
                        (304, vec![], String::new())
                    }
                }
                other => panic!("unexpected path: {other}"),
            })
            .await;

            let client = reqwest::Client::new();
            let manifest_url = format!("{base}/latest.json");
            let api_url = format!("{base}/api/latest");

            let first = fetch_latest_release(&client, repo, &manifest_url, &api_url, &cache_path)
                .await
                .unwrap();
            assert_eq!(first["version"], "0.3.30");
            assert_eq!(
                first["page"],
                "https://github.com/keytrap-x86/BetterDrive/releases/tag/v0.3.30"
            );
            assert_eq!(
                first["assets"][0]["url"],
                "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.30/BetterDrive-0.3.30-linux-x86_64.tar.gz"
            );

            let second = fetch_latest_release(&client, repo, &manifest_url, &api_url, &cache_path)
                .await
                .unwrap();
            assert_eq!(second, first);
            assert_eq!(api_hits.load(Ordering::SeqCst), 2);
            server.abort();
        });
    }

    #[test]
    fn latest_release_does_not_fallback_on_non_404_manifest_error() {
        let rt = shared_runtime().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let cache_path = tmp.path().join("updates").join(LATEST_RELEASE_CACHE_FILE);
        let api_called = Arc::new(AtomicBool::new(false));
        let api_called_srv = api_called.clone();

        rt.block_on(async {
            let (base, server) = spawn_mock_http(move |path, _req| match path.as_str() {
                "/latest.json" => (500, vec![], "Internal Server Error".into()),
                "/api/latest" => {
                    api_called_srv.store(true, Ordering::SeqCst);
                    (200, vec![], "{}".into())
                }
                other => panic!("unexpected path: {other}"),
            })
            .await;

            let client = reqwest::Client::new();
            let res = fetch_latest_release(
                &client,
                "keytrap-x86/BetterDrive",
                &format!("{base}/latest.json"),
                &format!("{base}/api/latest"),
                &cache_path,
            )
            .await;
            assert!(res.is_err());
            assert!(!api_called.load(Ordering::SeqCst));
            server.abort();
        });
    }

    #[test]
    fn cleanup_updates_dir_removes_directories_and_preserves_cache_and_new_file() {
        let tmp = tempfile::tempdir().unwrap();
        let updates = tmp.path().join("updates");
        std::fs::create_dir_all(updates.join("unpacked").join("BetterDrive")).unwrap();
        std::fs::write(
            updates.join("unpacked").join("BetterDrive").join("install.sh"),
            b"#!/bin/sh\n",
        )
        .unwrap();

        let new_file = updates.join("BetterDrive-0.4.0-linux-x86_64.tar.gz");
        let old_file = updates.join("BetterDrive-0.3.30-linux-x86_64.tar.gz");
        let cache_file = updates.join(LATEST_RELEASE_CACHE_FILE);
        std::fs::write(&new_file, b"new").unwrap();
        std::fs::write(&old_file, b"old").unwrap();
        std::fs::write(&cache_file, b"{}").unwrap();

        #[cfg(unix)]
        let external_dir = tmp.path().join("external_target");
        #[cfg(unix)]
        let symlink_path = updates.join("dir_symlink");
        #[cfg(unix)]
        {
            std::fs::create_dir_all(&external_dir).unwrap();
            std::fs::write(external_dir.join("keep.txt"), b"important").unwrap();
            std::os::unix::fs::symlink(&external_dir, &symlink_path).unwrap();
        }

        cleanup_updates_dir(&updates, &new_file);

        assert!(new_file.is_file());
        assert!(cache_file.is_file());
        assert!(!old_file.exists());
        assert!(!updates.join("unpacked").exists());
        #[cfg(unix)]
        {
            assert!(symlink_path.symlink_metadata().is_err());
            assert!(external_dir.join("keep.txt").is_file());
        }
    }

    #[test]
    fn bridge_open_with_sovereign_policy_routes_login_to_tenant_authority() {
        let dir = tempfile::tempdir().unwrap();
        let os = bd_auth::policy::PolicyLayer {
            client_id: Some("ent-client-123".into()),
            tenant_id: Some("contoso.us".into()),
            cloud: Some("us-gov-gcc-high".into()),
            ..Default::default()
        };
        let policy = bd_auth::policy::resolve_from_layers(
            os,
            bd_auth::policy::PolicyLayer::default(),
            bd_auth::policy::DEFAULT_CLIENT_ID,
        )
        .unwrap();
        let b = Bridge::open_with_policy(dir.path(), policy).unwrap();
        let begin = ask(&b, json!({"op": "login_begin", "client_id": ""}))["ok"].clone();
        let uri = begin["uri"].as_str().unwrap();
        assert!(
            uri.starts_with("https://login.microsoftonline.us/contoso.us/oauth2/v2.0/authorize?"),
            "{uri}"
        );
        assert!(uri.contains("client_id=ent-client-123"), "{uri}");
        let _ = ask(&b, json!({"op": "login_cancel"}));
    }

    #[test]
    fn auth_failure_maps_entra_id_rejections_to_structured_codes() {
        let admin = auth_failure(bd_auth::AuthError::Rejected {
            code: "consent_required".into(),
            description: "AADSTS65001".into(),
        });
        assert_eq!(admin.code, "auth_admin_consent");
        let ca = auth_failure(bd_auth::AuthError::Rejected {
            code: "invalid_grant".into(),
            description: "AADSTS53003 Conditional Access".into(),
        });
        assert_eq!(ca.code, "auth_conditional_access");
        let unauth = auth_failure(bd_auth::AuthError::Rejected {
            code: "unauthorized_client".into(),
            description: "AADSTS700016".into(),
        });
        assert_eq!(unauth.code, "auth_unauthorized_client");
        let expired = auth_failure(bd_auth::AuthError::DeviceCodeExpired);
        assert_eq!(expired.code, "auth_expired");
    }

    #[test]
    fn concurrent_wal_readers_do_not_serialize_behind_inner_mutex() {
        const { assert!(TOKIO_WORKER_THREADS >= 4) };
        let dir = data_dir();
        let bridge = Arc::new(Bridge::open(dir.path()).unwrap());

        // Hold the write mutex for the entire duration of concurrent read calls.
        // If any read-only op tried to lock `bridge.inner`, this test would deadlock.
        let _write_guard = bridge.inner.lock().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..6 {
                let b = Arc::clone(&bridge);
                scope.spawn(move || {
                    for _ in 0..10 {
                        assert_eq!(ask(&b, json!({"op": "root"}))["ok"]["id"], "R");
                        assert_eq!(ask(&b, json!({"op": "item", "id": "A"}))["ok"]["name"], "a.txt");
                        assert_eq!(
                            ask(&b, json!({"op": "child", "parent": "D", "name": "a.txt"}))["ok"]["id"],
                            "A"
                        );
                        assert_eq!(
                            ask(&b, json!({"op": "children", "parent": "D"}))["ok"]["items"][0]["id"],
                            "A"
                        );
                        assert_eq!(ask(&b, json!({"op": "anchor"}))["ok"], 3);
                        assert_eq!(
                            ask(&b, json!({"op": "changes", "anchor": 1, "parent": "D"}))["ok"]["updated"]
                                .as_array()
                                .unwrap()
                                .len(),
                            1
                        );
                    }
                });
            }
        });
    }

    #[test]
    fn adopt_account_is_throttled_and_invalidated_on_state_mutations() {
        let dir = data_dir();
        let b = Bridge::open(dir.path()).unwrap();
        assert_eq!(b.adopt_checks.load(Ordering::Relaxed), 0);

        // Repeated read calls within the throttle window must not re-run adopt_account.
        for _ in 0..8 {
            assert_eq!(ask(&b, json!({"op": "root"}))["ok"]["id"], "R");
            assert_eq!(ask(&b, json!({"op": "anchor"}))["ok"], 3);
        }
        assert_eq!(b.adopt_checks.load(Ordering::Relaxed), 0);

        // Explicit invalidation (e.g. set_prefs) forces a fresh adopt_account check on next call.
        assert_eq!(
            ask(&b, json!({"op": "set_prefs", "prefs": {"paused": false}}))["ok"]["paused"],
            false
        );
        assert_eq!(ask(&b, json!({"op": "root"}))["ok"]["id"], "R");
        let after_invalidation = b.adopt_checks.load(Ordering::Relaxed);
        assert_eq!(after_invalidation, 1);

        // Subsequent reads stay throttled again.
        for _ in 0..5 {
            assert_eq!(ask(&b, json!({"op": "item", "id": "A"}))["ok"]["id"], "A");
        }
        assert_eq!(b.adopt_checks.load(Ordering::Relaxed), after_invalidation);
    }

    #[test]
    fn changes_op_scopes_to_parent_folder_and_reports_moves_out() {
        let dir = data_dir();
        let drive = {
            let mut store = Store::open(&dir.path().join("state.db")).unwrap();
            let drive = store.list_drives().unwrap()[0].drive_id;
            store
                .apply_delta_page(
                    drive,
                    &[
                        item("E", Some("R"), "Other", true),
                        item("B", Some("E"), "b.txt", false),
                    ],
                    None,
                    Some("tok-1"),
                )
                .unwrap();
            drive
        };

        let b = Bridge::open(dir.path()).unwrap();
        let before = ask(&b, json!({"op": "anchor"}))["ok"].as_i64().unwrap();

        {
            let mut store = Store::open(&dir.path().join("state.db")).unwrap();
            store
                .apply_delta_page(
                    drive,
                    &[
                        item("C", Some("D"), "c.txt", false),
                        item("A", Some("E"), "a.txt", false), // moved out of D into E
                        RemoteChange::Deleted { id: "B".into() }, // deleted in unrelated folder E
                    ],
                    None,
                    Some("tok-2"),
                )
                .unwrap();
        }

        let scoped = ask(&b, json!({"op": "changes", "anchor": before, "parent": "D"}))["ok"].clone();
        let updated: Vec<&str> = scoped["updated"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["id"].as_str().unwrap())
            .collect();
        let deleted: Vec<&str> = scoped["deleted"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(updated, vec!["C"]);
        assert_eq!(deleted, vec!["A"]);
        assert_eq!(scoped["more"], false);
        assert_eq!(
            scoped["anchor"].as_i64().unwrap(),
            ask(&b, json!({"op": "anchor"}))["ok"].as_i64().unwrap()
        );
    }

    #[test]
    fn c_transfer_surface_supports_cancel_token_and_preserves_bd_call() {
        let dir = data_dir();
        let path = CString::new(dir.path().to_str().unwrap()).unwrap();
        let src = dir.path().join("upload.bin");
        std::fs::write(&src, b"payload").unwrap();
        let dest = dir.path().join("download.bin");

        unsafe {
            let h = bd_open(path.as_ptr());
            assert!(!h.is_null());

            // Pre-cancelled token aborts fetch and upload requests before hitting the network.
            let token = bd_cancel_token_new();
            assert!(!token.is_null());
            bd_cancel(token);

            let fetch_req = CString::new(json!({"op": "fetch", "id": "A", "dest": dest}).to_string()).unwrap();
            let fetch_out = bd_call_transfer(h, fetch_req.as_ptr(), token, None, std::ptr::null_mut());
            let fetch_json: Value = serde_json::from_str(CStr::from_ptr(fetch_out).to_str().unwrap()).unwrap();
            bd_string_free(fetch_out);
            assert_eq!(fetch_json["code"], "cancelled");
            assert!(!dest.exists());

            let upload_req =
                CString::new(json!({"op": "create_file", "parent": "D", "name": "new.bin", "src": src}).to_string())
                    .unwrap();
            let upload_out = bd_call_transfer(h, upload_req.as_ptr(), token, None, std::ptr::null_mut());
            let upload_json: Value = serde_json::from_str(CStr::from_ptr(upload_out).to_str().unwrap()).unwrap();
            bd_string_free(upload_out);
            assert_eq!(upload_json["code"], "cancelled");

            // Existing bd_call remains backward-compatible.
            let root_req = CString::new(r#"{"op":"root"}"#).unwrap();
            let root_out = bd_call(h, root_req.as_ptr());
            let root_json: Value = serde_json::from_str(CStr::from_ptr(root_out).to_str().unwrap()).unwrap();
            bd_string_free(root_out);
            assert_eq!(root_json["ok"]["id"], "R");

            bd_cancel_token_free(token);
            bd_close(h);
        }
    }

    #[test]
    fn skipped_refresh_always_returns_current_sqlite_anchor() {
        let dir = data_dir();
        let b = Bridge::open(dir.path()).unwrap();
        let initial_anchor = ask(&b, json!({"op": "anchor"}))["ok"].as_i64().unwrap();
        assert!(initial_anchor > 0);

        // 1. Skipped due to recent refresh.stamp still returns the current anchor.
        std::fs::write(dir.path().join("refresh.stamp"), b"").unwrap();
        let reply = ask(&b, json!({"op": "refresh", "min_interval": 60}))["ok"].clone();
        assert_eq!(reply["skipped"], true);
        assert_eq!(reply["upserted"], 0);
        assert_eq!(reply["deleted"], 0);
        assert_eq!(reply["anchor"].as_i64(), Some(initial_anchor));

        // Simulate another process (e.g. desktop app) advancing state.db while refresh.stamp is fresh.
        {
            let mut store = Store::open(&dir.path().join("state.db")).unwrap();
            let drive = store.list_drives().unwrap()[0].drive_id;
            store
                .apply_delta_page(
                    drive,
                    &[item("NEW_FROM_APP", Some("D"), "remote-edit.txt", false)],
                    None,
                    Some("fin-app"),
                )
                .unwrap();
        }
        std::fs::write(dir.path().join("refresh.stamp"), b"").unwrap();
        let reply2 = ask(&b, json!({"op": "refresh", "min_interval": 60}))["ok"].clone();
        assert_eq!(reply2["skipped"], true);
        let new_anchor = reply2["anchor"]
            .as_i64()
            .expect("anchor must be present on skipped refresh");
        assert!(
            new_anchor > initial_anchor,
            "skipped refresh must expose the advanced SQLite anchor ({new_anchor} > {initial_anchor})"
        );

        // 2. Skipped due to refresh.lock contention still returns the advanced anchor.
        let lock_file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.path().join("refresh.lock"))
            .unwrap();
        lock_file.lock().unwrap();
        let reply_locked = ask(&b, json!({"op": "refresh", "min_interval": 60}))["ok"].clone();
        assert_eq!(reply_locked["skipped"], true);
        assert_eq!(reply_locked["anchor"].as_i64(), Some(new_anchor));
        drop(lock_file);

        // 3. Skipped due to paused state still returns the advanced anchor.
        assert_eq!(
            ask(&b, json!({"op": "set_prefs", "prefs": {"paused": true}}))["ok"]["paused"],
            true
        );
        let reply_paused = ask(&b, json!({"op": "refresh", "min_interval": 60}))["ok"].clone();
        assert_eq!(reply_paused["skipped"], true);
        assert_eq!(reply_paused["anchor"].as_i64(), Some(new_anchor));
    }

    #[test]
    fn bd_call_json_contract_fixtures_match_typed_swift_models() {
        let dir = data_dir();
        let path = CString::new(dir.path().to_str().unwrap()).unwrap();
        let call_c = |handle: *mut BdHandle, req: &Value| -> Value {
            let req_c = CString::new(req.to_string()).unwrap();
            let raw = unsafe { bd_call(handle, req_c.as_ptr()) };
            assert!(!raw.is_null(), "bd_call must never return NULL");
            let text = unsafe { CStr::from_ptr(raw) }.to_str().unwrap().to_owned();
            unsafe { bd_string_free(raw) };
            serde_json::from_str(&text).unwrap()
        };

        let assert_engine_item_shape = |item: &Value| {
            assert!(item["id"].is_string(), "EngineItem.id: {item}");
            assert!(item["parent"].is_string() || item["parent"].is_null());
            assert!(item["name"].is_string(), "EngineItem.name: {item}");
            assert!(item["folder"].is_boolean(), "EngineItem.folder: {item}");
            assert!(item["size"].is_i64() || item["size"].is_u64() || item["size"].is_null());
            assert!(item["modified"].is_string() || item["modified"].is_null());
            assert!(item["version"].is_string() || item["version"].is_null());
            assert!(item["contentVersion"].is_string() || item["contentVersion"].is_null());
            assert!(item["canWrite"].is_boolean());
            assert!(item["canAdd"].is_boolean());
            assert!(item["canDelete"].is_boolean());
            assert!(item["readOnly"].is_boolean());
            assert!(item["locked"].is_boolean());
            assert!(item["shared"].is_boolean());
        };

        let handle = unsafe { bd_open(path.as_ptr()) };
        assert!(!handle.is_null());

        // root -> EngineItem
        let root = call_c(handle, &json!({ "op": "root" }));
        assert_engine_item_shape(&root["ok"]);
        assert_eq!(root["ok"]["id"], "R");
        assert_eq!(root["ok"]["folder"], true);

        // item -> EngineItem? (present and null)
        let item_hit = call_c(handle, &json!({ "op": "item", "id": "A" }));
        assert_engine_item_shape(&item_hit["ok"]);
        assert_eq!(item_hit["ok"]["name"], "a.txt");
        let item_miss = call_c(handle, &json!({ "op": "item", "id": "does-not-exist" }));
        assert!(item_miss.get("error").is_none());
        assert!(item_miss["ok"].is_null());

        // child -> EngineItem? (present and null)
        let child_hit = call_c(handle, &json!({ "op": "child", "parent": "D", "name": "a.txt" }));
        assert_engine_item_shape(&child_hit["ok"]);
        assert_eq!(child_hit["ok"]["id"], "A");
        let child_miss = call_c(handle, &json!({ "op": "child", "parent": "D", "name": "nope.txt" }));
        assert!(child_miss.get("error").is_none());
        assert!(child_miss["ok"].is_null());

        // match_child -> EngineMatchChildResponse? (present and null)
        let match_hit = call_c(
            handle,
            &json!({ "op": "match_child", "parent": "R", "name": "Docs", "folder": true }),
        );
        assert_eq!(match_hit["ok"]["matches"], true);
        assert_engine_item_shape(&match_hit["ok"]["item"]);
        let match_miss = call_c(
            handle,
            &json!({ "op": "match_child", "parent": "D", "name": "nope.txt", "folder": false }),
        );
        assert!(match_miss.get("error").is_none());
        assert!(match_miss["ok"].is_null());

        // children -> EngineChildrenResponse { items, next }
        let children = call_c(
            handle,
            &json!({ "op": "children", "parent": "D", "cursor": Value::Null, "limit": 500 }),
        );
        let items = children["ok"]["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_engine_item_shape(&items[0]);
        assert!(children["ok"]["next"].is_i64() || children["ok"]["next"].is_null());

        // anchor -> Int64
        let anchor = call_c(handle, &json!({ "op": "anchor" }));
        let anchor_val = anchor["ok"].as_i64().unwrap();
        assert!(anchor_val >= 1);

        // changes -> EngineChangesResponse { updated, deleted, anchor, more }
        let changes = call_c(handle, &json!({ "op": "changes", "anchor": 0, "limit": 500 }));
        assert!(changes["ok"]["updated"].is_array());
        for updated in changes["ok"]["updated"].as_array().unwrap() {
            assert_engine_item_shape(updated);
        }
        assert!(changes["ok"]["deleted"].is_array());
        assert!(changes["ok"]["anchor"].is_i64());
        assert!(changes["ok"]["more"].is_boolean());

        // status -> EngineStatusResponse { signedIn, ready }
        let status = call_c(handle, &json!({ "op": "status" }));
        assert!(status["ok"]["signedIn"].is_boolean());
        assert!(status["ok"]["ready"].is_boolean());

        // refresh -> error when not signed in, then skipped EngineRefreshResponse within min_interval
        let refresh_err = call_c(handle, &json!({ "op": "refresh", "min_interval": Value::Null }));
        assert_eq!(refresh_err["code"], "not_signed_in");
        assert!(refresh_err["error"].is_string());
        let refresh_skip = call_c(handle, &json!({ "op": "refresh", "min_interval": 60 }));
        assert_eq!(refresh_skip["ok"]["skipped"], true);
        assert_eq!(refresh_skip["ok"]["pages"], 0);
        assert_eq!(refresh_skip["ok"]["upserted"], 0);
        assert_eq!(refresh_skip["ok"]["deleted"], 0);

        // Write & action request contracts deserialize cleanly and return structured error envelopes
        // when offline / not signed in.
        let src_file = dir.path().join("upload.txt");
        std::fs::write(&src_file, b"hello").unwrap();
        let dest_file = dir.path().join("download.txt");
        for (req, expected_code) in [
            (json!({ "op": "fetch", "id": "A", "dest": dest_file }), "not_signed_in"),
            (
                json!({ "op": "create_folder", "parent": "D", "name": "NewFolder" }),
                "not_signed_in",
            ),
            (
                json!({ "op": "create_file", "parent": "D", "name": "upload.txt", "src": src_file }),
                "not_signed_in",
            ),
            (
                json!({ "op": "move", "id": "A", "parent": "D", "name": "renamed.txt", "base": "e-A" }),
                "not_signed_in",
            ),
            (
                json!({ "op": "replace", "id": "A", "src": src_file, "base": "e-A" }),
                "not_signed_in",
            ),
            (
                json!({ "op": "delete", "id": "A", "base": "e-A", "recursive": true }),
                "not_signed_in",
            ),
            (json!({ "op": "share_link", "id": "A" }), "not_signed_in"),
            (json!({ "op": "item_actions", "id": "A" }), "not_signed_in"),
        ] {
            let reply = call_c(handle, &req);
            assert_eq!(reply["code"], expected_code, "request={req}, reply={reply}");
            assert!(reply["error"].is_string(), "request={req}, reply={reply}");
        }

        unsafe { bd_close(handle) };
    }

    #[test]
    fn c_ffi_profile_and_domain_helpers_round_trip() {
        let take = |ptr: *mut c_char| -> String {
            assert!(!ptr.is_null());
            let s = unsafe { CStr::from_ptr(ptr) }.to_string_lossy().into_owned();
            unsafe { bd_string_free(ptr) };
            s
        };

        assert_eq!(take(bd_primary_domain_id()), "onedrive");

        let root = CString::new("/tmp/BetterDrive").unwrap();
        let acc2 = CString::new("/tmp/BetterDrive/accounts/2").unwrap();
        let d1 = CString::new("onedrive").unwrap();
        let d2 = CString::new("onedrive-2").unwrap();
        let d_bad = CString::new("onedrive-1").unwrap();

        assert_eq!(take(unsafe { bd_domain_id_for_profile(root.as_ptr()) }), "onedrive");
        assert_eq!(take(unsafe { bd_domain_id_for_profile(acc2.as_ptr()) }), "onedrive-2");
        assert_eq!(take(unsafe { bd_domain_id_for_profile(std::ptr::null()) }), "onedrive");

        assert_eq!(
            PathBuf::from(take(unsafe { bd_profile_dir_for_domain(root.as_ptr(), d1.as_ptr()) })),
            PathBuf::from("/tmp/BetterDrive")
        );
        assert_eq!(
            PathBuf::from(take(unsafe { bd_profile_dir_for_domain(root.as_ptr(), d2.as_ptr()) })),
            PathBuf::from("/tmp/BetterDrive").join("accounts").join("2")
        );
        assert_eq!(
            PathBuf::from(take(unsafe {
                bd_profile_dir_for_domain(root.as_ptr(), d_bad.as_ptr())
            })),
            PathBuf::from("/tmp/BetterDrive")
        );
        assert!(unsafe { bd_profile_dir_for_domain(std::ptr::null(), d1.as_ptr()) }.is_null());

        assert_eq!(take(unsafe { bd_domain_default_display_name(d1.as_ptr()) }), "OneDrive");
        assert_eq!(
            take(unsafe { bd_domain_default_display_name(d2.as_ptr()) }),
            "OneDrive 2"
        );
        assert_eq!(
            take(unsafe { bd_domain_default_display_name(std::ptr::null()) }),
            "OneDrive"
        );
    }

    #[test]
    fn match_child_verifies_kind_size_and_quick_xor_hash() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("state.db")).unwrap();
        let acc = store
            .upsert_account(AccountKind::Personal, None, "test@example.invalid")
            .unwrap();
        let drive = store.upsert_drive(acc, "d").unwrap();
        let hello_hash = bd_hash::hash_bytes(b"hello world");
        let empty_hash = bd_hash::hash_bytes(&[]);
        store
            .apply_delta_page(
                drive,
                &[
                    item("R", None, "root", true),
                    item("D", Some("R"), "Docs", true),
                    RemoteChange::Upsert(RemoteItem {
                        id: "F1".into(),
                        parent_id: Some("D".into()),
                        name: "note.txt".into(),
                        is_folder: false,
                        size: 11,
                        etag: Some("e-F1".into()),
                        ctag: None,
                        quick_xor_hash: Some(hello_hash),
                        modified: None,
                        package: false,
                        shared: false,
                        checked_out_by: None,
                        remote_drive_id: None,
                        remote_item_id: None,
                    }),
                    RemoteChange::Upsert(RemoteItem {
                        id: "F0".into(),
                        parent_id: Some("D".into()),
                        name: "empty.txt".into(),
                        is_folder: false,
                        size: 0,
                        etag: Some("e-F0".into()),
                        ctag: None,
                        quick_xor_hash: Some(empty_hash),
                        modified: None,
                        package: false,
                        shared: false,
                        checked_out_by: None,
                        remote_drive_id: None,
                        remote_item_id: None,
                    }),
                    RemoteChange::Upsert(RemoteItem {
                        id: "FNOHASH".into(),
                        parent_id: Some("D".into()),
                        name: "nohash.txt".into(),
                        is_folder: false,
                        size: 5,
                        etag: Some("e-FNH".into()),
                        ctag: None,
                        quick_xor_hash: None,
                        modified: None,
                        package: false,
                        shared: false,
                        checked_out_by: None,
                        remote_drive_id: None,
                        remote_item_id: None,
                    }),
                ],
                None,
                Some("fin"),
            )
            .unwrap();

        let b = Bridge::open(dir.path()).unwrap();

        let same_file = dir.path().join("same.txt");
        std::fs::write(&same_file, b"hello world").unwrap();
        let diff_content = dir.path().join("diff.txt");
        std::fs::write(&diff_content, b"HELLO WORLD").unwrap();
        let diff_size = dir.path().join("short.txt");
        std::fs::write(&diff_size, b"hi").unwrap();
        let zero_file = dir.path().join("zero.txt");
        std::fs::write(&zero_file, b"").unwrap();
        let five_bytes = dir.path().join("five.txt");
        std::fs::write(&five_bytes, b"12345").unwrap();

        // Missing child returns null so caller proceeds to create.
        assert!(ask(
            &b,
            json!({"op": "match_child", "parent": "D", "name": "missing.txt", "folder": false, "src": same_file})
        )["ok"]
            .is_null());

        // Matching file (kind, size, QuickXorHash) -> matches: true (case-insensitive name).
        let res = ask(
            &b,
            json!({"op": "match_child", "parent": "D", "name": "NOTE.TXT", "folder": false, "src": same_file}),
        );
        assert_eq!(res["ok"]["matches"], true);
        assert_eq!(res["ok"]["item"]["id"], "F1");

        // Same size but different content hash -> matches: false (collision).
        let res = ask(
            &b,
            json!({"op": "match_child", "parent": "D", "name": "note.txt", "folder": false, "src": diff_content}),
        );
        assert_eq!(res["ok"]["matches"], false);
        assert_eq!(res["ok"]["item"]["id"], "F1");

        // Different size -> matches: false (collision).
        let res = ask(
            &b,
            json!({"op": "match_child", "parent": "D", "name": "note.txt", "folder": false, "src": diff_size}),
        );
        assert_eq!(res["ok"]["matches"], false);

        // Kind mismatch (local folder vs remote file, local file vs remote folder) -> matches: false.
        let res = ask(
            &b,
            json!({"op": "match_child", "parent": "D", "name": "note.txt", "folder": true}),
        );
        assert_eq!(res["ok"]["matches"], false);
        let res = ask(
            &b,
            json!({"op": "match_child", "parent": "R", "name": "Docs", "folder": false, "src": same_file}),
        );
        assert_eq!(res["ok"]["matches"], false);

        // Matching folder -> matches: true.
        let res = ask(
            &b,
            json!({"op": "match_child", "parent": "R", "name": "Docs", "folder": true}),
        );
        assert_eq!(res["ok"]["matches"], true);
        assert_eq!(res["ok"]["item"]["id"], "D");

        // Zero-byte retry with src omitted matches 0-byte remote file, collides with non-empty remote file.
        let res = ask(
            &b,
            json!({"op": "match_child", "parent": "D", "name": "empty.txt", "folder": false}),
        );
        assert_eq!(res["ok"]["matches"], true);
        let res = ask(
            &b,
            json!({"op": "match_child", "parent": "D", "name": "empty.txt", "folder": false, "src": zero_file}),
        );
        assert_eq!(res["ok"]["matches"], true);
        let res = ask(
            &b,
            json!({"op": "match_child", "parent": "D", "name": "note.txt", "folder": false}),
        );
        assert_eq!(res["ok"]["matches"], false);

        // Non-empty remote file without a stored QuickXorHash cannot be verified -> matches: false.
        let res = ask(
            &b,
            json!({"op": "match_child", "parent": "D", "name": "nohash.txt", "folder": false, "src": five_bytes}),
        );
        assert_eq!(res["ok"]["matches"], false);

        // Request::Move parses optional base and rejects stale base before hitting the network.
        let res = ask(
            &b,
            json!({"op": "move", "id": "F1", "parent": "D", "name": "renamed.txt", "base": "stale"}),
        );
        assert_eq!(res["code"], "changed");
    }

    #[test]
    fn validated_release_page_enforces_https_github_host() {
        assert_eq!(
            validated_release_page(Some("https://github.com/keytrap-x86/BetterDrive/releases/tag/v1.0.0")).as_deref(),
            Some("https://github.com/keytrap-x86/BetterDrive/releases/tag/v1.0.0")
        );
        for bad in [
            None,
            Some(""),
            Some("file:///tmp/canary.txt"),
            Some("javascript:alert(1)"),
            Some("JavaScript:alert(1)"),
            Some("http://github.com/keytrap-x86/BetterDrive/releases/tag/v1.0.0"),
            Some("HTTP://github.com/keytrap-x86/BetterDrive/releases/tag/v1.0.0"),
            Some("https://evil.example/keytrap-x86/BetterDrive"),
            Some("https://github.com.evil.example/releases"),
            Some("https://"),
        ] {
            assert_eq!(validated_release_page(bad), None, "expected {bad:?} to be rejected");
        }
    }

    #[test]
    fn is_valid_https_url_rejects_unsafe_and_hostless_urls() {
        assert!(is_valid_https_url("https://onedrive.live.com/?v=managestorage"));
        assert!(is_valid_https_url("https://contoso.sharepoint.com/sites/Team"));
        for bad in [
            "",
            "file:///tmp/canary.txt",
            "FILE:///tmp/canary.txt",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "http://example.com",
            "HTTP://example.com",
            "https://",
            "https:///path",
        ] {
            assert!(!is_valid_https_url(bad), "expected {bad:?} to be rejected");
        }
    }

    #[test]
    fn library_drive_rejects_untrusted_hosts_before_scope_escalation() {
        let dir = tempfile::tempdir().unwrap();
        // Seed a signed-in token with only least-privilege OneDrive scopes (no SharePoint scopes).
        let token = json!({
            "client_id": "cid-demo",
            "refresh_token": "ref-basic",
            "scopes": "Files.ReadWrite User.Read offline_access",
            "access_token": "acc-basic",
            "access_expires_at": 4_000_000_000u64,
        });
        let token_path = dir.path().join("token.json");
        std::fs::write(&token_path, token.to_string()).unwrap();

        let bridge = Bridge::open(dir.path()).unwrap();

        let untrusted_link = "odopen://sync/?webUrl=https%3A%2F%2Funtrusted.example&siteId=%7B11111111-2222-3333-4444-555555555555%7D&webId=%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D&listId=%7B99999999-8888-7777-6666-555555555555%7D&webTitle=Test&listTitle=Docs";
        assert!(library::parse(untrusted_link).is_none());
        let reply = ask(&bridge, json!({ "op": "library_drive", "link": untrusted_link }));
        assert_eq!(reply["code"], "bad_request");

        for bad_web_url in [
            "https%3A%2F%2Fevilsharepoint.com%2Fsites%2Fteam",
            "https%3A%2F%2Fattacker-sharepoint.com%2Fsites%2Fteam",
            "https%3A%2F%2Fsharepoint.com%2Fsites%2Fteam",
            "https%3A%2F%2F127.0.0.1%2Fsites%2Fteam",
            "https%3A%2F%2Fuser%40contoso.sharepoint.com%2Fsites%2Fteam",
        ] {
            let link = format!(
                "odopen://sync/?webUrl={bad_web_url}&siteId=%7B11111111-2222-3333-4444-555555555555%7D&webId=%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D&listId=%7B99999999-8888-7777-6666-555555555555%7D&webTitle=Test&listTitle=Docs"
            );
            assert!(library::parse(&link).is_none(), "expected rejected link: {bad_web_url}");
            let reply = ask(&bridge, json!({ "op": "library_drive", "link": link }));
            assert_eq!(reply["code"], "bad_request", "expected bad_request for {bad_web_url}");
        }

        // Token on disk must remain untouched (no scope upgrade attempted).
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&token_path).unwrap()).unwrap();
        assert_eq!(after["scopes"], "Files.ReadWrite User.Read offline_access");
    }

    #[test]
    fn child_and_match_child_match_macos_nfd_names_against_nfc_remote_items() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = Store::open(&dir.path().join("state.db")).unwrap();
            let acc = store
                .upsert_account(bd_model::AccountKind::Personal, None, "user@example.com")
                .unwrap();
            let drive = store.upsert_drive(acc, "drive-1").unwrap();
            store
                .remote_put(
                    drive,
                    &bd_model::RemoteItem {
                        id: "root".into(),
                        parent_id: None,
                        name: "root".into(),
                        is_folder: true,
                        size: 0,
                        etag: None,
                        ctag: None,
                        quick_xor_hash: None,
                        modified: None,
                        package: false,
                        shared: false,
                        checked_out_by: None,
                        remote_drive_id: None,
                        remote_item_id: None,
                    },
                )
                .unwrap();
            for (id, nfc_name) in [("id-videos", "Vid\u{00E9}os"), ("id-pieces", "Pi\u{00E8}ces jointes")] {
                store
                    .remote_put(
                        drive,
                        &bd_model::RemoteItem {
                            id: id.into(),
                            parent_id: Some("root".into()),
                            name: nfc_name.into(),
                            is_folder: true,
                            size: 0,
                            etag: Some("etag-1".into()),
                            ctag: None,
                            quick_xor_hash: None,
                            modified: None,
                            package: false,
                            shared: false,
                            checked_out_by: None,
                            remote_drive_id: None,
                            remote_item_id: None,
                        },
                    )
                    .unwrap();
            }
        }
        let bridge = Bridge::open(dir.path()).unwrap();

        // NFD decomposed names as delivered by macOS FileProvider / APFS.
        for (expected_id, nfd_name) in [("id-videos", "Vide\u{0301}os"), ("id-pieces", "Pie\u{0300}ces jointes")] {
            let child = ask(&bridge, json!({ "op": "child", "parent": "root", "name": nfd_name }));
            assert_eq!(child["ok"]["id"], expected_id, "child lookup missed NFD {nfd_name:?}");

            let matched = ask(
                &bridge,
                json!({ "op": "match_child", "parent": "root", "name": nfd_name, "folder": true }),
            );
            assert_eq!(matched["ok"]["item"]["id"], expected_id);
            assert_eq!(matched["ok"]["matches"], true);
        }
    }
}
