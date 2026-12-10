//! SharePoint libraries: the "Sync" button of a library opens an
//! `odopen://sync?…` link that names the site and the library. A library is
//! served like one more account: its own data folder, its own folder on the
//! computer, signed in as the work account that opened the link.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bd_auth::{Authenticator, ScopedToken};
use bd_graph::{sharepoint_scope_for_url, SharePointClient, SharePointListMeta};
use bd_model::AccountKind;
use bd_store::Store;
use serde::{Deserialize, Serialize};

use crate::profiles;

/// In the data folder of an account that is a library.
pub const FILE: &str = "library.json";
/// In the app's data folder: a link another copy of the app was started with.
const PENDING_FILE: &str = "pending-link";

/// What a "Sync" link says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncLink {
    /// `contoso.sharepoint.com`
    pub host: String,
    pub web_url: String,
    pub site_id: String,
    pub web_id: String,
    pub list_id: String,
    /// Title of the site, then of the library, as SharePoint shows them.
    pub site: String,
    pub library: String,
    /// The account the browser was signed in with.
    pub email: String,
}

impl SyncLink {
    /// `Site - Library`, the name OneDrive gives the folder.
    pub fn title(&self) -> String {
        match (self.site.is_empty(), self.library.is_empty()) {
            (false, false) => format!("{} - {}", self.site, self.library),
            (false, true) => self.site.clone(),
            _ => self.library.clone(),
        }
    }
}

/// Is this argument a "Sync" link?
pub fn is_link(text: &str) -> bool {
    text.get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("odopen:"))
}

fn guid(text: &str) -> Option<String> {
    let id = text.trim().trim_start_matches('{').trim_end_matches('}').to_lowercase();
    let well_formed = id.len() == 36
        && id.chars().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    well_formed.then_some(id)
}

const SHAREPOINT_HOST_SUFFIXES: &[&str] = &[
    ".sharepoint.com",
    ".sharepoint.us",
    ".sharepoint.cn",
    ".sharepoint.de",
    ".sharepoint-df.com",
    ".sharepoint-mil.us",
    ".sharepoint.microsoftonline.us",
];

fn is_sharepoint_host(host: &str) -> bool {
    let Some(prefix) = SHAREPOINT_HOST_SUFFIXES
        .iter()
        .find_map(|suffix| host.strip_suffix(suffix))
    else {
        return false;
    };
    !prefix.is_empty()
        && prefix.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// Reads a "Sync" link. `None` for anything that does not name a library of
/// a SharePoint site reached over https.
pub fn parse(link: &str) -> Option<SyncLink> {
    if !is_link(link) {
        return None;
    }
    let url = url::Url::parse(link.trim()).ok()?;
    let value = |wanted: &str| {
        url.query_pairs()
            .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| value.trim().to_owned())
            .unwrap_or_default()
    };
    let web = url::Url::parse(&value("webUrl")).ok()?;
    if web.scheme() != "https" || !web.username().is_empty() || web.password().is_some() || web.port().is_some() {
        return None;
    }
    let url::Host::Domain(domain) = web.host()? else {
        return None;
    };
    let host = domain.to_ascii_lowercase();
    if !is_sharepoint_host(&host) {
        return None;
    }
    Some(SyncLink {
        host,
        web_url: web.as_str().trim_end_matches('/').to_owned(),
        site_id: guid(&value("siteId"))?,
        web_id: guid(&value("webId"))?,
        list_id: guid(&value("listId"))?,
        site: value("webTitle"),
        library: value("listTitle"),
        email: value("userEmail").to_lowercase(),
    })
}

/// The library an account's data folder is for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Library {
    /// The drive of the library in Microsoft Graph.
    pub drive_id: String,
    pub list_id: String,
    pub title: String,
    pub web_url: String,
    /// The account it is read as.
    pub email: String,
    /// Profile number of the owning work account whose `token.json` is shared
    /// (avoiding duplicate copies that race on refresh-token rotation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_profile: Option<u32>,
}

/// The library of this data folder; `None` for a OneDrive.
pub fn load(data_dir: &Path) -> Option<Library> {
    serde_json::from_slice(&std::fs::read(data_dir.join(FILE)).ok()?).ok()
}

/// Resolves the `token.json` path for `data_dir`. SharePoint libraries share
/// their owning work account's `token.json` (serialized via `token.json.lock`)
/// instead of keeping a stale copy that races on refresh-token rotation.
pub fn token_path(data_dir: &Path) -> PathBuf {
    if let Some(lib) = load(data_dir) {
        let shared = profiles::shared_dir(data_dir);
        if let Some(num) = lib.account_profile {
            let parent = if num <= 1 {
                shared.clone()
            } else {
                shared.join(profiles::ACCOUNTS_DIR).join(num.to_string())
            };
            let candidate = parent.join("token.json");
            if candidate.exists() {
                return candidate;
            }
        }
        // Fallback for libraries created before `account_profile` existed: match by email.
        if !lib.email.is_empty() {
            for dir in profiles::all(&shared) {
                if dir == data_dir || load(&dir).is_some() {
                    continue;
                }
                let ok_email = std::fs::read(dir.join(crate::ACCOUNT_FILE))
                    .ok()
                    .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                    .and_then(|v| v["email"].as_str().map(str::to_owned))
                    .is_some_and(|e| e.eq_ignore_ascii_case(&lib.email));
                if ok_email && dir.join("token.json").exists() {
                    return dir.join("token.json");
                }
            }
        }
    }
    data_dir.join("token.json")
}

/// Returns `true` if `data_dir` is a SharePoint library or is an account profile
/// that owns at least one SharePoint library (sharing its `token.json`).
pub fn needs_sharepoint_scopes(data_dir: &Path) -> bool {
    if load(data_dir).is_some() {
        return true;
    }
    let shared = profiles::shared_dir(data_dir);
    let own_token = data_dir.join("token.json");
    let own_num = profiles::number(data_dir);
    profiles::all(&shared).into_iter().any(|dir| {
        if dir == data_dir {
            return false;
        }
        let Some(lib) = load(&dir) else {
            return false;
        };
        lib.account_profile == Some(own_num) || token_path(&dir) == own_token
    })
}

/// The data folder that already serves this library, if one does.
pub fn find(root: &Path, list_id: &str) -> Option<PathBuf> {
    profiles::all(root)
        .into_iter()
        .find(|dir| load(dir).is_some_and(|library| library.list_id == list_id))
}

/// Makes the data folder of a library: signed in as the account of
/// `account_dir`, with the drive already known. Nothing is read yet.
pub fn create(root: &Path, account_dir: &Path, library: &Library) -> Result<PathBuf, String> {
    let dir = profiles::add(root).map_err(|e| e.to_string())?;
    let mut library = library.clone();
    library.account_profile = Some(profiles::number(account_dir));
    let made = (|| -> Result<(), String> {
        if !account_dir.join("token.json").exists() {
            return Err("the owning account is not signed in".into());
        }
        let json = serde_json::to_vec_pretty(&library).map_err(|e| e.to_string())?;
        bd_model::private_fs::write_private_atomic(&dir.join(FILE), &json).map_err(|e| e.to_string())?;
        // Shown before anything is read from the network.
        let shown =
            serde_json::json!({ "name": library.title, "email": library.email, "driveType": "documentLibrary" });
        bd_model::private_fs::write_private_atomic(&dir.join(crate::ACCOUNT_FILE), shown.to_string().as_bytes())
            .map_err(|e| e.to_string())?;
        let store = Store::open(&dir.join("state.db")).map_err(|e| e.to_string())?;
        let account = store
            .upsert_account(AccountKind::Business, None, &library.email)
            .map_err(|e| e.to_string())?;
        store
            .upsert_drive(account, &library.drive_id)
            .map_err(|e| e.to_string())?;
        Ok(())
    })();
    match made {
        Ok(()) => Ok(dir),
        Err(e) => {
            let _ = profiles::remove(&dir);
            Err(e)
        }
    }
}

