use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bd_auth::TokenSource;
use bd_model::{AccountKind, DeltaPage};
use reqwest::{header, StatusCode};
use serde::Deserialize;

use std::path::Path;

use bd_model::RemoteItem;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::limits::{self, Direction};
use crate::wire::{parse_delta_page, parse_item};
use crate::{DeltaSource, GraphError, RemoteDrive, Result};

/// Above this, an upload session is used (Microsoft recommends 10 MiB per chunk).
const SIMPLE_UPLOAD_MAX: u64 = 4 * 1024 * 1024;
/// Chunk size: 10 MiB, a multiple of 320 KiB as Graph requires.
const CHUNK_SIZE: usize = 10 * 1024 * 1024;

pub const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0";

const MAX_ATTEMPTS: u32 = 8;
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// Cap concurrent Graph HTTP requests so bulk folder operations never flood Microsoft Graph.
const MAX_CONCURRENT_REQUESTS: usize = 6;
/// Default bounded TTL for cached pre-authenticated `@microsoft.graph.downloadUrl` entries.
const DOWNLOAD_URL_TTL: Duration = Duration::from_secs(5 * 60);
/// Maximum cached download URLs retained per client instance.
const DOWNLOAD_URL_CACHE_MAX: usize = 512;
/// Default bounded concurrency for pipelined multi-chunk range downloads.
pub const DOWNLOAD_PIPELINE_CONCURRENCY: usize = 4;

#[derive(Debug, Clone)]
struct CachedDownloadUrl {
    url: String,
    etag: Option<String>,
    expires_at: Instant,
}

#[derive(Default)]
struct DownloadUrlCache {
    entries: HashMap<String, CachedDownloadUrl>,
}

impl DownloadUrlCache {
    fn get(&mut self, key: &str, if_match: Option<&str>) -> Option<String> {
        let now = Instant::now();
        let entry = self.entries.get(key)?;
        if now >= entry.expires_at {
            self.entries.remove(key);
            return None;
        }
        if let Some(expected) = if_match.filter(|e| !e.is_empty()) {
            if let Some(cached_etag) = entry.etag.as_deref().filter(|e| !e.is_empty()) {
                if cached_etag != expected {
                    self.entries.remove(key);
                    return None;
                }
            }
        }
        Some(entry.url.clone())
    }

    fn insert(&mut self, key: String, url: String, etag: Option<String>, ttl: Duration) {
        let now = Instant::now();
        if self.entries.len() >= DOWNLOAD_URL_CACHE_MAX {
            self.entries.retain(|_, v| now < v.expires_at);
            if self.entries.len() >= DOWNLOAD_URL_CACHE_MAX {
                if let Some(oldest_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, v)| v.expires_at)
                    .map(|(k, _)| k.clone())
                {
                    self.entries.remove(&oldest_key);
                }
            }
        }
        self.entries.insert(
            key,
            CachedDownloadUrl {
                url,
                etag,
                expires_at: now + ttl,
            },
        );
    }

    fn remove(&mut self, key: &str) {
        self.entries.remove(key);
    }
}

enum StorageRangeOutcome {
    Ok(reqwest::Response),
    /// Pre-authenticated URL expired or rejected (401/403/410).
    UrlExpired(StatusCode, String),
}

const DELTA_SELECT: &str =
    "id,name,size,eTag,cTag,lastModifiedDateTime,parentReference,folder,file,package,deleted,root,shared,publication";

/// Native OneDrive / SharePoint browser action URLs for an item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemWebActions {
    pub view_online: String,
    pub share: String,
    pub manage_access: String,
    pub version_history: String,
}

#[derive(Debug, Clone)]
pub struct DriveInfo {
    pub id: String,
    pub kind: AccountKind,
    pub owner: String,
    pub web_url: String,
}

/// Who the drive belongs to and how full it is, for the account page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountInfo {
    pub id: String,
    pub name: String,
    pub email: String,
    /// "personal", "business" or "documentLibrary".
    pub drive_type: String,
    /// Drive root URL on OneDrive / SharePoint (used for Office co-authoring `UrlNamespace`).
    pub web_url: String,
    /// Bytes; 0 when OneDrive does not say.
    pub quota_total: u64,
    pub quota_used: u64,
    /// "normal", "nearing", "critical" or "exceeded".
    pub quota_state: String,
}

#[derive(Clone)]
pub struct GraphClient {
    http: reqwest::Client,
    tokens: Arc<dyn TokenSource>,
    base: String,
    drive_id: Option<String>,
    simple_upload_max: u64,
    chunk_size: usize,
    delta_top: Option<u32>,
    /// Shared across clones so concurrent callers respect the concurrency cap.
    limiter: Arc<tokio::sync::Semaphore>,
    /// Shared Retry-After deadline so one 429/503 pauses all queued requests together.
    throttle_until: Arc<std::sync::Mutex<Option<tokio::time::Instant>>>,
    /// Short-TTL cache of pre-authenticated `@microsoft.graph.downloadUrl` values.
    download_urls: Arc<std::sync::Mutex<DownloadUrlCache>>,
    download_url_ttl: Duration,
}

impl GraphClient {
    pub fn new(tokens: Arc<dyn TokenSource>) -> Result<Self> {
        Self::with_base(tokens, GRAPH_BASE)
    }

