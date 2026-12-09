//! SharePoint libraries: the "Sync" button of a library opens an
//! `odopen://sync?…` link that names the site and the library. A library is
//! served like one more account: its own data folder, its own folder on the
//! computer, signed in as the work account that opened the link.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bd_auth::{Authenticator, ScopedToken};
use bd_graph::{sharepoint_scope_for_url, SharePointClient};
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
    if web.scheme() != "https"
        || !web.username().is_empty()
        || web.password().is_some()
        || web.port().is_some()
    {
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
        let client = SharePointClient::new(tokens, &lib.web_url, &lib.list_id).ok()?;
        return client.item_count().await.ok().filter(|&n| n > 0);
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

/// Minimum interval (seconds) between routine SharePoint REST permission syncs
/// for small libraries (<= `MEDIUM_LIBRARY_ITEMS`) and O(1) library-level checks.
pub const PERMS_REFRESH_INTERVAL_SECS: i64 = 1_800;
/// Minimum interval (seconds) between full item-level permission crawls on medium
/// SharePoint libraries (`MEDIUM_LIBRARY_ITEMS + 1 ..= MAX_FULL_PERMS_CRAWL_ITEMS`).
pub const MEDIUM_PERMS_REFRESH_INTERVAL_SECS: i64 = 6 * 3_600;
/// Above this item count, throttle full item-level permission crawls to every 6 hours.
const MEDIUM_LIBRARY_ITEMS: u64 = 10_000;
/// Above this item count (e.g. multi-hundred-thousand-document company libraries),
/// avoid crawling every `/items?$top=2000` page in the background: sync O(1) library-level
/// `EffectiveBasePermissions` + `ForceCheckout` and rely on Graph `publication` facets +
/// reactive 403/423 enforcement for per-item restrictions.
const MAX_FULL_PERMS_CRAWL_ITEMS: u64 = 50_000;
/// Base cooldown (seconds) after a transient SharePoint REST permission error (exponential up to 1 h).
const PERMS_FAILURE_BACKOFF_SECS: u64 = 300;
const PERMS_FAILURE_MAX_BACKOFF_SECS: u64 = 3_600;

fn perms_backoff_map() -> &'static Mutex<HashMap<String, (u32, Instant)>> {
    static MAP: OnceLock<Mutex<HashMap<String, (u32, Instant)>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn perms_backoff_active(list_id: &str) -> bool {
    let guard = perms_backoff_map().lock().unwrap_or_else(|p| p.into_inner());
    guard.get(list_id).is_some_and(|(_, retry_at)| Instant::now() < *retry_at)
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

/// Synchronizes SharePoint `EffectiveBasePermissions`, `ForceCheckout`, and
/// checkout lock state into `store` via SharePoint REST (`https://<host>/AllSites.Read`).
///
/// - No-op for non-SharePoint drives (OneDrive Personal / own OneDrive for Business).
/// - For libraries up to 50,000 items, streams pages of 2,000 items directly into SQLite
///   on an adaptive schedule (30 min for <=10k items, 6 h for 10k-50k items).
/// - For very large libraries (>50,000 items), applies O(1) library-level `list_meta()`
///   permissions + `ForceCheckout` every 30 min without paginating hundreds of thousands
///   of items at idle; per-item restrictions continue to be enforced via Graph `publication`
///   facets and reactive 403/423 handling.
/// - Applies exponential failure backoff (5 min → 60 min) on transient errors so a failing
///   page never loops on every 10-second background poll.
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
    let item_count = store
        .counts(drive_id)
        .map(|c| c.files + c.folders)
        .unwrap_or(0);
    let crawl_items = should_crawl_item_permissions(item_count);
    let refresh_interval = effective_perms_interval_secs(item_count);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let last_synced = store.drive_perms_synced_at(drive_id).unwrap_or(0);
    if !force {
        if last_synced > 0 && now.saturating_sub(last_synced) < refresh_interval {
            return Ok(0);
        }
        if perms_backoff_active(&lib.list_id) {
            return Ok(0);
        }
    } else {
        clear_perms_failure(&lib.list_id);
    }

    let tokens = Arc::new(ScopedToken::new(auth.clone(), scope));
    let client = SharePointClient::new(tokens, &lib.web_url, &lib.list_id).map_err(|e| e.to_string())?;
    let meta = match client.list_meta().await {
        Ok(m) => m,
        Err(bd_graph::GraphError::Auth(e)) => {
            bd_activity::log_info(
                "sync",
                &lib.title,
                format!("SharePoint REST permission sync skipped (scope unavailable): {e}"),
            );
            return Ok(0);
        }
        Err(bd_graph::GraphError::AccessDenied(msg)) => {
            bd_activity::log_info(
                "sync",
                &lib.title,
                format!("SharePoint REST list_meta access denied; falling back to Graph: {msg}"),
            );
            return Ok(0);
        }
        Err(e) => {
            let wait = record_perms_failure(&lib.list_id);
            bd_activity::log_warn(
                "sync",
                &lib.title,
                format!(
                    "SharePoint REST list_meta failed (backing off {}s): {e}",
                    wait.as_secs()
                ),
            );
            return Err(e.to_string());
        }
    };

    if !crawl_items {
        let mut total_changed = store
            .remote_apply_sharepoint_perms_page(drive_id, Some(meta.root_perms), &HashMap::new())
            .map_err(|e| e.to_string())?;
        if last_synced == 0 || total_changed > 0 {
            total_changed += store
                .remote_apply_drive_default_perms(drive_id, meta.root_perms)
                .map_err(|e| e.to_string())?;
        }
        let _ = store.drive_set_perms_meta(drive_id, now, meta.force_checkout);
        clear_perms_failure(&lib.list_id);
        if last_synced == 0 || total_changed > 0 {
            bd_activity::log_info(
                "sync",
                &lib.title,
                format!(
                    "Applied library-level SharePoint permissions for large library ({item_count} items, {total_changed} updated{})",
                    if meta.force_checkout { ", Require Check-Out" } else { "" }
                ),
            );
        }
        return Ok(total_changed);
    }

    if last_synced == 0 {
        let _ = store.backfill_unique_ids(drive_id);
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
                    .remote_apply_sharepoint_perms_page(drive_id, root_perms, &page.items)
                    .map_err(|e| e.to_string())?;
                total_changed += changed;
                match page.next_link {
                    Some(next) if seen_links.insert(next.clone()) => next_link = Some(next),
                    Some(_) => {
                        bd_activity::log_warn(
                            "sync",
                            &lib.title,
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
                    &lib.title,
                    format!("SharePoint REST item permissions access denied; applying library-level permissions: {msg}"),
                );
                first_page_denied = true;
                break;
            }
            Err(e) => {
                let wait = record_perms_failure(&lib.list_id);
                bd_activity::log_warn(
                    "sync",
                    &lib.title,
                    format!(
                        "SharePoint REST item permissions enumeration failed (backing off {}s): {e}",
                        wait.as_secs()
                    ),
                );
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
            .remote_apply_drive_default_perms(drive_id, meta.root_perms)
            .map_err(|e| e.to_string())?;
    }

    let _ = store.drive_set_perms_meta(drive_id, now, meta.force_checkout);
    clear_perms_failure(&lib.list_id);
    if total_changed > 0 {
        bd_activity::log_info(
            "sync",
            &lib.title,
            format!(
                "Updated SharePoint permissions on {total_changed} item(s){}",
                if meta.force_checkout { " (Require Check-Out)" } else { "" }
            ),
        );
    }
    Ok(total_changed)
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
            assert!(parse(&with_web_url(valid)).is_some(), "expected valid SharePoint URL: {valid}");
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
            assert!(parse(&with_web_url(invalid)).is_none(), "expected rejected URL: {invalid}");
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

    #[test]
    fn uppercase_scheme_and_percent_encoded_web_url_parse_cleanly() {
        let encoded = LINK.replace("odopen://", "ODOPEN://").replace(
            "contoso.sharepoint.com%2Fsites%2Fteam",
            "contoso.sharepoint.com%2Fsites%2FTeam%2520Space",
        );
        assert!(is_link(&encoded));
        let parsed = parse(&encoded).expect("should parse uppercase scheme with percent-encoded webUrl");
        assert_eq!(parsed.host, "contoso.sharepoint.com");
        assert_eq!(parsed.web_url, "https://contoso.sharepoint.com/sites/Team%20Space");
        assert_eq!(parsed.title(), "Team Space - Documents");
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
        assert_eq!(effective_perms_interval_secs(10_001), MEDIUM_PERMS_REFRESH_INTERVAL_SECS);
        assert_eq!(effective_perms_interval_secs(50_000), MEDIUM_PERMS_REFRESH_INTERVAL_SECS);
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
        assert_eq!(mode(parent.path()), 0o755, "parent dir above data_dir must not be modified");
        assert_eq!(mode(&dir) & 0o077, 0);
        assert_eq!(mode(&dir.join(FILE)) & 0o077, 0);
        assert_eq!(mode(&dir.join(crate::ACCOUNT_FILE)) & 0o077, 0);
        assert_eq!(mode(&dir.join("state.db")) & 0o077, 0);
        assert_eq!(mode(&root.join(PENDING_FILE)) & 0o077, 0);
        assert_eq!(mode(&refusal_journal) & 0o077, 0);
        assert_eq!(mode(&refusal_journal.with_extension("jsonl.lock")) & 0o077, 0);
    }
}
