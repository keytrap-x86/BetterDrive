//! SharePoint Online REST client for proactive per-folder and per-file
//! effective permissions (`EffectiveBasePermissions`, `ForceCheckout`, and
//! `CheckoutUserId`).
//!
//! Microsoft Graph's `GET /drives/{id}/items/{id}/permissions` returns `403`
//! or `{"value": []}` for non-owner SharePoint users (Visitors, Contributors,
//! Members). SharePoint's native REST API (`/_api/web/lists(guid'...')/...`)
//! evaluates the signed-in user's exact effective permissions (resolving nested
//! Entra ID groups, SharePoint site groups, custom permission levels, broken
//! inheritance, and library checkout policies) in O(items / 2000) paginated calls.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use bd_auth::TokenSource;
use bd_model::{normalize_guid, ItemPermissions};
use reqwest::{header, StatusCode};
use serde_json::Value;

use crate::{GraphError, Result};

const USER_AGENT: &str = concat!("ISV|BetterDrive|BetterDrive/", env!("CARGO_PKG_VERSION"));
const MAX_ATTEMPTS: u32 = 5;
const MAX_BACKOFF: Duration = Duration::from_secs(60);
const PAGE_SIZE: u32 = 2000;
const GET_CHANGES_FETCH_LIMIT: u32 = 1000;
const MAX_ITEM_FETCH_CONCURRENCY: usize = 8;

/// Library-level permission metadata from SharePoint REST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharePointListMeta {
    pub force_checkout: bool,
    pub root_perms: ItemPermissions,
    pub current_user_id: Option<i64>,
    pub current_change_token: Option<String>,
}

/// Parsed result of SharePoint `POST /_api/web/lists(guid'...')/GetChanges`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SharePointChanges {
    /// Newest `ChangeToken.StringValue` observed in the response, if any events were returned.
    pub latest_token: Option<String>,
    /// Deduplicated, sorted SharePoint numeric item IDs whose permissions or checkout state may have changed.
    pub changed_item_ids: Vec<i64>,
    /// True when a list-wide role definition, security policy, or list-scoped security change occurred.
    pub list_wide_security_change: bool,
    /// True when the response hit `FetchLimit` and additional changes may remain.
    pub has_more: bool,
}

/// One streamed page of item-level effective permissions from SharePoint REST.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SharePointPermsPage {
    /// Map from normalized 32-char lowercase hex `UniqueId` to effective permissions.
    pub items: HashMap<String, ItemPermissions>,
    /// Next page link (`odata.nextLink`), if more items remain.
    pub next_link: Option<String>,
}

/// Derives the SharePoint REST delegated read scope (`https://<host>/AllSites.Read`)
/// from a SharePoint site `web_url` (`https://<host>/sites/...`).
pub fn sharepoint_scope_for_url(web_url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(web_url.trim()).ok()?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !is_sharepoint_host(&host) {
        return None;
    }
    Some(format!("https://{host}/AllSites.Read"))
}

fn is_sharepoint_host(host: &str) -> bool {
    const SUFFIXES: &[&str] = &[
        ".sharepoint.com",
        ".sharepoint.us",
        ".sharepoint.de",
        ".sharepoint.cn",
        ".sharepoint-mil.us",
        ".sharepoint.microsoftonline.us",
    ];
    SUFFIXES
        .iter()
        .any(|suffix| host.ends_with(suffix) && host.len() > suffix.len())
}

fn is_valid_guid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| matches!(i, 8 | 13 | 18 | 23) || c.is_ascii_hexdigit())
}

fn canonical_guid(raw: &str) -> Option<String> {
    let clean = raw
        .trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .to_ascii_lowercase();
    if is_valid_guid(&clean) {
        return Some(clean);
    }
    if clean.len() == 32 && clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(format!(
            "{}-{}-{}-{}-{}",
            &clean[0..8],
            &clean[8..12],
            &clean[12..16],
            &clean[16..20],
            &clean[20..32]
        ));
    }
    None
}

/// Client for reading effective permissions from a SharePoint document library.
#[derive(Clone)]
pub struct SharePointClient {
    http: reqwest::Client,
    tokens: Arc<dyn TokenSource>,
    site_url: String,
    list_id: String,
}

fn shared_sharepoint_http() -> Result<reqwest::Client> {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client.clone());
    }
    let built = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .redirect(reqwest::redirect::Policy::none())
        .pool_max_idle_per_host(MAX_ITEM_FETCH_CONCURRENCY)
        .pool_idle_timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(45))
        .build()?;
    Ok(CLIENT.get_or_init(|| built).clone())
}

impl SharePointClient {
    pub fn new(tokens: Arc<dyn TokenSource>, site_url: &str, list_id: &str) -> Result<Self> {
        Self::new_inner(tokens, site_url, list_id, cfg!(test))
    }

    /// Test-only constructor allowing loopback `http://127.0.0.1` / `http://localhost` URLs
    /// for mock-server integration tests in downstream crates.
    #[doc(hidden)]
    pub fn new_for_test(tokens: Arc<dyn TokenSource>, site_url: &str, list_id: &str) -> Result<Self> {
        Self::new_inner(tokens, site_url, list_id, true)
    }