/// Fetches the total remote item count (`ItemCount`, matching SharePoint Site Contents)
/// in a single O(1) SharePoint REST call so initial and full enumerations display
/// real determinate progress instead of an indeterminate marquee.
///
/// Best-effort: returns `None` for Personal OneDrive or when SharePoint REST
/// `AllSites.Read` has not been consented.
pub async fn fetch_remote_item_count(data_dir: &Path, auth: &Arc<Authenticator>) -> Option<u64> {
    if let Some(lib) = load(data_dir) {
        let scope = sharepoint_scope_for_url(&lib.web_url)?;
        let tokens = Arc::new(ScopedToken::new(auth.clone(), scope));
        // 1. Direct query when `lib.web_url` is already the SharePoint site URL (e.g. `odopen://`).
        if let Ok(client) = SharePointClient::new(tokens.clone(), &lib.web_url, &lib.list_id) {
            if let Ok(n) = client.item_count().await {
                if n > 0 {
                    return Some(n);
                }
            }
        }
        // 2. Fallback when `lib.web_url` is a drive/library URL (e.g. Windows OneDrive registry
        //    `UrlNamespace` = `https://<tenant>.sharepoint.com/sites/<site>/Shared Documents`):
        //    strip the trailing library segment and query by exact `list_id` GUID first.
        if let Some((site_url, _)) = bd_graph::sharepoint::split_drive_web_url(&lib.web_url) {
            if let Ok(client) = SharePointClient::new(tokens.clone(), &site_url, &lib.list_id) {
                if let Ok(n) = client.item_count().await {
                    if n > 0 {
                        return Some(n);
                    }
                }
            }
        }
        // 3. Final fallback: query SharePoint list by title extracted from the drive URL.
        return SharePointClient::item_count_for_drive_url(tokens, &lib.web_url)
            .await
            .ok()
            .filter(|&n| n > 0);
    }
    let web_url = std::fs::read(data_dir.join(crate::ACCOUNT_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|v| v["webUrl"].as_str().map(str::to_owned))?;
    let scope = sharepoint_scope_for_url(&web_url)?;
    let tokens = Arc::new(ScopedToken::new(auth.clone(), scope));
    SharePointClient::item_count_for_drive_url(tokens, &web_url)
        .await
        .ok()
        .filter(|&n| n > 0)
}

/// Minimum interval (seconds) between routine SharePoint REST permission full sweeps
/// when `GetChanges` is unavailable (for small libraries <= `MEDIUM_LIBRARY_ITEMS`) and
/// O(1) library-level checks.
pub const PERMS_REFRESH_INTERVAL_SECS: i64 = 1_800;
/// Minimum interval (seconds) between full item-level permission crawls on medium
/// SharePoint libraries (`MEDIUM_LIBRARY_ITEMS + 1 ..= MAX_FULL_PERMS_CRAWL_ITEMS`).
pub const MEDIUM_PERMS_REFRESH_INTERVAL_SECS: i64 = 6 * 3_600;
/// Above this item count, throttle full item-level permission crawls to every 6 hours.
const MEDIUM_LIBRARY_ITEMS: u64 = 10_000;
/// Above this item count (e.g. multi-hundred-thousand-document company libraries),
/// avoid crawling every `/items?$top=2000` page in the background: sync O(1) library-level
/// `EffectiveBasePermissions` + `ForceCheckout` and rely on incremental `GetChanges`,
/// Graph `publication` facets, and reactive 403/423 enforcement for per-item restrictions.
const MAX_FULL_PERMS_CRAWL_ITEMS: u64 = 50_000;
/// Base cooldown (seconds) after a transient SharePoint REST permission error (exponential up to 1 h).
const PERMS_FAILURE_BACKOFF_SECS: u64 = 300;
const PERMS_FAILURE_MAX_BACKOFF_SECS: u64 = 3_600;

/// Maximum number of changed SharePoint item IDs from `GetChanges` fetched individually
/// by numeric `Id` before falling back to a full paginated `perms_page` sweep.
pub const MAX_INCREMENTAL_ITEMS: usize = 200;

fn perms_backoff_map() -> &'static Mutex<HashMap<String, (u32, Instant)>> {
    static MAP: OnceLock<Mutex<HashMap<String, (u32, Instant)>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn perms_backoff_active(list_id: &str) -> bool {
    let guard = perms_backoff_map().lock().unwrap_or_else(|p| p.into_inner());
    guard
        .get(list_id)
        .is_some_and(|(_, retry_at)| Instant::now() < *retry_at)
}

fn record_perms_failure(list_id: &str) -> Duration {
    let mut guard = perms_backoff_map().lock().unwrap_or_else(|p| p.into_inner());
    let attempts = guard.get(list_id).map_or(0, |(n, _)| *n).saturating_add(1);
    let shift = attempts.saturating_sub(1).min(4);
    let secs = (PERMS_FAILURE_BACKOFF_SECS << shift).min(PERMS_FAILURE_MAX_BACKOFF_SECS);
    let wait = Duration::from_secs(secs);
    guard.insert(list_id.to_owned(), (attempts, Instant::now() + wait));
    wait
}

fn clear_perms_failure(list_id: &str) {
    perms_backoff_map()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(list_id);
}

/// Returns whether a SharePoint library of `item_count` items should run the full
/// paginated `/items?$top=2000` permission crawl (`true`) or use O(1) library-level
/// `list_meta()` sync + reactive enforcement (`false`).
pub fn should_crawl_item_permissions(item_count: u64) -> bool {
    item_count <= MAX_FULL_PERMS_CRAWL_ITEMS
}

/// Returns the routine permission refresh cadence (seconds) for a library of `item_count` items.
pub fn effective_perms_interval_secs(item_count: u64) -> i64 {
    if item_count <= MEDIUM_LIBRARY_ITEMS || !should_crawl_item_permissions(item_count) {
        PERMS_REFRESH_INTERVAL_SECS
    } else {
        MEDIUM_PERMS_REFRESH_INTERVAL_SECS
    }
}

/// Outcome of [`sync_permissions_or_schedule`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermsSyncOutcome {
    /// Fast incremental check (or no-op) completed inline; `changed` items were updated.
    Completed { changed: usize },
    /// A full paginated sweep is required and has been spawned in the background
    /// (or coalesced into an already-running background sweep for this drive).
    ScheduledFullSweep { already_running: bool },
}

#[derive(Debug, Default)]
struct DriveSweepSlot {
    incremental_in_flight: bool,
    full_sweep_in_flight: bool,
    pending_full_sweep: bool,
    waiters: Vec<Arc<tokio::sync::Notify>>,
}

/// Process-wide coordinator that deduplicates concurrent incremental checks and
/// ensures at most one background full permission sweep runs per `(data_dir, drive_id)`.
#[derive(Debug, Default)]
pub struct PermsSweepCoordinator {
    slots: Mutex<HashMap<(PathBuf, i64), DriveSweepSlot>>,
}

impl PermsSweepCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_full_sweep_running(&self, data_dir: &Path, drive_id: i64) -> bool {
        self.slots
            .lock()
            .ok()
            .and_then(|map| {
                map.get(&(data_dir.to_path_buf(), drive_id))
                    .map(|s| s.full_sweep_in_flight)
            })
            .unwrap_or(false)
    }

    fn try_begin_incremental(
        self: &Arc<Self>,
        key: &(PathBuf, i64),
        nudge: Option<&Arc<tokio::sync::Notify>>,
    ) -> Result<IncrementalGuard, PermsSyncOutcome> {
        let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.entry(key.clone()).or_default();
        if slot.full_sweep_in_flight {
            if let Some(n) = nudge {
                if !slot.waiters.iter().any(|w| Arc::ptr_eq(w, n)) {
                    slot.waiters.push(n.clone());
                }
            }
            return Err(PermsSyncOutcome::ScheduledFullSweep { already_running: true });
        }
        if slot.incremental_in_flight {
            return Err(PermsSyncOutcome::Completed { changed: 0 });
        }
        slot.incremental_in_flight = true;
        Ok(IncrementalGuard {
            coord: self.clone(),
            key: key.clone(),
        })
    }

    fn try_begin_full_sweep(
        self: &Arc<Self>,
        key: &(PathBuf, i64),
        nudge: Option<&Arc<tokio::sync::Notify>>,
    ) -> Option<FullSweepGuard> {
        let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        let slot = map.entry(key.clone()).or_default();
        if let Some(n) = nudge {
            if !slot.waiters.iter().any(|w| Arc::ptr_eq(w, n)) {
                slot.waiters.push(n.clone());
            }
        }
        if slot.full_sweep_in_flight {
            slot.pending_full_sweep = true;
            return None;
        }
        slot.full_sweep_in_flight = true;
        slot.pending_full_sweep = false;
        Some(FullSweepGuard {
            coord: self.clone(),
            key: key.clone(),
            finished: false,
        })
    }

    fn take_pending_or_finish(&self, key: &(PathBuf, i64)) -> Option<Vec<Arc<tokio::sync::Notify>>> {
        let mut map = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map.get_mut(key) {
            if slot.pending_full_sweep {
                slot.pending_full_sweep = false;
                return None;
            }
            slot.full_sweep_in_flight = false;
            let waiters = std::mem::take(&mut slot.waiters);
            if !slot.incremental_in_flight {
                map.remove(key);
            }
            return Some(waiters);
        }
        Some(Vec::new())
    }
}

struct IncrementalGuard {
    coord: Arc<PermsSweepCoordinator>,
    key: (PathBuf, i64),
}