    pub fn with_base(tokens: Arc<dyn TokenSource>, base: &str) -> Result<Self> {
        // Reuse the process-wide shared HTTP/TLS client (ISV User-Agent, 30s connect,
        // 60s per-chunk read_timeout, capped idle pool) so multiple accounts and mount
        // engines do not duplicate rustls root stores or connection pools.
        let http = bd_auth::shared_http_client();
        Ok(Self {
            http,
            tokens,
            base: base.trim_end_matches('/').to_owned(),
            drive_id: None,
            simple_upload_max: SIMPLE_UPLOAD_MAX,
            chunk_size: CHUNK_SIZE,
            // Measured on a personal account of 67,000 files: 1,000 per page
            // halves the first read (177 s -> 80 s); above that, Graph caps
            // at 1,000 without an error.
            delta_top: Some(1000),
            limiter: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_REQUESTS)),
            throttle_until: Arc::new(std::sync::Mutex::new(None)),
            download_urls: Arc::new(std::sync::Mutex::new(DownloadUrlCache::default())),
            download_url_ttl: DOWNLOAD_URL_TTL,
        })
    }

    /// Overrides the cached download URL TTL (primarily for tests).
    pub fn with_download_url_ttl(mut self, ttl: Duration) -> Self {
        self.download_url_ttl = ttl;
        self
    }

    /// Targets a specific drive (SharePoint library) instead of `/me/drive`.
    pub fn for_drive(mut self, drive_id: impl Into<String>) -> Self {
        self.drive_id = Some(drive_id.into());
        self
    }

    /// Page size requested from the delta feed (`$top`). Graph accepts it
    /// without documenting a maximum; without it, a personal account serves
    /// about 200 items per page.
    pub fn with_delta_page_size(mut self, top: Option<u32>) -> Self {
        self.delta_top = top;
        self
    }

    /// Lower upload thresholds, to test sessions without large files.
    /// `chunk_size` must stay a multiple of 320 KiB against the real Graph.
    pub fn with_upload_limits(mut self, simple_upload_max: u64, chunk_size: usize) -> Self {
        self.simple_upload_max = simple_upload_max;
        self.chunk_size = chunk_size.max(1);
        self
    }

    fn drive_path(&self) -> String {
        match &self.drive_id {
            Some(id) => format!("{}/drives/{}", self.base, encode(id)),
            None => format!("{}/me/drive", self.base),
        }
    }

    pub async fn drive_info(&self) -> Result<DriveInfo> {
        #[derive(Deserialize)]
        struct Wire {
            id: String,
            #[serde(rename = "driveType", default)]
            drive_type: String,
            #[serde(rename = "webUrl", default)]
            web_url: String,
            owner: Option<Owner>,
        }
        #[derive(Deserialize)]
        struct Owner {
            user: Option<User>,
        }
        #[derive(Deserialize)]
        struct User {
            email: Option<String>,
            #[serde(rename = "displayName")]
            display_name: Option<String>,
        }
        let url = format!("{}?$select=id,driveType,owner,webUrl", self.drive_path());
        let body = self.get(&url).await?;
        let w: Wire = serde_json::from_slice(&body)?;
        let user = w.owner.and_then(|o| o.user);
        Ok(DriveInfo {
            kind: if w.drive_type == "personal" {
                AccountKind::Personal
            } else {
                AccountKind::Business
            },
            owner: user
                .and_then(|u| u.email.or(u.display_name))
                .unwrap_or_else(|| w.id.clone()),
            id: w.id,
            web_url: w.web_url,
        })
    }

    /// The owner of the drive and its storage, in one request.
    pub async fn account_info(&self) -> Result<AccountInfo> {
        let url = format!("{}?$select=id,driveType,owner,quota,webUrl", self.drive_path());
        let v: serde_json::Value = serde_json::from_slice(&self.get(&url).await?)?;
        let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_owned();
        let user = &v["owner"]["user"];
        Ok(AccountInfo {
            id: text(&v["id"]),
            name: text(&user["displayName"]),
            email: text(&user["email"]),
            drive_type: text(&v["driveType"]),
            web_url: text(&v["webUrl"]),
            quota_total: v["quota"]["total"].as_u64().unwrap_or(0),
            quota_used: v["quota"]["used"].as_u64().unwrap_or(0),
            quota_state: text(&v["quota"]["state"]),
        })
    }

    async fn get(&self, url: &str) -> Result<Vec<u8>> {
        let mut backoff = Duration::from_secs(2);
        for attempt in 1..=MAX_ATTEMPTS {
            let resp = self.send(true, || self.http.get(url)).await?;
            match resp.bytes().await {
                Ok(bytes) => return Ok(bytes.to_vec()),
                Err(e) if attempt < MAX_ATTEMPTS && (e.is_body() || e.is_timeout()) => {
                    tracing::warn!(attempt, error = %e, "body read interrupted, retrying");
                    bd_activity::waiting(bd_activity::Wait::Network, backoff);
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(GraphError::Throttled { attempts: MAX_ATTEMPTS })
    }

    /// Sends a request, retrying on 401 (once), 429 and 5xx (honouring
    /// `Retry-After`), and maps the error statuses the engine cares about.
    /// `build` is called again for each attempt; `auth` is `false` for
    /// pre-authenticated URLs (upload sessions), which must not get the token.
    async fn send(&self, auth: bool, build: impl Fn() -> reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let mut refreshed = false;
        let mut backoff = Duration::from_secs(2);
        for attempt in 1..=MAX_ATTEMPTS {
            // Respect any active Retry-After window reported by another concurrent request.
            let shared_wait = self
                .throttle_until
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .and_then(|until| until.checked_duration_since(tokio::time::Instant::now()));
            if let Some(d) = shared_wait {
                tokio::time::sleep(d).await;
            }
            let permit = self.limiter.acquire().await.ok();
            let mut req = build();
            if auth {
                req = req.bearer_auth(self.tokens.access_token().await?);
            }
            let sent = req.send().await;
            drop(permit);
            let resp = match sent {
                Ok(r) => r,
                Err(e)
                    if attempt < MAX_ATTEMPTS
                        && (e.is_timeout() || e.is_connect() || e.is_request()) =>
                {
                    tracing::warn!(attempt, error = %e, "network error, retrying");
                    bd_activity::waiting(bd_activity::Wait::Network, backoff);
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let status = resp.status();
            if status.is_success() {
                return Ok(resp);
            }
            match status {
                StatusCode::GONE => return Err(GraphError::DeltaTokenExpired),
                StatusCode::NOT_FOUND => return Err(GraphError::NotFound),
                StatusCode::CONFLICT => return Err(GraphError::NameConflict),
                StatusCode::PRECONDITION_FAILED => return Err(GraphError::PreconditionFailed),
                StatusCode::UNAUTHORIZED if auth && !refreshed => {
                    refreshed = true;
                    self.tokens.invalidate().await;
                    if attempt < MAX_ATTEMPTS {
                        continue;
                    }
                }
                StatusCode::UNAUTHORIZED if auth => {
                    let body = resp.text().await.unwrap_or_default();
                    return Err(GraphError::Auth(bd_auth::AuthError::Rejected {
                        code: "unauthorized".into(),
                        description: body.chars().take(300).collect(),
                    }));
                }
                _ => {}
            }
            let retryable = matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::REQUEST_TIMEOUT
                    | StatusCode::INTERNAL_SERVER_ERROR
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::GATEWAY_TIMEOUT
            );
            if retryable && attempt < MAX_ATTEMPTS {
                // Retry-After is honoured (integer/decimal seconds or HTTP-date, clamped to MAX_BACKOFF).
                let wait = resp
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_retry_after)
                    .map(|d| d.min(MAX_BACKOFF))
                    .unwrap_or_else(|| jittered(backoff));
                tracing::warn!(
                    attempt,
                    status = status.as_u16(),
                    wait_s = wait.as_secs(),
                    "Graph requested backoff"
                );
                // Share the Retry-After deadline so other in-flight/queued calls wait too.
                let until = tokio::time::Instant::now() + wait;
                {
                    let mut slot = self.throttle_until.lock().unwrap_or_else(|p| p.into_inner());
                    if slot.is_none_or(|cur| cur < until) {
                        *slot = Some(until);
                    }
                }
                // The person sees why nothing moves, and for how long.
                bd_activity::waiting(bd_activity::Wait::Throttled, wait);
                tokio::time::sleep(wait).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
            if retryable {
                return Err(GraphError::Throttled { attempts: MAX_ATTEMPTS });
            }
            let body = resp.text().await.unwrap_or_default();
            let (code, message) = parse_graph_error(&body);
            match status {
                StatusCode::FORBIDDEN => {
                    if matches!(code.as_deref(), Some("itemLocked" | "resourceLocked" | "locked")) {
                        return Err(GraphError::Locked(message));
                    }
                    if matches!(code.as_deref(), Some("quotaLimitReached")) {
                        return Err(GraphError::QuotaExceeded(message));
                    }
                    return Err(GraphError::AccessDenied(message));
                }
                StatusCode::LOCKED => return Err(GraphError::Locked(message)),
                StatusCode::INSUFFICIENT_STORAGE => return Err(GraphError::QuotaExceeded(message)),
                _ => {}
            }
            return Err(GraphError::Status {
                status: status.as_u16(),
                body: if message.is_empty() {
                    body.trim().chars().take(300).collect()
                } else {
                    message
                },
            });
        }
        Err(GraphError::Throttled { attempts: MAX_ATTEMPTS })
    }

    /// Fetches the current metadata for one item by ID (used to verify whether a
    /// `412 Precondition Failed` on upload was a SharePoint metadata-eTag bump with
    /// unchanged file bytes, rather than a real concurrent edit).
    pub async fn get_item(&self, id: &str) -> Result<RemoteItem> {
        let url = format!("{}?$select={DELTA_SELECT}", self.item_url(id));
        let body = self.get(&url).await?;
        parse_item(&body).map_err(Into::into)
    }

    fn evict_download_url(&self, id: &str) {
        let key = self.item_url(id);
        self.download_urls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&key);
    }

    /// Resolves and caches the pre-authenticated `@microsoft.graph.downloadUrl`
    /// for `id`. Returns `Ok(None)` when the endpoint does not expose a download
    /// URL (allowing callers to fall back to `/content`), and `Err(PreconditionFailed)`
    /// when `if_match` does not match the item's live `eTag`.
    async fn resolve_download_url(&self, id: &str, if_match: Option<&str>, force_refresh: bool) -> Result<Option<String>> {
        let key = self.item_url(id);
        if !force_refresh {
            if let Some(cached) = self
                .download_urls
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(&key, if_match)
            {
                return Ok(Some(cached));
            }
        } else {
            self.download_urls
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&key);
        }

        let meta_url = format!("{key}?$select=id,eTag,@microsoft.graph.downloadUrl");
        let body = match self.get(&meta_url).await {
            Ok(body) => body,
            // Some minimal servers/mocks only serve `/content` without item metadata.
            Err(GraphError::NotFound) => return Ok(None),
            Err(e) => return Err(e),
        };
        let v: serde_json::Value = match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => return Ok(None),
        };
        let live_etag = v["eTag"]
            .as_str()
            .filter(|e| !e.is_empty())
            .map(str::to_owned);
        if let Some(expected) = if_match.filter(|e| !e.is_empty()) {
            if let Some(actual) = live_etag.as_deref() {
                if actual != expected {
                    self.download_urls
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .remove(&key);
                    return Err(GraphError::PreconditionFailed);
                }
            }
        }
        let Some(download_url) = v["@microsoft.graph.downloadUrl"]
            .as_str()
            .filter(|u| !u.is_empty())
            .map(str::to_owned)
        else {
            return Ok(None);
        };
        let cached_etag = live_etag.or_else(|| if_match.filter(|e| !e.is_empty()).map(str::to_owned));
        self.download_urls.lock().unwrap_or_else(|p| p.into_inner()).insert(
            key,
            download_url.clone(),
            cached_etag,
            self.download_url_ttl,
        );
        Ok(Some(download_url))
    }

    /// Sends a range GET directly to a pre-authenticated storage URL without
    /// Bearer auth and without acquiring a Graph API `self.limiter` permit.
    async fn send_storage_range(
        &self,
        url: &str,
        range: &str,
        if_match: Option<&str>,
    ) -> Result<StorageRangeOutcome> {
        let mut backoff = Duration::from_secs(2);
        for attempt in 1..=MAX_ATTEMPTS {
            let mut req = self.http.get(url).header(header::RANGE, range);
            if let Some(etag) = if_match.filter(|e| !e.is_empty()) {
                req = req.header(header::IF_MATCH, etag);
            }
            let sent = req.send().await;
            let resp = match sent {
                Ok(r) => r,
                Err(e)
                    if attempt < MAX_ATTEMPTS
                        && (e.is_timeout() || e.is_connect() || e.is_request()) =>
                {
                    tracing::warn!(attempt, error = %e, "storage range network error, retrying");
                    bd_activity::waiting(bd_activity::Wait::Network, backoff);
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let status = resp.status();
            if status.is_success() {
                return Ok(StorageRangeOutcome::Ok(resp));
            }
            match status {
                StatusCode::PRECONDITION_FAILED => return Err(GraphError::PreconditionFailed),
                StatusCode::NOT_FOUND => return Err(GraphError::NotFound),
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::GONE => {
                    let body = resp.text().await.unwrap_or_default();
                    return Ok(StorageRangeOutcome::UrlExpired(status, body));
                }
                _ => {}
            }
            let retryable = matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::REQUEST_TIMEOUT
                    | StatusCode::INTERNAL_SERVER_ERROR
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::GATEWAY_TIMEOUT
            );
            if retryable && attempt < MAX_ATTEMPTS {
                let wait = resp
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_retry_after)
                    .map(|d| d.min(MAX_BACKOFF))
                    .unwrap_or_else(|| jittered(backoff));
                bd_activity::waiting(bd_activity::Wait::Throttled, wait);
                tokio::time::sleep(wait).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
            if retryable {
                return Err(GraphError::Throttled { attempts: MAX_ATTEMPTS });
            }
            let body = resp.text().await.unwrap_or_default();
            let (_, message) = parse_graph_error(&body);
            return Err(GraphError::Status {
                status: status.as_u16(),
                body: if message.is_empty() {
                    body.trim().chars().take(300).collect()
                } else {
                    message
                },
            });
        }
        Err(GraphError::Throttled { attempts: MAX_ATTEMPTS })
    }

    async fn read_range_body(
        mut resp: reqwest::Response,
        offset: u64,
        len: u64,
    ) -> std::result::Result<Vec<u8>, std::result::Result<reqwest::Error, GraphError>> {
        if resp.status() == StatusCode::OK {
            // Prevent O(N^2) re-downloads when a server ignores Range on large offsets.
            if offset > 4 * 1024 * 1024 {
                return Err(Err(GraphError::Status {
                    status: 200,
                    body: "server ignored Range header for high offset".into(),
                }));
            }
            let want = usize::try_from(len).unwrap_or(usize::MAX);
            let mut out = Vec::with_capacity(want.min(1024 * 1024));
            let mut skipped = 0u64;
            while out.len() < want {
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        limits::pace(Direction::Download, chunk.len() as u64).await;
                        let chunk_len = chunk.len() as u64;
                        if skipped.saturating_add(chunk_len) <= offset {
                            skipped += chunk_len;
                            continue;
                        }
                        let start_in_chunk = offset.saturating_sub(skipped) as usize;
                        skipped = skipped.saturating_add(chunk_len);
                        let avail = &chunk[start_in_chunk..];
                        let take = avail.len().min(want - out.len());
                        out.extend_from_slice(&avail[..take]);
                    }
                    Ok(None) => break,
                    Err(e) => return Err(Ok(e)),
                }
            }
            return Ok(out);
        }
        match resp.bytes().await {
            Ok(bytes) => {
                limits::pace(Direction::Download, bytes.len() as u64).await;
                Ok(bytes.to_vec())
            }
            Err(e) => Err(Ok(e)),
        }
    }

    async fn download_range_via_content(
        &self,
        id: &str,
        offset: u64,
        len: u64,
        range: &str,
        if_match: Option<&str>,
    ) -> Result<Vec<u8>> {
        let url = format!("{}/content", self.item_url(id));
        let mut backoff = Duration::from_secs(2);
        for attempt in 1..=MAX_ATTEMPTS {
            let resp = self
                .send(true, || {
                    let req = self.http.get(&url).header(header::RANGE, range);
                    match if_match {
                        Some(etag) if !etag.is_empty() => req.header(header::IF_MATCH, etag),
                        _ => req,
                    }
                })
                .await?;
            match Self::read_range_body(resp, offset, len).await {
                Ok(bytes) => return Ok(bytes),
                Err(Err(ge)) => return Err(ge),
                Err(Ok(e)) if attempt < MAX_ATTEMPTS && (e.is_body() || e.is_timeout()) => {
                    bd_activity::waiting(bd_activity::Wait::Network, backoff);
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(Ok(e)) => return Err(e.into()),
            }
        }
        Err(GraphError::Throttled { attempts: MAX_ATTEMPTS })
    }

    /// `len` bytes of a file's content from `offset` (fewer at its end).
    /// For on-demand files, which are fetched piece by piece.
    pub async fn download_range(&self, id: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.download_range_matching(id, offset, len, None).await
    }

    /// Like [`download_range`], additionally checking `If-Match` when an eTag is known
    /// so cross-version range splicing returns `PreconditionFailed`.
    ///
    /// Uses a cached pre-authenticated `@microsoft.graph.downloadUrl` when available
    /// so consecutive range reads avoid Graph redirect round-trips, Bearer auth, and
    /// `self.limiter` permits.
    pub async fn download_range_matching(
        &self,
        id: &str,
        offset: u64,
        len: u64,
        if_match: Option<&str>,
    ) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = offset.saturating_add(len - 1);
        let range = format!("bytes={offset}-{end}");

        if let Some(mut storage_url) = self.resolve_download_url(id, if_match, false).await? {
            let mut refreshed_url = false;
            let mut backoff = Duration::from_secs(2);
            for attempt in 1..=MAX_ATTEMPTS {
                match self.send_storage_range(&storage_url, &range, if_match).await {
                    Ok(StorageRangeOutcome::Ok(resp)) => {
                        match Self::read_range_body(resp, offset, len).await {
                            Ok(bytes) => return Ok(bytes),
                            Err(Err(ge)) => return Err(ge),
                            Err(Ok(e)) if attempt < MAX_ATTEMPTS && (e.is_body() || e.is_timeout()) => {
                                bd_activity::waiting(bd_activity::Wait::Network, backoff);
                                tokio::time::sleep(backoff).await;
                                backoff = (backoff * 2).min(MAX_BACKOFF);
                            }
                            Err(Ok(e)) => return Err(e.into()),
                        }
                    }
                    Ok(StorageRangeOutcome::UrlExpired(status, body)) => {
                        self.evict_download_url(id);
                        if !refreshed_url {
                            refreshed_url = true;
                            match self.resolve_download_url(id, if_match, true).await? {
                                Some(fresh_url) => {
                                    storage_url = fresh_url;
                                    continue;
                                }
                                None => {
                                    return self
                                        .download_range_via_content(id, offset, len, &range, if_match)
                                        .await;
                                }
                            }
                        }
                        let (_, message) = parse_graph_error(&body);
                        if status == StatusCode::FORBIDDEN {
                            return Err(GraphError::AccessDenied(message));
                        }
                        return Err(GraphError::Status {
                            status: status.as_u16(),
                            body: if message.is_empty() {
                                body.trim().chars().take(300).collect()
                            } else {
                                message
                            },
                        });
                    }
                    Err(GraphError::PreconditionFailed) => {
                        self.evict_download_url(id);
                        return Err(GraphError::PreconditionFailed);
                    }
                    Err(GraphError::NotFound) => {
                        self.evict_download_url(id);
                        return Err(GraphError::NotFound);
                    }
                    Err(e) => return Err(e),
                }
            }
            return Err(GraphError::Throttled { attempts: MAX_ATTEMPTS });
        }

        self.download_range_via_content(id, offset, len, &range, if_match).await
    }

    /// Downloads multiple `(offset, len)` ranges concurrently (up to `concurrency`
    /// in flight), returning their byte buffers in the same order as `ranges`.
    /// Primes the cached download URL once so all range requests share it.
    pub async fn download_ranges_matching(
        &self,
        id: &str,
        ranges: &[(u64, u64)],
        if_match: Option<&str>,
        concurrency: usize,
    ) -> Result<Vec<Vec<u8>>> {
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        if ranges.len() == 1 {
            let (offset, len) = ranges[0];
            return Ok(vec![self.download_range_matching(id, offset, len, if_match).await?]);
        }
        // Prime the cached download URL once before fanning out concurrent range fetches.
        let _ = self.resolve_download_url(id, if_match, false).await?;

        let max_in_flight = concurrency.max(1).min(ranges.len());
        let sem = Arc::new(tokio::sync::Semaphore::new(max_in_flight));
        let mut set = tokio::task::JoinSet::new();
        for (idx, &(offset, len)) in ranges.iter().enumerate() {
            let client = self.clone();
            let id = id.to_owned();
            let if_match = if_match.map(str::to_owned);
            let sem = sem.clone();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                let res = client
                    .download_range_matching(&id, offset, len, if_match.as_deref())
                    .await;
                (idx, res)
            });
        }
        let mut out = vec![Vec::new(); ranges.len()];
        while let Some(joined) = set.join_next().await {
            let (idx, res) = joined.map_err(|e| GraphError::Status {
                status: 500,
                body: format!("range fetch task failed: {e}"),
            })?;
            match res {
                Ok(bytes) => out[idx] = bytes,
                Err(e) => {
                    set.abort_all();
                    return Err(e);
                }
            }
        }
        Ok(out)
    }

    /// Read-only diagnostic: the raw description of an item given by its
    /// path, and of its first children, limited to the fields that say
    /// what it is (folder, file, OneNote package, shortcut…).
    pub async fn inspect_path(&self, path: &str) -> Result<(serde_json::Value, serde_json::Value)> {
        const FIELDS: &str = "id,name,size,folder,file,package,bundle,remoteItem,specialFolder";
        let encoded: Vec<String> = path.split('/').filter(|p| !p.is_empty()).map(encode).collect();
        let base = if encoded.is_empty() {
            format!("{}/root", self.drive_path())
        } else {
            format!("{}/root:/{}:", self.drive_path(), encoded.join("/"))
        };
        let item = serde_json::from_slice(&self.get(&format!("{base}?$select={FIELDS}")).await?)?;
        let children = match self.get(&format!("{base}/children?$select={FIELDS}&$top=10")).await {
            Ok(body) => serde_json::from_slice(&body)?,
            Err(e) => serde_json::json!({ "error": e.to_string() }),
        };
        Ok((item, children))
    }

    /// The drive of a SharePoint library, from the ids its "Sync" link gives.
    pub async fn library_drive(&self, host: &str, site_id: &str, web_id: &str, list_id: &str) -> Result<String> {
        let site = format!(
            "{}/sites/{},{},{}",
            self.base,
            encode(host),
            encode(site_id),
            encode(web_id)
        );
        let direct = self
            .get(&format!("{site}/lists/{}/drive?$select=id", encode(list_id)))
            .await;
        if let Ok(body) = &direct {
            let v: serde_json::Value = serde_json::from_slice(body)?;
            if let Some(id) = v["id"].as_str().filter(|id| !id.is_empty()) {
                return Ok(id.to_owned());
            }
        }
        // Some sites only answer through the list of their libraries.
        let body = self.get(&format!("{site}/drives?$select=id,sharePointIds")).await?;
        let v: serde_json::Value = serde_json::from_slice(&body)?;
        let found = v["value"].as_array().into_iter().flatten().find_map(|drive| {
            let list = drive["sharePointIds"]["listId"].as_str()?;
            list.trim_matches(|c| c == '{' || c == '}')
                .eq_ignore_ascii_case(list_id)
                .then(|| drive["id"].as_str().map(str::to_owned))?
        });
        match (found, direct) {
            (Some(id), _) if !id.is_empty() => Ok(id),
            (_, Err(e)) => Err(e),
            _ => Err(GraphError::NotFound),
        }
    }

    /// The address of an item on the OneDrive website.
    pub async fn web_url(&self, id: &str) -> Result<String> {
        Ok(self.item_web_actions(id).await?.view_online)
    }

    /// Native OneDrive / SharePoint URLs for View online, Share, Manage access,
    /// and Version history. Uses `sharepointIds` for SharePoint / OneDrive for
    /// Business dialogs and falls back to `webUrl` for Personal OneDrive.
    pub async fn item_web_actions(&self, id: &str) -> Result<ItemWebActions> {
        let body = self
            .get(&format!("{}?$select=id,webUrl,sharepointIds", self.item_url(id)))
            .await?;
        let v: serde_json::Value = serde_json::from_slice(&body)?;
        parse_item_web_actions(&v)
    }

    /// A link that lets others view an item, never change it. OneDrive
    /// gives back the same link when one of this kind already exists.
    /// `scope` is `organization` (people of the tenant) or `anonymous`.
    pub async fn view_link(&self, id: &str, scope: &str) -> Result<String> {
        let url = format!("{}/createLink", self.item_url(id));
        let body = serde_json::json!({ "type": "view", "scope": scope });
        let resp = self.send(true, || self.http.post(&url).json(&body)).await?;
        let v: serde_json::Value = serde_json::from_slice(&resp.bytes().await?)?;
        v["link"]["webUrl"]
            .as_str()
            .filter(|u| !u.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| GraphError::Status {
                status: 502,
                body: "missing link.webUrl in Graph response".into(),
            })
    }

    fn item_url(&self, id: &str) -> String {
        format!("{}/items/{}", self.drive_path(), encode(id))
    }

    /// Address of a child by its name: `/items/{parent}:/{name}:`.
    fn child_url(&self, parent_id: &str, name: &str) -> String {
        format!("{}/items/{}:/{}:", self.drive_path(), encode(parent_id), encode(name))
    }

    async fn item_from(resp: reqwest::Response) -> Result<RemoteItem> {
        Ok(parse_item(&resp.bytes().await?)?)
    }

    /// Queries an active upload session for the next expected byte offset so
    /// interrupted or duplicate chunks resume cleanly instead of discarding progress.
    async fn session_next_offset(&self, upload_url: &str) -> Option<u64> {
        #[derive(Deserialize)]
        struct Status {
            #[serde(rename = "nextExpectedRanges", default)]
            next_expected_ranges: Vec<String>,
        }
        let resp = self.http.get(upload_url).send().await.ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body = resp.bytes().await.ok()?;
        let status: Status = serde_json::from_slice(&body).ok()?;
        let first = status.next_expected_ranges.first()?;
        let start = first.split('-').next()?;
        start.parse::<u64>().ok()
    }

    /// Upload by session, in chunks: resumable, and memory bounded to one chunk.
    async fn upload_session(
        &self,
        create_url: String,
        if_match: Option<&str>,
        conflict: &str,
        src: &Path,
        size: u64,
    ) -> Result<RemoteItem> {
        #[derive(Deserialize)]
        struct Session {
            #[serde(rename = "uploadUrl")]
            upload_url: String,
        }
        let body = serde_json::json!({ "item": { "@microsoft.graph.conflictBehavior": conflict } });
        let resp = self
            .send(true, || {
                let req = self.http.post(&create_url).json(&body);
                match if_match {
                    Some(etag) => req.header(header::IF_MATCH, etag),
                    None => req,
                }
            })
            .await?;
        let session: Session = serde_json::from_slice(&resp.bytes().await?)?;

        let mut file = tokio::fs::File::open(src).await?;
        let mut offset = 0u64;
        let mut resyncs = 0u32;
        loop {
            file.seek(std::io::SeekFrom::Start(offset)).await?;
            let want = (size - offset).min(self.chunk_size as u64) as usize;
            let mut buf = vec![0u8; want];
            if let Err(e) = file.read_exact(&mut buf).await {
                let _ = self.http.delete(&session.upload_url).send().await;
                return Err(e.into());
            }
            let range = format!("bytes {}-{}/{}", offset, offset + want as u64 - 1, size);
            // Zero-copy conversion from Vec into Bytes (halves peak upload RAM).
            let chunk = bytes::Bytes::from(buf);
            limits::pace(Direction::Upload, want as u64).await;
            let resp = self
                .send(false, || {
                    self.http
                        .put(&session.upload_url)
                        .header(header::CONTENT_RANGE, &range)
                        .header(header::CONTENT_LENGTH, want)
                        .body(chunk.clone())
                })
                .await;
            let resp = match resp {
                Ok(r) => {
                    resyncs = 0;
                    r
                }
                Err(e) => {
                    let recoverable = matches!(
                        e,
                        GraphError::NameConflict
                            | GraphError::Http(_)
                            | GraphError::Status { status: 416, .. }
                    );
                    if recoverable && resyncs < 4 {
                        if let Some(next_start) = self.session_next_offset(&session.upload_url).await {
                            if next_start < size && (next_start != offset || matches!(e, GraphError::Http(_))) {
                                resyncs += 1;
                                offset = next_start;
                                bd_activity::progress(&src.to_string_lossy(), offset);
                                continue;
                            }
                        }
                    }
                    // Release the session on the server; the upload will restart from scratch.
                    let _ = self.http.delete(&session.upload_url).send().await;
                    return Err(e);
                }
            };
            offset += want as u64;
            bd_activity::progress(&src.to_string_lossy(), offset);
            if offset >= size {
                return Self::item_from(resp).await;
            }
        }
    }
}

