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

use std::collections::HashMap;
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

/// Library-level permission metadata from SharePoint REST.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharePointListMeta {
    pub force_checkout: bool,
    pub root_perms: ItemPermissions,
    pub current_user_id: Option<i64>,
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
        .pool_max_idle_per_host(2)
        .pool_idle_timeout(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(45))
        .build()?;
    Ok(CLIENT.get_or_init(|| built).clone())
}

impl SharePointClient {
    pub fn new(tokens: Arc<dyn TokenSource>, site_url: &str, list_id: &str) -> Result<Self> {
        let http = shared_sharepoint_http()?;
        let clean_list = list_id
            .trim()
            .trim_start_matches('{')
            .trim_end_matches('}')
            .to_lowercase();
        if !is_valid_guid(&clean_list) {
            return Err(GraphError::Status {
                status: 400,
                body: "invalid SharePoint list GUID".into(),
            });
        }
        let parsed_site = reqwest::Url::parse(site_url.trim()).map_err(|_| GraphError::Status {
            status: 400,
            body: "invalid SharePoint site URL".into(),
        })?;
        let scheme = parsed_site.scheme();
        if scheme != "https" && !(cfg!(test) && scheme == "http") {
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
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let status = resp.status();
            if status.is_success() {
                let bytes = resp.bytes().await?;
                return Ok(serde_json::from_slice(&bytes)?);
            }
            match status {
                StatusCode::UNAUTHORIZED if !refreshed && attempt < MAX_ATTEMPTS => {
                    refreshed = true;
                    self.tokens.invalidate().await;
                    continue;
                }
                StatusCode::UNAUTHORIZED => {
                    let body = resp.text().await.unwrap_or_default();
                    return Err(GraphError::Auth(bd_auth::AuthError::Rejected {
                        code: "unauthorized".into(),
                        description: body.chars().take(300).collect(),
                    }));
                }
                StatusCode::FORBIDDEN => {
                    let body = resp.text().await.unwrap_or_default();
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
                    tokio::time::sleep(wait).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                _ => {
                    let body = resp.text().await.unwrap_or_default();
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

    /// Reads library-level `ForceCheckout`, root `EffectiveBasePermissions`,
    /// and the signed-in user's SharePoint numeric `Id` (for checkout ownership checks).
    pub async fn list_meta(&self) -> Result<SharePointListMeta> {
        let list_url = format!(
            "{}/_api/web/lists(guid'{}')?$select=ForceCheckout,EffectiveBasePermissions",
            self.site_url, self.list_id
        );
        let list_json = self.get_json(&list_url).await?;
        let obj = list_json.get("d").unwrap_or(&list_json);
        let force_checkout = obj["ForceCheckout"].as_bool().unwrap_or(false);
        let low = parse_low_mask(&obj["EffectiveBasePermissions"]).unwrap_or(0x0000_000F);
        let root_perms = ItemPermissions::from_sp_low_mask(low, force_checkout, false);

        let user_url = format!("{}/_api/web/currentuser?$select=Id", self.site_url);
        let current_user_id = match self.get_json(&user_url).await {
            Ok(v) => v.get("d").unwrap_or(&v).get("Id").and_then(parse_i64),
            Err(e) => {
                tracing::warn!("SharePoint currentuser lookup failed (own checkouts may show locked): {e}");
                None
            }
        };

        Ok(SharePointListMeta {
            force_checkout,
            root_perms,
            current_user_id,
        })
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
            let Some(guid) = row.get("UniqueId").and_then(Value::as_str).and_then(normalize_guid) else {
                continue;
            };
            let Some(low) = row.get("EffectiveBasePermissions").and_then(parse_low_mask) else {
                continue;
            };
            let is_folder = row.get("FSObjType").and_then(parse_i64) == Some(1);
            let checkout_uid = row.get("CheckoutUserId").and_then(parse_i64).filter(|&id| id > 0);
            let checked_out_other =
                !is_folder && checkout_uid.is_some_and(|uid| current_user_id.is_none_or(|me| me != uid));
            items.insert(
                guid,
                ItemPermissions::from_sp_low_mask(low, force_checkout, checked_out_other),
            );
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

fn split_drive_web_url(web_url: &str) -> Option<(String, String)> {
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
}
