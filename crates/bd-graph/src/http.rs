use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bd_auth::TokenSource;
use bd_model::{AccountKind, DeltaPage};
use reqwest::{header, StatusCode};
use serde::Deserialize;

use std::path::Path;

use bd_model::RemoteItem;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::limits::{self, Direction};
use crate::wire::{parse_delta_page, parse_item};
use crate::{DeltaSource, GraphError, RemoteDrive, Result};

/// Above this, an upload session is used (Microsoft recommends 10 MiB per chunk).
const SIMPLE_UPLOAD_MAX: u64 = 4 * 1024 * 1024;
/// Chunk size: 10 MiB, a multiple of 320 KiB as Graph requires.
const CHUNK_SIZE: usize = 10 * 1024 * 1024;

pub const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0";

/// “Decorated” traffic: Microsoft gives low priority to traffic without an ISV User-Agent.
const USER_AGENT: &str = concat!("ISV|BetterDrive|BetterDrive/", env!("CARGO_PKG_VERSION"));

const MAX_ATTEMPTS: u32 = 8;
const MAX_BACKOFF: Duration = Duration::from_secs(300);

const DELTA_SELECT: &str =
    "id,name,size,eTag,cTag,lastModifiedDateTime,parentReference,folder,file,package,deleted,root";

#[derive(Debug, Clone)]
pub struct DriveInfo {
    pub id: String,
    pub kind: AccountKind,
    pub owner: String,
}

/// Who the drive belongs to and how full it is, for the account page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountInfo {
    pub name: String,
    pub email: String,
    /// "personal", "business" or "documentLibrary".
    pub drive_type: String,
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
}

impl GraphClient {
    pub fn new(tokens: Arc<dyn TokenSource>) -> Result<Self> {
        Self::with_base(tokens, GRAPH_BASE)
    }

    pub fn with_base(tokens: Arc<dyn TokenSource>, base: &str) -> Result<Self> {
        // Use read_timeout (per-chunk stall timeout) instead of a total request timeout
        // so large downloads, slow uploads, and rate-limited transfers are not aborted mid-stream.
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .pool_max_idle_per_host(4)
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(60))
            .build()?;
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
        let url = format!("{}?$select=id,driveType,owner", self.drive_path());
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
        })
    }

    /// The owner of the drive and its storage, in one request.
    pub async fn account_info(&self) -> Result<AccountInfo> {
        let url = format!("{}?$select=id,driveType,owner,quota", self.drive_path());
        let v: serde_json::Value = serde_json::from_slice(&self.get(&url).await?)?;
        let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_owned();
        let user = &v["owner"]["user"];
        Ok(AccountInfo {
            name: text(&user["displayName"]),
            email: text(&user["email"]),
            drive_type: text(&v["driveType"]),
            quota_total: v["quota"]["total"].as_u64().unwrap_or(0),
            quota_used: v["quota"]["used"].as_u64().unwrap_or(0),
            quota_state: text(&v["quota"]["state"]),
        })
    }

    async fn get(&self, url: &str) -> Result<Vec<u8>> {
        let resp = self.send(true, || self.http.get(url)).await?;
        Ok(resp.bytes().await?.to_vec())
    }

    /// Sends a request, retrying on 401 (once), 429 and 5xx (honouring
    /// `Retry-After`), and maps the error statuses the engine cares about.
    /// `build` is called again for each attempt; `auth` is `false` for
    /// pre-authenticated URLs (upload sessions), which must not get the token.
    async fn send(&self, auth: bool, build: impl Fn() -> reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let mut refreshed = false;
        let mut backoff = Duration::from_secs(2);
        for attempt in 1..=MAX_ATTEMPTS {
            let mut req = build();
            if auth {
                req = req.bearer_auth(self.tokens.access_token().await?);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) if attempt < MAX_ATTEMPTS && (e.is_timeout() || e.is_connect()) => {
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
                // Retry-After is honoured (clamped to MAX_BACKOFF so a rogue header
                // cannot overflow Instant or stall the engine indefinitely).
                let wait = resp
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .map(|s| Duration::from_secs(s).min(MAX_BACKOFF))
                    .unwrap_or_else(|| jittered(backoff));
                tracing::warn!(
                    attempt,
                    status = status.as_u16(),
                    wait_s = wait.as_secs(),
                    "Graph requested backoff"
                );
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
            return Err(GraphError::Status {
                status: status.as_u16(),
                body: body.chars().take(500).collect(),
            });
        }
        Err(GraphError::Throttled { attempts: MAX_ATTEMPTS })
    }

    /// `len` bytes of a file's content from `offset` (fewer at its end).
    /// For on-demand files, which are fetched piece by piece.
    pub async fn download_range(&self, id: &str, offset: u64, len: u64) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        // Same redirect as `download`; the range travels with it.
        let url = format!("{}/content", self.item_url(id));
        let end = offset.saturating_add(len - 1);
        let range = format!("bytes={offset}-{end}");
        let mut resp = self
            .send(true, || self.http.get(&url).header(header::RANGE, &range))
            .await?;
        if resp.status() == StatusCode::OK {
            // A server that ignores Range sends the whole file: stream and keep only
            // `[offset, offset + len)` so we never buffer a huge file in RAM.
            let want = usize::try_from(len).unwrap_or(usize::MAX);
            let mut out = Vec::with_capacity(want.min(1024 * 1024));
            let mut skipped = 0u64;
            while out.len() < want {
                let Some(chunk) = resp.chunk().await? else {
                    break;
                };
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
            return Ok(out);
        }
        let bytes = resp.bytes().await?;
        limits::pace(Direction::Download, bytes.len() as u64).await;
        Ok(bytes.to_vec())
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
        let body = self.get(&format!("{}?$select=webUrl", self.item_url(id))).await?;
        let v: serde_json::Value = serde_json::from_slice(&body)?;
        v["webUrl"]
            .as_str()
            .filter(|u| !u.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| GraphError::Status {
                status: 502,
                body: "missing webUrl in Graph response".into(),
            })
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
        loop {
            let want = (size - offset).min(self.chunk_size as u64) as usize;
            let mut buf = vec![0u8; want];
            file.read_exact(&mut buf).await?;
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
                Ok(r) => r,
                Err(e) => {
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
        if let Err(e) = write_res {
            drop(file);
            let _ = tokio::fs::remove_file(dest).await;
            return Err(e);
        }
        Ok(())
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