impl Drop for IncrementalGuard {
    fn drop(&mut self) {
        let mut map = self.coord.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map.get_mut(&self.key) {
            slot.incremental_in_flight = false;
            if !slot.full_sweep_in_flight && slot.waiters.is_empty() {
                map.remove(&self.key);
            }
        }
    }
}

struct FullSweepGuard {
    coord: Arc<PermsSweepCoordinator>,
    key: (PathBuf, i64),
    finished: bool,
}

impl FullSweepGuard {
    fn mark_finished(&mut self) {
        self.finished = true;
    }
}

impl Drop for FullSweepGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut map = self.coord.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = map.get_mut(&self.key) {
            slot.full_sweep_in_flight = false;
            slot.pending_full_sweep = false;
            slot.waiters.clear();
            if !slot.incremental_in_flight {
                map.remove(&self.key);
            }
        }
    }
}

fn global_perms_coordinator() -> &'static Arc<PermsSweepCoordinator> {
    static COORD: OnceLock<Arc<PermsSweepCoordinator>> = OnceLock::new();
    COORD.get_or_init(|| Arc::new(PermsSweepCoordinator::new()))
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

enum IncrementalStep {
    Done(usize),
    NeedsFullSweep { meta: SharePointListMeta, save_token: bool },
}

async fn try_incremental_sync(
    title: &str,
    backoff_key: Option<&str>,
    client: &SharePointClient,
    store: &Store,
    drive_id: i64,
    force: bool,
) -> Result<IncrementalStep, String> {
    let item_count = store.counts(drive_id).map(|c| c.files + c.folders).unwrap_or(0);
    let refresh_interval = effective_perms_interval_secs(item_count);
    let now = unix_now();
    let state = store.drive_perms_state(drive_id).unwrap_or_default();

    if !force {
        if backoff_key.is_some_and(perms_backoff_active) {
            return Ok(IncrementalStep::Done(0));
        }
        // When no change token exists (e.g. GetChanges denied with 403), gate routine
        // full sweeps by the adaptive refresh interval unless forced.
        if state.change_token.is_none() && state.synced_at > 0 && now.saturating_sub(state.synced_at) < refresh_interval
        {
            return Ok(IncrementalStep::Done(0));
        }
    } else if let Some(key) = backoff_key {
        clear_perms_failure(key);
    }

    let meta = match client.list_meta_with_cached_user(state.current_user_id).await {
        Ok(m) => m,
        Err(bd_graph::GraphError::NotFound) => return Err("not_found".into()),
        Err(bd_graph::GraphError::Auth(e)) => {
            bd_activity::log_info(
                "sync",
                title,
                format!("SharePoint REST permission sync skipped (scope unavailable): {e}"),
            );
            return Ok(IncrementalStep::Done(0));
        }
        Err(bd_graph::GraphError::AccessDenied(msg)) => {
            bd_activity::log_info(
                "sync",
                title,
                format!("SharePoint REST list_meta access denied; falling back to Graph: {msg}"),
            );
            return Ok(IncrementalStep::Done(0));
        }
        Err(e) => {
            if let Some(key) = backoff_key {
                let wait = record_perms_failure(key);
                bd_activity::log_warn(
                    "sync",
                    title,
                    format!(
                        "SharePoint REST list_meta failed (backing off {}s): {e}",
                        wait.as_secs()
                    ),
                );
            } else {
                bd_activity::log_warn("sync", title, format!("SharePoint REST list_meta failed: {e}"));
            }
            return Err(e.to_string());
        }
    };

    let force_checkout_changed = state.synced_at > 0 && meta.force_checkout != state.force_checkout;
    let root_perms_changed = state.root_perms.is_some_and(|prev| prev != meta.root_perms);
    let Some(saved_token) = state.change_token.clone() else {
        return Ok(IncrementalStep::NeedsFullSweep { meta, save_token: true });
    };
    if force_checkout_changed || root_perms_changed {
        return Ok(IncrementalStep::NeedsFullSweep { meta, save_token: true });
    }

    match client.get_changes(&saved_token).await {
        Ok(changes) => {
            if changes.list_wide_security_change
                || changes.has_more
                || changes.changed_item_ids.len() > MAX_INCREMENTAL_ITEMS
            {
                return Ok(IncrementalStep::NeedsFullSweep { meta, save_token: true });
            }

            let next_token = changes
                .latest_token
                .or_else(|| meta.current_change_token.clone())
                .or(Some(saved_token));

            if changes.changed_item_ids.is_empty() {
                let meta_changed = next_token.as_deref() != state.change_token.as_deref()
                    || meta.current_user_id != state.current_user_id
                    || state.root_perms != Some(meta.root_perms);
                if meta_changed || now.saturating_sub(state.synced_at) >= refresh_interval {
                    let _ = store.drive_set_perms_state(
                        drive_id,
                        now,
                        meta.force_checkout,
                        next_token.as_deref(),
                        meta.current_user_id,
                        Some(meta.root_perms),
                    );
                }
                if let Some(key) = backoff_key {
                    clear_perms_failure(key);
                }
                return Ok(IncrementalStep::Done(0));
            }

            let items = match client
                .perms_for_item_ids(&changes.changed_item_ids, meta.force_checkout, meta.current_user_id)
                .await
            {
                Ok(items) => items,
                Err(bd_graph::GraphError::AccessDenied(msg)) => {
                    bd_activity::log_warn(
                        "sync",
                        title,
                        format!("SharePoint REST targeted item permissions denied; falling back: {msg}"),
                    );
                    return Ok(IncrementalStep::NeedsFullSweep {
                        meta,
                        save_token: false,
                    });
                }
                Err(e) => {
                    if let Some(key) = backoff_key {
                        let wait = record_perms_failure(key);
                        bd_activity::log_warn(
                            "sync",
                            title,
                            format!(
                                "SharePoint REST targeted item permissions failed (backing off {}s): {e}",
                                wait.as_secs()
                            ),
                        );
                    }
                    return Err(e.to_string());
                }
            };

            let changed = if items.is_empty() {
                0
            } else {
                store
                    .remote_apply_sharepoint_perms_page(drive_id, None, &items)
                    .map_err(|e| e.to_string())?
            };
            let _ = store.drive_set_perms_state(
                drive_id,
                now,
                meta.force_checkout,
                next_token.as_deref(),
                meta.current_user_id,
                Some(meta.root_perms),
            );
            if let Some(key) = backoff_key {
                clear_perms_failure(key);
            }
            if changed > 0 {
                bd_activity::log_info(
                    "sync",
                    title,
                    format!("Updated SharePoint permissions on {changed} item(s) incrementally"),
                );
            }
            Ok(IncrementalStep::Done(changed))
        }
        Err(bd_graph::GraphError::ChangeTokenExpired) => {
            bd_activity::log_info(
                "sync",
                title,
                "SharePoint change token expired; falling back to full permission sweep",
            );
            Ok(IncrementalStep::NeedsFullSweep { meta, save_token: true })
        }
        Err(bd_graph::GraphError::AccessDenied(msg)) => {
            bd_activity::log_info(
                "sync",
                title,
                format!("SharePoint GetChanges access denied; falling back to cooldown-gated full sweeps: {msg}"),
            );
            let _ = store.drive_set_perms_state(
                drive_id,
                state.synced_at,
                meta.force_checkout,
                None,
                meta.current_user_id,
                Some(meta.root_perms),
            );
            if force || state.synced_at == 0 || now.saturating_sub(state.synced_at) >= refresh_interval {
                Ok(IncrementalStep::NeedsFullSweep {
                    meta,
                    save_token: false,
                })
            } else {
                if let Some(key) = backoff_key {
                    clear_perms_failure(key);
                }
                Ok(IncrementalStep::Done(0))
            }
        }
        Err(e) => {
            if let Some(key) = backoff_key {
                let wait = record_perms_failure(key);
                bd_activity::log_warn(
                    "sync",
                    title,
                    format!("SharePoint GetChanges failed (backing off {}s): {e}", wait.as_secs()),
                );
            } else {
                bd_activity::log_warn("sync", title, format!("SharePoint GetChanges failed: {e}"));
            }
            Err(e.to_string())
        }
    }
}

trait PermsStore {
    fn with_store<R>(&self, f: impl FnOnce(&Store) -> R) -> R;
}

impl PermsStore for Store {
    fn with_store<R>(&self, f: impl FnOnce(&Store) -> R) -> R {
        f(self)
    }
}

impl PermsStore for Mutex<Store> {
    fn with_store<R>(&self, f: impl FnOnce(&Store) -> R) -> R {
        let guard = self.lock().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }
}