    fn new_inner(
        tokens: Arc<dyn TokenSource>,
        site_url: &str,
        list_id: &str,
        allow_http_loopback: bool,
    ) -> Result<Self> {
        let http = shared_sharepoint_http()?;
        let Some(clean_list) = canonical_guid(list_id) else {
            return Err(GraphError::Status {
                status: 400,
                body: "invalid SharePoint list GUID".into(),
            });
        };
        let parsed_site = reqwest::Url::parse(site_url.trim()).map_err(|_| GraphError::Status {
            status: 400,
            body: "invalid SharePoint site URL".into(),
        })?;
        let scheme = parsed_site.scheme();
        let is_loopback = matches!(parsed_site.host_str(), Some("127.0.0.1" | "localhost" | "::1"));
        if scheme != "https" && !(allow_http_loopback && scheme == "http" && is_loopback) {
            return Err(GraphError::Status {
                status: 400,
                body: "SharePoint site URL must use https".into(),
            });
        }
        Ok(Self {
            http,
            tokens,
            site_url: site_url.trim().trim_end_matches('/').to_owned(),
            list_id: clean_list,
        })
    }

    async fn get_json(&self, url: &str) -> Result<Value> {
        let started = tokio::time::Instant::now();
        let safe_url = bd_log::redact::sanitize_url(url);
        let mut refreshed = false;
        let mut backoff = Duration::from_secs(2);
        for attempt in 1..=MAX_ATTEMPTS {
            let token = self.tokens.access_token().await?;
            let sent = self
                .http
                .get(url)
                .bearer_auth(token)
                .header(header::ACCEPT, "application/json;odata=nometadata")
                .send()
                .await;
            let resp = match sent {
                Ok(r) => r,
                Err(e) if attempt < MAX_ATTEMPTS && (e.is_timeout() || e.is_connect() || e.is_request()) => {
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "GET",
                        attempt,
                        backoff_ms = backoff.as_millis() as u64,
                        url = %safe_url,
                        err_msg = %bd_log::redact::sanitize_http_error(&e.to_string(), e.url().map(|u| u.as_str())),
                        "SharePoint GET failed, retrying"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "GET",
                        attempt,
                        duration_ms = started.elapsed().as_millis() as u64,
                        url = %safe_url,
                        err_msg = %bd_log::redact::sanitize_http_error(&e.to_string(), e.url().map(|u| u.as_str())),
                        "SharePoint GET failed"
                    );
                    return Err(e.into());
                }
            };
            let status = resp.status();
            let sp_guid = resp
                .headers()
                .get("sprequestguid")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let duration_ms = started.elapsed().as_millis() as u64;
            if status.is_success() {
                let bytes = resp.bytes().await?;
                if duration_ms >= 2_000 {
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "GET",
                        http_status = status.as_u16(),
                        sp_request_guid = %sp_guid,
                        resp_bytes = bytes.len(),
                        duration_ms,
                        url = %safe_url,
                        "slow SharePoint GET response"
                    );
                } else {
                    tracing::debug!(
                        target: "bd_graph::sharepoint",
                        http_method = "GET",
                        http_status = status.as_u16(),
                        sp_request_guid = %sp_guid,
                        resp_bytes = bytes.len(),
                        duration_ms,
                        url = %safe_url,
                        "SharePoint GET ok"
                    );
                }
                return Ok(serde_json::from_slice(&bytes)?);
            }
            match status {
                StatusCode::UNAUTHORIZED if !refreshed && attempt < MAX_ATTEMPTS => {
                    refreshed = true;
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "GET",
                        attempt,
                        http_status = 401u16,
                        sp_request_guid = %sp_guid,
                        url = %safe_url,
                        "SharePoint GET returned 401; invalidating token"
                    );
                    self.tokens.invalidate().await;
                    continue;
                }
                StatusCode::UNAUTHORIZED => {
                    let body = resp.text().await.unwrap_or_default();
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "GET",
                        http_status = 401u16,
                        sp_request_guid = %sp_guid,
                        duration_ms,
                        url = %safe_url,
                        "SharePoint GET unauthorized"
                    );
                    return Err(GraphError::Auth(bd_auth::AuthError::Rejected {
                        code: "unauthorized".into(),
                        description: body.chars().take(300).collect(),
                    }));
                }
                StatusCode::FORBIDDEN => {
                    let body = resp.text().await.unwrap_or_default();
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "GET",
                        http_status = 403u16,
                        sp_request_guid = %sp_guid,
                        duration_ms,
                        url = %safe_url,
                        "SharePoint GET access denied"
                    );
                    return Err(GraphError::AccessDenied(body.chars().take(300).collect()));
                }
                StatusCode::NOT_FOUND => return Err(GraphError::NotFound),
                StatusCode::TOO_MANY_REQUESTS
                | StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::BAD_GATEWAY
                | StatusCode::GATEWAY_TIMEOUT
                    if attempt < MAX_ATTEMPTS =>
                {
                    let wait = resp
                        .headers()
                        .get(header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .map(|s| Duration::from_secs(s).min(MAX_BACKOFF))
                        .unwrap_or(backoff);
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "GET",
                        attempt,
                        http_status = status.as_u16(),
                        sp_request_guid = %sp_guid,
                        retry_after_ms = wait.as_millis() as u64,
                        url = %safe_url,
                        "SharePoint GET throttled, retrying"
                    );
                    tokio::time::sleep(wait).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                _ => {
                    let body = resp.text().await.unwrap_or_default();
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "GET",
                        http_status = status.as_u16(),
                        sp_request_guid = %sp_guid,
                        duration_ms,
                        url = %safe_url,
                        "SharePoint GET error status"
                    );
                    return Err(GraphError::Status {
                        status: status.as_u16(),
                        body: body.chars().take(300).collect(),
                    });
                }
            }
        }
        Err(GraphError::Throttled { attempts: MAX_ATTEMPTS })
    }

    async fn post_json(&self, url: &str, payload: &Value, accept: &str) -> Result<Value> {
        let started = tokio::time::Instant::now();
        let safe_url = bd_log::redact::sanitize_url(url);
        let mut refreshed = false;
        let mut backoff = Duration::from_secs(2);
        for attempt in 1..=MAX_ATTEMPTS {
            let token = self.tokens.access_token().await?;
            let sent = self
                .http
                .post(url)
                .bearer_auth(token)
                .header(header::ACCEPT, accept)
                .header(header::CONTENT_TYPE, "application/json;odata=nometadata")
                .json(payload)
                .send()
                .await;
            let resp = match sent {
                Ok(r) => r,
                Err(e) if attempt < MAX_ATTEMPTS && (e.is_timeout() || e.is_connect() || e.is_request()) => {
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "POST",
                        attempt,
                        backoff_ms = backoff.as_millis() as u64,
                        url = %safe_url,
                        err_msg = %bd_log::redact::sanitize_http_error(&e.to_string(), e.url().map(|u| u.as_str())),
                        "SharePoint POST failed, retrying"
                    );
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "POST",
                        attempt,
                        duration_ms = started.elapsed().as_millis() as u64,
                        url = %safe_url,
                        err_msg = %bd_log::redact::sanitize_http_error(&e.to_string(), e.url().map(|u| u.as_str())),
                        "SharePoint POST failed"
                    );
                    return Err(e.into());
                }
            };
            let status = resp.status();
            let sp_guid = resp
                .headers()
                .get("sprequestguid")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let duration_ms = started.elapsed().as_millis() as u64;
            if status.is_success() {
                let bytes = resp.bytes().await?;
                if duration_ms >= 2_000 {
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "POST",
                        http_status = status.as_u16(),
                        sp_request_guid = %sp_guid,
                        resp_bytes = bytes.len(),
                        duration_ms,
                        url = %safe_url,
                        "slow SharePoint POST response"
                    );
                } else {
                    tracing::debug!(
                        target: "bd_graph::sharepoint",
                        http_method = "POST",
                        http_status = status.as_u16(),
                        sp_request_guid = %sp_guid,
                        resp_bytes = bytes.len(),
                        duration_ms,
                        url = %safe_url,
                        "SharePoint POST ok"
                    );
                }
                return Ok(serde_json::from_slice(&bytes)?);
            }
            match status {
                StatusCode::UNAUTHORIZED if !refreshed && attempt < MAX_ATTEMPTS => {
                    refreshed = true;
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "POST",
                        attempt,
                        http_status = 401u16,
                        sp_request_guid = %sp_guid,
                        url = %safe_url,
                        "SharePoint POST returned 401; invalidating token"
                    );
                    self.tokens.invalidate().await;
                    continue;
                }
                StatusCode::UNAUTHORIZED => {
                    let body = resp.text().await.unwrap_or_default();
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "POST",
                        http_status = 401u16,
                        sp_request_guid = %sp_guid,
                        duration_ms,
                        url = %safe_url,
                        "SharePoint POST unauthorized"
                    );
                    return Err(GraphError::Auth(bd_auth::AuthError::Rejected {
                        code: "unauthorized".into(),
                        description: body.chars().take(300).collect(),
                    }));
                }
                StatusCode::FORBIDDEN => {
                    let body = resp.text().await.unwrap_or_default();
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "POST",
                        http_status = 403u16,
                        sp_request_guid = %sp_guid,
                        duration_ms,
                        url = %safe_url,
                        "SharePoint POST access denied"
                    );
                    return Err(GraphError::AccessDenied(body.chars().take(300).collect()));
                }
                StatusCode::NOT_FOUND => return Err(GraphError::NotFound),
                StatusCode::GONE => {
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "POST",
                        http_status = 410u16,
                        sp_request_guid = %sp_guid,
                        url = %safe_url,
                        "SharePoint change token expired (410)"
                    );
                    return Err(GraphError::ChangeTokenExpired);
                }
                StatusCode::TOO_MANY_REQUESTS
                | StatusCode::SERVICE_UNAVAILABLE
                | StatusCode::BAD_GATEWAY
                | StatusCode::GATEWAY_TIMEOUT
                    if attempt < MAX_ATTEMPTS =>
                {
                    let wait = resp
                        .headers()
                        .get(header::RETRY_AFTER)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<u64>().ok())
                        .map(|s| Duration::from_secs(s).min(MAX_BACKOFF))
                        .unwrap_or(backoff);
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "POST",
                        attempt,
                        http_status = status.as_u16(),
                        sp_request_guid = %sp_guid,
                        retry_after_ms = wait.as_millis() as u64,
                        url = %safe_url,
                        "SharePoint POST throttled, retrying"
                    );
                    tokio::time::sleep(wait).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                _ => {
                    let body = resp.text().await.unwrap_or_default();
                    if is_expired_change_token_response(status, &body) {
                        tracing::warn!(
                            target: "bd_graph::sharepoint",
                            http_method = "POST",
                            http_status = status.as_u16(),
                            sp_request_guid = %sp_guid,
                            url = %safe_url,
                            "SharePoint change token expired"
                        );
                        return Err(GraphError::ChangeTokenExpired);
                    }
                    tracing::warn!(
                        target: "bd_graph::sharepoint",
                        http_method = "POST",
                        http_status = status.as_u16(),
                        sp_request_guid = %sp_guid,
                        duration_ms,
                        url = %safe_url,
                        "SharePoint POST error status"
                    );
                    return Err(GraphError::Status {
                        status: status.as_u16(),
                        body: body.chars().take(300).collect(),
                    });
                }
            }
        }
        Err(GraphError::Throttled { attempts: MAX_ATTEMPTS })
    }

    /// Reads the total item count (`ItemCount`, matching SharePoint Site Contents)
    /// of this document library in a single O(1) metadata request.
    pub async fn item_count(&self) -> Result<u64> {
        let url = format!(
            "{}/_api/web/lists(guid'{}')?$select=ItemCount",
            self.site_url, self.list_id
        );
        let json = self.get_json(&url).await?;
        let obj = json.get("d").unwrap_or(&json);
        obj.get("ItemCount")
            .and_then(parse_i64)
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(|| GraphError::Status {
                status: 502,
                body: "missing ItemCount in SharePoint list response".into(),
            })
    }

    /// Reads the total item count (`ItemCount`) for a SharePoint / OneDrive for Business
    /// drive root URL (e.g. `https://<tenant>-my.sharepoint.com/personal/<user>/Documents`)
    /// by querying the backing SharePoint document library by title.
    pub async fn item_count_for_drive_url(tokens: Arc<dyn TokenSource>, drive_web_url: &str) -> Result<u64> {
        let (site_url, list_title) = split_drive_web_url(drive_web_url).ok_or_else(|| GraphError::Status {
            status: 400,
            body: "invalid SharePoint drive webUrl".into(),
        })?;
        let http = shared_sharepoint_http()?;
        let client = Self {
            http,
            tokens,
            site_url,
            list_id: String::new(),
        };
        let escaped_title = list_title.replace('\'', "''");
        let encoded_title = percent_encoding::utf8_percent_encode(&escaped_title, percent_encoding::NON_ALPHANUMERIC);
        let url = format!(
            "{}/_api/web/lists/GetByTitle('{encoded_title}')?$select=ItemCount",
            client.site_url
        );
        let json = client.get_json(&url).await?;
        let obj = json.get("d").unwrap_or(&json);
        obj.get("ItemCount")
            .and_then(parse_i64)
            .and_then(|n| u64::try_from(n).ok())
            .ok_or_else(|| GraphError::Status {
                status: 502,
                body: "missing ItemCount in SharePoint list response".into(),
            })
    }

    /// Reads library-level `ForceCheckout`, root `EffectiveBasePermissions`, `CurrentChangeToken`,
    /// and the signed-in user's SharePoint numeric `Id` (for checkout ownership checks).
    pub async fn list_meta(&self) -> Result<SharePointListMeta> {
        self.list_meta_with_cached_user(None).await
    }

    /// Reads library-level `ForceCheckout`, root `EffectiveBasePermissions`, and `CurrentChangeToken`.
    /// When `cached_user_id` is `Some`, reuses it without calling `/_api/web/currentuser`.
    /// When `cached_user_id` is `None`, issues both GET requests in parallel via `tokio::join!`.
    pub async fn list_meta_with_cached_user(&self, cached_user_id: Option<i64>) -> Result<SharePointListMeta> {
        let list_url = format!(
            "{}/_api/web/lists(guid'{}')?$select=ForceCheckout,EffectiveBasePermissions,CurrentChangeToken",
            self.site_url, self.list_id
        );
        let (list_json, current_user_id) = if let Some(uid) = cached_user_id {
            let list_json = self.get_json(&list_url).await?;
            (list_json, Some(uid))
        } else {
            let user_url = format!("{}/_api/web/currentuser?$select=Id", self.site_url);
            let (list_res, user_res) = tokio::join!(self.get_json(&list_url), self.get_json(&user_url));
            let list_json = list_res?;
            let uid = match user_res {
                Ok(v) => v.get("d").unwrap_or(&v).get("Id").and_then(parse_i64),
                Err(e) => {
                    tracing::warn!("SharePoint currentuser lookup failed (own checkouts may show locked): {e}");
                    None
                }
            };
            (list_json, uid)
        };

        let obj = list_json.get("d").unwrap_or(&list_json);
        let force_checkout = obj["ForceCheckout"].as_bool().unwrap_or(false);
        let low = parse_low_mask(&obj["EffectiveBasePermissions"]).unwrap_or(0x0000_000F);
        let root_perms = ItemPermissions::from_sp_low_mask(low, force_checkout, false);
        let current_change_token = obj.get("CurrentChangeToken").and_then(parse_change_token);

        Ok(SharePointListMeta {
            force_checkout,
            root_perms,
            current_user_id,
            current_change_token,
        })
    }

    /// Queries the SharePoint list change log (`POST /_api/web/lists(guid'...')/GetChanges`)
    /// starting after `change_token` for item, role assignment, role definition, and list changes.
    pub async fn get_changes(&self, change_token: &str) -> Result<SharePointChanges> {
        let url = format!("{}/_api/web/lists(guid'{}')/GetChanges", self.site_url, self.list_id);
        let payload = serde_json::json!({
            "query": {
                "Add": true,
                "Update": true,
                "DeleteObject": true,
                "Restore": true,
                "Move": true,
                "Item": true,
                "List": true,
                "RoleAssignmentAdd": true,
                "RoleAssignmentDelete": true,
                "RoleDefinitionAdd": true,
                "RoleDefinitionDelete": true,
                "RoleDefinitionUpdate": true,
                "SecurityPolicy": true,
                "FetchLimit": GET_CHANGES_FETCH_LIMIT.to_string(),
                "ChangeTokenStart": {
                    "StringValue": change_token
                }
            }
        });
        let json = self
            .post_json(&url, &payload, "application/json;odata=minimalmetadata")
            .await?;
        Ok(parse_changes(&json))
    }

    /// Fetches effective permissions for a small set of changed SharePoint item IDs
    /// using indexed numeric `Id` lookups (`/_api/web/lists(guid'...')/items(<id>)`)
    /// with bounded concurrency. Never uses unindexed `$filter` expressions.
    pub async fn perms_for_item_ids(
        &self,
        item_ids: &[i64],
        force_checkout: bool,
        current_user_id: Option<i64>,
    ) -> Result<HashMap<String, ItemPermissions>> {
        if item_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let sem = Arc::new(tokio::sync::Semaphore::new(MAX_ITEM_FETCH_CONCURRENCY));
        let mut join_set = tokio::task::JoinSet::new();
        for &item_id in item_ids {
            let client = self.clone();
            let sem = sem.clone();
            join_set.spawn(async move {
                let _permit = sem.acquire_owned().await.expect("semaphore not closed");
                let url = format!(
                    "{}/_api/web/lists(guid'{}')/items({item_id})?$select=Id,UniqueId,FSObjType,EffectiveBasePermissions,CheckoutUserId",
                    client.site_url, client.list_id
                );
                match client.get_json(&url).await {
                    Ok(json) => {
                        let obj = json.get("d").unwrap_or(&json);
                        Ok(parse_perm_item(obj, force_checkout, current_user_id))
                    }
                    Err(GraphError::NotFound) => Ok(None),
                    Err(e) => Err(e),
                }
            });
        }
        let mut items = HashMap::with_capacity(item_ids.len());
        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(Ok(Some((guid, perms)))) => {
                    items.insert(guid, perms);
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) => {
                    join_set.abort_all();
                    return Err(e);
                }
                Err(join_err) => {
                    join_set.abort_all();
                    return Err(GraphError::Status {
                        status: 500,
                        body: format!("SharePoint item fetch task failed: {join_err}"),
                    });
                }
            }
        }
        Ok(items)
    }

    /// Streams one page of item-level `EffectiveBasePermissions` and `CheckoutUserId`.
    /// Uses default ID ordering (`$top=2000`, no `$filter`) so SharePoint Online
    /// safely paginates past the 5,000-item List View Threshold via `$skiptoken`.
    pub async fn perms_page(
        &self,
        next_link: Option<&str>,
        force_checkout: bool,
        current_user_id: Option<i64>,
    ) -> Result<SharePointPermsPage> {
        let first_url;
        let url = match next_link {
            Some(link) => {
                if !same_origin(&self.site_url, link) {
                    return Err(GraphError::Status {
                        status: 400,
                        body: "refusing to send credentials to SharePoint nextLink with unexpected origin".into(),
                    });
                }
                link
            }
            None => {
                first_url = format!(
                    "{}/_api/web/lists(guid'{}')/items?$select=Id,UniqueId,FSObjType,EffectiveBasePermissions,CheckoutUserId&$top={PAGE_SIZE}",
                    self.site_url, self.list_id
                );
                &first_url
            }
        };
        let json = self.get_json(url).await?;
        Ok(parse_perms_page(&json, force_checkout, current_user_id))
    }
}