/// Extracts `(error.code, error.message)` from a Graph JSON or HTML error body,
/// falling back to a bounded single-line slice.
fn parse_graph_error(body: &str) -> (Option<String>, String) {
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(body) {
        let err = &v["error"];
        let code = err["code"].as_str().map(str::to_owned);
        if let Some(msg) = err["message"].as_str().filter(|m| !m.is_empty()) {
            return (code, msg.chars().take(800).collect());
        }
        if let Some(c) = &code {
            return (code.clone(), c.clone());
        }
    }
    if let Some(title) = extract_html_title(body) {
        return (None, title);
    }
    let fallback: String = body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
    (None, fallback)
}

fn extract_html_title(body: &str) -> Option<String> {
    let lower = body.to_ascii_lowercase();
    let start = lower.find("<title>")? + "<title>".len();
    let end = lower[start..].find("</title>")? + start;
    let title = body[start..end].split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty()).then(|| title.chars().take(200).collect())
}

/// Parses `Retry-After` headers as integer/decimal seconds or an RFC 7231 IMF-fixdate.
fn parse_retry_after(raw: &str) -> Option<Duration> {
    let trimmed = raw.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            return Some(Duration::from_secs_f64(secs.min(3600.0)));
        }
    }
    // RFC 7231 IMF-fixdate: "Sun, 06 Nov 1994 08:49:37 GMT"
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 6 && parts[5].eq_ignore_ascii_case("GMT") {
        let day: i64 = parts[1].parse().ok()?;
        let month: i64 = match parts[2] {
            "Jan" => 1,
            "Feb" => 2,
            "Mar" => 3,
            "Apr" => 4,
            "May" => 5,
            "Jun" => 6,
            "Jul" => 7,
            "Aug" => 8,
            "Sep" => 9,
            "Oct" => 10,
            "Nov" => 11,
            "Dec" => 12,
            _ => return None,
        };
        let year: i64 = parts[3].parse().ok()?;
        let mut hms = parts[4].split(':');
        let hour: i64 = hms.next()?.parse().ok()?;
        let min: i64 = hms.next()?.parse().ok()?;
        let sec: i64 = hms.next()?.parse().ok()?;
        // Civil-to-days (Howard Hinnant's algorithm).
        let y = year - i64::from(month <= 2);
        let era = y.div_euclid(400);
        let yoe = y.rem_euclid(400);
        let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        let target = days * 86_400 + hour * 3600 + min * 60 + sec;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_secs() as i64;
        return Some(Duration::from_secs(target.saturating_sub(now).max(0) as u64));
    }
    None
}