async fn run_full_perms_sweep<S: PermsStore>(
    title: &str,
    backoff_key: Option<&str>,
    client: &SharePointClient,
    store: &S,
    drive_id: i64,
    meta: &SharePointListMeta,
    save_token: bool,
) -> Result<usize, String> {
    let now = unix_now();
    let (last_synced, item_count) = store.with_store(|s| {
        (
            s.drive_perms_synced_at(drive_id).unwrap_or(0),
            s.counts(drive_id).map(|c| c.files + c.folders).unwrap_or(0),
        )
    });

    if !should_crawl_item_permissions(item_count) {
        let mut total_changed = store
            .with_store(|s| s.remote_apply_sharepoint_perms_page(drive_id, Some(meta.root_perms), &HashMap::new()))
            .map_err(|e| e.to_string())?;
        if last_synced == 0 || total_changed > 0 {
            total_changed += store
                .with_store(|s| s.remote_apply_drive_default_perms(drive_id, meta.root_perms))
                .map_err(|e| e.to_string())?;
        }
        let token_to_save = if save_token {
            meta.current_change_token.as_deref()
        } else {
            None
        };
        store.with_store(|s| {
            let _ = s.drive_set_perms_state(
                drive_id,
                now,
                meta.force_checkout,
                token_to_save,
                meta.current_user_id,
                Some(meta.root_perms),
            );
        });
        if let Some(key) = backoff_key {
            clear_perms_failure(key);
        }
        if last_synced == 0 || total_changed > 0 {
            bd_activity::log_info(
                "sync",
                title,
                format!(
                    "Applied library-level SharePoint permissions for large library ({item_count} items, {total_changed} updated{})",
                    if meta.force_checkout { ", Require Check-Out" } else { "" }
                ),
            );
        }
        return Ok(total_changed);
    }
    if last_synced == 0 {
        store.with_store(|s| {
            let _ = s.backfill_unique_ids(drive_id);
        });
    }

    const MAX_PERMS_PAGES: usize = 5_000;
    let mut total_changed = 0usize;
    let mut next_link: Option<String> = None;
    let mut seen_links = std::collections::HashSet::new();
    let mut first_page = true;
    let mut first_page_denied = false;
    let mut transient_err: Option<String> = None;

    for _ in 0..MAX_PERMS_PAGES {
        match client
            .perms_page(next_link.as_deref(), meta.force_checkout, meta.current_user_id)
            .await
        {
            Ok(page) => {
                let root_perms = first_page.then_some(meta.root_perms);
                first_page = false;
                let changed = store
                    .with_store(|s| s.remote_apply_sharepoint_perms_page(drive_id, root_perms, &page.items))
                    .map_err(|e| e.to_string())?;
                total_changed += changed;
                match page.next_link {
                    Some(next) if seen_links.insert(next.clone()) => next_link = Some(next),
                    Some(_) => {
                        bd_activity::log_warn(
                            "sync",
                            title,
                            "SharePoint REST pagination returned duplicate nextLink; stopping page walk",
                        );
                        break;
                    }
                    None => break,
                }
            }
            Err(bd_graph::GraphError::AccessDenied(msg)) if first_page => {
                bd_activity::log_warn(
                    "sync",
                    title,
                    format!(
                        "SharePoint REST item permissions access denied; applying library-level permissions: {msg}"
                    ),
                );
                first_page_denied = true;
                break;
            }
            Err(e) => {
                if let Some(key) = backoff_key {
                    let wait = record_perms_failure(key);
                    bd_activity::log_warn(
                        "sync",
                        title,
                        format!(
                            "SharePoint REST item permissions enumeration failed (backing off {}s): {e}",
                            wait.as_secs()
                        ),
                    );
                } else {
                    bd_activity::log_warn(
                        "sync",
                        title,
                        format!("SharePoint REST item permissions enumeration failed (will retry on next sync): {e}"),
                    );
                }
                transient_err = Some(e.to_string());
                break;
            }
        }
    }

    if let Some(err) = transient_err {
        return Err(err);
    }

    if first_page_denied {
        total_changed += store
            .with_store(|s| s.remote_apply_drive_default_perms(drive_id, meta.root_perms))
            .map_err(|e| e.to_string())?;
    }

    let token_to_save = if save_token && !first_page_denied {
        meta.current_change_token.as_deref()
    } else {
        None
    };
    store.with_store(|s| {
        let _ = s.drive_set_perms_state(
            drive_id,
            now,
            meta.force_checkout,
            token_to_save,
            meta.current_user_id,
            Some(meta.root_perms),
        );
    });
    if let Some(key) = backoff_key {
        clear_perms_failure(key);
    }
    if total_changed > 0 {
        bd_activity::log_info(
            "sync",
            title,
            format!(
                "Updated SharePoint permissions on {total_changed} item(s){}",
                if meta.force_checkout {
                    " (Require Check-Out)"
                } else {
                    ""
                }
            ),
        );
    }
    Ok(total_changed)
}

async fn sync_permissions_with_client_inner(
    title: &str,
    backoff_key: Option<&str>,
    client: &SharePointClient,
    store: &Store,
    drive_id: i64,
    force: bool,
) -> Result<usize, String> {
    match try_incremental_sync(title, backoff_key, client, store, drive_id, force).await? {
        IncrementalStep::Done(changed) => Ok(changed),
        IncrementalStep::NeedsFullSweep { meta, save_token } => {
            run_full_perms_sweep(title, backoff_key, client, store, drive_id, &meta, save_token).await
        }
    }
}

/// Executes incremental SharePoint permission sync (or an inline fallback full sweep)
/// against an explicit [`SharePointClient`].
pub async fn sync_permissions_with_client(
    title: &str,
    client: &SharePointClient,
    store: &Store,
    drive_id: i64,
    force: bool,
) -> Result<usize, String> {
    sync_permissions_with_client_inner(title, None, client, store, drive_id, force).await
}

