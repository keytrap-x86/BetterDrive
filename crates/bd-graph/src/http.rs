use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bd_auth::TokenSource;
use bd_model::{AccountKind, DeltaPage};
use reqwest::{header, StatusCode};
use serde::Deserialize;

use std::path::Path;

use bd_model::RemoteItem;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter};

use crate::limits::{self, Direction};
use crate::wire::{parse_children_page, parse_delta_page, parse_item, parse_items_page, ChildrenPage};
use crate::{
    CancelToken, DeltaSource, DownloadExpectation, DownloadReceipt, GraphError, PushSubscriptionSource, RemoteDrive,
    Result, SocketIoSubscription,
};

/// Races `fut` against an optional [`CancelToken`] so active HTTP streams and waits abort immediately.
async fn run_cancellable<F, T>(cancel: Option<&CancelToken>, fut: F) -> Result<T>
where
    F: std::future::Future<Output = T>,
{
    let Some(token) = cancel else {
        return Ok(fut.await);
    };
    if token.is_cancelled() {
        return Err(GraphError::Cancelled);
    }
    tokio::select! {
        biased;
        () = token.cancelled() => Err(GraphError::Cancelled),
        res = fut => Ok(res),
    }
}

/// Above this, an upload session is used (Microsoft recommends 10 MiB per chunk).
const SIMPLE_UPLOAD_MAX: u64 = 4 * 1024 * 1024;
/// Chunk size: 10 MiB, a multiple of 320 KiB as Graph requires.
const CHUNK_SIZE: usize = 10 * 1024 * 1024;
/// Write buffer size for streaming downloaded HTTP chunks to disk.
const DOWNLOAD_WRITE_BUFFER_BYTES: usize = 256 * 1024;

pub const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0";

const MAX_ATTEMPTS: u32 = 8;
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// Cap concurrent Graph HTTP requests so bulk folder operations never flood Microsoft Graph.
const MAX_CONCURRENT_REQUESTS: usize = 6;
/// Conservative TTL for cached pre-authenticated download URLs (Microsoft Graph URLs live ~1 hour).
const DOWNLOAD_URL_TTL: Duration = Duration::from_secs(15 * 60);
/// Upper bound on cached pre-authenticated download URLs per client.
const DOWNLOAD_URL_CACHE_CAPACITY: usize = 256;
/// Default bounded concurrency for pipelined multi-chunk range downloads.
pub const DOWNLOAD_PIPELINE_CONCURRENCY: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DownloadUrlKey {
    item_id: String,
    if_match: Option<String>,
}

#[derive(Clone)]
struct CachedDownloadUrl {
    url: String,
    expires_at: tokio::time::Instant,
    seq: u64,
}

impl std::fmt::Debug for CachedDownloadUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedDownloadUrl")
            .field("url", &bd_log::redact::sanitize_url(&self.url))
            .field("expires_at", &self.expires_at)
            .field("seq", &self.seq)
            .finish()
    }
}

fn sanitize_reqwest_err(e: &reqwest::Error) -> String {
    bd_log::redact::sanitize_http_error(&e.to_string(), e.url().map(|u| u.as_str()))
}

#[derive(Default)]
struct DownloadUrlCache {
    entries: HashMap<DownloadUrlKey, CachedDownloadUrl>,
    next_seq: u64,
}

impl DownloadUrlCache {
    fn get(&mut self, key: &DownloadUrlKey, now: tokio::time::Instant) -> Option<String> {
        let expired = self.entries.get(key).is_some_and(|entry| entry.expires_at <= now);
        if expired {
            self.entries.remove(key);
            return None;
        }
        self.entries.get(key).map(|entry| entry.url.clone())
    }

    fn insert(&mut self, key: DownloadUrlKey, url: String, ttl: Duration, now: tokio::time::Instant) {
        if ttl.is_zero() {
            self.entries.remove(&key);
            return;
        }
        if !self.entries.contains_key(&key) && self.entries.len() >= DOWNLOAD_URL_CACHE_CAPACITY {
            self.entries.retain(|_, entry| entry.expires_at > now);
            while self.entries.len() >= DOWNLOAD_URL_CACHE_CAPACITY {
                if let Some(oldest_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, entry)| entry.seq)
                    .map(|(k, _)| k.clone())
                {
                    self.entries.remove(&oldest_key);
                } else {
                    break;
                }
            }
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        self.entries.insert(
            key,
            CachedDownloadUrl {
                url,
                expires_at: now + ttl,
                seq,
            },
        );
    }

    fn remove(&mut self, key: &DownloadUrlKey) {
        self.entries.remove(key);
    }

    fn remove_if_url(&mut self, key: &DownloadUrlKey, url: &str) {
        if self.entries.get(key).is_some_and(|entry| entry.url == url) {
            self.entries.remove(key);
        }
    }

    fn remove_item(&mut self, item_id: &str) {
        self.entries.retain(|k, _| k.item_id != item_id);
    }
}

const DELTA_SELECT: &str =
    "id,name,size,eTag,cTag,lastModifiedDateTime,parentReference,folder,file,package,deleted,root,shared,publication,remoteItem";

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
    /// Graph can omit the quota or individual byte counts. Zero is a reported value.
    pub quota_total: Option<u64>,
    pub quota_used: Option<u64>,
    pub quota_remaining: Option<u64>,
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
    initial_backoff: Duration,
    /// Shared across clones so concurrent callers respect the concurrency cap.
    limiter: Arc<tokio::sync::Semaphore>,
    /// Shared Retry-After deadline so one 429/503 pauses all queued requests together.
    throttle_until: Arc<std::sync::Mutex<Option<tokio::time::Instant>>>,
    /// Shared cache of pre-authenticated CDN download URLs keyed by `(item_id, if_match)`.
    download_urls: Arc<std::sync::Mutex<DownloadUrlCache>>,
    /// TTL for cached pre-authenticated download URLs.
    download_url_ttl: Duration,
}

impl GraphClient {
    pub fn new(tokens: Arc<dyn TokenSource>) -> Result<Self> {
        Self::with_base(tokens, GRAPH_BASE)
    }

    /// Creates a [`GraphClient`] targeting the Microsoft Graph base URL from `policy`.
    pub fn from_policy(tokens: Arc<dyn TokenSource>, policy: &bd_auth::policy::EnterprisePolicy) -> Result<Self> {
        Self::with_base(tokens, &policy.graph_base_url)
    }