fn encode(segment: &str) -> String {
    percent_encoding::utf8_percent_encode(segment, percent_encoding::NON_ALPHANUMERIC).to_string()
}

/// Adds ±20% jitter derived from subsec nanos so concurrent retries don't synchronize.
fn jittered(base: Duration) -> Duration {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    // Factor in [0.80, 1.20].
    let pct = 80 + (nanos % 41) as u64;
    Duration::from_millis((base.as_millis() as u64).saturating_mul(pct) / 100).max(Duration::from_millis(200))
}

/// Ensures a delta continuation URL points to the same origin as `base` before
/// attaching the user's Bearer token.
fn same_origin(base: &str, candidate: &str) -> bool {
    fn origin(u: &str) -> Option<(&str, &str)> {
        let (scheme, rest) = u.split_once("://")?;
        let authority = rest.split(['/', '?', '#']).next()?;
        Some((scheme, authority))
    }
    match (origin(base), origin(candidate)) {
        (Some((s1, a1)), Some((s2, a2))) => s1.eq_ignore_ascii_case(s2) && a1.eq_ignore_ascii_case(a2),
        _ => false,
    }
}

#[async_trait]
impl RemoteDrive for GraphClient {
    async fn download(&mut self, id: &str, dest: &Path) -> Result<()> {
        // Graph answers with a redirect to a pre-authenticated URL; reqwest
        // follows it without sending the token there. Content goes to disk block by block.
        let url = format!("{}/content", self.item_url(id));
        let mut backoff = Duration::from_secs(2);
        for attempt in 1..=MAX_ATTEMPTS {
            let mut resp = self.send(true, || self.http.get(&url)).await?;
            let mut file = tokio::fs::File::create(dest).await?;
            let write_res: Result<()> = async {
                while let Some(chunk) = resp.chunk().await? {
                    file.write_all(&chunk).await?;
                    limits::pace(Direction::Download, chunk.len() as u64).await;
                }
                file.sync_all().await?;
                Ok(())
            }
            .await;
            match write_res {
                Ok(()) => return Ok(()),
                Err(e) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(dest).await;
                    let retryable = matches!(&e, GraphError::Http(err) if err.is_body() || err.is_timeout());
                    if retryable && attempt < MAX_ATTEMPTS {
                        tracing::warn!(attempt, error = %e, "download interrupted, retrying");
                        bd_activity::waiting(bd_activity::Wait::Network, backoff);
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        Err(GraphError::Throttled { attempts: MAX_ATTEMPTS })
    }

    async fn upload_new(&mut self, parent_id: &str, name: &str, src: &Path) -> Result<RemoteItem> {
        let size = tokio::fs::metadata(src).await?.len();
        let base = self.child_url(parent_id, name);
        if size > 0 && size > self.simple_upload_max {
            return self
                .upload_session(format!("{base}/createUploadSession"), None, "fail", src, size)
                .await;
        }
        let content = bytes::Bytes::from(tokio::fs::read(src).await?);
        limits::pace(Direction::Upload, content.len() as u64).await;
        let url = format!("{base}/content?@microsoft.graph.conflictBehavior=fail");
        let resp = self
            .send(true, || {
                self.http
                    .put(&url)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::CONTENT_LENGTH, content.len())
                    .body(content.clone())
            })
            .await?;
        Self::item_from(resp).await
    }

    async fn upload_replace(&mut self, id: &str, if_match: &str, src: &Path) -> Result<RemoteItem> {
        self.evict_download_url(id);
        let size = tokio::fs::metadata(src).await?.len();
        let base = self.item_url(id);
        let etag = (!if_match.is_empty()).then_some(if_match);
        if size > 0 && size > self.simple_upload_max {
            return self
                .upload_session(
                    format!("{base}/createUploadSession"),
                    etag,
                    "replace",
                    src,
                    size,
                )
                .await;
        }
        let content = bytes::Bytes::from(tokio::fs::read(src).await?);
        limits::pace(Direction::Upload, content.len() as u64).await;
        let url = format!("{base}/content");
        let resp = self
            .send(true, || {
                let req = self
                    .http
                    .put(&url)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::CONTENT_LENGTH, content.len())
                    .body(content.clone());
                match etag {
                    Some(e) => req.header(header::IF_MATCH, e),
                    None => req,
                }
            })
            .await?;
        Self::item_from(resp).await
    }

    async fn create_folder(&mut self, parent_id: &str, name: &str) -> Result<RemoteItem> {
        let url = format!("{}/children", self.item_url(parent_id));
        let body = serde_json::json!({
            "name": name,
            "folder": {},
            "@microsoft.graph.conflictBehavior": "fail",
        });
        let resp = self.send(true, || self.http.post(&url).json(&body)).await?;
        Self::item_from(resp).await
    }

    async fn move_item(&mut self, id: &str, new_parent_id: &str, new_name: &str) -> Result<RemoteItem> {
        self.evict_download_url(id);
        let url = self.item_url(id);
        let body = serde_json::json!({
            "name": new_name,
            "parentReference": { "id": new_parent_id },
        });
        // No conflictBehavior here: for a move, Graph already refuses by
        // default (409 nameAlreadyExists) if the name is taken at the destination.
        let resp = self.send(true, || self.http.patch(&url).json(&body)).await?;
        Self::item_from(resp).await
    }

    async fn delete(&mut self, id: &str, if_match: Option<&str>) -> Result<()> {
        self.evict_download_url(id);
        let url = self.item_url(id);
        self.send(true, || {
            let req = self.http.delete(&url);
            match if_match {
                Some(etag) => req.header(header::IF_MATCH, etag),
                None => req,
            }
        })
        .await?;
        Ok(())
    }

    async fn has_children(&mut self, id: &str) -> Result<bool> {
        let url = format!("{}/children?$select=id&$top=1", self.item_url(id));
        let body = self.get(&url).await?;
        let v: serde_json::Value = serde_json::from_slice(&body)?;
        Ok(v["value"].as_array().is_some_and(|arr| !arr.is_empty()))
    }
}

#[async_trait]
impl DeltaSource for GraphClient {
    async fn delta_page(&mut self, link: Option<&str>) -> Result<DeltaPage> {
        let mut first;
        let url = match link {
            Some(l) => {
                if !same_origin(&self.base, l) {
                    return Err(GraphError::Status {
                        status: 400,
                        body: "refusing to send credentials to delta link with unexpected origin".into(),
                    });
                }
                l
            }
            None => {
                first = format!("{}/root/delta?$select={}", self.drive_path(), DELTA_SELECT);
                if let Some(top) = self.delta_top {
                    first.push_str(&format!("&$top={top}"));
                }
                &first
            }
        };
        let body = self.get(url).await?;
        Ok(parse_delta_page(&body)?)
    }
}

fn parse_item_web_actions(v: &serde_json::Value) -> Result<ItemWebActions> {
    let view_online = v["webUrl"]
        .as_str()
        .filter(|u| !u.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| GraphError::Status {
            status: 502,
            body: "missing webUrl in Graph response".into(),
        })?;
    let sp = &v["sharepointIds"];
    let site = sp["siteUrl"].as_str().unwrap_or_default().trim_end_matches('/');
    let list = sp["listId"]
        .as_str()
        .unwrap_or_default()
        .trim_matches(|c| c == '{' || c == '}');
    let item_id = sp["listItemId"].as_str().unwrap_or_default().trim();
    let (share, manage_access, version_history) =
        if site.starts_with("https://") && !list.is_empty() && !item_id.is_empty() {
            (
                format!("{site}/_layouts/15/sharedialog.aspx?listId={list}&listItemId={item_id}&clientId=sharePoint&ma=0"),
                format!("{site}/_layouts/15/sharedialog.aspx?listId={list}&listItemId={item_id}&clientId=sharePoint&ma=1"),
                format!("{site}/_layouts/15/Versions.aspx?list=%7B{list}%7D&ID={item_id}"),
            )
        } else {
            (view_online.clone(), view_online.clone(), view_online.clone())
        };
    Ok(ItemWebActions {
        view_online,
        share,
        manage_access,
        version_history,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn item_web_actions_builds_sharepoint_dialogs() {
        let v = serde_json::json!({
            "id": "01ABC",
            "webUrl": "https://contoso.sharepoint.com/sites/Team/Documents/Plan.xlsx",
            "sharepointIds": {
                "siteUrl": "https://contoso.sharepoint.com/sites/Team/",
                "listId": "{11111111-2222-3333-4444-555555555555}",
                "listItemId": "42"
            }
        });
        let a = parse_item_web_actions(&v).unwrap();
        assert_eq!(a.view_online, "https://contoso.sharepoint.com/sites/Team/Documents/Plan.xlsx");
        assert_eq!(
            a.share,
            "https://contoso.sharepoint.com/sites/Team/_layouts/15/sharedialog.aspx?listId=11111111-2222-3333-4444-555555555555&listItemId=42&clientId=sharePoint&ma=0"
        );
        assert_eq!(
            a.manage_access,
            "https://contoso.sharepoint.com/sites/Team/_layouts/15/sharedialog.aspx?listId=11111111-2222-3333-4444-555555555555&listItemId=42&clientId=sharePoint&ma=1"
        );
        assert_eq!(
            a.version_history,
            "https://contoso.sharepoint.com/sites/Team/_layouts/15/Versions.aspx?list=%7B11111111-2222-3333-4444-555555555555%7D&ID=42"
        );
    }

    #[test]
    fn item_web_actions_falls_back_to_web_url_on_personal_drive() {
        let v = serde_json::json!({
            "id": "ABC123",
            "webUrl": "https://1drv.ms/x/s!Example"
        });
        let a = parse_item_web_actions(&v).unwrap();
        assert_eq!(a.view_online, "https://1drv.ms/x/s!Example");
        assert_eq!(a.share, "https://1drv.ms/x/s!Example");
        assert_eq!(a.manage_access, "https://1drv.ms/x/s!Example");
        assert_eq!(a.version_history, "https://1drv.ms/x/s!Example");
    }

    #[test]
    fn item_web_actions_errors_without_web_url() {
        let v = serde_json::json!({ "id": "ABC123" });
        assert!(parse_item_web_actions(&v).is_err());
    }

    #[tokio::test]
    async fn download_range_reuses_cached_url_without_bearer_or_limiter() {
        use bd_auth::StaticToken;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let storage_url = format!("{}/storage/blob-1", server.uri());

        Mock::given(method("GET"))
            .and(path("/me/drive/items/ITEM1"))
            .and(header("authorization", "Bearer secret-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "ITEM1",
                "eTag": "etag-v1",
                "@microsoft.graph.downloadUrl": storage_url,
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/storage/blob-1"))
            .and(header("range", "bytes=0-3"))
            .and(header("if-match", "etag-v1"))
            .respond_with(ResponseTemplate::new(206).set_body_bytes(b"abcd".to_vec()))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/storage/blob-1"))
            .and(header("range", "bytes=4-7"))
            .and(header("if-match", "etag-v1"))
            .respond_with(ResponseTemplate::new(206).set_body_bytes(b"efgh".to_vec()))
            .expect(1)
            .mount(&server)
            .await;

        let client = GraphClient::with_base(Arc::new(StaticToken("secret-token".into())), &server.uri()).unwrap();

        let first = client
            .download_range_matching("ITEM1", 0, 4, Some("etag-v1"))
            .await
            .unwrap();
        assert_eq!(first, b"abcd");

        // Exhaust all Graph API concurrency permits: cached storage range reads must still proceed.
        let _held = client
            .limiter
            .acquire_many(MAX_CONCURRENT_REQUESTS as u32)
            .await
            .unwrap();
        let second = tokio::time::timeout(
            Duration::from_secs(2),
            client.download_range_matching("ITEM1", 4, 4, Some("etag-v1")),
        )
        .await
        .expect("cached range read must not block on Graph API limiter")
        .unwrap();
        assert_eq!(second, b"efgh");

        // Verify Bearer auth was never sent to the pre-authenticated storage URL.
        let leaked = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.url.path() == "/storage/blob-1" && r.headers.contains_key("authorization"));
        assert!(!leaked, "Bearer token must never be sent to pre-authenticated storage URL");
    }

    #[tokio::test]
    async fn download_url_cache_expires_after_ttl() {
        use bd_auth::StaticToken;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let url1 = format!("{}/storage/v1", server.uri());
        let url2 = format!("{}/storage/v2", server.uri());

        Mock::given(method("GET"))
            .and(path("/me/drive/items/TTL1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "TTL1",
                "eTag": "e1",
                "@microsoft.graph.downloadUrl": url1,
            })))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/me/drive/items/TTL1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "TTL1",
                "eTag": "e1",
                "@microsoft.graph.downloadUrl": url2,
            })))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/storage/v1"))
            .respond_with(ResponseTemplate::new(206).set_body_bytes(b"1111".to_vec()))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/storage/v2"))
            .respond_with(ResponseTemplate::new(206).set_body_bytes(b"2222".to_vec()))
            .expect(1)
            .mount(&server)
            .await;

        let client = GraphClient::with_base(Arc::new(StaticToken("tok".into())), &server.uri())
            .unwrap()
            .with_download_url_ttl(Duration::from_millis(40));

        assert_eq!(
            client.download_range_matching("TTL1", 0, 4, Some("e1")).await.unwrap(),
            b"1111"
        );
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(
            client.download_range_matching("TTL1", 0, 4, Some("e1")).await.unwrap(),
            b"2222"
        );
    }

    #[tokio::test]
    async fn download_url_refreshes_once_on_401_403_410_and_checks_412() {
        use bd_auth::StaticToken;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for status in [401u16, 403, 410] {
            let server = MockServer::start().await;
            let stale_url = format!("{}/storage/stale", server.uri());
            let fresh_url = format!("{}/storage/fresh", server.uri());

            Mock::given(method("GET"))
                .and(path("/me/drive/items/EXP"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "EXP",
                    "eTag": "e1",
                    "@microsoft.graph.downloadUrl": stale_url,
                })))
                .up_to_n_times(1)
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/me/drive/items/EXP"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "EXP",
                    "eTag": "e1",
                    "@microsoft.graph.downloadUrl": fresh_url,
                })))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/storage/stale"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/storage/fresh"))
                .respond_with(ResponseTemplate::new(206).set_body_bytes(b"ok!!".to_vec()))
                .expect(1)
                .mount(&server)
                .await;

            let client = GraphClient::with_base(Arc::new(StaticToken("tok".into())), &server.uri()).unwrap();
            let got = client
                .download_range_matching("EXP", 0, 4, Some("e1"))
                .await
                .unwrap();
            assert_eq!(got, b"ok!!", "failed refresh on status {status}");
        }

        // 412 Precondition Failed must invalidate the cache and return PreconditionFailed.
        let server = MockServer::start().await;
        let storage_url = format!("{}/storage/v1", server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive/items/PRE"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "PRE",
                "eTag": "e1",
                "@microsoft.graph.downloadUrl": storage_url,
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/storage/v1"))
            .respond_with(ResponseTemplate::new(412))
            .expect(1)
            .mount(&server)
            .await;

        let client = GraphClient::with_base(Arc::new(StaticToken("tok".into())), &server.uri()).unwrap();
        let err = client
            .download_range_matching("PRE", 0, 4, Some("e1"))
            .await
            .unwrap_err();
        assert!(matches!(err, GraphError::PreconditionFailed));
        assert!(
            client
                .download_urls
                .lock()
                .unwrap()
                .entries
                .is_empty(),
            "412 must evict cached download URL"
        );
    }

    #[tokio::test]
    async fn download_ranges_matching_pipelines_chunks_in_order() {
        use bd_auth::StaticToken;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let storage_url = format!("{}/storage/big", server.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive/items/BIG"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "BIG",
                "eTag": "ebig",
                "@microsoft.graph.downloadUrl": storage_url,
            })))
            .expect(1)
            .mount(&server)
            .await;

        for (i, (start, end, body)) in [
            (0u64, 3u64, b"0000"),
            (4, 7, b"1111"),
            (8, 11, b"2222"),
            (12, 15, b"3333"),
        ]
        .into_iter()
        .enumerate()
        {
            Mock::given(method("GET"))
                .and(path("/storage/big"))
                .and(header("range", format!("bytes={start}-{end}").as_str()))
                .respond_with(
                    ResponseTemplate::new(206)
                        .set_body_bytes(body.to_vec())
                        .set_delay(Duration::from_millis((4 - i as u64) * 15)),
                )
                .expect(1)
                .mount(&server)
                .await;
        }

        let client = GraphClient::with_base(Arc::new(StaticToken("tok".into())), &server.uri()).unwrap();
        let chunks = client
            .download_ranges_matching("BIG", &[(0, 4), (4, 4), (8, 4), (12, 4)], Some("ebig"), 4)
            .await
            .unwrap();
        assert_eq!(
            chunks,
            vec![b"0000".to_vec(), b"1111".to_vec(), b"2222".to_vec(), b"3333".to_vec()]
        );
    }
}