impl PermsSweepCoordinator {
    /// Runs a fast incremental SharePoint `GetChanges` permission check inline, or offloads
    /// any required fallback full sweep to a single coalesced background task per drive.
    ///
    /// Concurrent calls for the same `(data_dir, drive_id)` are deduplicated so neither
    /// `bd-mount` nor `Bridge::refresh` ever spawns overlapping full permission sweeps.
    #[allow(clippy::too_many_arguments)]
    pub async fn sync_or_schedule_with_client(
        self: &Arc<Self>,
        data_dir: &Path,
        title: &str,
        client: SharePointClient,
        store: &Store,
        drive_id: i64,
        force: bool,
        nudge: Option<Arc<tokio::sync::Notify>>,
    ) -> Result<PermsSyncOutcome, String> {
        self.sync_or_schedule_with_client_inner(data_dir, title, None, client, store, drive_id, force, nudge)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn sync_or_schedule_with_client_inner(
        self: &Arc<Self>,
        data_dir: &Path,
        title: &str,
        backoff_key: Option<String>,
        client: SharePointClient,
        store: &Store,
        drive_id: i64,
        force: bool,
        nudge: Option<Arc<tokio::sync::Notify>>,
    ) -> Result<PermsSyncOutcome, String> {
        let key = (data_dir.to_path_buf(), drive_id);
        let _inc_guard = match self.try_begin_incremental(&key, nudge.as_ref()) {
            Ok(guard) => guard,
            Err(outcome) => return Ok(outcome),
        };

        match try_incremental_sync(title, backoff_key.as_deref(), &client, store, drive_id, force).await? {
            IncrementalStep::Done(changed) => Ok(PermsSyncOutcome::Completed { changed }),
            IncrementalStep::NeedsFullSweep { meta, save_token } => {
                let Some(sweep_guard) = self.try_begin_full_sweep(&key, nudge.as_ref()) else {
                    return Ok(PermsSyncOutcome::ScheduledFullSweep { already_running: true });
                };
                drop(_inc_guard);

                let coord_bg = self.clone();
                let key_bg = key;
                let db_path = data_dir.join("state.db");
                let title_bg = title.to_owned();
                let backoff_bg = backoff_key;
                tokio::spawn(async move {
                    let mut sweep_guard = sweep_guard;
                    let Ok(bg_store) = Store::open(&db_path) else {
                        bd_activity::log_warn(
                            "sync",
                            &title_bg,
                            "Could not open state.db for background SharePoint permission sweep",
                        );
                        return;
                    };
                    let bg_store = Mutex::new(bg_store);
                    let mut current_meta = meta;
                    let mut current_save_token = save_token;
                    let mut any_changed = false;
                    loop {
                        match run_full_perms_sweep(
                            &title_bg,
                            backoff_bg.as_deref(),
                            &client,
                            &bg_store,
                            drive_id,
                            &current_meta,
                            current_save_token,
                        )
                        .await
                        {
                            Ok(changed) => {
                                if changed > 0 {
                                    any_changed = true;
                                }
                            }
                            Err(e) => {
                                bd_activity::log_warn(
                                    "sync",
                                    &title_bg,
                                    format!("Background SharePoint permission sweep failed: {e}"),
                                );
                            }
                        }
                        bg_store.with_store(Store::shrink_memory);
                        match coord_bg.take_pending_or_finish(&key_bg) {
                            None => {
                                // Another sweep was requested while this one ran: refresh meta once and rerun.
                                let cached_uid = bg_store.with_store(|s| {
                                    s.drive_perms_state(drive_id).ok().and_then(|st| st.current_user_id)
                                });
                                match client.list_meta_with_cached_user(cached_uid).await {
                                    Ok(next_meta) => {
                                        current_meta = next_meta;
                                        current_save_token = save_token;
                                    }
                                    Err(_) => {
                                        if let Some(waiters) = coord_bg.take_pending_or_finish(&key_bg) {
                                            sweep_guard.mark_finished();
                                            if any_changed {
                                                for w in waiters {
                                                    w.notify_one();
                                                }
                                            }
                                        }
                                        break;
                                    }
                                }
                            }
                            Some(waiters) => {
                                sweep_guard.mark_finished();
                                if any_changed {
                                    for w in waiters {
                                        w.notify_one();
                                    }
                                }
                                break;
                            }
                        }
                    }
                });
                Ok(PermsSyncOutcome::ScheduledFullSweep { already_running: false })
            }
        }
    }
}

/// Synchronizes per-folder and per-file SharePoint `EffectiveBasePermissions`,
/// `ForceCheckout`, and checkout lock state into `store` via SharePoint REST
/// (`https://<host>/AllSites.Read`).
///
/// - No-op for non-SharePoint drives (OneDrive Personal / own OneDrive for Business).
/// - Uses incremental SharePoint `GetChanges` when a change token is persisted.
/// - For libraries up to 50,000 items, streams pages of 2,000 items directly into SQLite
///   on fallback full sweeps so peak RAM stays O(single page).
/// - For very large libraries (>50,000 items), applies O(1) library-level `list_meta()`
///   permissions + `ForceCheckout` without paginating hundreds of thousands of items.
/// - Applies exponential failure backoff (5 min → 60 min) on transient errors.
/// - Gracefully returns `Ok(0)` if the tenant has not consented to SharePoint REST
///   `AllSites.Read`, allowing BetterDrive to fall back cleanly to Graph `publication`
///   facets and reactive 403/423 handling.
pub async fn sync_permissions(
    data_dir: &Path,
    auth: &Arc<Authenticator>,
    store: &Store,
    drive_id: i64,
    force: bool,
) -> Result<usize, String> {
    let Some(lib) = load(data_dir) else {
        return Ok(0);
    };
    let Some(scope) = sharepoint_scope_for_url(&lib.web_url) else {
        return Ok(0);
    };
    let tokens = Arc::new(ScopedToken::new(auth.clone(), scope));
    let client = SharePointClient::new(tokens.clone(), &lib.web_url, &lib.list_id).map_err(|e| e.to_string())?;
    match sync_permissions_with_client_inner(&lib.title, Some(&lib.list_id), &client, store, drive_id, force).await {
        Err(e) if e == "not_found" => {
            if let Some((site_url, _)) = bd_graph::sharepoint::split_drive_web_url(&lib.web_url) {
                let fallback = SharePointClient::new(tokens, &site_url, &lib.list_id).map_err(|err| err.to_string())?;
                return sync_permissions_with_client_inner(
                    &lib.title,
                    Some(&lib.list_id),
                    &fallback,
                    store,
                    drive_id,
                    force,
                )
                .await;
            }
            Err(e)
        }
        other => other,
    }
}

/// Non-blocking SharePoint permission sync used by `bd-mount` and `Bridge::refresh`.
///
/// Runs fast incremental `GetChanges` checks inline and offloads any fallback full
/// library sweep to a single coalesced background task per drive.
pub async fn sync_permissions_or_schedule(
    data_dir: &Path,
    auth: &Arc<Authenticator>,
    store: &Store,
    drive_id: i64,
    force: bool,
    nudge: Option<Arc<tokio::sync::Notify>>,
) -> Result<PermsSyncOutcome, String> {
    let Some(lib) = load(data_dir) else {
        return Ok(PermsSyncOutcome::Completed { changed: 0 });
    };
    let Some(scope) = sharepoint_scope_for_url(&lib.web_url) else {
        return Ok(PermsSyncOutcome::Completed { changed: 0 });
    };
    let tokens = Arc::new(ScopedToken::new(auth.clone(), scope));
    let client = SharePointClient::new(tokens.clone(), &lib.web_url, &lib.list_id).map_err(|e| e.to_string())?;
    match global_perms_coordinator()
        .sync_or_schedule_with_client_inner(
            data_dir,
            &lib.title,
            Some(lib.list_id.clone()),
            client,
            store,
            drive_id,
            force,
            nudge.clone(),
        )
        .await
    {
        Err(e) if e == "not_found" => {
            if let Some((site_url, _)) = bd_graph::sharepoint::split_drive_web_url(&lib.web_url) {
                let fallback = SharePointClient::new(tokens, &site_url, &lib.list_id).map_err(|err| err.to_string())?;
                return global_perms_coordinator()
                    .sync_or_schedule_with_client_inner(
                        data_dir,
                        &lib.title,
                        Some(lib.list_id),
                        fallback,
                        store,
                        drive_id,
                        force,
                        nudge,
                    )
                    .await;
            }
            Err(e)
        }
        other => other,
    }
}

/// Leaves a link for the copy of the app that runs (or is about to).
pub fn leave(root: &Path, link: &str) {
    let _ = bd_model::private_fs::create_private_dir_all(root);
    let _ = bd_model::private_fs::write_private_atomic(&root.join(PENDING_FILE), link.trim().as_bytes());
}

/// The link left by [`leave`], once.
pub fn take(root: &Path) -> Option<String> {
    let path = root.join(PENDING_FILE);
    let link = std::fs::read_to_string(&path).ok()?;
    let _ = std::fs::remove_file(&path);
    Some(link).filter(|link| !link.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "odopen://sync/?userEmail=Sam%40contoso.com&siteId=%7B11111111-2222-3333-4444-555555555555%7D&webId=%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D&webTitle=Team%20Space&webTemplate=64&webUrl=https%3A%2F%2Fcontoso.sharepoint.com%2Fsites%2Fteam&onPrem=0&libraryType=3&listId=%7B99999999-8888-7777-6666-555555555555%7D&listTitle=Documents&scope=OPENLIST&version=1";

    #[test]
    fn a_sync_link_names_the_library() {
        let link = parse(LINK).unwrap();
        assert_eq!(link.host, "contoso.sharepoint.com");
        assert_eq!(link.web_url, "https://contoso.sharepoint.com/sites/team");
        assert_eq!(link.site_id, "11111111-2222-3333-4444-555555555555");
        assert_eq!(link.web_id, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee");
        assert_eq!(link.list_id, "99999999-8888-7777-6666-555555555555");
        assert_eq!(link.title(), "Team Space - Documents");
        assert_eq!(link.email, "sam@contoso.com");
    }

    #[test]
    fn anything_else_is_not_a_library() {
        assert!(parse("https://contoso.sharepoint.com/sites/team").is_none());
        assert!(parse("odopen://sync/?webUrl=https%3A%2F%2Fcontoso.sharepoint.com").is_none());
        // An id that could slip something else into a request is refused.
        assert!(parse(&LINK.replace("11111111-2222-3333-4444-555555555555", "x/../../me")).is_none());
        assert!(parse(&LINK.replace("https%3A", "http%3A")).is_none());
    }

    #[test]
    fn accepts_legitimate_sharepoint_clouds_and_rejects_untrusted_hosts() {
        let with_web_url = |web_url: &str| {
            let encoded = url::form_urlencoded::byte_serialize(web_url.as_bytes()).collect::<String>();
            format!(
                "odopen://sync/?userEmail=Sam%40contoso.com&siteId=%7B11111111-2222-3333-4444-555555555555%7D&webId=%7Baaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee%7D&listId=%7B99999999-8888-7777-6666-555555555555%7D&webTitle=Team&listTitle=Documents&webUrl={encoded}"
            )
        };

        // Legitimate Microsoft 365 and sovereign SharePoint cloud hosts.
        for valid in [
            "https://contoso.sharepoint.com/sites/team",
            "https://CONTOSO-my.SHAREPOINT.COM:443/personal/sam",
            "https://tenant.sharepoint.us/sites/gov",
            "https://tenant.sharepoint.cn/sites/cn",
            "https://tenant.sharepoint.de/sites/de",
            "https://tenant.sharepoint-df.com/sites/df",
            "https://tenant.sharepoint-mil.us/sites/dod",
            "https://tenant.sharepoint.microsoftonline.us/sites/us",
        ] {
            assert!(
                parse(&with_web_url(valid)).is_some(),
                "expected valid SharePoint URL: {valid}"
            );
        }

        // Untrusted domains, suffix tricks, bare hosts, IP literals, non-default ports, and userinfo.
        for invalid in [
            "https://untrusted.example/sites/team",
            "https://evilsharepoint.com/sites/team",
            "https://attacker-sharepoint.com/sites/team",
            "https://contoso.sharepoint.com.evil.com/sites/team",
            "https://sharepoint.com/sites/team",
            "https://sharepoint.us/sites/team",
            "https://sharepoint.cn/sites/team",
            "https://sharepoint.de/sites/team",
            "https://sharepoint-df.com/sites/team",
            "https://.sharepoint.com/sites/team",
            "https://a..sharepoint.com/sites/team",
            "https://-bad.sharepoint.com/sites/team",
            "https://127.0.0.1/sites/team",
            "https://[::1]/sites/team",
            "https://user@contoso.sharepoint.com/sites/team",
            "https://user:pass@contoso.sharepoint.com/sites/team",
            "https://:pass@contoso.sharepoint.com/sites/team",
            "https://contoso.sharepoint.com:8443/sites/team",
        ] {
            assert!(
                parse(&with_web_url(invalid)).is_none(),
                "expected rejected URL: {invalid}"
            );
        }
    }

    #[test]
    fn a_library_gets_its_own_data_folder() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        std::fs::write(root.join("token.json"), b"{}").unwrap();
        let library = Library {
            drive_id: "b!drive".into(),
            list_id: "99999999-8888-7777-6666-555555555555".into(),
            title: "Team Space - Documents".into(),
            web_url: "https://contoso.sharepoint.com/sites/team".into(),
            email: "sam@contoso.com".into(),
            account_profile: None,
        };
        let dir = create(root, root, &library).unwrap();
        assert_eq!(dir, root.join("accounts").join("2"));
        let mut expected = library.clone();
        expected.account_profile = Some(1);
        assert_eq!(load(&dir), Some(expected));
        assert_eq!(token_path(&dir), root.join("token.json"));
        assert!(!dir.join("token.json").exists(), "library shares parent token.json");
        assert!(needs_sharepoint_scopes(&dir));
        assert!(needs_sharepoint_scopes(root));
        let other = profiles::add(root).unwrap();
        assert!(!needs_sharepoint_scopes(&other));
        assert!(load(root).is_none());
        assert_eq!(find(root, &library.list_id), Some(dir.clone()));
        let store = Store::open(&dir.join("state.db")).unwrap();
        assert_eq!(store.list_drives().unwrap().len(), 1);

        leave(root, LINK);
        assert_eq!(take(root).as_deref(), Some(LINK));
        assert!(take(root).is_none());
    }

    fn setup_sharepoint_store(db_path: &Path) -> (Store, i64) {
        let mut store = Store::open(db_path).unwrap();
        let acc = store
            .upsert_account(AccountKind::Business, None, "sam@contoso.com")
            .unwrap();
        let drive_id = store.upsert_drive(acc, "b!sp-drive").unwrap();
        let mk = |id: &str, parent: Option<&str>, name: &str, is_folder: bool, etag: Option<&str>| {
            bd_model::RemoteChange::Upsert(bd_model::RemoteItem {
                id: id.into(),
                parent_id: parent.map(str::to_owned),
                name: name.into(),
                is_folder,
                size: if is_folder { 0 } else { 100 },
                etag: etag.map(str::to_owned),
                ctag: Some("c1".into()),
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: None,
                remote_drive_id: None,
                remote_item_id: None,
            })
        };
        store
            .apply_delta_page(
                drive_id,
                &[
                    mk("root", None, "root", true, None),
                    mk(
                        "folder_a",
                        Some("root"),
                        "Policies",
                        true,
                        Some("\"{11111111-1111-1111-1111-111111111111},1\""),
                    ),
                    mk(
                        "file_b",
                        Some("folder_a"),
                        "Spec.docx",
                        false,
                        Some("\"{22222222-2222-2222-2222-222222222222},1\""),
                    ),
                ],
                None,
                Some("delta-1"),
            )
            .unwrap();
        (store, drive_id)
    }

    async fn read_http_request(sock: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 8192];
        let n = sock.read(&mut buf).await.unwrap_or(0);
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    async fn write_http_json(sock: &mut tokio::net::TcpStream, status: &str, body: &str) {
        use tokio::io::AsyncWriteExt;
        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = sock.write_all(resp.as_bytes()).await;
    }

    #[tokio::test]
    async fn idle_poll_issues_get_changes_advances_token_and_runs_zero_perms_pages() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let (store, drive_id) = setup_sharepoint_store(&dir.path().join("state.db"));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/sites/Team");
        let list_guid = "99999999-8888-7777-6666-555555555555";

        let phase = Arc::new(AtomicUsize::new(0));
        let perms_page_hits = Arc::new(AtomicUsize::new(0));
        let currentuser_hits = Arc::new(AtomicUsize::new(0));
        let get_changes_hits = Arc::new(AtomicUsize::new(0));

        let phase_srv = phase.clone();
        let pp_srv = perms_page_hits.clone();
        let cu_srv = currentuser_hits.clone();
        let gc_srv = get_changes_hits.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let req = read_http_request(&mut sock).await;
                let first_line = req.lines().next().unwrap_or("");
                let p = phase_srv.load(Ordering::SeqCst);
                if first_line.contains("currentuser") {
                    cu_srv.fetch_add(1, Ordering::SeqCst);
                    write_http_json(&mut sock, "200 OK", r#"{"Id": 7}"#).await;
                } else if first_line.contains("ForceCheckout") {
                    let tok = if p == 0 { "tok-initial" } else { "tok-idle-advanced" };
                    let body = serde_json::json!({
                        "ForceCheckout": false,
                        "EffectiveBasePermissions": {"High": "0", "Low": "15"},
                        "CurrentChangeToken": {"StringValue": tok}
                    })
                    .to_string();
                    write_http_json(&mut sock, "200 OK", &body).await;
                } else if first_line.contains("GetChanges") {
                    gc_srv.fetch_add(1, Ordering::SeqCst);
                    write_http_json(&mut sock, "200 OK", r#"{"value": []}"#).await;
                } else if first_line.contains("/items?") {
                    pp_srv.fetch_add(1, Ordering::SeqCst);
                    let body = serde_json::json!({
                        "value": [
                            {
                                "Id": 1,
                                "UniqueId": "11111111-1111-1111-1111-111111111111",
                                "FSObjType": 1,
                                "EffectiveBasePermissions": {"High": "0", "Low": "15"},
                                "CheckoutUserId": null
                            },
                            {
                                "Id": 2,
                                "UniqueId": "22222222-2222-2222-2222-222222222222",
                                "FSObjType": 0,
                                "EffectiveBasePermissions": {"High": "0", "Low": "15"},
                                "CheckoutUserId": null
                            }
                        ]
                    })
                    .to_string();
                    write_http_json(&mut sock, "200 OK", &body).await;
                } else {
                    write_http_json(&mut sock, "404 Not Found", "{}").await;
                }
            }
        });

        let client =
            SharePointClient::new_for_test(Arc::new(bd_auth::StaticToken("tok".into())), &base, list_guid).unwrap();

        // Initial sync: no saved token -> runs full sweep once, caches current_user_id and tok-initial.
        let changed = sync_permissions_with_client("Team - Docs", &client, &store, drive_id, false)
            .await
            .unwrap();
        assert_eq!(changed, 0);
        assert_eq!(perms_page_hits.load(Ordering::SeqCst), 1);
        assert_eq!(currentuser_hits.load(Ordering::SeqCst), 1);
        assert_eq!(get_changes_hits.load(Ordering::SeqCst), 0);
        let state = store.drive_perms_state(drive_id).unwrap();
        assert_eq!(state.change_token.as_deref(), Some("tok-initial"));
        assert_eq!(state.current_user_id, Some(7));

        // Idle poll after initial sync: issues GetChanges, sees 0 events, advances token,
        // skips currentuser, and performs 0 perms_page requests.
        phase.store(1, Ordering::SeqCst);
        let seq_before = store.change_anchor(drive_id).unwrap();
        let changed2 = sync_permissions_with_client("Team - Docs", &client, &store, drive_id, false)
            .await
            .unwrap();
        assert_eq!(changed2, 0);
        assert_eq!(
            perms_page_hits.load(Ordering::SeqCst),
            1,
            "must perform 0 additional perms_page requests"
        );
        assert_eq!(
            currentuser_hits.load(Ordering::SeqCst),
            1,
            "must reuse cached current_user_id"
        );
        assert_eq!(get_changes_hits.load(Ordering::SeqCst), 1);
        assert_eq!(store.change_anchor(drive_id).unwrap(), seq_before);
        assert_eq!(
            store.drive_perms_state(drive_id).unwrap().change_token.as_deref(),
            Some("tok-idle-advanced")
        );

        server.abort();
    }