    /// Configured Microsoft Graph API base URL.
    pub fn base(&self) -> &str {
        &self.base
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
            initial_backoff: Duration::from_secs(2),
            limiter: Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_REQUESTS)),
            throttle_until: Arc::new(std::sync::Mutex::new(None)),
            download_urls: Arc::new(std::sync::Mutex::new(DownloadUrlCache::default())),
            download_url_ttl: DOWNLOAD_URL_TTL,
        })
    }

    /// Targets a specific drive (SharePoint library) instead of `/me/drive`.
    pub fn for_drive(mut self, drive_id: impl Into<String>) -> Self {
        self.drive_id = Some(drive_id.into());
        self.download_urls = Arc::new(std::sync::Mutex::new(DownloadUrlCache::default()));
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

    /// Overrides the TTL of cached pre-authenticated download URLs (for tests).
    pub fn with_download_url_ttl(mut self, ttl: Duration) -> Self {
        self.download_url_ttl = ttl;
        self
    }

    /// Overrides the initial retry backoff (default: 2 s), for fast deterministic tests.
    pub fn with_retry_backoff(mut self, initial: Duration) -> Self {
        self.initial_backoff = initial;
        self
    }

    fn drive_path(&self) -> String {
        match &self.drive_id {
            Some(id) => format!("{}/drives/{}", self.base, encode(id)),
            None => format!("{}/me/drive", self.base),
        }
    }

    /// Requests a direct Microsoft Graph Socket.IO push-notification endpoint
    /// (`/me/drive/root/subscriptions/socketIo` or `/drives/{drive_id}/root/subscriptions/socketIo`).
    pub async fn socket_io_subscription(&self) -> Result<SocketIoSubscription> {
        #[derive(Deserialize)]
        struct Wire {
            #[serde(default)]
            id: Option<String>,
            #[serde(rename = "notificationUrl", default)]
            notification_url: String,
            #[serde(rename = "expirationDateTime", default)]
            expiration_date_time: Option<String>,
        }
        let url = format!("{}/root/subscriptions/socketIo", self.drive_path());
        let body = self.get(&url).await?;
        let w: Wire = serde_json::from_slice(&body)?;
        if w.notification_url.trim().is_empty() {
            return Err(GraphError::Status {
                status: 502,
                body: "missing notificationUrl in Graph socketIo subscription response".into(),
            });
        }
        Ok(SocketIoSubscription {
            id: w.id.filter(|s| !s.is_empty()),
            notification_url: w.notification_url,
            expiration_date_time: w.expiration_date_time.filter(|s| !s.is_empty()),
        })
    }

    /// Returns the remaining shared `Retry-After` throttle duration, if any.
    pub fn throttle_remaining(&self) -> Option<Duration> {
        self.throttle_until
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .and_then(|until| until.checked_duration_since(tokio::time::Instant::now()))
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
        let quota = &v["quota"];
        Ok(AccountInfo {
            id: text(&v["id"]),
            name: text(&user["displayName"]),
            email: text(&user["email"]),
            drive_type: text(&v["driveType"]),
            web_url: text(&v["webUrl"]),
            quota_total: quota["total"].as_u64(),
            quota_used: quota["used"].as_u64(),
            // Graph reports a signed Int64. A negative balance leaves no writable space.
            quota_remaining: quota["remaining"].as_i64().map(|bytes| bytes.max(0) as u64),
            quota_state: text(&quota["state"]),
        })
    }

    async fn get(&self, url: &str) -> Result<Vec<u8>> {
        let mut backoff = Duration::from_secs(2);
        for attempt in 1..=MAX_ATTEMPTS {
            let resp = self.send(true, || self.http.get(url)).await?;
            match resp.bytes().await {
                Ok(bytes) => return Ok(bytes.to_vec()),
                Err(e) if attempt < MAX_ATTEMPTS && (e.is_body() || e.is_decode() || e.is_timeout()) => {
                    tracing::warn!(attempt, error = %sanitize_reqwest_err(&e), "body read interrupted, retrying");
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
        self.send_cancellable(auth, None, build).await
    }

    async fn send_cancellable(
        &self,
        auth: bool,
        cancel: Option<&CancelToken>,
        build: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        let started = tokio::time::Instant::now();
        let mut refreshed = false;
        let mut backoff = Duration::from_secs(2);
        let mut throttle_wait_ms = 0u64;
        let mut sem_wait_ms = 0u64;
        for attempt in 1..=MAX_ATTEMPTS {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(GraphError::Cancelled);
            }
            // Respect any active Retry-After window reported by another concurrent request.
            let shared_wait = self
                .throttle_until
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .and_then(|until| until.checked_duration_since(tokio::time::Instant::now()));
            if let Some(d) = shared_wait {
                throttle_wait_ms = throttle_wait_ms.saturating_add(d.as_millis() as u64);
                run_cancellable(cancel, tokio::time::sleep(d)).await?;
            }
            // Only cap authenticated Microsoft Graph API calls; pre-authenticated
            // CDN/storage URLs (range downloads, upload session chunks) do not count
            // against Graph API concurrency limits.
            let permit = if auth {
                let sem_start = tokio::time::Instant::now();
                let p = run_cancellable(cancel, self.limiter.acquire()).await?.ok();
                sem_wait_ms = sem_wait_ms.saturating_add(sem_start.elapsed().as_millis() as u64);
                p
            } else {
                None
            };
            let mut req = build();
            if auth {
                let token = run_cancellable(cancel, self.tokens.access_token()).await??;
                req = req.bearer_auth(token);
            }
            let sent = run_cancellable(cancel, req.send()).await?;
            drop(permit);
            let resp = match sent {
                Ok(r) => r,
                Err(e) if attempt < MAX_ATTEMPTS && (e.is_timeout() || e.is_connect() || e.is_request()) => {
                    tracing::warn!(
                        target: "bd_graph::http",
                        attempt,
                        backoff_ms = backoff.as_millis() as u64,
                        err_msg = %sanitize_reqwest_err(&e),
                        "network error, retrying"
                    );
                    bd_activity::waiting(bd_activity::Wait::Network, backoff);
                    run_cancellable(cancel, tokio::time::sleep(backoff)).await?;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                Err(e) => {
                    tracing::warn!(
                        target: "bd_graph::http",
                        attempt,
                        duration_ms = started.elapsed().as_millis() as u64,
                        err_msg = %sanitize_reqwest_err(&e),
                        "HTTP request failed"
                    );
                    return Err(e.into());
                }
            };
            let status = resp.status();
            let req_url = bd_log::redact::sanitize_url(resp.url().as_str());
            let request_id = resp
                .headers()
                .get("request-id")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            let duration_ms = started.elapsed().as_millis() as u64;
            if status.is_success() {
                if duration_ms >= 2_000 {
                    tracing::warn!(
                        target: "bd_graph::http",
                        http_status = status.as_u16(),
                        request_id = %request_id,
                        sem_wait_ms,
                        throttle_wait_ms,
                        duration_ms,
                        url = %req_url,
                        "slow Graph HTTP response"
                    );
                } else {
                    tracing::debug!(
                        target: "bd_graph::http",
                        http_status = status.as_u16(),
                        request_id = %request_id,
                        sem_wait_ms,
                        throttle_wait_ms,
                        duration_ms,
                        url = %req_url,
                        "Graph HTTP response ok"
                    );
                }
                return Ok(resp);
            }
            match status {
                StatusCode::GONE => {
                    tracing::warn!(
                        target: "bd_graph::http",
                        http_status = 410u16,
                        request_id = %request_id,
                        duration_ms,
                        url = %req_url,
                        "delta token expired (410 Gone)"
                    );
                    return Err(GraphError::DeltaTokenExpired);
                }
                StatusCode::NOT_FOUND => {
                    tracing::debug!(
                        target: "bd_graph::http",
                        http_status = 404u16,
                        request_id = %request_id,
                        duration_ms,
                        url = %req_url,
                        "Graph resource not found"
                    );
                    return Err(GraphError::NotFound);
                }
                StatusCode::CONFLICT => {
                    tracing::debug!(
                        target: "bd_graph::http",
                        http_status = 409u16,
                        request_id = %request_id,
                        duration_ms,
                        url = %req_url,
                        "Graph name conflict"
                    );
                    return Err(GraphError::NameConflict);
                }
                StatusCode::PRECONDITION_FAILED => {
                    tracing::debug!(
                        target: "bd_graph::http",
                        http_status = 412u16,
                        request_id = %request_id,
                        duration_ms,
                        url = %req_url,
                        "Graph precondition failed (412)"
                    );
                    return Err(GraphError::PreconditionFailed);
                }
                StatusCode::UNAUTHORIZED if auth && !refreshed => {
                    refreshed = true;
                    tracing::warn!(
                        target: "bd_graph::http",
                        attempt,
                        http_status = 401u16,
                        request_id = %request_id,
                        url = %req_url,
                        "Graph returned 401; invalidating token and retrying"
                    );
                    run_cancellable(cancel, self.tokens.invalidate()).await?;
                    if attempt < MAX_ATTEMPTS {
                        continue;
                    }
                }
                StatusCode::UNAUTHORIZED if auth => {
                    let body = run_cancellable(cancel, resp.text()).await?.unwrap_or_default();
                    tracing::warn!(
                        target: "bd_graph::http",
                        attempt,
                        http_status = 401u16,
                        request_id = %request_id,
                        duration_ms,
                        url = %req_url,
                        "Graph rejected refreshed token (401)"
                    );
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
                    target: "bd_graph::http",
                    attempt,
                    http_status = status.as_u16(),
                    request_id = %request_id,
                    retry_after_ms = wait.as_millis() as u64,
                    url = %req_url,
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
                run_cancellable(cancel, tokio::time::sleep(wait)).await?;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
            if retryable {
                tracing::warn!(
                    target: "bd_graph::http",
                    attempt,
                    http_status = status.as_u16(),
                    request_id = %request_id,
                    duration_ms,
                    url = %req_url,
                    "Graph retries exhausted"
                );
                return Err(GraphError::Throttled { attempts: MAX_ATTEMPTS });
            }
            let body = run_cancellable(cancel, resp.text()).await?.unwrap_or_default();
            let (code, message) = parse_graph_error(&body);
            tracing::warn!(
                target: "bd_graph::http",
                http_status = status.as_u16(),
                graph_code = code.as_deref().unwrap_or(""),
                request_id = %request_id,
                duration_ms,
                url = %req_url,
                err_msg = %bd_log::redact::sanitize_text(&message),
                "Graph API returned error"
            );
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

    /// Fetches one page of `/me/drive/sharedWithMe` items.
    pub async fn shared_with_me_page(&self, next_link: Option<&str>) -> Result<(Vec<RemoteItem>, Option<String>)> {
        let mut first;
        let url = match next_link {
            Some(l) => {
                if !same_origin(&self.base, l) {
                    return Err(GraphError::Status {
                        status: 400,
                        body: "refusing to send credentials to sharedWithMe link with unexpected origin".into(),
                    });
                }
                l
            }
            None => {
                first = format!("{}/me/drive/sharedWithMe?$select={DELTA_SELECT}", self.base);
                if let Some(top) = self.delta_top {
                    first.push_str(&format!("&$top={top}"));
                }
                &first
            }
        };
        let body = self.get(url).await?;
        Ok(parse_items_page(&body)?)
    }

    /// Fetches the current `deltaLink` in a single O(1) request (`{drive_path}/root/delta?token=latest`)
    /// without enumerating any items, preserving `DELTA_SELECT` so all subsequent incremental deltas
    /// return full item metadata.
    pub async fn delta_latest_link(&self) -> Result<String> {
        let url = format!("{}/root/delta?token=latest&$select={DELTA_SELECT}", self.drive_path());
        let body = self.get(&url).await?;
        let page = parse_delta_page(&body)?;
        page.delta_link.ok_or_else(|| GraphError::Status {
            status: 502,
            body: "delta?token=latest response missing @odata.deltaLink".into(),
        })
    }

    /// Fetches the drive root item metadata (`{drive_path}/root`).
    pub async fn root_item(&self) -> Result<RemoteItem> {
        let url = format!("{}/root?$select={DELTA_SELECT}", self.drive_path());
        let body = self.get(&url).await?;
        parse_item(&body).map_err(Into::into)
    }

    /// Fetches one page of a folder's children together with `childCount == 0` empty-folder flags.
    pub async fn list_children_page_meta(&self, item_id: &str, next_link: Option<&str>) -> Result<ChildrenPage> {
        let mut first;
        let url = match next_link {
            Some(l) => {
                if !same_origin(&self.base, l) {
                    return Err(GraphError::Status {
                        status: 400,
                        body: "refusing to send credentials to children link with unexpected origin".into(),
                    });
                }
                l
            }
            None => {
                first = format!("{}/children?$select={}", self.item_url(item_id), DELTA_SELECT);
                if let Some(top) = self.delta_top {
                    first.push_str(&format!("&$top={top}"));
                }
                &first
            }
        };
        let body = self.get(url).await?;
        Ok(parse_children_page(&body)?)
    }

    /// Fetches all pages of direct children of `item_id`, returning `(RemoteItem, is_empty_folder)` pairs.
    pub async fn list_all_children(&self, item_id: &str) -> Result<Vec<(RemoteItem, bool)>> {
        let mut out = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let (page, next_link) = self.list_children_page_meta(item_id, next.as_deref()).await?;
            out.extend(page);
            match next_link {
                Some(n) => next = Some(n),
                None => return Ok(out),
            }
        }
    }

    /// Fetches all items shared directly with the signed-in user (`/me/drive/sharedWithMe`).
    pub async fn shared_with_me(&self) -> Result<Vec<RemoteItem>> {
        let mut out = Vec::new();
        let mut next: Option<String> = None;
        loop {
            let (items, link) = self.shared_with_me_page(next.as_deref()).await?;
            out.extend(items);
            match link {
                Some(l) => next = Some(l),
                None => return Ok(out),
            }
        }
    }

    /// Fetches one page of an item-scoped delta feed (`{drive_path}/items/{item_id}/delta`).
    pub async fn item_delta_page(&self, item_id: &str, link: Option<&str>) -> Result<DeltaPage> {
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
                first = format!("{}/delta?$select={}", self.item_url(item_id), DELTA_SELECT);
                if let Some(top) = self.delta_top {
                    first.push_str(&format!("&$top={top}"));
                }
                &first
            }
        };
        let body = self.get(url).await?;
        Ok(parse_delta_page(&body)?)
    }

    /// Fetches one page of a folder's children (`{drive_path}/items/{item_id}/children`).
    pub async fn list_children_page(
        &self,
        item_id: &str,
        next_link: Option<&str>,
    ) -> Result<(Vec<RemoteItem>, Option<String>)> {
        let mut first;
        let url = match next_link {
            Some(l) => {
                if !same_origin(&self.base, l) {
                    return Err(GraphError::Status {
                        status: 400,
                        body: "refusing to send credentials to children link with unexpected origin".into(),
                    });
                }
                l
            }
            None => {
                first = format!("{}/children?$select={}", self.item_url(item_id), DELTA_SELECT);
                if let Some(top) = self.delta_top {
                    first.push_str(&format!("&$top={top}"));
                }
                &first
            }
        };
        let body = self.get(url).await?;
        Ok(parse_items_page(&body)?)
    }

    /// Fetches the current metadata for one item by ID (used to verify whether a
    /// `412 Precondition Failed` on upload was a SharePoint metadata-eTag bump with
    /// unchanged file bytes, rather than a real concurrent edit).
    pub async fn get_item(&self, id: &str) -> Result<RemoteItem> {
        let url = format!("{}?$select={DELTA_SELECT}", self.item_url(id));
        let body = self.get(&url).await?;
        parse_item(&body).map_err(Into::into)
    }

    /// `len` bytes of a file's content from `offset` (fewer at its end).
    /// For on-demand files, which are fetched piece by piece.
    pub async fn download_range(&self, id: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.download_range_matching(id, offset, len, None).await
    }

    fn build_range_request(&self, url: &str, range: &str, if_match: Option<&str>) -> reqwest::RequestBuilder {
        let req = self.http.get(url).header(header::RANGE, range);
        match if_match {
            Some(etag) => req.header(header::IF_MATCH, etag),
            None => req,
        }
    }

    fn cached_download_url(&self, key: &DownloadUrlKey) -> Option<String> {
        self.download_urls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(key, tokio::time::Instant::now())
    }

    fn cache_download_url(&self, key: &DownloadUrlKey, final_url: &str) {
        if !same_origin(&self.base, final_url) {
            self.download_urls.lock().unwrap_or_else(|p| p.into_inner()).insert(
                key.clone(),
                final_url.to_owned(),
                self.download_url_ttl,
                tokio::time::Instant::now(),
            );
        }
    }

    fn evict_download_url(&self, key: &DownloadUrlKey) {
        self.download_urls.lock().unwrap_or_else(|p| p.into_inner()).remove(key);
    }

    fn evict_download_url_if_matches(&self, key: &DownloadUrlKey, url: &str) {
        self.download_urls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove_if_url(key, url);
    }

    fn evict_download_urls_for_item(&self, item_id: &str) {
        self.download_urls
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove_item(item_id);
    }

    async fn fetch_range_response(
        &self,
        cache_key: &DownloadUrlKey,
        content_url: &str,
        range: &str,
        if_match: Option<&str>,
    ) -> Result<reqwest::Response> {
        if let Some(cached_url) = self.cached_download_url(cache_key) {
            // Never attach the Graph Bearer token to a cached pre-authenticated CDN URL.
            match self
                .send(false, || self.build_range_request(&cached_url, range, if_match))
                .await
            {
                Ok(resp) => return Ok(resp),
                Err(GraphError::PreconditionFailed) => {
                    self.evict_download_url(cache_key);
                    return Err(GraphError::PreconditionFailed);
                }
                Err(e) if is_stale_download_url_error(&e) => {
                    self.evict_download_url_if_matches(cache_key, &cached_url);
                }
                Err(e) => return Err(e),
            }
        }
        let resp = self
            .send(true, || self.build_range_request(content_url, range, if_match))
            .await?;
        self.cache_download_url(cache_key, resp.url().as_str());
        Ok(resp)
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
        let if_match = if_match.filter(|etag| !etag.is_empty());
        let cache_key = DownloadUrlKey {
            item_id: id.to_owned(),
            if_match: if_match.map(str::to_owned),
        };
        let content_url = format!("{}/content", self.item_url(id));
        let end = offset.saturating_add(len - 1);
        let range = format!("bytes={offset}-{end}");
        let mut backoff = self.initial_backoff;
        for attempt in 1..=MAX_ATTEMPTS {
            let mut resp = self
                .fetch_range_response(&cache_key, &content_url, &range, if_match)
                .await?;
            let content_length = match parse_content_length(resp.headers()) {
                Ok(cl) => cl,
                Err(e) => {
                    if attempt < MAX_ATTEMPTS {
                        tracing::warn!(attempt, error = %e, "range download header invalid, retrying");
                        bd_activity::waiting(bd_activity::Wait::Network, backoff);
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                    return Err(e);
                }
            };
            if resp.status() == StatusCode::OK {
                // Prevent O(N^2) re-downloads when a server ignores Range on large offsets.
                if offset > 4 * 1024 * 1024 {
                    return Err(GraphError::Status {
                        status: 200,
                        body: "server ignored Range header for high offset".into(),
                    });
                }
                let want = usize::try_from(len).unwrap_or(usize::MAX);
                let mut out = Vec::with_capacity(want.min(1024 * 1024));
                let mut received = 0u64;
                let mut reached_eof = false;
                let mut stream_err = None;
                while out.len() < want {
                    match resp.chunk().await {
                        Ok(Some(chunk)) => {
                            limits::pace(Direction::Download, chunk.len() as u64).await;
                            let chunk_len = chunk.len() as u64;
                            if received.saturating_add(chunk_len) <= offset {
                                received = received.saturating_add(chunk_len);
                                continue;
                            }
                            let start_in_chunk = offset.saturating_sub(received) as usize;
                            received = received.saturating_add(chunk_len);
                            let avail = &chunk[start_in_chunk..];
                            let take = avail.len().min(want - out.len());
                            out.extend_from_slice(&avail[..take]);
                        }
                        Ok(None) => {
                            reached_eof = true;
                            break;
                        }
                        Err(e) => {
                            stream_err = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = stream_err {
                    if attempt < MAX_ATTEMPTS && (e.is_body() || e.is_decode() || e.is_timeout()) {
                        tracing::warn!(
                            attempt,
                            error = %sanitize_reqwest_err(&e),
                            "range download stream interrupted, retrying"
                        );
                        bd_activity::waiting(bd_activity::Wait::Network, backoff);
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                    return Err(e.into());
                }
                let integrity_err = match content_length {
                    Some(cl) if reached_eof && received != cl => Some(GraphError::IntegrityMismatch(format!(
                        "200 range fallback Content-Length mismatch: expected {cl} bytes, received {received}"
                    ))),
                    Some(cl) if received > cl => Some(GraphError::IntegrityMismatch(format!(
                        "200 range fallback exceeded Content-Length: expected at most {cl} bytes, received {received}"
                    ))),
                    _ => None,
                };
                if let Some(e) = integrity_err {
                    if attempt < MAX_ATTEMPTS {
                        tracing::warn!(attempt, error = %e, "range download integrity mismatch, retrying");
                        bd_activity::waiting(bd_activity::Wait::Network, backoff);
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                    return Err(e);
                }
                return Ok(out);
            }
            if resp.status() != StatusCode::PARTIAL_CONTENT {
                return Err(GraphError::Status {
                    status: resp.status().as_u16(),
                    body: format!("unexpected status {} for range download", resp.status().as_u16()),
                });
            }
            let range_len = match validate_content_range(resp.headers(), offset, len, content_length) {
                Ok(n) => n,
                Err(e) => {
                    if attempt < MAX_ATTEMPTS {
                        tracing::warn!(attempt, error = %e, "206 Content-Range mismatch, retrying");
                        bd_activity::waiting(bd_activity::Wait::Network, backoff);
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                    return Err(e);
                }
            };
            match resp.bytes().await {
                Ok(bytes) => {
                    let got = bytes.len() as u64;
                    if got != range_len || content_length.is_some_and(|cl| cl != got) {
                        let e = GraphError::IntegrityMismatch(format!(
                            "206 body length mismatch: expected {range_len} bytes from Content-Range, received {got}"
                        ));
                        if attempt < MAX_ATTEMPTS {
                            tracing::warn!(attempt, error = %e, "206 body truncated, retrying");
                            bd_activity::waiting(bd_activity::Wait::Network, backoff);
                            tokio::time::sleep(backoff).await;
                            backoff = (backoff * 2).min(MAX_BACKOFF);
                            continue;
                        }
                        return Err(e);
                    }
                    limits::pace(Direction::Download, got).await;
                    return Ok(bytes.to_vec());
                }
                Err(e) if attempt < MAX_ATTEMPTS && (e.is_body() || e.is_decode() || e.is_timeout()) => {
                    tracing::warn!(
                        attempt,
                        error = %sanitize_reqwest_err(&e),
                        "206 body read interrupted, retrying"
                    );
                    bd_activity::waiting(bd_activity::Wait::Network, backoff);
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(GraphError::Throttled { attempts: MAX_ATTEMPTS })
    }

    /// Downloads multiple `(offset, len)` ranges concurrently (up to `concurrency`
    /// in flight), returning their byte buffers in the same order as `ranges`.
    /// Primes the cached download URL with the first range so subsequent concurrent
    /// fetches reuse the pre-authenticated CDN URL without extra Graph redirects.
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
        let (o0, l0) = ranges[0];
        let first = self.download_range_matching(id, o0, l0, if_match).await?;
        if ranges.len() == 1 {
            return Ok(vec![first]);
        }

        let remaining = &ranges[1..];
        let max_in_flight = concurrency.max(1).min(remaining.len());
        let sem = Arc::new(tokio::sync::Semaphore::new(max_in_flight));
        let mut set = tokio::task::JoinSet::new();
        for (idx, &(offset, len)) in remaining.iter().enumerate() {
            let client = self.clone();
            let id = id.to_owned();
            let if_match = if_match.map(str::to_owned);
            let sem = sem.clone();
            set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                let res = client
                    .download_range_matching(&id, offset, len, if_match.as_deref())
                    .await;
                (idx + 1, res)
            });
        }
        let mut out = vec![Vec::new(); ranges.len()];
        out[0] = first;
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

    /// Direct lookup of a SharePoint library drive by its Microsoft Graph drive ID
    /// (e.g. from Linux `onedrive` config `drive_id` or `items.sqlite3`).
    pub async fn library_drive_by_id(&self, drive_id: &str) -> Result<ResolvedLibraryDrive> {
        let id = drive_id.trim();
        if id.is_empty() {
            return Err(GraphError::NotFound);
        }
        let body = self
            .get(&format!(
                "{}/drives/{}?$select=id,name,webUrl,driveType,sharePointIds",
                self.base,
                encode(id)
            ))
            .await?;
        let v: serde_json::Value = serde_json::from_slice(&body)?;
        resolved_library_drive_from_json(&v, "").ok_or(GraphError::NotFound)
    }

    /// Fallback lookup when local registry / `.ini` files lack SharePoint GUIDs:
    /// resolves the site from its SharePoint URL via `/sites/{host}:/{path}` and
    /// selects the matching document library drive.
    pub async fn library_drive_by_url(
        &self,
        web_url: &str,
        library_hint: Option<&str>,
    ) -> Result<ResolvedLibraryDrive> {
        let candidates = sharepoint_site_candidates(web_url).ok_or(GraphError::NotFound)?;
        let mut last_err: Option<GraphError> = None;
        for (host, site_path, url_library_hint) in candidates {
            let site_url = if site_path.is_empty() {
                format!("{}/sites/{}?$select=id,displayName,webUrl", self.base, encode(&host))
            } else {
                let encoded_path: String = site_path
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .map(encode)
                    .collect::<Vec<_>>()
                    .join("/");
                format!(
                    "{}/sites/{}:/{}:?$select=id,displayName,webUrl",
                    self.base,
                    encode(&host),
                    encoded_path
                )
            };
            let site_body = match self.get(&site_url).await {
                Ok(b) => b,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
            let site: serde_json::Value = serde_json::from_slice(&site_body)?;
            let Some(site_id) = site["id"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let site_title = site["displayName"].as_str().unwrap_or_default().trim();
            let drives_body = self
                .get(&format!(
                    "{}/sites/{}/drives?$select=id,name,webUrl,driveType,sharePointIds",
                    self.base,
                    encode(site_id)
                ))
                .await?;
            let drives: serde_json::Value = serde_json::from_slice(&drives_body)?;
            let hint = library_hint
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or(url_library_hint.as_deref());
            if let Some(resolved) = select_library_drive(&drives, Some(web_url), site_title, hint) {
                return Ok(resolved);
            }
        }
        Err(last_err.unwrap_or(GraphError::NotFound))
    }

    /// Fallback lookup when neither GUIDs nor a SharePoint URL are available locally
    /// (for example macOS `~/Library/CloudStorage/OneDrive-SharedLibraries-*` folders):
    /// searches Microsoft Graph sites by title and selects the matching library drive.
    pub async fn find_sharepoint_drive_by_name(
        &self,
        site_hint: &str,
        library_hint: Option<&str>,
    ) -> Result<ResolvedLibraryDrive> {
        let query = site_hint.trim();
        if query.is_empty() {
            return Err(GraphError::NotFound);
        }
        let body = self
            .get(&format!(
                "{}/sites?search={}&$select=id,displayName,name,webUrl",
                self.base,
                encode(query)
            ))
            .await?;
        let v: serde_json::Value = serde_json::from_slice(&body)?;
        let sites = v["value"].as_array().into_iter().flatten();
        for site in sites {
            let Some(site_id) = site["id"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let site_title = site["displayName"]
                .as_str()
                .or_else(|| site["name"].as_str())
                .unwrap_or_default()
                .trim();
            let drives_body = match self
                .get(&format!(
                    "{}/sites/{}/drives?$select=id,name,webUrl,driveType,sharePointIds",
                    self.base,
                    encode(site_id)
                ))
                .await
            {
                Ok(b) => b,
                Err(_) => continue,
            };
            let drives: serde_json::Value = serde_json::from_slice(&drives_body)?;
            if let Some(resolved) = select_library_drive(&drives, None, site_title, library_hint) {
                return Ok(resolved);
            }
        }
        Err(GraphError::NotFound)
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
            .and_then(validated_https_url)
            .map(str::to_owned)
            .ok_or_else(|| GraphError::Status {
                status: 502,
                body: "missing or invalid link.webUrl in Graph response".into(),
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

    /// Upload by simple PUT (bounded to `simple_upload_max`), reading from the
    /// already-open handle, verifying file stability, and computing QuickXorHash.
    #[allow(clippy::too_many_arguments)]
    async fn upload_simple(
        &self,
        url: &str,
        if_match: Option<&str>,
        src: &Path,
        mut file: tokio::fs::File,
        initial: FileStamp,
        cancel: Option<&CancelToken>,
        on_progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    ) -> Result<RemoteItem> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(GraphError::Cancelled);
        }
        let limit = self.simple_upload_max.saturating_add(1);
        let cap = usize::try_from(initial.size).unwrap_or(0).min(1024 * 1024);
        let mut buf = Vec::with_capacity(cap);
        run_cancellable(cancel, (&mut file).take(limit).read_to_end(&mut buf)).await??;
        if (buf.len() as u64) > self.simple_upload_max || (buf.len() as u64) != initial.size {
            return Err(GraphError::LocalFileChanged);
        }
        verify_unchanged(&file, src, initial).await?;

        let mut hasher = bd_hash::QuickXor::new();
        hasher.update(&buf);
        let uploaded_hash = hasher.finalize_base64();

        let content = bytes::Bytes::from(buf);
        run_cancellable(cancel, limits::pace(Direction::Upload, content.len() as u64)).await?;
        let resp = self
            .send_cancellable(true, cancel, || {
                let req = self
                    .http
                    .put(url)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::CONTENT_LENGTH, content.len())
                    .body(content.clone());
                match if_match {
                    Some(e) => req.header(header::IF_MATCH, e),
                    None => req,
                }
            })
            .await?;
        let mut item = run_cancellable(cancel, Self::item_from(resp)).await??;
        fill_missing_hash(&mut item, uploaded_hash);
        if let Some(cb) = on_progress {
            cb(initial.size, initial.size);
        }
        Ok(item)
    }

    /// Upload by session, in chunks: resumable, cancellable, memory bounded to one chunk,
    /// with per-chunk stability checks and streaming QuickXorHash.
    #[allow(clippy::too_many_arguments)]
    async fn upload_session(
        &self,
        create_url: String,
        if_match: Option<&str>,
        conflict: &str,
        src: &Path,
        mut file: tokio::fs::File,
        initial: FileStamp,
        cancel: Option<&CancelToken>,
        on_progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    ) -> Result<RemoteItem> {
        #[derive(Deserialize)]
        struct Session {
            #[serde(rename = "uploadUrl")]
            upload_url: String,
        }
        let size = initial.size;
        verify_unchanged(&file, src, initial).await?;
        let body = serde_json::json!({ "item": { "@microsoft.graph.conflictBehavior": conflict } });
        let resp = self
            .send_cancellable(true, cancel, || {
                let req = self.http.post(&create_url).json(&body);
                match if_match {
                    Some(etag) => req.header(header::IF_MATCH, etag),
                    None => req,
                }
            })
            .await?;
        let session_bytes = run_cancellable(cancel, resp.bytes()).await??;
        let session: Session = serde_json::from_slice(&session_bytes)?;

        let mut offset = 0u64;
        let mut resyncs = 0u32;
        let mut hasher = bd_hash::QuickXor::new();
        let mut hashed_offset = 0u64;
        loop {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                let http = self.http.clone();
                let url = session.upload_url.clone();
                tokio::spawn(async move {
                    let _ = http.delete(&url).send().await;
                });
                return Err(GraphError::Cancelled);
            }
            if let Err(e) = verify_unchanged(&file, src, initial).await {
                let _ = self.http.delete(&session.upload_url).send().await;
                return Err(e);
            }
            if let Err(e) = file.seek(std::io::SeekFrom::Start(offset)).await {
                let _ = self.http.delete(&session.upload_url).send().await;
                return Err(e.into());
            }
            let want = (size - offset).min(self.chunk_size as u64) as usize;
            let mut buf = vec![0u8; want];
            if let Err(e) = file.read_exact(&mut buf).await {
                let _ = self.http.delete(&session.upload_url).send().await;
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    return Err(GraphError::LocalFileChanged);
                }
                return Err(e.into());
            }
            // Re-verify before transmitting (including before the final committing chunk).
            if let Err(e) = verify_unchanged(&file, src, initial).await {
                let _ = self.http.delete(&session.upload_url).send().await;
                return Err(e);
            }
            let range = format!("bytes {}-{}/{}", offset, offset + want as u64 - 1, size);
            // Zero-copy conversion from Vec into Bytes (halves peak upload RAM).
            let chunk = bytes::Bytes::from(buf);
            if let Err(e) = run_cancellable(cancel, limits::pace(Direction::Upload, want as u64)).await {
                let http = self.http.clone();
                let url = session.upload_url.clone();
                tokio::spawn(async move {
                    let _ = http.delete(&url).send().await;
                });
                return Err(e);
            }
            let resp = self
                .send_cancellable(false, cancel, || {
                    let req = self
                        .http
                        .put(&session.upload_url)
                        .header(header::CONTENT_RANGE, &range)
                        .header(header::CONTENT_LENGTH, want)
                        .body(chunk.clone());
                    match if_match {
                        Some(etag) => req.header(header::IF_MATCH, etag),
                        None => req,
                    }
                })
                .await;
            let resp = match resp {
                Ok(r) => {
                    resyncs = 0;
                    r
                }
                Err(GraphError::Cancelled) => {
                    let http = self.http.clone();
                    let url = session.upload_url.clone();
                    tokio::spawn(async move {
                        let _ = http.delete(&url).send().await;
                    });
                    return Err(GraphError::Cancelled);
                }
                Err(e) => {
                    let recoverable = matches!(
                        e,
                        GraphError::NameConflict | GraphError::Http(_) | GraphError::Status { status: 416, .. }
                    );
                    if recoverable && resyncs < 4 {
                        if let Some(next_start) = run_cancellable(cancel, self.session_next_offset(&session.upload_url))
                            .await
                            .ok()
                            .flatten()
                        {
                            if next_start < size && (next_start != offset || matches!(e, GraphError::Http(_))) {
                                resyncs += 1;
                                if let Err(sync_err) =
                                    sync_hasher_to(&mut file, src, initial, &mut hasher, &mut hashed_offset, next_start)
                                        .await
                                {
                                    let _ = self.http.delete(&session.upload_url).send().await;
                                    return Err(sync_err);
                                }
                                offset = next_start;
                                bd_activity::progress(&src.to_string_lossy(), offset);
                                if let Some(cb) = on_progress {
                                    cb(offset, size);
                                }
                                continue;
                            }
                        }
                    }
                    // Release the session on the server; the upload will restart from scratch.
                    let _ = self.http.delete(&session.upload_url).send().await;
                    return Err(e);
                }
            };
            hasher.update(&chunk);
            hashed_offset += want as u64;
            offset += want as u64;
            bd_activity::progress(&src.to_string_lossy(), offset);
            if let Some(cb) = on_progress {
                cb(offset, size);
            }
            if offset >= size {
                let mut item = run_cancellable(cancel, Self::item_from(resp)).await??;
                fill_missing_hash(&mut item, hasher.finalize_base64());
                return Ok(item);
            }
        }
    }

    /// Downloads an item to `dest` with integrity verification, optional cooperative cancellation,
    /// and byte progress callbacks. Partial files are always deleted on cancellation or error.
    pub async fn download_cancellable(
        &self,
        id: &str,
        dest: &Path,
        expected: &DownloadExpectation,
        cancel: Option<&CancelToken>,
        on_progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    ) -> Result<DownloadReceipt> {
        // Graph answers with a redirect to a pre-authenticated URL; reqwest
        // follows it without sending the token there. Content goes to disk block by block
        // while streaming QuickXor in constant memory.
        let url = format!("{}/content", self.item_url(id));
        let mut backoff = self.initial_backoff;
        for attempt in 1..=MAX_ATTEMPTS {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(GraphError::Cancelled);
            }
            let mut resp = self
                .send_cancellable(true, cancel, || {
                    let req = self.http.get(&url);
                    match expected.if_match.as_deref() {
                        Some(etag) if !etag.is_empty() => req.header(header::IF_MATCH, etag),
                        _ => req,
                    }
                })
                .await?;
            let content_length = match parse_content_length(resp.headers()) {
                Ok(cl) => cl,
                Err(e) => {
                    if attempt < MAX_ATTEMPTS {
                        tracing::warn!(attempt, error = %e, "download header invalid, retrying");
                        bd_activity::waiting(bd_activity::Wait::Network, backoff);
                        run_cancellable(cancel, tokio::time::sleep(backoff)).await?;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                    return Err(e);
                }
            };
            if let (Some(cl), Some(exp_size)) = (content_length, expected.size) {
                if cl != exp_size {
                    let e = GraphError::IntegrityMismatch(format!(
                        "Content-Length ({cl}) does not match expected file size ({exp_size})"
                    ));
                    if attempt < MAX_ATTEMPTS {
                        tracing::warn!(attempt, error = %e, "download size mismatch, retrying");
                        bd_activity::waiting(bd_activity::Wait::Network, backoff);
                        run_cancellable(cancel, tokio::time::sleep(backoff)).await?;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                    return Err(e);
                }
            }
            let total = content_length.or(expected.size).unwrap_or(0);
            let file = tokio::fs::File::create(dest).await?;
            let mut writer = BufWriter::with_capacity(DOWNLOAD_WRITE_BUFFER_BYTES, file);
            let write_res: Result<DownloadReceipt> = async {
                let mut hasher = bd_hash::QuickXor::new();
                let mut written = 0u64;
                loop {
                    let Some(chunk) = run_cancellable(cancel, resp.chunk()).await?? else {
                        break;
                    };
                    run_cancellable(cancel, writer.write_all(&chunk)).await??;
                    hasher.update(&chunk);
                    written = written.saturating_add(chunk.len() as u64);
                    if let Some(cb) = on_progress {
                        cb(written, total);
                    }
                    run_cancellable(cancel, limits::pace(Direction::Download, chunk.len() as u64)).await?;
                }
                if let Some(token) = cancel {
                    if token.is_cancelled() {
                        return Err(GraphError::Cancelled);
                    }
                    tokio::select! {
                        biased;
                        () = token.cancelled() => return Err(GraphError::Cancelled),
                        res = writer.flush() => res?,
                    }
                } else {
                    writer.flush().await?;
                }
                if let Some(cl) = content_length {
                    if written != cl {
                        return Err(GraphError::IntegrityMismatch(format!(
                            "Content-Length mismatch: expected {cl} bytes, received {written}"
                        )));
                    }
                }
                if let Some(exp_size) = expected.size {
                    if written != exp_size {
                        return Err(GraphError::IntegrityMismatch(format!(
                            "file size mismatch: expected {exp_size} bytes, received {written}"
                        )));
                    }
                }
                let quick_xor_hash = hasher.finalize_base64();
                if let Some(exp_hash) = expected.quick_xor_hash.as_deref().filter(|h| !h.is_empty()) {
                    if quick_xor_hash != exp_hash {
                        return Err(GraphError::IntegrityMismatch(format!(
                            "quickXorHash mismatch: expected {exp_hash}, got {quick_xor_hash}"
                        )));
                    }
                }
                Ok(DownloadReceipt {
                    bytes: written,
                    quick_xor_hash,
                })
            }
            .await;
            match write_res {
                Ok(receipt) => return Ok(receipt),
                Err(GraphError::Cancelled) => {
                    drop(writer);
                    let _ = tokio::fs::remove_file(dest).await;
                    return Err(GraphError::Cancelled);
                }
                Err(e) => {
                    drop(writer);
                    let _ = tokio::fs::remove_file(dest).await;
                    let retryable = matches!(&e, GraphError::IntegrityMismatch(_))
                        || matches!(&e, GraphError::Http(err) if {
                            let is_transient = |r: &reqwest::Error| r.is_body() || r.is_decode() || r.is_timeout();
                            is_transient(err)
                                || std::error::Error::source(err)
                                    .and_then(|s| s.downcast_ref::<reqwest::Error>())
                                    .is_some_and(is_transient)
                        });
                    if retryable && attempt < MAX_ATTEMPTS {
                        tracing::warn!(
                            attempt,
                            error = %bd_log::redact::sanitize_text(&e.to_string()),
                            "download interrupted or failed integrity check, retrying"
                        );
                        bd_activity::waiting(bd_activity::Wait::Network, backoff);
                        run_cancellable(cancel, tokio::time::sleep(backoff)).await?;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        Err(GraphError::Throttled { attempts: MAX_ATTEMPTS })
    }

    /// Uploads a new file with optional cooperative cancellation and byte progress callbacks.
    pub async fn upload_new_cancellable(
        &self,
        parent_id: &str,
        name: &str,
        src: &Path,
        cancel: Option<&CancelToken>,
        on_progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    ) -> Result<RemoteItem> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(GraphError::Cancelled);
        }
        let file = run_cancellable(cancel, tokio::fs::File::open(src)).await??;
        let initial = stamp_from_file(&file).await?;
        let base = self.child_url(parent_id, name);
        if initial.size > 0 && initial.size > self.simple_upload_max {
            return self
                .upload_session(
                    format!("{base}/createUploadSession"),
                    None,
                    "fail",
                    src,
                    file,
                    initial,
                    cancel,
                    on_progress,
                )
                .await;
        }
        let url = format!("{base}/content?@microsoft.graph.conflictBehavior=fail");
        self.upload_simple(&url, None, src, file, initial, cancel, on_progress)
            .await
    }

    /// Replaces an existing file's content with optional cooperative cancellation and byte progress callbacks.
    pub async fn upload_replace_cancellable(
        &self,
        id: &str,
        if_match: &str,
        src: &Path,
        cancel: Option<&CancelToken>,
        on_progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    ) -> Result<RemoteItem> {
        self.evict_download_urls_for_item(id);
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(GraphError::Cancelled);
        }
        if if_match.is_empty() {
            return Err(GraphError::PreconditionFailed);
        }
        let file = run_cancellable(cancel, tokio::fs::File::open(src)).await??;
        let initial = stamp_from_file(&file).await?;
        let base = self.item_url(id);
        if initial.size > 0 && initial.size > self.simple_upload_max {
            return self
                .upload_session(
                    format!("{base}/createUploadSession"),
                    Some(if_match),
                    "replace",
                    src,
                    file,
                    initial,
                    cancel,
                    on_progress,
                )
                .await;
        }
        let url = format!("{base}/content");
        self.upload_simple(&url, Some(if_match), src, file, initial, cancel, on_progress)
            .await
    }
}

/// Snapshot of a local file's size, modification time, and platform identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    mtime: Option<std::time::SystemTime>,
    identity: Option<(u64, u64)>,
}

#[cfg(unix)]
fn file_identity_from_metadata(m: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((m.dev(), m.ino()))
}

#[cfg(windows)]
fn file_identity_from_handle(file: &tokio::fs::File) -> Option<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    // SAFETY: `file` remains open for the duration of `HandleRef`.
    let handle = unsafe { winapi_util::HandleRef::from_raw_handle(file.as_raw_handle()) };
    winapi_util::file::information(&handle)
        .ok()
        .map(|info| (info.volume_serial_number(), info.file_index()))
}

#[cfg(windows)]
fn file_identity_from_path(path: &Path) -> Option<(u64, u64)> {
    winapi_util::Handle::from_path_any(path)
        .and_then(|h| winapi_util::file::information(&h))
        .ok()
        .map(|info| (info.volume_serial_number(), info.file_index()))
}

async fn stamp_from_file(file: &tokio::fs::File) -> std::io::Result<FileStamp> {
    let m = file.metadata().await?;
    #[cfg(unix)]
    let identity = file_identity_from_metadata(&m);
    #[cfg(windows)]
    let identity = file_identity_from_handle(file);
    #[cfg(not(any(unix, windows)))]
    let identity = None;
    Ok(FileStamp {
        size: m.len(),
        mtime: m.modified().ok(),
        identity,
    })
}

async fn stamp_from_path(path: &Path) -> std::io::Result<FileStamp> {
    let m = tokio::fs::metadata(path).await?;
    #[cfg(unix)]
    let identity = file_identity_from_metadata(&m);
    #[cfg(windows)]
    let identity = file_identity_from_path(path);
    #[cfg(not(any(unix, windows)))]
    let identity = None;
    Ok(FileStamp {
        size: m.len(),
        mtime: m.modified().ok(),
        identity,
    })
}

async fn verify_unchanged(file: &tokio::fs::File, src: &Path, initial: FileStamp) -> Result<()> {
    let handle_stamp = stamp_from_file(file).await.map_err(|_| GraphError::LocalFileChanged)?;
    if handle_stamp != initial {
        return Err(GraphError::LocalFileChanged);
    }
    let path_stamp = stamp_from_path(src).await.map_err(|_| GraphError::LocalFileChanged)?;
    if path_stamp != initial {
        return Err(GraphError::LocalFileChanged);
    }
    Ok(())
}

async fn sync_hasher_to(
    file: &mut tokio::fs::File,
    src: &Path,
    initial: FileStamp,
    hasher: &mut bd_hash::QuickXor,
    hashed_offset: &mut u64,
    target_offset: u64,
) -> Result<()> {
    if target_offset < *hashed_offset {
        *hasher = bd_hash::QuickXor::new();
        *hashed_offset = 0;
    }
    if target_offset == *hashed_offset {
        return Ok(());
    }
    verify_unchanged(file, src, initial).await?;
    file.seek(std::io::SeekFrom::Start(*hashed_offset)).await?;
    let mut buf = [0u8; 64 * 1024];
    while *hashed_offset < target_offset {
        let want = (target_offset - *hashed_offset).min(buf.len() as u64) as usize;
        match file.read_exact(&mut buf[..want]).await {
            Ok(_) => {
                hasher.update(&buf[..want]);
                *hashed_offset += want as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Err(GraphError::LocalFileChanged);
            }
            Err(e) => return Err(e.into()),
        }
    }
    verify_unchanged(file, src, initial).await?;
    Ok(())
}

fn fill_missing_hash(item: &mut RemoteItem, computed: String) {
    if item.quick_xor_hash.is_none() && !item.is_folder {
        item.quick_xor_hash = Some(computed);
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
    let fallback: String = body
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(300)
        .collect();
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

const QUERY_VALUE_ENCODE: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

fn encode(segment: &str) -> String {
    percent_encoding::utf8_percent_encode(segment, percent_encoding::NON_ALPHANUMERIC).to_string()
}

fn encode_query_value(value: &str) -> String {
    percent_encoding::utf8_percent_encode(value, QUERY_VALUE_ENCODE).to_string()
}

fn validated_https_url(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let rest = trimmed
        .get(..8)
        .filter(|prefix| prefix.eq_ignore_ascii_case("https://"))
        .map(|_| &trimmed[8..])?;
    if rest.is_empty() || rest.starts_with(['/', '\\', '?', '#']) {
        return None;
    }
    let parsed = reqwest::Url::parse(trimmed).ok()?;
    (parsed.scheme() == "https" && parsed.host_str().is_some_and(|h| !h.is_empty())).then_some(trimmed)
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

/// Whether a cached pre-authenticated download URL error (401/403/404/410)
/// indicates the cached URL is stale and should be refreshed via Graph `/content`.
fn is_stale_download_url_error(err: &GraphError) -> bool {
    matches!(
        err,
        GraphError::Status { status: 401, .. }
            | GraphError::AccessDenied(_)
            | GraphError::NotFound
            | GraphError::DeltaTokenExpired
    )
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

/// Parses `Content-Length` if present, rejecting malformed values.
fn parse_content_length(headers: &header::HeaderMap) -> Result<Option<u64>> {
    let Some(val) = headers.get(header::CONTENT_LENGTH) else {
        return Ok(None);
    };
    let text = val
        .to_str()
        .map_err(|_| GraphError::IntegrityMismatch("non-UTF-8 Content-Length header".into()))?;
    let n = text
        .trim()
        .parse::<u64>()
        .map_err(|_| GraphError::IntegrityMismatch(format!("invalid Content-Length header: {text:?}")))?;
    Ok(Some(n))
}

/// Parses an RFC 9110 `Content-Range: bytes <start>-<end>/<total|*>` header.
fn parse_content_range(raw: &str) -> Option<(u64, u64, Option<u64>)> {
    let trimmed = raw.trim();
    let (unit, rest) = trimmed.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (range_part, total_part) = rest.trim().split_once('/')?;
    let (start_str, end_str) = range_part.split_once('-')?;
    let start: u64 = start_str.parse().ok()?;
    let end: u64 = end_str.parse().ok()?;
    if start > end {
        return None;
    }
    let total = if total_part == "*" {
        None
    } else {
        let t: u64 = total_part.parse().ok()?;
        if end >= t {
            return None;
        }
        Some(t)
    };
    Some((start, end, total))
}

/// Validates `Content-Range` (and optional `Content-Length`) on a `206 Partial Content`
/// response against the requested `(offset, len)`, returning the expected byte count.
fn validate_content_range(
    headers: &header::HeaderMap,
    offset: u64,
    len: u64,
    content_length: Option<u64>,
) -> Result<u64> {
    let raw = headers
        .get(header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| GraphError::IntegrityMismatch("missing Content-Range header on 206 response".into()))?;
    let (cr_start, cr_end, cr_total) = parse_content_range(raw)
        .ok_or_else(|| GraphError::IntegrityMismatch(format!("invalid Content-Range header: {raw:?}")))?;
    if cr_start != offset {
        return Err(GraphError::IntegrityMismatch(format!(
            "misaligned Content-Range start: requested {offset}, got {cr_start} ({raw})"
        )));
    }
    let range_len = cr_end - cr_start + 1;
    if range_len > len {
        return Err(GraphError::IntegrityMismatch(format!(
            "oversized Content-Range: requested at most {len} bytes, got {range_len} ({raw})"
        )));
    }
    if let Some(total) = cr_total {
        if range_len < len && cr_end + 1 != total {
            return Err(GraphError::IntegrityMismatch(format!(
                "short Content-Range before EOF: requested {len} bytes from {offset}, got {raw}"
            )));
        }
    }
    if let Some(cl) = content_length {
        if cl != range_len {
            return Err(GraphError::IntegrityMismatch(format!(
                "206 Content-Length ({cl}) disagrees with Content-Range length ({range_len})"
            )));
        }
    }
    Ok(range_len)
}

#[async_trait]
impl RemoteDrive for GraphClient {
    async fn download(&mut self, id: &str, dest: &Path, expected: &DownloadExpectation) -> Result<DownloadReceipt> {
        self.download_cancellable(id, dest, expected, None, None).await
    }

    async fn upload_new(&mut self, parent_id: &str, name: &str, src: &Path) -> Result<RemoteItem> {
        self.upload_new_cancellable(parent_id, name, src, None, None).await
    }

    async fn upload_replace(&mut self, id: &str, if_match: &str, src: &Path) -> Result<RemoteItem> {
        self.upload_replace_cancellable(id, if_match, src, None, None).await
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

    async fn move_item(
        &mut self,
        id: &str,
        new_parent_id: &str,
        new_name: &str,
        if_match: Option<&str>,
    ) -> Result<RemoteItem> {
        self.evict_download_urls_for_item(id);
        let url = self.item_url(id);
        let body = serde_json::json!({
            "name": new_name,
            "parentReference": { "id": new_parent_id },
        });
        // No conflictBehavior here: for a move, Graph already refuses by
        // default (409 nameAlreadyExists) if the name is taken at the destination.
        let resp = self
            .send(true, || {
                let req = self.http.patch(&url).json(&body);
                match if_match {
                    Some(etag) => req.header(header::IF_MATCH, etag),
                    None => req,
                }
            })
            .await?;
        Self::item_from(resp).await
    }

    async fn delete(&mut self, id: &str, if_match: Option<&str>) -> Result<()> {
        self.evict_download_urls_for_item(id);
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

    async fn get_item(&mut self, id: &str) -> Result<RemoteItem> {
        GraphClient::get_item(self, id).await
    }

    async fn has_children(&mut self, id: &str) -> Result<bool> {
        let url = format!("{}/children?$select=id&$top=1", self.item_url(id));
        let body = self.get(&url).await?;
        let v: serde_json::Value = serde_json::from_slice(&body)?;
        Ok(v["value"].as_array().is_some_and(|arr| !arr.is_empty()))
    }

    async fn download_from_drive(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        dest: &Path,
        expected: &DownloadExpectation,
    ) -> Result<DownloadReceipt> {
        let mut target = self.clone().for_drive(remote_drive_id);
        target.download(remote_item_id, dest, expected).await
    }

    async fn upload_new_in_drive(
        &mut self,
        remote_drive_id: &str,
        parent_item_id: &str,
        name: &str,
        src: &Path,
    ) -> Result<RemoteItem> {
        let mut target = self.clone().for_drive(remote_drive_id);
        target.upload_new(parent_item_id, name, src).await
    }

    async fn upload_replace_in_drive(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        if_match: &str,
        src: &Path,
    ) -> Result<RemoteItem> {
        let mut target = self.clone().for_drive(remote_drive_id);
        target.upload_replace(remote_item_id, if_match, src).await
    }

    async fn create_folder_in_drive(
        &mut self,
        remote_drive_id: &str,
        parent_item_id: &str,
        name: &str,
    ) -> Result<RemoteItem> {
        let mut target = self.clone().for_drive(remote_drive_id);
        target.create_folder(parent_item_id, name).await
    }

    async fn move_item_in_drive(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        new_parent_item_id: &str,
        new_name: &str,
        if_match: Option<&str>,
    ) -> Result<RemoteItem> {
        let mut target = self.clone().for_drive(remote_drive_id);
        target
            .move_item(remote_item_id, new_parent_item_id, new_name, if_match)
            .await
    }

    async fn delete_in_drive(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        if_match: Option<&str>,
    ) -> Result<()> {
        let mut target = self.clone().for_drive(remote_drive_id);
        target.delete(remote_item_id, if_match).await
    }

    async fn get_item_in_drive(&mut self, remote_drive_id: &str, remote_item_id: &str) -> Result<RemoteItem> {
        let target = self.clone().for_drive(remote_drive_id);
        GraphClient::get_item(&target, remote_item_id).await
    }

    async fn has_children_in_drive(&mut self, remote_drive_id: &str, remote_item_id: &str) -> Result<bool> {
        let mut target = self.clone().for_drive(remote_drive_id);
        target.has_children(remote_item_id).await
    }
}

/// Self-heals legacy v0.5.0–v0.5.2 `delta?token=latest&$select=id` links stored in SQLite
/// by upgrading the bare `$select=id` parameter to `$select={DELTA_SELECT}` so incremental
/// delta polls return full item metadata without forcing a full re-enumeration.
fn upgrade_minimal_delta_select(link: &str) -> std::borrow::Cow<'_, str> {
    if let Some(prefix) = link.strip_suffix("$select=id") {
        return std::borrow::Cow::Owned(format!("{prefix}$select={DELTA_SELECT}"));
    }
    if let Some(pos) = link.find("$select=id&") {
        let mut upgraded = String::with_capacity(link.len() + DELTA_SELECT.len());
        upgraded.push_str(&link[..pos]);
        upgraded.push_str("$select=");
        upgraded.push_str(DELTA_SELECT);
        upgraded.push_str(&link[pos + "$select=id".len()..]);
        return std::borrow::Cow::Owned(upgraded);
    }
    std::borrow::Cow::Borrowed(link)
}

#[async_trait]
impl DeltaSource for GraphClient {
    async fn delta_page(&mut self, link: Option<&str>) -> Result<DeltaPage> {
        let url: std::borrow::Cow<'_, str> = match link {
            Some(l) => {
                if !same_origin(&self.base, l) {
                    return Err(GraphError::Status {
                        status: 400,
                        body: "refusing to send credentials to delta link with unexpected origin".into(),
                    });
                }
                upgrade_minimal_delta_select(l)
            }
            None => {
                let mut first = format!("{}/root/delta?$select={}", self.drive_path(), DELTA_SELECT);
                if let Some(top) = self.delta_top {
                    first.push_str(&format!("&$top={top}"));
                }
                std::borrow::Cow::Owned(first)
            }
        };
        let body = self.get(url.as_ref()).await?;
        Ok(parse_delta_page(&body)?)
    }

    async fn item_delta_page(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        link: Option<&str>,
    ) -> Result<DeltaPage> {
        let target = self.clone().for_drive(remote_drive_id);
        GraphClient::item_delta_page(&target, remote_item_id, link).await
    }

    async fn list_children_page(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        next_link: Option<&str>,
    ) -> Result<(Vec<RemoteItem>, Option<String>)> {
        let target = self.clone().for_drive(remote_drive_id);
        GraphClient::list_children_page(&target, remote_item_id, next_link).await
    }

    async fn shared_with_me(&mut self) -> Result<Vec<RemoteItem>> {
        GraphClient::shared_with_me(self).await
    }
}

/// Metadata returned when resolving a SharePoint document library drive by URL or name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedLibraryDrive {
    pub drive_id: String,
    pub list_id: Option<String>,
    pub title: String,
    pub web_url: String,
}

/// Breaks a SharePoint URL (e.g. `https://contoso.sharepoint.com/sites/Eng/Shared%20Documents`)
/// into candidate `(host, site_relative_path, trailing_library_hint)` tuples, most-specific first.
fn sharepoint_site_candidates(raw_url: &str) -> Option<Vec<(String, String, Option<String>)>> {
    let url = reqwest::Url::parse(raw_url.trim()).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?.to_lowercase();
    let segments: Vec<String> = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .map(|s| percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned())
        .collect();
    let mut out = Vec::new();
    if segments.is_empty() {
        out.push((host, String::new(), None));
        return Some(out);
    }
    // If URL looks like /sites/<Site>/<Library...>, try /sites/<Site> first with <Library> as hint,
    // then the full path in case of a subsite, and finally root site.
    if segments.len() >= 3 && (segments[0].eq_ignore_ascii_case("sites") || segments[0].eq_ignore_ascii_case("teams")) {
        let site_path = format!("{}/{}", segments[0], segments[1]);
        let lib_hint = segments[2].clone();
        out.push((host.clone(), site_path, Some(lib_hint)));
    }
    if segments.len() >= 2 {
        let parent_path = segments[..segments.len() - 1].join("/");
        let tail = segments.last().cloned();
        if !out.iter().any(|(_, p, _)| p == &parent_path) {
            out.push((host.clone(), parent_path, tail));
        }
    }
    let full_path = segments.join("/");
    if !out.iter().any(|(_, p, _)| p == &full_path) {
        out.push((host.clone(), full_path, None));
    }
    if !out.iter().any(|(_, p, _)| p.is_empty()) {
        out.push((host, String::new(), segments.first().cloned()));
    }
    Some(out)
}

fn format_library_title(site_title: &str, drive_name: &str) -> String {
    match (site_title.trim().is_empty(), drive_name.trim().is_empty()) {
        (false, false) => format!("{} - {}", site_title.trim(), drive_name.trim()),
        (false, true) => site_title.trim().to_owned(),
        (true, false) => drive_name.trim().to_owned(),
        (true, true) => "SharePoint".to_owned(),
    }
}

fn resolved_library_drive_from_json(d: &serde_json::Value, site_title: &str) -> Option<ResolvedLibraryDrive> {
    let drive_id = d["id"].as_str().filter(|id| !id.is_empty())?.to_owned();
    let name = d["name"].as_str().unwrap_or_default();
    let web_url = d["webUrl"]
        .as_str()
        .unwrap_or_default()
        .trim_end_matches('/')
        .to_owned();
    let list_id = d["sharePointIds"]["listId"]
        .as_str()
        .map(|s| s.trim_matches(|c| c == '{' || c == '}').to_lowercase())
        .filter(|s| !s.is_empty());
    Some(ResolvedLibraryDrive {
        drive_id,
        list_id,
        title: format_library_title(site_title, name),
        web_url,
    })
}

fn select_library_drive(
    drives_json: &serde_json::Value,
    target_url: Option<&str>,
    site_title: &str,
    library_hint: Option<&str>,
) -> Option<ResolvedLibraryDrive> {
    let drives: Vec<&serde_json::Value> = drives_json["value"]
        .as_array()?
        .iter()
        .filter(|d| d["id"].as_str().is_some_and(|id| !id.is_empty()))
        .collect();
    if drives.is_empty() {
        return None;
    }
    let normalize_url = |u: &str| {
        percent_encoding::percent_decode_str(u.trim().trim_end_matches('/'))
            .decode_utf8_lossy()
            .to_lowercase()
    };
    let to_resolved = |d: &serde_json::Value| resolved_library_drive_from_json(d, site_title);

    // 1. Exact or prefix URL match.
    if let Some(target) = target_url.map(normalize_url).filter(|u| !u.is_empty()) {
        if let Some(matched) = drives.iter().find(|d| {
            d["webUrl"].as_str().map(normalize_url).is_some_and(|u| {
                !u.is_empty()
                    && (u == target || target.starts_with(&format!("{u}/")) || u.starts_with(&format!("{target}/")))
            })
        }) {
            return to_resolved(matched);
        }
    }

    // 2. Library title / URL segment hint match.
    if let Some(hint) = library_hint.map(str::trim).filter(|h| !h.is_empty()) {
        let hint_lower = hint.to_lowercase();
        let is_default_docs = matches!(
            hint_lower.as_str(),
            "shared documents" | "documents" | "documents partages" | "documents partagés"
        );
        if let Some(matched) = drives.iter().find(|d| {
            let name = d["name"].as_str().unwrap_or_default().trim();
            let last_seg = d["webUrl"]
                .as_str()
                .and_then(|u| u.trim_end_matches('/').rsplit('/').next())
                .map(|s| percent_encoding::percent_decode_str(s).decode_utf8_lossy().into_owned())
                .unwrap_or_default();
            name.eq_ignore_ascii_case(hint)
                || last_seg.eq_ignore_ascii_case(hint)
                || (is_default_docs
                    && (last_seg.eq_ignore_ascii_case("Shared Documents") || name.eq_ignore_ascii_case("Documents")))
        }) {
            return to_resolved(matched);
        }
    }

    // 3. Unambiguous single document library fallback.
    let doc_libs: Vec<_> = drives
        .iter()
        .copied()
        .filter(|d| d["driveType"].as_str().is_none_or(|t| t == "documentLibrary"))
        .collect();
    if doc_libs.len() == 1 {
        return to_resolved(doc_libs[0]);
    }
    if drives.len() == 1 {
        return to_resolved(drives[0]);
    }
    None
}

#[async_trait]
impl PushSubscriptionSource for GraphClient {
    async fn socket_io_subscription(&self) -> Result<Option<SocketIoSubscription>> {
        GraphClient::socket_io_subscription(self).await.map(Some)
    }

    fn throttle_remaining(&self) -> Option<Duration> {
        GraphClient::throttle_remaining(self)
    }
}

fn parse_item_web_actions(v: &serde_json::Value) -> Result<ItemWebActions> {
    let view_online = v["webUrl"]
        .as_str()
        .and_then(validated_https_url)
        .map(str::to_owned)
        .ok_or_else(|| GraphError::Status {
            status: 502,
            body: "missing or invalid webUrl in Graph response".into(),
        })?;
    let sp = &v["sharepointIds"];
    let site = sp["siteUrl"]
        .as_str()
        .and_then(validated_https_url)
        .map(|u| u.trim_end_matches('/'));
    let list = sp["listId"]
        .as_str()
        .unwrap_or_default()
        .trim_matches(|c| c == '{' || c == '}');
    let item_id = sp["listItemId"].as_str().unwrap_or_default().trim();
    let (share, manage_access, version_history) = if let Some(site) =
        site.filter(|_| !list.is_empty() && !item_id.is_empty())
    {
        let encoded_list = encode_query_value(list);
        let encoded_item_id = encode_query_value(item_id);
        (
            format!("{site}/_layouts/15/sharedialog.aspx?listId={encoded_list}&listItemId={encoded_item_id}&clientId=sharePoint&ma=0"),
            format!("{site}/_layouts/15/sharedialog.aspx?listId={encoded_list}&listItemId={encoded_item_id}&clientId=sharePoint&ma=1"),
            format!("{site}/_layouts/15/Versions.aspx?list=%7B{encoded_list}%7D&ID={encoded_item_id}"),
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
        assert_eq!(
            a.view_online,
            "https://contoso.sharepoint.com/sites/Team/Documents/Plan.xlsx"
        );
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
    async fn cached_range_read_bypasses_graph_limiter() {
        use bd_auth::StaticToken;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let graph = MockServer::start().await;
        let cdn = MockServer::start().await;
        let storage_url = format!("{}/storage/blob-1", cdn.uri());

        Mock::given(method("GET"))
            .and(path("/me/drive/items/ITEM1/content"))
            .and(header("authorization", "Bearer secret-token"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", storage_url))
            .expect(1)
            .mount(&graph)
            .await;

        Mock::given(method("GET"))
            .and(path("/storage/blob-1"))
            .and(header("range", "bytes=0-3"))
            .and(header("if-match", "etag-v1"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("Content-Range", "bytes 0-3/8")
                    .set_body_bytes(b"abcd".to_vec()),
            )
            .expect(1)
            .mount(&cdn)
            .await;

        Mock::given(method("GET"))
            .and(path("/storage/blob-1"))
            .and(header("range", "bytes=4-7"))
            .and(header("if-match", "etag-v1"))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("Content-Range", "bytes 4-7/8")
                    .set_body_bytes(b"efgh".to_vec()),
            )
            .expect(1)
            .mount(&cdn)
            .await;

        let client = GraphClient::with_base(Arc::new(StaticToken("secret-token".into())), &graph.uri()).unwrap();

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
        let leaked = cdn
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.headers.contains_key("authorization"));
        assert!(
            !leaked,
            "Bearer token must never be sent to pre-authenticated storage URL"
        );
    }

    #[tokio::test]
    async fn download_ranges_matching_pipelines_chunks_in_order() {
        use bd_auth::StaticToken;
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let graph = MockServer::start().await;
        let cdn = MockServer::start().await;
        let storage_url = format!("{}/storage/big", cdn.uri());
        Mock::given(method("GET"))
            .and(path("/me/drive/items/BIG/content"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", storage_url))
            .expect(1)
            .mount(&graph)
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
                        .insert_header("Content-Range", format!("bytes {start}-{end}/16").as_str())
                        .set_body_bytes(body.to_vec())
                        .set_delay(Duration::from_millis((4 - i as u64) * 15)),
                )
                .expect(1)
                .mount(&cdn)
                .await;
        }

        let client = GraphClient::with_base(Arc::new(StaticToken("tok".into())), &graph.uri()).unwrap();
        let chunks = client
            .download_ranges_matching("BIG", &[(0, 4), (4, 4), (8, 4), (12, 4)], Some("ebig"), 4)
            .await
            .unwrap();
        assert_eq!(
            chunks,
            vec![b"0000".to_vec(), b"1111".to_vec(), b"2222".to_vec(), b"3333".to_vec()]
        );
    }

    #[test]
    fn sharepoint_site_candidates_splits_site_and_library() {
        let cands =
            sharepoint_site_candidates("https://contoso.sharepoint.com/sites/Engineering/Shared%20Documents").unwrap();
        assert_eq!(
            cands[0],
            (
                "contoso.sharepoint.com".into(),
                "sites/Engineering".into(),
                Some("Shared Documents".into())
            )
        );
    }

    #[test]
    fn select_library_drive_matches_by_url_and_hint() {
        let drives = serde_json::json!({
            "value": [
                {
                    "id": "b!drive-docs",
                    "name": "Documents",
                    "driveType": "documentLibrary",
                    "webUrl": "https://contoso.sharepoint.com/sites/Eng/Shared%20Documents",
                    "sharePointIds": { "listId": "{11111111-2222-3333-4444-555555555555}" }
                },
                {
                    "id": "b!drive-specs",
                    "name": "Specs",
                    "driveType": "documentLibrary",
                    "webUrl": "https://contoso.sharepoint.com/sites/Eng/Specs",
                    "sharePointIds": { "listId": "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee" }
                }
            ]
        });
        let by_url = select_library_drive(
            &drives,
            Some("https://contoso.sharepoint.com/sites/Eng/Specs"),
            "Engineering",
            None,
        )
        .unwrap();
        assert_eq!(by_url.drive_id, "b!drive-specs");
        assert_eq!(by_url.list_id.as_deref(), Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        assert_eq!(by_url.title, "Engineering - Specs");

        let by_hint = select_library_drive(&drives, None, "Engineering", Some("Shared Documents")).unwrap();
        assert_eq!(by_hint.drive_id, "b!drive-docs");
        assert_eq!(by_hint.list_id.as_deref(), Some("11111111-2222-3333-4444-555555555555"));
    }

    #[tokio::test]
    async fn library_drive_by_id_resolves_drive_and_handles_not_found() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(format!("/drives/{}", encode("b!drive-123"))))
            .and(query_param("$select", "id,name,webUrl,driveType,sharePointIds"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "b!drive-123",
                "name": "Engineering Documents",
                "driveType": "documentLibrary",
                "webUrl": "https://contoso.sharepoint.com/sites/Eng/Shared%20Documents/",
                "sharePointIds": {
                    "listId": "{11111111-2222-3333-4444-555555555555}"
                }
            })))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/drives/{}", encode("b!missing"))))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let client = GraphClient::with_base(Arc::new(bd_auth::StaticToken("tok".into())), &server.uri()).unwrap();

        let resolved = client.library_drive_by_id(" b!drive-123 ").await.unwrap();
        assert_eq!(resolved.drive_id, "b!drive-123");
        assert_eq!(
            resolved.list_id.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(resolved.title, "Engineering Documents");
        assert_eq!(
            resolved.web_url,
            "https://contoso.sharepoint.com/sites/Eng/Shared%20Documents"
        );

        let err = client.library_drive_by_id("b!missing").await.unwrap_err();
        assert!(matches!(err, GraphError::NotFound), "got {err:?}");

        let empty_err = client.library_drive_by_id("   ").await.unwrap_err();
        assert!(matches!(empty_err, GraphError::NotFound), "got {empty_err:?}");
    }

    #[test]
    fn download_url_cache_evicts_expired_then_oldest_at_capacity() {
        let mut cache = DownloadUrlCache::default();
        let t0 = tokio::time::Instant::now();
        let key = |i: usize| DownloadUrlKey {
            item_id: format!("item-{i}"),
            if_match: None,
        };

        for i in 0..DOWNLOAD_URL_CACHE_CAPACITY {
            cache.insert(key(i), format!("https://cdn.example/{i}"), Duration::from_secs(60), t0);
        }
        assert_eq!(cache.entries.len(), DOWNLOAD_URL_CACHE_CAPACITY);

        // Updating an existing key at capacity does not evict other entries.
        cache.insert(key(0), "https://cdn.example/0-new".into(), Duration::from_secs(60), t0);
        assert_eq!(cache.entries.len(), DOWNLOAD_URL_CACHE_CAPACITY);
        assert_eq!(cache.get(&key(0), t0).as_deref(), Some("https://cdn.example/0-new"));
        assert_eq!(cache.get(&key(1), t0).as_deref(), Some("https://cdn.example/1"));

        // Inserting a new key at capacity evicts the oldest entry (item-1, since item-0 was updated).
        cache.insert(
            key(DOWNLOAD_URL_CACHE_CAPACITY),
            "https://cdn.example/overflow".into(),
            Duration::from_secs(60),
            t0,
        );
        assert_eq!(cache.entries.len(), DOWNLOAD_URL_CACHE_CAPACITY);
        assert_eq!(cache.get(&key(1), t0), None);
        assert_eq!(
            cache.get(&key(DOWNLOAD_URL_CACHE_CAPACITY), t0).as_deref(),
            Some("https://cdn.example/overflow")
        );

        // Expired entries are evicted before live oldest entries when at capacity.
        let t_later = t0 + Duration::from_secs(30);
        cache.insert(
            key(2),
            "https://cdn.example/2-short".into(),
            Duration::from_secs(5),
            t_later,
        );
        let t_after_short = t_later + Duration::from_secs(10);
        cache.insert(
            key(DOWNLOAD_URL_CACHE_CAPACITY + 1),
            "https://cdn.example/fresh".into(),
            Duration::from_secs(60),
            t_after_short,
        );
        assert_eq!(cache.entries.len(), DOWNLOAD_URL_CACHE_CAPACITY);
        assert_eq!(cache.get(&key(2), t_after_short), None);
        assert_eq!(
            cache.get(&key(3), t_after_short).as_deref(),
            Some("https://cdn.example/3")
        );
    }

    #[test]
    fn download_url_cache_expires_entries_after_ttl() {
        let mut cache = DownloadUrlCache::default();
        let t0 = tokio::time::Instant::now();
        let key = DownloadUrlKey {
            item_id: "A".into(),
            if_match: Some("e1".into()),
        };
        cache.insert(key.clone(), "https://cdn.example/a".into(), Duration::from_secs(10), t0);
        assert_eq!(
            cache.get(&key, t0 + Duration::from_secs(9)).as_deref(),
            Some("https://cdn.example/a")
        );
        assert_eq!(cache.get(&key, t0 + Duration::from_secs(10)), None);
        assert!(cache.entries.is_empty());
    }

    #[tokio::test]
    async fn simple_upload_aborts_without_sending_when_file_grows_past_limit() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(413))
            .expect(0)
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("growing.bin");
        std::fs::write(&src, b"small").unwrap();

        let file = tokio::fs::File::open(&src).await.unwrap();
        let initial = stamp_from_file(&file).await.unwrap();
        assert!(initial.size <= 64);

        // Grow the file past simple_upload_max between metadata inspection and transfer.
        std::fs::write(&src, vec![b'x'; 200]).unwrap();

        let client = GraphClient::with_base(Arc::new(bd_auth::StaticToken("tok".into())), &server.uri())
            .unwrap()
            .with_upload_limits(64, 32);
        let url = format!("{}/me/drive/items/P:/growing.bin:/content", server.uri());
        let err = client
            .upload_simple(&url, None, &src, file, initial, None, None)
            .await
            .unwrap_err();
        assert!(matches!(err, GraphError::LocalFileChanged), "got {err:?}");
        assert!(
            server.received_requests().await.unwrap().is_empty(),
            "no HTTP request (and no 413) should be sent when file grows past simple_upload_max"
        );
    }

    #[test]
    fn item_web_actions_rejects_non_https_and_hostless_web_urls() {
        for bad in [
            "file:///tmp/canary.txt",
            "FILE:///tmp/canary.txt",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "http://contoso.sharepoint.com/sites/Team/Doc.docx",
            "HTTP://contoso.sharepoint.com/sites/Team/Doc.docx",
            "https://",
            "https:///no-host",
        ] {
            let v = serde_json::json!({ "id": "1", "webUrl": bad });
            assert!(
                parse_item_web_actions(&v).is_err(),
                "expected webUrl {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn item_web_actions_falls_back_when_site_url_is_invalid() {
        for bad_site in [
            "http://contoso.sharepoint.com/sites/Team",
            "file:///tmp/site",
            "javascript:alert(1)",
            "https://",
        ] {
            let v = serde_json::json!({
                "id": "1",
                "webUrl": "https://contoso.sharepoint.com/sites/Team/Documents/Plan.xlsx",
                "sharepointIds": {
                    "siteUrl": bad_site,
                    "listId": "11111111-2222-3333-4444-555555555555",
                    "listItemId": "42"
                }
            });
            let a = parse_item_web_actions(&v).unwrap();
            assert_eq!(a.share, a.view_online, "siteUrl {bad_site:?} should fall back");
            assert_eq!(a.manage_access, a.view_online);
            assert_eq!(a.version_history, a.view_online);
        }
    }

    #[test]
    fn item_web_actions_percent_encodes_sharepoint_ids() {
        let v = serde_json::json!({
            "id": "1",
            "webUrl": "https://contoso.sharepoint.com/sites/Team/Documents/Plan.xlsx",
            "sharepointIds": {
                "siteUrl": "https://contoso.sharepoint.com/sites/Team/",
                "listId": "{1111&injected=1}",
                "listItemId": "42#frag&x=1"
            }
        });
        let a = parse_item_web_actions(&v).unwrap();
        assert_eq!(
            a.share,
            "https://contoso.sharepoint.com/sites/Team/_layouts/15/sharedialog.aspx?listId=1111%26injected%3D1&listItemId=42%23frag%26x%3D1&clientId=sharePoint&ma=0"
        );
        assert_eq!(
            a.manage_access,
            "https://contoso.sharepoint.com/sites/Team/_layouts/15/sharedialog.aspx?listId=1111%26injected%3D1&listItemId=42%23frag%26x%3D1&clientId=sharePoint&ma=1"
        );
        assert_eq!(
            a.version_history,
            "https://contoso.sharepoint.com/sites/Team/_layouts/15/Versions.aspx?list=%7B1111%26injected%3D1%7D&ID=42%23frag%26x%3D1"
        );
    }

    #[test]
    fn upgrade_minimal_delta_select_heals_bare_id_select_and_preserves_full_select() {
        let trailing = "https://graph.microsoft.com/v1.0/me/drive/root/delta?token=abc&$select=id";
        assert_eq!(
            upgrade_minimal_delta_select(trailing),
            format!("https://graph.microsoft.com/v1.0/me/drive/root/delta?token=abc&$select={DELTA_SELECT}")
        );

        let middle = "https://graph.microsoft.com/v1.0/me/drive/root/delta?$select=id&token=abc";
        assert_eq!(
            upgrade_minimal_delta_select(middle),
            format!("https://graph.microsoft.com/v1.0/me/drive/root/delta?$select={DELTA_SELECT}&token=abc")
        );

        let full = format!("https://graph.microsoft.com/v1.0/me/drive/root/delta?token=abc&$select={DELTA_SELECT}");
        assert_eq!(upgrade_minimal_delta_select(&full), full);
    }
}
