use std::sync::Arc;
use std::time::Duration;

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
        })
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

    /// `len` bytes of a file's content from `offset` (fewer at its end).
    /// For on-demand files, which are fetched piece by piece.
    pub async fn download_range(&self, id: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.download_range_matching(id, offset, len, None).await
    }

    /// Like [`download_range`], additionally checking `If-Match` when an eTag is known
    /// so cross-version range splicing returns `PreconditionFailed`.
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
        let url = format!("{}/content", self.item_url(id));
        let end = offset.saturating_add(len - 1);
        let range = format!("bytes={offset}-{end}");
        let mut backoff = Duration::from_secs(2);
        for attempt in 1..=MAX_ATTEMPTS {
            let mut resp = self
                .send(true, || {
                    let req = self.http.get(&url).header(header::RANGE, &range);
                    match if_match {
                        Some(etag) if !etag.is_empty() => req.header(header::IF_MATCH, etag),
                        _ => req,
                    }
                })
                .await?;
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
                let mut skipped = 0u64;
                let mut stream_err = None;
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
                        Err(e) => {
                            stream_err = Some(e);
                            break;
                        }
                    }
                }
                if let Some(e) = stream_err {
                    if attempt < MAX_ATTEMPTS && (e.is_body() || e.is_timeout()) {
                        bd_activity::waiting(bd_activity::Wait::Network, backoff);
                        tokio::time::sleep(backoff).await;
                        backoff = (backoff * 2).min(MAX_BACKOFF);
                        continue;
                    }
                    return Err(e.into());
                }
                return Ok(out);
            }
            match resp.bytes().await {
                Ok(bytes) => {
                    limits::pace(Direction::Download, bytes.len() as u64).await;
                    return Ok(bytes.to_vec());
                }
                Err(e) if attempt < MAX_ATTEMPTS && (e.is_body() || e.is_timeout()) => {
                    bd_activity::waiting(bd_activity::Wait::Network, backoff);
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(GraphError::Throttled { attempts: MAX_ATTEMPTS })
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
    if segments.len() >= 3
        && (segments[0].eq_ignore_ascii_case("sites") || segments[0].eq_ignore_ascii_case("teams"))
    {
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
    let to_resolved = |d: &serde_json::Value| -> Option<ResolvedLibraryDrive> {
        let drive_id = d["id"].as_str()?.to_owned();
        let name = d["name"].as_str().unwrap_or_default();
        let web_url = d["webUrl"].as_str().unwrap_or_default().trim_end_matches('/').to_owned();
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
    };

    // 1. Exact or prefix URL match.
    if let Some(target) = target_url.map(normalize_url).filter(|u| !u.is_empty()) {
        if let Some(matched) = drives.iter().find(|d| {
            d["webUrl"].as_str().map(normalize_url).is_some_and(|u| {
                !u.is_empty() && (u == target || target.starts_with(&format!("{u}/")) || u.starts_with(&format!("{target}/")))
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
                    && (last_seg.eq_ignore_ascii_case("Shared Documents")
                        || name.eq_ignore_ascii_case("Documents")))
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

    #[test]
    fn sharepoint_site_candidates_splits_site_and_library() {
        let cands = sharepoint_site_candidates("https://contoso.sharepoint.com/sites/Engineering/Shared%20Documents").unwrap();
        assert_eq!(cands[0], ("contoso.sharepoint.com".into(), "sites/Engineering".into(), Some("Shared Documents".into())));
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
}