    #[tokio::test]
    async fn single_item_change_fetches_only_that_item_by_id_and_updates_sqlite() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let (store, drive_id) = setup_sharepoint_store(&dir.path().join("state.db"));
        store
            .drive_set_perms_state(
                drive_id,
                unix_now(),
                false,
                Some("tok-1"),
                Some(7),
                Some(bd_model::ItemPermissions::FULL),
            )
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/sites/Team");
        let list_guid = "99999999-8888-7777-6666-555555555555";

        let perms_page_hits = Arc::new(AtomicUsize::new(0));
        let item_42_hits = Arc::new(AtomicUsize::new(0));
        let pp_srv = perms_page_hits.clone();
        let i42_srv = item_42_hits.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let req = read_http_request(&mut sock).await;
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains("ForceCheckout") {
                    let body = serde_json::json!({
                        "ForceCheckout": false,
                        "EffectiveBasePermissions": {"High": "0", "Low": "15"},
                        "CurrentChangeToken": {"StringValue": "tok-2"}
                    })
                    .to_string();
                    write_http_json(&mut sock, "200 OK", &body).await;
                } else if first_line.contains("GetChanges") {
                    let body = serde_json::json!({
                        "value": [
                            {
                                "odata.type": "SP.ChangeItem",
                                "ChangeToken": {"StringValue": "tok-2"},
                                "ChangeType": 11,
                                "ItemId": 42
                            }
                        ]
                    })
                    .to_string();
                    write_http_json(&mut sock, "200 OK", &body).await;
                } else if first_line.contains("/items(42)") {
                    i42_srv.fetch_add(1, Ordering::SeqCst);
                    let body = serde_json::json!({
                        "Id": 42,
                        "UniqueId": "11111111-1111-1111-1111-111111111111",
                        "FSObjType": 1,
                        "EffectiveBasePermissions": {"High": "0", "Low": "1"},
                        "CheckoutUserId": null
                    })
                    .to_string();
                    write_http_json(&mut sock, "200 OK", &body).await;
                } else if first_line.contains("/items?") {
                    pp_srv.fetch_add(1, Ordering::SeqCst);
                    write_http_json(&mut sock, "200 OK", r#"{"value": []}"#).await;
                } else {
                    write_http_json(&mut sock, "404 Not Found", "{}").await;
                }
            }
        });

        let client =
            SharePointClient::new_for_test(Arc::new(bd_auth::StaticToken("tok".into())), &base, list_guid).unwrap();

        let seq_before = store.change_anchor(drive_id).unwrap();
        let changed = sync_permissions_with_client("Team - Docs", &client, &store, drive_id, false)
            .await
            .unwrap();
        assert_eq!(changed, 1);
        assert_eq!(item_42_hits.load(Ordering::SeqCst), 1);
        assert_eq!(perms_page_hits.load(Ordering::SeqCst), 0);
        assert_eq!(store.change_anchor(drive_id).unwrap(), seq_before + 1);

        let folder = store.remote_get(drive_id, "folder_a").unwrap().unwrap();
        assert_eq!(folder.perms, bd_model::ItemPermissions::READ_ONLY);
        assert!(folder.read_only);
        assert_eq!(
            store.drive_perms_state(drive_id).unwrap().change_token.as_deref(),
            Some("tok-2")
        );

        server.abort();
    }

    #[tokio::test]
    async fn expired_token_and_list_wide_security_event_trigger_full_sweep_and_save_new_token() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let (store, drive_id) = setup_sharepoint_store(&dir.path().join("state.db"));
        store
            .drive_set_perms_state(
                drive_id,
                unix_now(),
                false,
                Some("tok-expired"),
                Some(7),
                Some(bd_model::ItemPermissions::FULL),
            )
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/sites/Team");
        let list_guid = "99999999-8888-7777-6666-555555555555";

        let mode = Arc::new(AtomicUsize::new(0)); // 0 = expired token, 1 = list-wide role change
        let full_pages = Arc::new(AtomicUsize::new(0));
        let mode_srv = mode.clone();
        let fp_srv = full_pages.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let req = read_http_request(&mut sock).await;
                let first_line = req.lines().next().unwrap_or("");
                let m = mode_srv.load(Ordering::SeqCst);
                if first_line.contains("ForceCheckout") {
                    let tok = if m == 0 { "tok-fresh-1" } else { "tok-fresh-2" };
                    let body = serde_json::json!({
                        "ForceCheckout": false,
                        "EffectiveBasePermissions": {"High": "0", "Low": "15"},
                        "CurrentChangeToken": {"StringValue": tok}
                    })
                    .to_string();
                    write_http_json(&mut sock, "200 OK", &body).await;
                } else if first_line.contains("GetChanges") {
                    if m == 0 {
                        write_http_json(
                            &mut sock,
                            "400 Bad Request",
                            r#"{"odata.error":{"message":{"value":"Invalid ChangeToken"}}}"#,
                        )
                        .await;
                    } else {
                        let body = serde_json::json!({
                            "value": [
                                {
                                    "odata.type": "SP.ChangeList",
                                    "ChangeToken": {"StringValue": "tok-role-ev"},
                                    "ChangeType": 10
                                }
                            ]
                        })
                        .to_string();
                        write_http_json(&mut sock, "200 OK", &body).await;
                    }
                } else if first_line.contains("/items?") {
                    fp_srv.fetch_add(1, Ordering::SeqCst);
                    let low = if m == 0 { "1" } else { "15" };
                    let body = serde_json::json!({
                        "value": [
                            {
                                "Id": 2,
                                "UniqueId": "22222222-2222-2222-2222-222222222222",
                                "FSObjType": 0,
                                "EffectiveBasePermissions": {"High": "0", "Low": low},
                                "CheckoutUserId": null
                            }
                        ]
                    })
                    .to_string();
                    write_http_json(&mut sock, "200 OK", &body).await;
                } else {
                    write_http_json(&mut sock, "404 Not Found", "{}").await;
                }
            }
        });

        let client =
            SharePointClient::new_for_test(Arc::new(bd_auth::StaticToken("tok".into())), &base, list_guid).unwrap();

        // Case 1: Expired change token triggers full sweep and saves tok-fresh-1.
        let changed = sync_permissions_with_client("Team - Docs", &client, &store, drive_id, false)
            .await
            .unwrap();
        assert_eq!(changed, 1);
        assert_eq!(full_pages.load(Ordering::SeqCst), 1);
        assert_eq!(
            store.drive_perms_state(drive_id).unwrap().change_token.as_deref(),
            Some("tok-fresh-1")
        );
        assert!(store.remote_get(drive_id, "file_b").unwrap().unwrap().read_only);

        // Case 2: List-wide role change triggers full sweep and saves tok-fresh-2.
        mode.store(1, Ordering::SeqCst);
        let changed2 = sync_permissions_with_client("Team - Docs", &client, &store, drive_id, false)
            .await
            .unwrap();
        assert_eq!(changed2, 1);
        assert_eq!(full_pages.load(Ordering::SeqCst), 2);
        assert_eq!(
            store.drive_perms_state(drive_id).unwrap().change_token.as_deref(),
            Some("tok-fresh-2")
        );
        assert!(!store.remote_get(drive_id, "file_b").unwrap().unwrap().read_only);

        server.abort();
    }

    #[tokio::test]
    async fn coalesced_background_full_sweeps_never_overlap_for_same_drive() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let (store, drive_id) = setup_sharepoint_store(&dir.path().join("state.db"));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/sites/Team");
        let list_guid = "99999999-8888-7777-6666-555555555555";

        let sweep_started = Arc::new(tokio::sync::Notify::new());
        let sweep_release = Arc::new(tokio::sync::Notify::new());
        let active_sweeps = Arc::new(AtomicUsize::new(0));
        let max_concurrent_sweeps = Arc::new(AtomicUsize::new(0));
        let total_sweeps = Arc::new(AtomicUsize::new(0));

        let started_srv = sweep_started.clone();
        let release_srv = sweep_release.clone();
        let active_srv = active_sweeps.clone();
        let max_srv = max_concurrent_sweeps.clone();
        let total_srv = total_sweeps.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let started = started_srv.clone();
                let release = release_srv.clone();
                let active = active_srv.clone();
                let max_c = max_srv.clone();
                let total = total_srv.clone();
                tokio::spawn(async move {
                    let req = read_http_request(&mut sock).await;
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.contains("currentuser") {
                        write_http_json(&mut sock, "200 OK", r#"{"Id": 7}"#).await;
                    } else if first_line.contains("ForceCheckout") {
                        let body = serde_json::json!({
                            "ForceCheckout": false,
                            "EffectiveBasePermissions": {"High": "0", "Low": "15"},
                            "CurrentChangeToken": {"StringValue": "tok-bg-1"}
                        })
                        .to_string();
                        write_http_json(&mut sock, "200 OK", &body).await;
                    } else if first_line.contains("/items?") {
                        let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_c.fetch_max(cur, Ordering::SeqCst);
                        let n = total.fetch_add(1, Ordering::SeqCst);
                        if n == 0 {
                            started.notify_one();
                            release.notified().await;
                        }
                        let body = serde_json::json!({
                            "value": [
                                {
                                    "Id": 1,
                                    "UniqueId": "11111111-1111-1111-1111-111111111111",
                                    "FSObjType": 1,
                                    "EffectiveBasePermissions": {"High": "0", "Low": "1"},
                                    "CheckoutUserId": null
                                }
                            ]
                        })
                        .to_string();
                        write_http_json(&mut sock, "200 OK", &body).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                    } else {
                        write_http_json(&mut sock, "404 Not Found", "{}").await;
                    }
                });
            }
        });

        let client =
            SharePointClient::new_for_test(Arc::new(bd_auth::StaticToken("tok".into())), &base, list_guid).unwrap();
        let coord = Arc::new(PermsSweepCoordinator::new());
        let nudge = Arc::new(tokio::sync::Notify::new());

        // First caller (e.g. bd-mount) triggers background full sweep.
        let out1 = coord
            .sync_or_schedule_with_client(
                dir.path(),
                "Team - Docs",
                client.clone(),
                &store,
                drive_id,
                true,
                Some(nudge.clone()),
            )
            .await
            .unwrap();
        assert_eq!(out1, PermsSyncOutcome::ScheduledFullSweep { already_running: false });

        // Wait until background sweep is actively inside perms_page.
        sweep_started.notified().await;
        assert!(coord.is_full_sweep_running(dir.path(), drive_id));

        // Second caller (e.g. Bridge::refresh) must NOT spawn an overlapping sweep.
        let out2 = coord
            .sync_or_schedule_with_client(dir.path(), "Team - Docs", client.clone(), &store, drive_id, true, None)
            .await
            .unwrap();
        assert_eq!(out2, PermsSyncOutcome::ScheduledFullSweep { already_running: true });

        // Release the in-flight sweep and wait for the nudge notification.
        sweep_release.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(5), nudge.notified())
            .await
            .expect("background sweep must notify engine nudge when permissions change");

        assert_eq!(max_concurrent_sweeps.load(Ordering::SeqCst), 1);
        assert_eq!(total_sweeps.load(Ordering::SeqCst), 1);
        assert!(!coord.is_full_sweep_running(dir.path(), drive_id));
        assert!(store.remote_get(drive_id, "folder_a").unwrap().unwrap().read_only);
        assert_eq!(
            store.drive_perms_state(drive_id).unwrap().change_token.as_deref(),
            Some("tok-bg-1")
        );

        server.abort();
    }

    #[tokio::test]
    async fn get_changes_403_gracefully_degrades_to_cooldown_gated_full_sweeps() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let (store, drive_id) = setup_sharepoint_store(&dir.path().join("state.db"));
        store
            .drive_set_perms_state(
                drive_id,
                unix_now(),
                false,
                Some("tok-1"),
                Some(7),
                Some(bd_model::ItemPermissions::FULL),
            )
            .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/sites/Team");
        let list_guid = "99999999-8888-7777-6666-555555555555";

        let perms_page_hits = Arc::new(AtomicUsize::new(0));
        let pp_srv = perms_page_hits.clone();

        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let req = read_http_request(&mut sock).await;
                let first_line = req.lines().next().unwrap_or("");
                if first_line.contains("ForceCheckout") {
                    let body = serde_json::json!({
                        "ForceCheckout": false,
                        "EffectiveBasePermissions": {"High": "0", "Low": "15"},
                        "CurrentChangeToken": {"StringValue": "tok-2"}
                    })
                    .to_string();
                    write_http_json(&mut sock, "200 OK", &body).await;
                } else if first_line.contains("GetChanges") {
                    write_http_json(&mut sock, "403 Forbidden", r#"{"error":"access denied"}"#).await;
                } else if first_line.contains("/items?") {
                    pp_srv.fetch_add(1, Ordering::SeqCst);
                    write_http_json(&mut sock, "200 OK", r#"{"value": []}"#).await;
                } else {
                    write_http_json(&mut sock, "404 Not Found", "{}").await;
                }
            }
        });

        let client =
            SharePointClient::new_for_test(Arc::new(bd_auth::StaticToken("tok".into())), &base, list_guid).unwrap();

        // Within cooldown and not forced: 403 on GetChanges clears token and returns Ok(0) without full sweep.
        let changed = sync_permissions_with_client("Team - Docs", &client, &store, drive_id, false)
            .await
            .unwrap();
        assert_eq!(changed, 0);
        assert_eq!(perms_page_hits.load(Ordering::SeqCst), 0);
        assert!(store.drive_perms_state(drive_id).unwrap().change_token.is_none());

        // Forced refresh: runs full sweep and keeps token cleared (or re-acquires on next sweep).
        let changed2 = sync_permissions_with_client("Team - Docs", &client, &store, drive_id, true)
            .await
            .unwrap();
        assert_eq!(changed2, 0);
        assert_eq!(perms_page_hits.load(Ordering::SeqCst), 1);

        server.abort();
    }

    #[test]
    fn adaptive_perms_schedule_scales_with_library_size_and_backs_off() {
        assert!(should_crawl_item_permissions(0));
        assert!(should_crawl_item_permissions(10_000));
        assert!(should_crawl_item_permissions(50_000));
        assert!(!should_crawl_item_permissions(50_001));
        assert!(!should_crawl_item_permissions(834_692));

        assert_eq!(effective_perms_interval_secs(1_000), PERMS_REFRESH_INTERVAL_SECS);
        assert_eq!(effective_perms_interval_secs(10_000), PERMS_REFRESH_INTERVAL_SECS);
        assert_eq!(
            effective_perms_interval_secs(10_001),
            MEDIUM_PERMS_REFRESH_INTERVAL_SECS
        );
        assert_eq!(
            effective_perms_interval_secs(50_000),
            MEDIUM_PERMS_REFRESH_INTERVAL_SECS
        );
        assert_eq!(effective_perms_interval_secs(834_692), PERMS_REFRESH_INTERVAL_SECS);

        let key = "test-backoff-list-id";
        clear_perms_failure(key);
        assert!(!perms_backoff_active(key));
        let d1 = record_perms_failure(key);
        assert_eq!(d1.as_secs(), 300);
        assert!(perms_backoff_active(key));
        let d2 = record_perms_failure(key);
        assert_eq!(d2.as_secs(), 600);
        clear_perms_failure(key);
        assert!(!perms_backoff_active(key));
    }

    #[cfg(unix)]
    #[test]
    fn library_and_refusal_files_are_private_without_touching_parent() {
        use std::os::unix::fs::PermissionsExt as _;

        let parent = tempfile::tempdir().unwrap();
        std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let root = parent.path().join("BetterDrive");
        bd_model::private_fs::create_private_dir_all(&root).unwrap();
        bd_model::private_fs::write_private_atomic(&root.join("token.json"), b"{}").unwrap();

        let library = Library {
            drive_id: "b!drive".into(),
            list_id: "99999999-8888-7777-6666-555555555555".into(),
            title: "Team Space - Documents".into(),
            web_url: "https://contoso.sharepoint.com/sites/team".into(),
            email: "sam@contoso.com".into(),
            account_profile: None,
        };
        let dir = create(&root, &root, &library).unwrap();
        leave(&root, LINK);
        let refusal_journal = root.join(crate::REFUSALS_FILE);
        crate::append_refusal(&refusal_journal, "upload", "secret.docx", "read_only", "locked");

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode(parent.path()),
            0o755,
            "parent dir above data_dir must not be modified"
        );
        assert_eq!(mode(&dir) & 0o077, 0);
        assert_eq!(mode(&dir.join(FILE)) & 0o077, 0);
        assert_eq!(mode(&dir.join(crate::ACCOUNT_FILE)) & 0o077, 0);
        assert_eq!(mode(&dir.join("state.db")) & 0o077, 0);
        assert_eq!(mode(&root.join(PENDING_FILE)) & 0o077, 0);
        assert_eq!(mode(&refusal_journal) & 0o077, 0);
        assert_eq!(mode(&refusal_journal.with_extension("jsonl.lock")) & 0o077, 0);
    }
}