fn parse_perm_item(
    row: &Value,
    force_checkout: bool,
    current_user_id: Option<i64>,
) -> Option<(String, ItemPermissions)> {
    let guid = row.get("UniqueId").and_then(Value::as_str).and_then(normalize_guid)?;
    let low = row.get("EffectiveBasePermissions").and_then(parse_low_mask)?;
    let is_folder = row.get("FSObjType").and_then(parse_i64) == Some(1);
    let checkout_uid = row.get("CheckoutUserId").and_then(parse_i64).filter(|&id| id > 0);
    let checked_out_other = !is_folder && checkout_uid.is_some_and(|uid| current_user_id.is_none_or(|me| me != uid));
    Some((
        guid,
        ItemPermissions::from_sp_low_mask(low, force_checkout, checked_out_other),
    ))
}

fn parse_perms_page(json: &Value, force_checkout: bool, current_user_id: Option<i64>) -> SharePointPermsPage {
    let root = json.get("d").unwrap_or(json);
    let rows = root
        .get("value")
        .or_else(|| root.get("results"))
        .and_then(Value::as_array);
    let mut items = HashMap::new();
    if let Some(arr) = rows {
        items.reserve(arr.len());
        for row in arr {
            if let Some((guid, perms)) = parse_perm_item(row, force_checkout, current_user_id) {
                items.insert(guid, perms);
            }
        }
    }
    let next_link = root
        .get("odata.nextLink")
        .or_else(|| root.get("@odata.nextLink"))
        .or_else(|| root.get("__next"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    SharePointPermsPage { items, next_link }
}

fn parse_change_token(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    v.get("StringValue")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn parse_changes(json: &Value) -> SharePointChanges {
    let root = json.get("d").unwrap_or(json);
    let rows = root
        .get("value")
        .or_else(|| root.get("results"))
        .and_then(Value::as_array);
    let mut latest_token = None;
    let mut item_ids = BTreeSet::new();
    let mut list_wide_security_change = false;
    let mut has_more = false;

    if let Some(arr) = rows {
        if arr.len() >= GET_CHANGES_FETCH_LIMIT as usize {
            has_more = true;
        }
        for row in arr {
            if let Some(tok) = row.get("ChangeToken").and_then(parse_change_token) {
                latest_token = Some(tok);
            }
            let odata_type = row
                .get("odata.type")
                .or_else(|| row.get("@odata.type"))
                .or_else(|| row.get("__metadata").and_then(|m| m.get("type")))
                .and_then(Value::as_str)
                .unwrap_or("");
            let change_type = row.get("ChangeType").and_then(parse_i64);
            let item_id = row.get("ItemId").and_then(parse_i64).filter(|&id| id > 0);

            // SharePoint SP.ChangeType enum values:
            // 1=Add, 2=Update, 3=DeleteObject, 4=Rename, 5=MoveAway, 6=MoveInto, 7=Restore,
            // 8=RoleAdd, 9=RoleDelete, 10=RoleUpdate, 11=AssignmentAdd, 12=AssignmentDelete,
            // 13=MemberAdd, 14=MemberDelete, 15=SystemUpdate, 17=ScopeAdd, 18=ScopeDelete.
            let is_role_def_change = matches!(change_type, Some(8..=10));
            let is_security_policy = odata_type.eq_ignore_ascii_case("SP.ChangeSecurityPolicy");
            let is_list_level = odata_type.eq_ignore_ascii_case("SP.ChangeList")
                || (item_id.is_none() && matches!(change_type, Some(2 | 8..=12 | 17 | 18)));

            if is_role_def_change || is_security_policy || is_list_level {
                list_wide_security_change = true;
                continue;
            }
            if let Some(id) = item_id {
                // Deleted items do not need a permissions GET (Graph delta handles removal).
                if change_type != Some(3) {
                    item_ids.insert(id);
                }
            }
        }
    }

    SharePointChanges {
        latest_token,
        changed_item_ids: item_ids.into_iter().collect(),
        list_wide_security_change,
        has_more,
    }
}

fn is_expired_change_token_response(status: StatusCode, body: &str) -> bool {
    if status == StatusCode::GONE {
        return true;
    }
    if !matches!(status, StatusCode::BAD_REQUEST | StatusCode::INTERNAL_SERVER_ERROR) {
        return false;
    }
    let lower = body.to_ascii_lowercase();
    lower.contains("changetoken")
        || lower.contains("change token")
        || lower.contains("out of the range of valid values")
        || lower.contains("-2146232832")
        || lower.contains("-2147024809")
}

fn parse_low_mask(v: &Value) -> Option<u32> {
    let low = v.get("Low")?;
    if let Some(n) = low.as_u64() {
        return u32::try_from(n).ok();
    }
    if let Some(n) = low.as_i64() {
        return i32::try_from(n).ok().map(|signed| signed as u32);
    }
    if let Some(s) = low.as_str() {
        let trimmed = s.trim();
        if let Ok(u) = trimmed.parse::<u32>() {
            return Some(u);
        }
        if let Ok(i) = trimmed.parse::<i32>() {
            return Some(i as u32);
        }
    }
    None
}

fn parse_i64(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<i64>().ok();
    }
    None
}

/// Splits a SharePoint drive or library URL (`https://<host>/sites/<site>/<library>`)
/// into `(parent_site_url, decoded_library_segment)`.
pub fn split_drive_web_url(web_url: &str) -> Option<(String, String)> {
    let mut parsed = reqwest::Url::parse(web_url.trim()).ok()?;
    let scheme = parsed.scheme();
    if (scheme != "https" && !(cfg!(test) && scheme == "http"))
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !is_sharepoint_host(&host) && !(cfg!(test) && host == "127.0.0.1") {
        return None;
    }
    parsed.set_query(None);
    parsed.set_fragment(None);
    let segments: Vec<String> = parsed
        .path_segments()?
        .filter(|s| !s.is_empty())
        .map(|s| percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned())
        .collect();
    if segments.is_empty() {
        return None;
    }
    let title = segments.last()?.trim().to_owned();
    if title.is_empty() {
        return None;
    }
    let site_path = if segments.len() > 1 {
        let mut p = String::new();
        for seg in &segments[..segments.len() - 1] {
            p.push('/');
            p.push_str(seg);
        }
        p
    } else {
        String::new()
    };
    let origin = parsed.origin().ascii_serialization();
    Some((format!("{origin}{site_path}"), title))
}

fn same_origin(base: &str, candidate: &str) -> bool {
    let (Ok(u1), Ok(u2)) = (reqwest::Url::parse(base), reqwest::Url::parse(candidate)) else {
        return false;
    };
    if !u2.username().is_empty() || u2.password().is_some() {
        return false;
    }
    u1.origin() == u2.origin()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bd_auth::StaticToken;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn derives_sharepoint_scope_from_site_url() {
        assert_eq!(
            sharepoint_scope_for_url("https://contoso.sharepoint.com/sites/Team").as_deref(),
            Some("https://contoso.sharepoint.com/AllSites.Read")
        );
        assert_eq!(
            sharepoint_scope_for_url("http://insecure.sharepoint.com/sites/Team"),
            None
        );
        assert_eq!(sharepoint_scope_for_url("https://evil.example.com/sites/Team"), None);
        assert_eq!(
            sharepoint_scope_for_url("https://CONTOSO.SHAREPOINT.COM:443/sites/Team").as_deref(),
            Some("https://contoso.sharepoint.com/AllSites.Read")
        );
        assert!(same_origin(
            "https://contoso.sharepoint.com/sites/Team",
            "https://contoso.sharepoint.com:443/sites/Team/_api/web/lists/items?$skiptoken=p2"
        ));
        assert!(!same_origin(
            "https://contoso.sharepoint.com/sites/Team",
            "https://evil.example.com/sites/Team"
        ));
    }

    #[test]
    fn parses_signed_negative_low_masks() {
        assert_eq!(parse_low_mask(&serde_json::json!({ "Low": -1 })), Some(u32::MAX));
        assert_eq!(
            parse_low_mask(&serde_json::json!({ "Low": "-2147418113" })),
            Some((-2147418113i32) as u32)
        );
    }

    #[test]
    fn parses_nometadata_and_verbose_permission_pages() {
        let payload = serde_json::json!({
            "odata.nextLink": "https://contoso.sharepoint.com/sites/Team/_api/web/lists/items?$skiptoken=p2",
            "value": [
                {
                    "Id": 1,
                    "UniqueId": "11111111-2222-3333-4444-555555555555",
                    "FSObjType": 1,
                    "EffectiveBasePermissions": { "High": "0", "Low": "1" },
                    "CheckoutUserId": null
                },
                {
                    "Id": 2,
                    "UniqueId": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                    "FSObjType": 0,
                    "EffectiveBasePermissions": { "High": "0", "Low": 7 },
                    "CheckoutUserId": 99
                },
                {
                    "Id": 3,
                    "UniqueId": "99999999-8888-7777-6666-555555555555",
                    "FSObjType": 0,
                    "EffectiveBasePermissions": { "High": "0", "Low": "15" },
                    "CheckoutUserId": 42
                }
            ]
        });
        let page = parse_perms_page(&payload, false, Some(42));
        assert!(page.next_link.is_some());
        let ro_folder = page.items["11111111222233334444555555555555"];
        assert!(ro_folder.is_read_only(true));
        assert!(!ro_folder.can_add());

        // Checked out by user 99 (not current user 42): edit & delete blocked even though Low=7
        let locked_file = page.items["aaaaaaaabbbbccccddddeeeeeeeeeeee"];
        assert!(locked_file.is_checked_out_other());
        assert!(!locked_file.can_edit());
        assert!(!locked_file.can_delete());

        // Checked out by current user 42: remains editable & deletable
        let own_co = page.items["99999999888877776666555555555555"];
        assert!(!own_co.is_checked_out_other());
        assert!(own_co.can_edit());
        assert!(own_co.can_delete());
    }

    #[tokio::test]
    async fn client_fetches_list_meta_and_paginated_permissions() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/sites/Team");
        let list_guid = "{11111111-2222-3333-4444-555555555555}";
        let next_url = format!("{base}/_api/web/lists(guid'11111111-2222-3333-4444-555555555555')/items?page=2");

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if first_line.contains("currentuser") {
                    r#"{"Id": 7}"#.to_owned()
                } else if first_line.contains("ForceCheckout") {
                    r#"{"ForceCheckout": false, "EffectiveBasePermissions": {"High": "0", "Low": "1"}}"#.to_owned()
                } else if first_line.contains("page=2") {
                    r#"{"value": [{"Id": 2, "UniqueId": "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb", "FSObjType": 0, "EffectiveBasePermissions": {"High": "0", "Low": "7"}, "CheckoutUserId": null}]}"#.to_owned()
                } else {
                    format!(
                        r#"{{"odata.nextLink": "{next_url}", "value": [{{"Id": 1, "UniqueId": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "FSObjType": 1, "EffectiveBasePermissions": {{"High": "0", "Low": "15"}}, "CheckoutUserId": null}}]}}"#
                    )
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = SharePointClient::new(Arc::new(StaticToken("tok".into())), &base, list_guid).unwrap();
        let meta = client.list_meta().await.unwrap();
        assert!(!meta.force_checkout);
        assert!(meta.root_perms.is_read_only(true));
        assert_eq!(meta.current_user_id, Some(7));

        let p1 = client
            .perms_page(None, meta.force_checkout, meta.current_user_id)
            .await
            .unwrap();
        assert_eq!(p1.items["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"], ItemPermissions::FULL);
        assert!(p1.next_link.is_some());

        let p2 = client
            .perms_page(p1.next_link.as_deref(), meta.force_checkout, meta.current_user_id)
            .await
            .unwrap();
        let no_del = p2.items["bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"];
        assert!(no_del.can_edit() && no_del.can_add() && !no_del.can_delete());
        assert!(p2.next_link.is_none());

        server.await.unwrap();
    }

    #[tokio::test]
    async fn list_meta_with_cached_user_skips_currentuser_and_parses_change_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/sites/Team");
        let list_guid = "11111111-2222-3333-4444-555555555555";
        let token = "1;3;11111111-2222-3333-4444-555555555555;638000000000000000;100";

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            assert!(!req.contains("currentuser"), "must not call currentuser when cached");
            assert!(req.contains("CurrentChangeToken"));
            let body = serde_json::json!({
                "ForceCheckout": true,
                "EffectiveBasePermissions": {"High": "0", "Low": "15"},
                "CurrentChangeToken": {"StringValue": token}
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let client = SharePointClient::new(Arc::new(StaticToken("tok".into())), &base, list_guid).unwrap();
        let meta = client.list_meta_with_cached_user(Some(42)).await.unwrap();
        assert!(meta.force_checkout);
        assert_eq!(meta.current_user_id, Some(42));
        assert_eq!(meta.current_change_token.as_deref(), Some(token));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn get_changes_and_targeted_item_fetch_work_and_detect_expired_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/sites/Team");
        let list_guid = "11111111-2222-3333-4444-555555555555";

        let server = tokio::spawn(async move {
            for _ in 0..4 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let (status, body) = if first_line.contains("GetChanges") && req.contains("expired-tok") {
                    (
                        "400 Bad Request",
                        r#"{"odata.error":{"message":{"value":"Specified argument was out of the range of valid values. Parameter name: ChangeToken"}}}"#.to_owned(),
                    )
                } else if first_line.contains("GetChanges") {
                    let expected_limit = format!("\"FetchLimit\":\"{GET_CHANGES_FETCH_LIMIT}\"");
                    assert!(
                        req.contains(&expected_limit),
                        "FetchLimit must be a string for SharePoint Edm.Int64: {req}"
                    );
                    (
                        "200 OK",
                        serde_json::json!({
                            "value": [
                                {
                                    "odata.type": "SP.ChangeItem",
                                    "ChangeToken": {"StringValue": "tok-2"},
                                    "ChangeType": 11,
                                    "ItemId": 10
                                },
                                {
                                    "odata.type": "SP.ChangeItem",
                                    "ChangeToken": {"StringValue": "tok-3"},
                                    "ChangeType": 3,
                                    "ItemId": 11
                                },
                                {
                                    "odata.type": "SP.ChangeItem",
                                    "ChangeToken": {"StringValue": "tok-4"},
                                    "ChangeType": 2,
                                    "ItemId": 12
                                }
                            ]
                        })
                        .to_string(),
                    )
                } else if first_line.contains("/items(10)") {
                    (
                        "200 OK",
                        serde_json::json!({
                            "Id": 10,
                            "UniqueId": "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
                            "FSObjType": 1,
                            "EffectiveBasePermissions": {"High": "0", "Low": "1"},
                            "CheckoutUserId": null
                        })
                        .to_string(),
                    )
                } else if first_line.contains("/items(12)") {
                    ("404 Not Found", r#"{"error":"gone"}"#.to_owned())
                } else {
                    ("500 Internal Server Error", "{}".to_owned())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = SharePointClient::new(Arc::new(StaticToken("tok".into())), &base, list_guid).unwrap();

        let changes = client.get_changes("tok-1").await.unwrap();
        assert_eq!(changes.latest_token.as_deref(), Some("tok-4"));
        assert_eq!(changes.changed_item_ids, vec![10, 12]);
        assert!(!changes.list_wide_security_change);

        let perms = client.perms_for_item_ids(&[10, 12], false, Some(42)).await.unwrap();
        assert_eq!(perms.len(), 1);
        assert_eq!(perms["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"], ItemPermissions::READ_ONLY);

        let err = client.get_changes("expired-tok").await.unwrap_err();
        assert!(matches!(err, GraphError::ChangeTokenExpired));

        server.await.unwrap();
    }

    #[test]
    fn parse_changes_flags_list_wide_role_and_security_events() {
        let role_def = serde_json::json!({
            "value": [
                {
                    "ChangeToken": {"StringValue": "tok-role"},
                    "ChangeType": 10
                }
            ]
        });
        let parsed = parse_changes(&role_def);
        assert!(parsed.list_wide_security_change);
        assert_eq!(parsed.latest_token.as_deref(), Some("tok-role"));

        let list_assign = serde_json::json!({
            "value": [
                {
                    "odata.type": "SP.ChangeList",
                    "ChangeToken": {"StringValue": "tok-list"},
                    "ChangeType": 11
                }
            ]
        });
        assert!(parse_changes(&list_assign).list_wide_security_change);
    }

    #[tokio::test]
    async fn client_fetches_item_count_for_library_and_drive_url() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://{addr}/sites/CodexCloud");
        let list_guid = "{11111111-2222-3333-4444-555555555555}";

        let server = tokio::spawn(async move {
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let body = if idx == 0 {
                    assert!(first_line.contains("ItemCount"), "{first_line}");
                    r#"{"ItemCount": 834692}"#
                } else {
                    assert!(first_line.contains("GetByTitle('Documents')"), "{first_line}");
                    r#"{"d": {"ItemCount": "42015"}}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let client = SharePointClient::new(Arc::new(StaticToken("tok".into())), &base, list_guid).unwrap();
        assert_eq!(client.item_count().await.unwrap(), 834_692);

        let drive_url = format!("http://{addr}/personal/alice_contoso_com/Documents");
        assert_eq!(
            SharePointClient::item_count_for_drive_url(Arc::new(StaticToken("tok".into())), &drive_url)
                .await
                .unwrap(),
            42_015
        );

        server.await.unwrap();
    }

    #[test]
    fn sharepoint_client_accepts_unhyphenated_list_guid() {
        let client = SharePointClient::new(
            Arc::new(StaticToken("tok".into())),
            "https://contoso.sharepoint.com/sites/Team",
            "ce0610eba18c4b68a283c393fe477748",
        )
        .unwrap();
        assert_eq!(client.list_id, "ce0610eb-a18c-4b68-a283-c393fe477748");
    }
}
