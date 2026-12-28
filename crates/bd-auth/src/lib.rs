//! Microsoft identity platform authentication for a public application
//! (no secret), personal and work accounts through the `common` endpoint.
//!
//! Supports OAuth 2.0 Authorization Code flow with PKCE over a loopback
//! listener (`http://localhost:<port>`) as the primary sign-in method, with
//! device code flow kept as a fallback for headless or restricted environments.

use std::collections::HashMap;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use url::Url;

pub mod policy;

pub const DEFAULT_AUTHORITY: &str = "https://login.microsoftonline.com/common/oauth2/v2.0";

/// `Files.ReadWrite` covers the signed-in user's own OneDrive (`/me/drive`)
/// without triggering Entra ID's default admin-consent block on `.All` scopes.
/// `Files.ReadWrite.All` and `Sites.ReadWrite.All` are only requested
/// incrementally when a SharePoint library is added.
pub const DEFAULT_SCOPES: &str = "Files.ReadWrite User.Read offline_access";
/// Scopes required for work/school accounts accessing SharePoint libraries.
pub const SHAREPOINT_SCOPES: &str = "Files.ReadWrite.All Sites.ReadWrite.All User.Read offline_access";

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("sign-in refused by Microsoft: {code}: {description}")]
    Rejected { code: String, description: String },
    #[error("temporary sign-in error ({status}): {description}")]
    Transient { status: u16, description: String },
    #[error("the sign-in code expired before it was confirmed")]
    DeviceCodeExpired,
    #[error("sign-in timed out before it was completed")]
    LoginExpired,
    #[error("sign-in was cancelled")]
    Cancelled,
    #[error("no account signed in: run `betterdrive login`")]
    NotLoggedIn,
}

/// Structured classification of Microsoft Entra ID OAuth rejection errors so
/// UI layers can render actionable, localized guidance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthRejectionKind {
    /// Tenant requires an IT administrator to grant consent (`consent_required`,
    /// `AADSTS65001`, `AADSTS90094`, `AADSTS900941`).
    AdminConsentRequired,
    /// Blocked by Conditional Access, device compliance, or MFA policy
    /// (`AADSTS53000`, `AADSTS53001`, `AADSTS53002`, `AADSTS53003`, `AADSTS50076`, `AADSTS50079`).
    ConditionalAccess,
    /// Application is not allowed in the user's tenant or misconfigured
    /// (`unauthorized_client`, `invalid_client`, `AADSTS50020`, `AADSTS700016`, `AADSTS7000112`, `AADSTS650057`).
    UnauthorizedClient,
    /// User declined consent or access was denied (`access_denied`, `authorization_declined`, `AADSTS65004`).
    AccessDenied,
    /// Sign-in or device code timed out / expired.
    Expired,
    /// Unclassified rejection.
    Other,
}

/// Classifies an Entra ID OAuth `error` code and `error_description` into a
/// structured [`AuthRejectionKind`].
pub fn classify_rejection(code: &str, description: &str) -> AuthRejectionKind {
    let code_lc = code.trim().to_ascii_lowercase();
    let desc_uc = description.to_ascii_uppercase();

    // Check specific Entra ID AADSTS codes in the description first because
    // Entra often pairs them with a generic OAuth code like `invalid_grant` or `access_denied`.
    if desc_uc.contains("AADSTS90094") || desc_uc.contains("AADSTS65001") || code_lc == "consent_required" {
        return AuthRejectionKind::AdminConsentRequired;
    }
    if desc_uc.contains("AADSTS53000")
        || desc_uc.contains("AADSTS53001")
        || desc_uc.contains("AADSTS53002")
        || desc_uc.contains("AADSTS53003")
        || desc_uc.contains("AADSTS50076")
        || desc_uc.contains("AADSTS50079")
        || desc_uc.contains("CONDITIONAL ACCESS")
    {
        return AuthRejectionKind::ConditionalAccess;
    }
    if desc_uc.contains("AADSTS50020")
        || desc_uc.contains("AADSTS700016")
        || desc_uc.contains("AADSTS7000112")
        || desc_uc.contains("AADSTS650057")
        || code_lc == "unauthorized_client"
        || code_lc == "invalid_client"
    {
        return AuthRejectionKind::UnauthorizedClient;
    }
    if desc_uc.contains("AADSTS65004") || code_lc == "access_denied" || code_lc == "authorization_declined" {
        return AuthRejectionKind::AccessDenied;
    }
    if code_lc == "expired_token" {
        return AuthRejectionKind::Expired;
    }
    AuthRejectionKind::Other
}

impl AuthError {
    /// True when the stored credentials are definitively invalid and the user
    /// must sign in again (as opposed to a transient network/5xx/429 glitch).
    pub fn is_permanent_rejection(&self) -> bool {
        matches!(self, AuthError::NotLoggedIn | AuthError::Rejected { .. })
    }

    /// Classifies rejection/expiry errors into a structured [`AuthRejectionKind`].
    pub fn rejection_kind(&self) -> Option<AuthRejectionKind> {
        match self {
            AuthError::Rejected { code, description } => Some(classify_rejection(code, description)),
            AuthError::DeviceCodeExpired | AuthError::LoginExpired => Some(AuthRejectionKind::Expired),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, AuthError>;

/// Provides a valid access token. `bd-graph` only knows this trait.
#[async_trait]
pub trait TokenSource: Send + Sync {
    async fn access_token(&self) -> Result<String>;
    /// Called after a 401: the cached token must not be served again.
    async fn invalidate(&self);
}

#[derive(Clone, Serialize, Deserialize)]
pub struct StoredToken {
    pub client_id: String,
    pub refresh_token: String,
    #[serde(default)]
    pub scopes: String,
    /// Shared access token cached on disk so multiple processes (app, File Provider,
    /// SharePoint libraries) reuse it without racing on refresh-token rotation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    /// Wall-clock Unix seconds when `access_token` expires (advances across OS sleep).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_expires_at: Option<u64>,
}

impl fmt::Debug for StoredToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredToken")
            .field("client_id", &self.client_id)
            .field("refresh_token", &"<redacted>")
            .field("scopes", &self.scopes)
            .finish()
    }
}

#[derive(Deserialize)]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub expires_in: u64,
    #[serde(default = "default_interval")]
    pub interval: u64,
    #[serde(default)]
    pub message: String,
}

impl fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceCode")
            .field("device_code", &"<redacted>")
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish()
    }
}

/// Active OAuth 2.0 Authorization Code + PKCE sign-in waiting on a loopback callback.
pub struct BrowserLogin {
    pub authorize_url: String,
    pub redirect_uri: String,
    pub expires_in: u64,
    code_verifier: String,
    state: String,
    scopes: String,
    listeners: Vec<TcpListener>,
}

impl fmt::Debug for BrowserLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserLogin")
            .field("authorize_url", &bd_log::redact::sanitize_url(&self.authorize_url))
            .field("redirect_uri", &self.redirect_uri)
            .field("expires_in", &self.expires_in)
            .field("code_verifier", &"<redacted>")
            .field("state", &"<redacted>")
            .field("scopes", &self.scopes)
            .finish()
    }
}

const BROWSER_LOGIN_TIMEOUT_SECS: u64 = 600;

fn random_b64url(len: usize) -> Result<String> {
    let mut buf = vec![0u8; len];
    getrandom::fill(&mut buf).map_err(|e| std::io::Error::other(format!("OS randomness unavailable: {e}")))?;
    Ok(URL_SAFE_NO_PAD.encode(&buf))
}

fn pkce_challenge(verifier: &str) -> String {
    let digest = Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest)
}

fn default_interval() -> u64 {
    5
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    expires_in: u64,
    #[serde(default)]
    scope: String,
}

/// An interactive sign-in held in memory until its drive has been checked.
/// A failed identity check must never replace the sync worker's credentials.
pub struct LoginGrant {
    stored: StoredToken,
    invalid: AtomicBool,
}

impl LoginGrant {
    fn new(client_id: &str, tok: TokenResponse) -> Result<Self> {
        let refresh_token = tok
            .refresh_token
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AuthError::Rejected {
                code: "no_refresh_token".into(),
                description: "the offline_access scope was not granted".into(),
            })?;
        Ok(Self {
            stored: StoredToken {
                client_id: client_id.to_owned(),
                refresh_token,
                scopes: tok.scope,
                access_token: Some(tok.access_token),
                access_expires_at: Some(now_unix().saturating_add(tok.expires_in)),
            },
            invalid: AtomicBool::new(false),
        })
    }
}

#[async_trait]
impl TokenSource for LoginGrant {
    async fn access_token(&self) -> Result<String> {
        if self.invalid.load(Ordering::Acquire) || self.stored.access_expires_at.unwrap_or(0) <= now_unix() {
            return Err(AuthError::LoginExpired);
        }
        self.stored.access_token.clone().ok_or(AuthError::NotLoggedIn)
    }

    async fn invalidate(&self) {
        self.invalid.store(true, Ordering::Release);
    }
}

#[derive(Debug, Deserialize)]
struct ErrorResponse {
    error: String,
    #[serde(default)]
    error_description: String,
}

struct Cached {
    access_token: String,
    /// Wall-clock Unix seconds so expiry remains accurate across OS sleep/hibernation.
    expires_at: u64,
}

pub struct Authenticator {
    http: reqwest::Client,
    authority: String,
    cache_path: PathBuf,
    /// Minimum Microsoft Graph scopes required for this authenticator (e.g. `SHAREPOINT_SCOPES`
    /// for SharePoint libraries and work accounts owning SharePoint libraries).
    required_scopes: Option<String>,
    cached: std::sync::Mutex<Option<Cached>>,
    /// Per-scope cached access tokens for secondary resources (e.g. SharePoint REST
    /// `https://<tenant>.sharepoint.com/AllSites.Read`) without clobbering the Graph token.
    scoped_cached: std::sync::Mutex<HashMap<String, Cached>>,
    /// Cooldown deadline (Unix seconds) for secondary scopes rejected by Entra ID so
    /// periodic polls do not spam `/token` when a tenant hasn't granted SharePoint REST consent.
    scoped_blocked_until: std::sync::Mutex<HashMap<String, u64>>,
    refresh_lock: Mutex<()>,
}

const EXPIRY_MARGIN_SECS: u64 = 120;

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn lock_file_path(cache_path: &Path) -> PathBuf {
    let mut name = cache_path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("token.json"));
    name.push(".lock");
    cache_path.with_file_name(name)
}

/// Acquires an exclusive cross-process OS advisory lock beside `cache_path`.
fn lock_token_file(cache_path: &Path) -> std::io::Result<std::fs::File> {
    let path = lock_file_path(cache_path);
    if let Some(dir) = path.parent() {
        bd_model::private_fs::create_private_dir_all(dir)?;
    }
    let file = bd_model::private_fs::open_private(&path)?;
    file.lock()?;
    Ok(file)
}

const GRAPH_SCOPE_HOSTS: [&str; 4] = [
    "graph.microsoft.com/",
    "graph.microsoft.us/",
    "dod-graph.microsoft.us/",
    "microsoftgraph.chinacloudapi.cn/",
];

fn normalize_graph_scope(scope: &str) -> &str {
    for scheme in ["https://", "http://"] {
        if scope.len() > scheme.len() && scope[..scheme.len()].eq_ignore_ascii_case(scheme) {
            let rest = &scope[scheme.len()..];
            for host in GRAPH_SCOPE_HOSTS {
                if rest.len() > host.len() && rest[..host.len()].eq_ignore_ascii_case(host) {
                    return &rest[host.len()..];
                }
            }
        }
    }
    scope
}

fn is_graph_scope(scope: &str) -> bool {
    if let Some(rest) = scope.strip_prefix("https://").or_else(|| scope.strip_prefix("http://")) {
        let lower = rest.to_ascii_lowercase();
        GRAPH_SCOPE_HOSTS.iter().any(|host| lower.starts_with(host))
    } else {
        !scope.contains("://")
    }
}

fn is_oidc_meta_scope(scope: &str) -> bool {
    matches!(
        scope.to_ascii_lowercase().as_str(),
        "offline_access" | "openid" | "profile" | "email"
    )
}

fn has_graph_api_scope(scopes: &str) -> bool {
    scopes
        .split_whitespace()
        .any(|s| is_graph_scope(s) && !is_oidc_meta_scope(s))
}

fn ensure_offline_access(scopes: &str) -> String {
    let mut parts: Vec<&str> = scopes.split_whitespace().collect();
    if !parts.iter().any(|s| s.eq_ignore_ascii_case("offline_access")) {
        parts.push("offline_access");
    }
    parts.join(" ")
}

fn filter_graph_scopes(scopes: &str) -> Option<String> {
    let kept: Vec<&str> = scopes.split_whitespace().filter(|s| is_graph_scope(s)).collect();
    if !kept.iter().any(|s| !is_oidc_meta_scope(s)) {
        return None;
    }
    Some(ensure_offline_access(&kept.join(" ")))
}

fn has_all_scopes(granted: &str, wanted: &str) -> bool {
    wanted
        .split_whitespace()
        .filter(|req| !req.eq_ignore_ascii_case("offline_access"))
        .all(|req| {
            let req_norm = normalize_graph_scope(req);
            granted
                .split_whitespace()
                .any(|have| normalize_graph_scope(have).eq_ignore_ascii_case(req_norm))
        })
}

fn is_transient_win_io(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::PermissionDenied || err.raw_os_error() == Some(32)
}

/// Process-wide shared HTTP/TLS client so all accounts, auth flows, and Graph
/// clients reuse a single `rustls` root certificate store and connection pool.
pub fn shared_http_client() -> reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(concat!("ISV|BetterDrive|BetterDrive/", env!("CARGO_PKG_VERSION")))
                .pool_max_idle_per_host(4)
                .pool_idle_timeout(Duration::from_secs(60))
                .connect_timeout(Duration::from_secs(30))
                .read_timeout(Duration::from_secs(60))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new())
        })
        .clone()
}

fn build_http() -> reqwest::Client {
    shared_http_client()
}

impl Authenticator {
    pub fn new(cache_path: impl Into<PathBuf>) -> Self {
        Self::with_authority(cache_path, DEFAULT_AUTHORITY)
    }

    pub fn with_authority(cache_path: impl Into<PathBuf>, authority: &str) -> Self {
        Self {
            http: build_http(),
            authority: authority.trim_end_matches('/').to_owned(),
            cache_path: cache_path.into(),
            required_scopes: None,
            cached: std::sync::Mutex::new(None),
            scoped_cached: std::sync::Mutex::new(HashMap::new()),
            scoped_blocked_until: std::sync::Mutex::new(HashMap::new()),
            refresh_lock: Mutex::new(()),
        }
    }

    /// Creates an [`Authenticator`] configured with the OAuth authority from `policy`.
    pub fn from_policy(cache_path: impl Into<PathBuf>, policy: &policy::EnterprisePolicy) -> Self {
        Self::with_authority(cache_path, &policy.authority_url)
    }

    /// Configured OAuth 2.0 v2.0 authority URL.
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// Also used by profiles sharing this authenticator's credential file.
    pub fn cache_path(&self) -> &Path {
        &self.cache_path
    }

    /// Requires at least `scopes` (e.g. `SHAREPOINT_SCOPES`) whenever refreshing
    /// Microsoft Graph access tokens from `token.json`.
    pub fn with_required_scopes(mut self, scopes: impl Into<String>) -> Self {
        let scopes = scopes.into();
        self.required_scopes = (!scopes.trim().is_empty()).then_some(scopes);
        self
    }

    pub fn is_logged_in(&self) -> bool {
        self.load().is_ok_and(|t| !t.refresh_token.is_empty())
    }

    /// Evicts only the in-memory cached access token so the next request reloads
    /// `token.json` from disk without modifying the shared token file.
    pub fn evict_cached(&self) {
        self.set_cached(None);
    }

    /// SHA-256 fingerprint of the currently stored credentials on disk, used to
    /// detect when another space or process re-authenticated a shared `token.json`.
    pub fn token_fingerprint(&self) -> Option<[u8; 32]> {
        let stored = self.load().ok()?;
        if stored.refresh_token.is_empty() {
            return None;
        }
        let mut hasher = Sha256::new();
        hasher.update(stored.refresh_token.as_bytes());
        hasher.update(b"\0");
        hasher.update(stored.scopes.as_bytes());
        hasher.update(b"\0");
        if let Some(access) = &stored.access_token {
            hasher.update(access.as_bytes());
        }
        Some(hasher.finalize().into())
    }

    fn set_cached(&self, value: Option<Cached>) {
        *self.cached.lock().unwrap_or_else(|p| p.into_inner()) = value;
    }

    fn fresh_cached(&self) -> Option<String> {
        let guard = self.cached.lock().unwrap_or_else(|p| p.into_inner());
        let c = guard.as_ref()?;
        (c.expires_at > now_unix().saturating_add(EXPIRY_MARGIN_SECS)).then(|| c.access_token.clone())
    }

    fn fresh_from_stored(&self, stored: &StoredToken) -> Option<Cached> {
        let token = stored.access_token.as_ref().filter(|t| !t.is_empty())?;
        let expires_at = stored.access_expires_at?;
        if expires_at <= now_unix().saturating_add(EXPIRY_MARGIN_SECS) {
            return None;
        }
        // Never serve a cached token whose recorded scopes are non-Graph (e.g. a
        // SharePoint REST token) or missing required Graph scopes.
        if !stored.scopes.trim().is_empty() && !has_graph_api_scope(&stored.scopes) {
            return None;
        }
        if let Some(req) = self.required_scopes.as_deref() {
            if !has_all_scopes(&stored.scopes, req) {
                return None;
            }
        }
        Some(Cached {
            access_token: token.clone(),
            expires_at,
        })
    }

    /// Chooses explicit Microsoft Graph scopes for a `grant_type=refresh_token` call.
    /// Microsoft Entra ID v2.0 requires an explicit `scope` on multi-resource refresh
    /// tokens; omitting it after a SharePoint REST refresh (`AllSites.Read`) yields a
    /// SharePoint-audience token that Microsoft Graph rejects with 401.
    fn graph_refresh_scopes(&self, stored: &StoredToken, scope_override: Option<&str>) -> String {
        if let Some(override_scopes) = scope_override.map(str::trim).filter(|s| !s.is_empty()) {
            return ensure_offline_access(override_scopes);
        }
        if let Some(req) = self.required_scopes.as_deref() {
            if !has_all_scopes(&stored.scopes, req) {
                return ensure_offline_access(req);
            }
        }
        if let Some(existing) = filter_graph_scopes(&stored.scopes) {
            return existing;
        }
        ensure_offline_access(self.required_scopes.as_deref().unwrap_or(DEFAULT_SCOPES))
    }

    fn org_authority(&self) -> String {
        if self.authority.contains("/common/") {
            self.authority.replacen("/common/", "/organizations/", 1)
        } else {
            self.authority.clone()
        }
    }

    async fn bind_loopback_login(
        authority: &str,
        client_id: &str,
        scopes: &str,
        login_hint: Option<&str>,
        select_account: bool,
    ) -> Result<BrowserLogin> {
        let code_verifier = random_b64url(32)?;
        let code_challenge = pkce_challenge(&code_verifier);
        let state = random_b64url(16)?;

        let v4 = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
        let port = v4.local_addr()?.port();
        let mut listeners = vec![v4];
        // Also bind IPv6 loopback on the same port when available so browsers
        // resolving `localhost` to `::1` connect without fallback delay.
        if let Ok(v6) = TcpListener::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, port))).await {
            listeners.push(v6);
        }

        let redirect_uri = format!("http://localhost:{port}");
        let mut url = Url::parse(&format!("{authority}/authorize"))
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        {
            let mut qp = url.query_pairs_mut();
            qp.append_pair("client_id", client_id)
                .append_pair("response_type", "code")
                .append_pair("redirect_uri", &redirect_uri)
                .append_pair("response_mode", "query")
                .append_pair("scope", scopes)
                .append_pair("state", &state)
                .append_pair("code_challenge", &code_challenge)
                .append_pair("code_challenge_method", "S256");
            if let Some(hint) = login_hint.filter(|s| !s.is_empty()) {
                qp.append_pair("login_hint", hint);
            } else if select_account {
                qp.append_pair("prompt", "select_account");
            }
        }

        Ok(BrowserLogin {
            authorize_url: url.into(),
            redirect_uri,
            expires_in: BROWSER_LOGIN_TIMEOUT_SECS,
            code_verifier,
            state,
            scopes: scopes.to_owned(),
            listeners,
        })
    }

    async fn await_browser_code(login: &BrowserLogin, cancel: &AtomicBool) -> Result<String> {
        let deadline = now_unix().saturating_add(login.expires_in);
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(AuthError::Cancelled);
            }
            if now_unix() > deadline {
                return Err(AuthError::LoginExpired);
            }
            let accepted = tokio::time::timeout(Duration::from_millis(250), accept_any(&login.listeners)).await;
            let mut stream = match accepted {
                Ok(Ok(stream)) => stream,
                Ok(Err(e)) => return Err(e.into()),
                Err(_) => continue,
            };
            match handle_loopback_request(&mut stream, &login.state).await {
                CallbackOutcome::Code(code) => return Ok(code),
                CallbackOutcome::Rejected { code, description } => {
                    return Err(AuthError::Rejected { code, description });
                }
                CallbackOutcome::Ignore => continue,
            }
        }
    }

    /// Step 1 of the PKCE + loopback flow: binds a local callback port and builds
    /// the Microsoft authorization URL to open in the user's system browser.
    /// When `login_hint` is non-empty, Microsoft pre-fills that account; otherwise
    /// `prompt=select_account` is sent so the user can choose freely.
    pub async fn begin_browser_login(
        &self,
        client_id: &str,
        scopes: &str,
        login_hint: Option<&str>,
    ) -> Result<BrowserLogin> {
        Self::bind_loopback_login(&self.authority, client_id, scopes, login_hint, true).await
    }

    /// Step 2 of the PKCE + loopback flow: waits for the browser redirect and
    /// exchanges the authorization code for tokens.
    pub async fn finish_browser_login(&self, client_id: &str, login: BrowserLogin) -> Result<()> {
        let never = AtomicBool::new(false);
        self.finish_browser_login_cancellable(client_id, login, &never).await
    }

    /// Step 2 (cancellable): waits on the loopback listener until Microsoft redirects
    /// back, the timeout elapses, or `cancel` becomes `true`.
    pub async fn finish_browser_login_cancellable(
        &self,
        client_id: &str,
        login: BrowserLogin,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let grant = self.exchange_browser_login(client_id, login, cancel).await?;
        self.accept_login(&grant).await
    }

    /// Exchange a browser response without exposing it to other processes.
    pub async fn exchange_browser_login(
        &self,
        client_id: &str,
        login: BrowserLogin,
        cancel: &AtomicBool,
    ) -> Result<LoginGrant> {
        let started = std::time::Instant::now();
        let auth_code = Self::await_browser_code(&login, cancel).await?;
        if cancel.load(Ordering::Relaxed) {
            return Err(AuthError::Cancelled);
        }

        let resp = self
            .http
            .post(format!("{}/token", self.authority))
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", client_id),
                ("code", auth_code.as_str()),
                ("redirect_uri", login.redirect_uri.as_str()),
                ("code_verifier", login.code_verifier.as_str()),
                ("scope", login.scopes.as_str()),
            ])
            .send()
            .await?;
        let tok: TokenResponse = match Self::parse(resp).await {
            Ok(tok) => tok,
            Err(err) => {
                tracing::warn!(
                    target: "bd_auth::login",
                    op = "browser_login_exchange",
                    duration_ms = started.elapsed().as_millis() as u64,
                    err_msg = %err,
                    "browser PKCE token exchange failed"
                );
                return Err(err);
            }
        };
        if cancel.load(Ordering::Relaxed) {
            return Err(AuthError::Cancelled);
        }
        LoginGrant::new(client_id, tok)
    }

    /// Step 1 of dynamic one-time browser consent for a secondary organizational resource
    /// scope (e.g. `https://<tenant>.sharepoint.com/AllSites.Read`). Uses the `/organizations`
    /// endpoint so work/school accounts can consent even when the Entra app registration also
    /// supports personal Microsoft accounts.
    pub async fn begin_scope_consent(
        &self,
        client_id: &str,
        scope: &str,
        login_hint: Option<&str>,
    ) -> Result<BrowserLogin> {
        let authority = self.org_authority();
        let full_scope = format!("{} offline_access", scope.trim());
        Self::bind_loopback_login(&authority, client_id, &full_scope, login_hint, false).await
    }

    /// Step 2 of dynamic secondary-scope consent: exchanges the code, caches the resulting
    /// token strictly in the secondary-scope cache (never overwriting the primary Microsoft
    /// Graph access token or scopes), clears any rejection cooldown, and persists any rotated
    /// refresh token.
    pub async fn finish_scope_consent_cancellable(
        &self,
        client_id: &str,
        scope: &str,
        login: BrowserLogin,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let auth_code = Self::await_browser_code(&login, cancel).await?;
        if cancel.load(Ordering::Relaxed) {
            return Err(AuthError::Cancelled);
        }

        let authority = self.org_authority();
        let resp = self
            .http
            .post(format!("{authority}/token"))
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", client_id),
                ("code", auth_code.as_str()),
                ("redirect_uri", login.redirect_uri.as_str()),
                ("code_verifier", login.code_verifier.as_str()),
                ("scope", login.scopes.as_str()),
            ])
            .send()
            .await?;
        let tok: TokenResponse = Self::parse(resp).await?;
        if cancel.load(Ordering::Relaxed) {
            return Err(AuthError::Cancelled);
        }

        let key = scope.trim().to_ascii_lowercase();
        let _refresh = self.refresh_lock.lock().await;
        if let Some(ref rotated) = tok.refresh_token {
            if !rotated.is_empty() && self.cache_path.exists() {
                let lock_path = self.cache_path.clone();
                let _file_lock = tokio::task::spawn_blocking(move || lock_token_file(&lock_path))
                    .await
                    .map_err(std::io::Error::other)??;
                if let Ok(mut stored) = self.load() {
                    // Guard against cross-account token contamination if the user picked a
                    // different Microsoft account in the browser despite `login_hint`.
                    if let (Some(expected_oid), Some(actual_oid)) = (
                        stored.access_token.as_deref().and_then(jwt_subject_oid),
                        jwt_subject_oid(&tok.access_token),
                    ) {
                        if !expected_oid.eq_ignore_ascii_case(&actual_oid) {
                            return Err(AuthError::Rejected {
                                code: "account_mismatch".into(),
                                description: "consented with a different Microsoft account than the signed-in profile"
                                    .into(),
                            });
                        }
                    }
                    if stored.refresh_token != *rotated {
                        stored.refresh_token = rotated.clone();
                        self.save(&stored)?;
                    }
                }
            }
        }
        let expires_at = now_unix().saturating_add(tok.expires_in);
        self.scoped_blocked_until
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&key);
        self.scoped_cached.lock().unwrap_or_else(|p| p.into_inner()).insert(
            key,
            Cached {
                access_token: tok.access_token,
                expires_at,
            },
        );
        Ok(())
    }

    /// Atomically publish the accepted sign-in to the shared credential store.
    pub async fn accept_login(&self, grant: &LoginGrant) -> Result<()> {
        let lock_path = self.cache_path.clone();
        let _file_lock = tokio::task::spawn_blocking(move || lock_token_file(&lock_path))
            .await
            .map_err(std::io::Error::other)??;
        let access_token = grant.access_token().await?;
        self.save(&grant.stored)?;
        self.set_cached(Some(Cached {
            access_token,
            expires_at: grant.stored.access_expires_at.unwrap_or(0),
        }));
        self.scoped_cached.lock().unwrap_or_else(|p| p.into_inner()).clear();
        self.scoped_blocked_until
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        tracing::info!(target: "bd_auth::login", op = "login", outcome = "ok", "sign-in succeeded");
        Ok(())
    }

    /// Step 1 of the device code flow: get the code to show the user.
    pub async fn begin_device_login(&self, client_id: &str, scopes: &str) -> Result<DeviceCode> {
        let resp = self
            .http
            .post(format!("{}/devicecode", self.authority))
            .form(&[("client_id", client_id), ("scope", scopes)])
            .send()
            .await?;
        Self::parse(resp).await
    }

    /// Step 2: wait for the user to confirm in their browser, then
    /// store the refresh token.
    pub async fn finish_device_login(&self, client_id: &str, code: &DeviceCode) -> Result<()> {
        let never = AtomicBool::new(false);
        self.finish_device_login_cancellable(client_id, code, &never).await
    }

    /// Step 2 (cancellable): polls until confirmed, expired, or `cancel` becomes `true`.
    pub async fn finish_device_login_cancellable(
        &self,
        client_id: &str,
        code: &DeviceCode,
        cancel: &AtomicBool,
    ) -> Result<()> {
        let grant = self.exchange_device_login(client_id, code, cancel).await?;
        self.accept_login(&grant).await
    }

    /// Poll the device flow, retaining its result only in memory.
    pub async fn exchange_device_login(
        &self,
        client_id: &str,
        code: &DeviceCode,
        cancel: &AtomicBool,
    ) -> Result<LoginGrant> {
        let started = std::time::Instant::now();
        let deadline = now_unix().saturating_add(code.expires_in);
        let mut interval = code.interval.max(1);
        let mut polls = 0u32;
        loop {
            let mut waited = 0u64;
            while waited < interval * 1000 {
                if cancel.load(Ordering::Relaxed) {
                    return Err(AuthError::Cancelled);
                }
                let step = (interval * 1000 - waited).min(250);
                tokio::time::sleep(Duration::from_millis(step)).await;
                waited += step;
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(AuthError::Cancelled);
            }
            if now_unix() > deadline {
                tracing::warn!(
                    target: "bd_auth::login",
                    op = "device_login",
                    polls,
                    duration_ms = started.elapsed().as_millis() as u64,
                    "device code sign-in expired"
                );
                return Err(AuthError::DeviceCodeExpired);
            }
            polls += 1;
            let resp = self
                .http
                .post(format!("{}/token", self.authority))
                .form(&[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("client_id", client_id),
                    ("device_code", code.device_code.as_str()),
                ])
                .send()
                .await?;
            match Self::parse::<TokenResponse>(resp).await {
                Ok(tok) => {
                    if cancel.load(Ordering::Relaxed) {
                        return Err(AuthError::Cancelled);
                    }
                    return LoginGrant::new(client_id, tok);
                }
                Err(AuthError::Rejected { code, .. }) if code == "authorization_pending" => {}
                Err(AuthError::Rejected { code, .. }) if code == "slow_down" => interval += 5,
                Err(AuthError::Rejected { code, .. }) if code == "expired_token" => {
                    tracing::warn!(
                        target: "bd_auth::login",
                        op = "device_login",
                        polls,
                        duration_ms = started.elapsed().as_millis() as u64,
                        "device code sign-in expired remotely"
                    );
                    return Err(AuthError::DeviceCodeExpired);
                }
                Err(AuthError::Transient { .. }) => {}
                Err(e) => {
                    tracing::warn!(
                        target: "bd_auth::login",
                        op = "device_login",
                        polls,
                        duration_ms = started.elapsed().as_millis() as u64,
                        err_msg = %e,
                        "device code sign-in failed"
                    );
                    return Err(e);
                }
            }
        }
    }

    pub fn logout(&self) -> Result<()> {
        let _file_lock = lock_token_file(&self.cache_path)?;
        self.set_cached(None);
        self.scoped_cached.lock().unwrap_or_else(|p| p.into_inner()).clear();
        self.scoped_blocked_until
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        match std::fs::remove_file(&self.cache_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    /// Acquires an access token for a secondary resource scope (such as SharePoint REST
    /// `https://<tenant>.sharepoint.com/AllSites.Read`) using the stored refresh token,
    /// without overwriting the primary Microsoft Graph access token or its cached scopes.
    pub async fn access_token_for_scope(&self, scope: &str) -> Result<String> {
        const REJECT_COOLDOWN_SECS: u64 = 600;
        let started = std::time::Instant::now();
        let key = scope.trim().to_ascii_lowercase();
        let now = now_unix();
        if let Some(tok) = self
            .scoped_cached
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .filter(|c| c.expires_at > now.saturating_add(EXPIRY_MARGIN_SECS))
            .map(|c| c.access_token.clone())
        {
            return Ok(tok);
        }
        if self
            .scoped_blocked_until
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .is_some_and(|&until| now < until)
        {
            return Err(AuthError::Rejected {
                code: "scope_unavailable".into(),
                description: format!("secondary scope {scope} is in cooldown after rejection"),
            });
        }
        let lock_started = std::time::Instant::now();
        let _refresh = self.refresh_lock.lock().await;
        let lock_wait_ms = lock_started.elapsed().as_millis() as u64;
        let now = now_unix();
        if let Some(tok) = self
            .scoped_cached
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .filter(|c| c.expires_at > now.saturating_add(EXPIRY_MARGIN_SECS))
            .map(|c| c.access_token.clone())
        {
            return Ok(tok);
        }
        if self
            .scoped_blocked_until
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
            .is_some_and(|&until| now < until)
        {
            return Err(AuthError::Rejected {
                code: "scope_unavailable".into(),
                description: format!("secondary scope {scope} is in cooldown after rejection"),
            });
        }
        let lock_path = self.cache_path.clone();
        let _file_lock = tokio::task::spawn_blocking(move || lock_token_file(&lock_path))
            .await
            .map_err(std::io::Error::other)??;
        let stored = self.load()?;
        let resp = self
            .http
            .post(format!("{}/token", self.authority))
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", stored.client_id.as_str()),
                ("refresh_token", stored.refresh_token.as_str()),
                ("scope", scope),
            ])
            .send()
            .await?;
        let tok: TokenResponse = match Self::parse(resp).await {
            Ok(t) => t,
            Err(e @ AuthError::Rejected { .. }) => {
                tracing::warn!(
                    target: "bd_auth::token",
                    op = "access_token_for_scope",
                    scope_kind = "sharepoint_rest",
                    duration_ms = started.elapsed().as_millis() as u64,
                    err_msg = %e,
                    "secondary scope token rejected; entering 600s cooldown"
                );
                self.scoped_blocked_until
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(key, now_unix().saturating_add(REJECT_COOLDOWN_SECS));
                return Err(e);
            }
            Err(e) => {
                tracing::warn!(
                    target: "bd_auth::token",
                    op = "access_token_for_scope",
                    scope_kind = "sharepoint_rest",
                    duration_ms = started.elapsed().as_millis() as u64,
                    err_msg = %e,
                    "secondary scope token refresh failed"
                );
                return Err(e);
            }
        };
        // Persist any rotated refresh_token while preserving the Graph token & scopes on disk.
        let mut rotated = false;
        if let Some(next_refresh) = tok.refresh_token {
            if !next_refresh.is_empty() && next_refresh != stored.refresh_token && self.cache_path.exists() {
                let mut updated = stored;
                updated.refresh_token = next_refresh;
                self.save(&updated)?;
                rotated = true;
            }
        }
        let expires_at = now_unix().saturating_add(tok.expires_in);
        let access_token = tok.access_token;
        self.scoped_cached.lock().unwrap_or_else(|p| p.into_inner()).insert(
            key,
            Cached {
                access_token: access_token.clone(),
                expires_at,
            },
        );
        tracing::debug!(
            target: "bd_auth::token",
            op = "access_token_for_scope",
            scope_kind = "sharepoint_rest",
            cache_hit = "refresh",
            rotated,
            expires_in_s = tok.expires_in,
            lock_wait_ms,
            duration_ms = started.elapsed().as_millis() as u64,
            "acquired secondary scope token"
        );
        Ok(access_token)
    }

    /// Evicts a cached secondary-scope access token (e.g. after a 401 from SharePoint REST).
    pub fn invalidate_scope(&self, scope: &str) {
        let key = scope.trim().to_ascii_lowercase();
        self.scoped_cached
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&key);
    }

    /// Clears all secondary-scope rejection cooldowns (e.g. after dynamic consent or an explicit user refresh).
    pub fn clear_scope_cooldowns(&self) {
        self.scoped_blocked_until
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    /// Ensures the stored token includes all requested `scopes` (e.g. `SHAREPOINT_SCOPES`),
    /// upgrading silently via the refresh token if Microsoft allows it.
    pub async fn ensure_scopes(&self, scopes: &str) -> Result<()> {
        let _refresh = self.refresh_lock.lock().await;
        let lock_path = self.cache_path.clone();
        let _file_lock = tokio::task::spawn_blocking(move || lock_token_file(&lock_path))
            .await
            .map_err(std::io::Error::other)??;
        let stored = self.load()?;
        if has_all_scopes(&stored.scopes, scopes) {
            return Ok(());
        }
        let fresh = self.refresh_locked(&stored, Some(scopes)).await?;
        self.set_cached(Some(fresh));
        Ok(())
    }

    async fn refresh(&self) -> Result<Cached> {
        let started = std::time::Instant::now();
        let lock_path = self.cache_path.clone();
        let _file_lock = tokio::task::spawn_blocking(move || lock_token_file(&lock_path))
            .await
            .map_err(std::io::Error::other)??;
        let file_lock_wait_ms = started.elapsed().as_millis() as u64;
        let stored = self.load()?;
        // Another process may have already refreshed the token while we waited for the lock.
        if let Some(fresh) = self.fresh_from_stored(&stored) {
            tracing::debug!(
                target: "bd_auth::token",
                op = "access_token",
                scope_kind = "graph",
                cache_hit = "disk",
                file_lock_wait_ms,
                duration_ms = started.elapsed().as_millis() as u64,
                "reused fresh access token from disk"
            );
            return Ok(fresh);
        }
        let res = self.refresh_locked(&stored, None).await;
        match &res {
            Ok(_) => {
                tracing::debug!(
                    target: "bd_auth::token",
                    op = "access_token",
                    scope_kind = "graph",
                    cache_hit = "refresh",
                    file_lock_wait_ms,
                    duration_ms = started.elapsed().as_millis() as u64,
                    "refreshed Graph access token"
                );
            }
            Err(err) => {
                tracing::warn!(
                    target: "bd_auth::token",
                    op = "access_token",
                    scope_kind = "graph",
                    file_lock_wait_ms,
                    duration_ms = started.elapsed().as_millis() as u64,
                    err_msg = %err,
                    "Graph access token refresh failed"
                );
            }
        }
        res
    }

    async fn refresh_locked(&self, stored: &StoredToken, scope_override: Option<&str>) -> Result<Cached> {
        let requested_scopes = self.graph_refresh_scopes(stored, scope_override);
        let form: [(&str, &str); 4] = [
            ("grant_type", "refresh_token"),
            ("client_id", stored.client_id.as_str()),
            ("refresh_token", stored.refresh_token.as_str()),
            ("scope", requested_scopes.as_str()),
        ];
        let resp = self
            .http
            .post(format!("{}/token", self.authority))
            .form(&form)
            .send()
            .await?;
        let tok: TokenResponse = Self::parse(resp).await?;
        let expires_at = now_unix().saturating_add(tok.expires_in);
        let granted_scopes = filter_graph_scopes(&tok.scope).unwrap_or(requested_scopes);
        let updated = StoredToken {
            client_id: stored.client_id.clone(),
            refresh_token: tok.refresh_token.unwrap_or_else(|| stored.refresh_token.clone()),
            scopes: granted_scopes,
            access_token: Some(tok.access_token.clone()),
            access_expires_at: Some(expires_at),
        };
        // Only persist if the account was not logged out (protected by `_file_lock`).
        if self.cache_path.exists() {
            self.save(&updated)?;
        }
        Ok(Cached {
            access_token: tok.access_token,
            expires_at,
        })
    }

    async fn parse<T: for<'de> Deserialize<'de>>(resp: reqwest::Response) -> Result<T> {
        let status = resp.status();
        let body = resp.bytes().await?;
        if status.is_success() {
            return Ok(serde_json::from_slice(&body)?);
        }
        let code_u16 = status.as_u16();
        let transient_status = status.is_server_error()
            || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || status == reqwest::StatusCode::REQUEST_TIMEOUT;
        match serde_json::from_slice::<ErrorResponse>(&body) {
            Ok(e) => {
                if transient_status || matches!(e.error.as_str(), "temporarily_unavailable" | "server_error") {
                    Err(AuthError::Transient {
                        status: code_u16,
                        description: if e.error_description.is_empty() {
                            e.error
                        } else {
                            e.error_description
                        },
                    })
                } else {
                    Err(AuthError::Rejected {
                        code: e.error,
                        description: e.error_description,
                    })
                }
            }
            Err(_) => {
                let description: String = String::from_utf8_lossy(&body).chars().take(200).collect();
                if transient_status {
                    Err(AuthError::Transient {
                        status: code_u16,
                        description,
                    })
                } else {
                    Err(AuthError::Rejected {
                        code: format!("http_{code_u16}"),
                        description,
                    })
                }
            }
        }
    }

    fn load(&self) -> Result<StoredToken> {
        for attempt in 0..5 {
            match std::fs::read(&self.cache_path) {
                Ok(bytes) => return Ok(serde_json::from_slice(&bytes)?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(AuthError::NotLoggedIn),
                Err(e) if attempt < 4 && is_transient_win_io(&e) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(e.into()),
            }
        }
        Err(AuthError::NotLoggedIn)
    }

    fn save(&self, token: &StoredToken) -> Result<()> {
        write_private(&self.cache_path, &serde_json::to_vec(token)?)?;
        Ok(())
    }
}

/// Writes a file readable by the current user only, atomically.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        bd_model::private_fs::create_private_dir_all(dir)?;
    }
    bd_model::private_fs::write_private_atomic_synced(path, bytes)
}

#[async_trait]
impl TokenSource for Authenticator {
    async fn access_token(&self) -> Result<String> {
        if let Some(tok) = self.fresh_cached() {
            return Ok(tok);
        }
        let _refresh = self.refresh_lock.lock().await;
        if let Some(tok) = self.fresh_cached() {
            return Ok(tok);
        }
        let fresh = self.refresh().await?;
        let token = fresh.access_token.clone();
        self.set_cached(Some(fresh));
        Ok(token)
    }

    async fn invalidate(&self) {
        let evicted = {
            let mut guard = self.cached.lock().unwrap_or_else(|p| p.into_inner());
            guard.take().map(|c| c.access_token)
        };
        // Clear the shared on-disk access token if it matches the rejected one so the
        // next refresh call hits `/token` instead of re-reading the revoked token.
        let path = self.cache_path.clone();
        let join_path = self.cache_path.clone();
        if let Err(err) = tokio::task::spawn_blocking(move || {
            let _lock = match lock_token_file(&path) {
                Ok(lock) => lock,
                Err(err) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "failed to lock token file during invalidation"
                    );
                    return;
                }
            };
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
                Err(err) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "failed to read token file during invalidation"
                    );
                    return;
                }
            };
            let mut stored = match serde_json::from_slice::<StoredToken>(&bytes) {
                Ok(stored) => stored,
                Err(err) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "failed to parse token file during invalidation"
                    );
                    return;
                }
            };
            if let Some(ref rejected) = evicted {
                if stored.access_token.as_deref() == Some(rejected.as_str()) {
                    stored.access_token = None;
                    stored.access_expires_at = None;
                    match serde_json::to_vec(&stored) {
                        Ok(encoded) => {
                            if let Err(err) = write_private(&path, &encoded) {
                                tracing::warn!(
                                    path = %path.display(),
                                    error = %err,
                                    "failed to write token file during invalidation"
                                );
                            }
                        }
                        Err(err) => {
                            tracing::warn!(
                                path = %path.display(),
                                error = %err,
                                "failed to serialize token file during invalidation"
                            );
                        }
                    }
                }
            }
        })
        .await
        {
            tracing::warn!(
                path = %join_path.display(),
                error = %err,
                "token invalidation task failed"
            );
        }
    }
}

/// Token source backed by an [`Authenticator`] for a secondary OAuth resource scope
/// (e.g. `https://<tenant>.sharepoint.com/AllSites.Read`).
pub struct ScopedToken {
    auth: std::sync::Arc<Authenticator>,
    scope: String,
}

impl ScopedToken {
    pub fn new(auth: std::sync::Arc<Authenticator>, scope: impl Into<String>) -> Self {
        Self {
            auth,
            scope: scope.into(),
        }
    }
}

#[async_trait]
impl TokenSource for ScopedToken {
    async fn access_token(&self) -> Result<String> {
        self.auth.access_token_for_scope(&self.scope).await
    }

    async fn invalidate(&self) {
        self.auth.invalidate_scope(&self.scope);
    }
}

/// Fixed token, for tests and fake servers.
pub struct StaticToken(pub String);

#[async_trait]
impl TokenSource for StaticToken {
    async fn access_token(&self) -> Result<String> {
        Ok(self.0.clone())
    }
    async fn invalidate(&self) {}
}

enum CallbackOutcome {
    Code(String),
    Rejected { code: String, description: String },
    Ignore,
}

async fn accept_any(listeners: &[TcpListener]) -> std::io::Result<TcpStream> {
    match listeners {
        [v4] => Ok(v4.accept().await?.0),
        [v4, v6, ..] => tokio::select! {
            r = v4.accept() => Ok(r?.0),
            r = v6.accept() => Ok(r?.0),
        },
        [] => Err(std::io::Error::other("no loopback listener available")),
    }
}

async fn handle_loopback_request(stream: &mut TcpStream, expected_state: &str) -> CallbackOutcome {
    let mut buf = vec![0u8; 16 * 1024];
    let mut filled = 0usize;
    let read_result = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if filled >= buf.len() {
                break;
            }
            let n = stream.read(&mut buf[filled..]).await?;
            if n == 0 {
                break;
            }
            filled += n;
            if buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        Ok::<(), std::io::Error>(())
    })
    .await;
    if read_result.is_err() || filled == 0 {
        return CallbackOutcome::Ignore;
    }

    let request = String::from_utf8_lossy(&buf[..filled]);
    let Some(first_line) = request.lines().next() else {
        return CallbackOutcome::Ignore;
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    if method != "GET" || !target.starts_with('/') {
        let _ = write_http_response(
            stream,
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            "Method not allowed",
        )
        .await;
        return CallbackOutcome::Ignore;
    }

    let Ok(parsed) = Url::parse(&format!("http://localhost{target}")) else {
        let _ = write_http_response(
            stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            "Invalid request",
        )
        .await;
        return CallbackOutcome::Ignore;
    };
    if parsed.path() != "/" {
        let _ = write_http_response(stream, "404 Not Found", "text/plain; charset=utf-8", "Not found").await;
        return CallbackOutcome::Ignore;
    }

    let mut code = None;
    let mut state = None;
    let mut error = None;
    let mut error_description = None;
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "code" => code = Some(v.into_owned()),
            "state" => state = Some(v.into_owned()),
            "error" => error = Some(v.into_owned()),
            "error_description" => error_description = Some(v.into_owned()),
            _ => {}
        }
    }

    if state.as_deref() != Some(expected_state) {
        let _ = write_http_response(
            stream,
            "400 Bad Request",
            "text/html; charset=utf-8",
            &callback_html(
                "Sign-in mismatch",
                "This sign-in response did not match an active BetterDrive request. You can close this tab and try again from BetterDrive.",
                false,
            ),
        )
        .await;
        return CallbackOutcome::Ignore;
    }

    if let Some(err_code) = error {
        let desc = error_description.unwrap_or_else(|| err_code.clone());
        let _ = write_http_response(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            &callback_html(
                "Sign-in was not completed",
                &format!("Microsoft returned an error ({err_code}). You can close this tab and return to BetterDrive."),
                false,
            ),
        )
        .await;
        return CallbackOutcome::Rejected {
            code: err_code,
            description: desc,
        };
    }

    if let Some(auth_code) = code.filter(|c| !c.is_empty()) {
        let _ = write_http_response(
            stream,
            "200 OK",
            "text/html; charset=utf-8",
            &callback_html(
                "Signed in to BetterDrive",
                "You can close this tab and return to BetterDrive.",
                true,
            ),
        )
        .await;
        return CallbackOutcome::Code(auth_code);
    }

    let _ = write_http_response(
        stream,
        "400 Bad Request",
        "text/html; charset=utf-8",
        &callback_html(
            "Sign-in incomplete",
            "No authorization code was returned. You can close this tab and try again from BetterDrive.",
            false,
        ),
    )
    .await;
    CallbackOutcome::Ignore
}

async fn write_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &str,
) -> std::io::Result<()> {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

fn jwt_subject_oid(token: &str) -> Option<String> {
    let payload_b64 = token.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let val: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    val.get("oid")
        .or_else(|| val.get("sub"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn callback_html(title: &str, message: &str, ok: bool) -> String {
    let title = escape_html(title);
    let message = escape_html(message);
    let accent = if ok { "#16a34a" } else { "#dc2626" };
    let symbol = if ok { "&#10003;" } else { "!" };
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title}</title><style>\
         body{{margin:0;min-height:100vh;display:grid;place-items:center;\
         font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,sans-serif;\
         background:#f5f5f7;color:#111827}}\
         @media(prefers-color-scheme:dark){{body{{background:#111318;color:#f3f4f6}}\
         .card{{background:#1c1f26;border-color:#2d323e}}.msg{{color:#9ca3af}}}}\
         .card{{max-width:420px;margin:24px;padding:32px;border-radius:14px;\
         background:#fff;border:1px solid #e5e7eb;text-align:center;\
         box-shadow:0 8px 24px rgba(0,0,0,.06)}}\
         .badge{{width:44px;height:44px;margin:0 auto 16px;border-radius:999px;\
         display:grid;place-items:center;font-size:22px;font-weight:700;\
         color:#fff;background:{accent}}}\
         h1{{margin:0 0 8px;font-size:19px;font-weight:600}}\
         .msg{{margin:0;font-size:14px;line-height:1.5;color:#4b5563}}\
         </style></head><body><main class=\"card\">\
         <div class=\"badge\" aria-hidden=\"true\">{symbol}</div>\
         <h1>{title}</h1><p class=\"msg\">{message}</p>\
         </main></body></html>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn callback_html_uses_main_landmark_and_hides_decorative_badge() {
        let ok_html = callback_html("Signed in", "You can close this tab.", true);
        assert!(ok_html.contains("<main class=\"card\">"));
        assert!(ok_html.contains("</main>"));
        assert!(!ok_html.contains("<div class=\"card\">"));
        assert!(ok_html.contains("<div class=\"badge\" aria-hidden=\"true\">&#10003;</div>"));

        let err_html = callback_html("Sign-in failed", "Try again.", false);
        assert!(err_html.contains("<main class=\"card\">"));
        assert!(err_html.contains("</main>"));
        assert!(!err_html.contains("<div class=\"card\">"));
        assert!(err_html.contains("<div class=\"badge\" aria-hidden=\"true\">!</div>"));
    }

    #[test]
    fn callback_html_escapes_title_and_message() {
        let html = callback_html(
            "Sign-in <script>&\"bad\"</script>",
            "Error: <img src=\"x\" onerror=\"alert(1)\"> & details",
            false,
        );
        assert!(html.contains("<title>Sign-in &lt;script&gt;&amp;&quot;bad&quot;&lt;/script&gt;</title>"));
        assert!(html.contains("<h1>Sign-in &lt;script&gt;&amp;&quot;bad&quot;&lt;/script&gt;</h1>"));
        assert!(html.contains(
            "<p class=\"msg\">Error: &lt;img src=&quot;x&quot; onerror=&quot;alert(1)&quot;&gt; &amp; details</p>"
        ));
        assert!(!html.contains("<script>"));
        assert!(!html.contains("<img"));
    }

    #[test]
    fn default_scopes_avoid_admin_only_all_scopes() {
        let scopes: Vec<&str> = DEFAULT_SCOPES.split_whitespace().collect();
        assert!(scopes.contains(&"Files.ReadWrite"));
        assert!(scopes.contains(&"User.Read"));
        assert!(scopes.contains(&"offline_access"));
        assert!(!scopes.contains(&"Files.ReadWrite.All"));
        assert!(!scopes.contains(&"Sites.ReadWrite.All"));
    }

    #[test]
    fn pkce_challenge_matches_rfc7636_vector() {
        // RFC 7636 Appendix B test vector.
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(pkce_challenge(verifier), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[tokio::test]
    async fn browser_login_pkce_loopback_round_trip() {
        // Start a mock OAuth token server on localhost.
        let token_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_port = token_listener.local_addr().unwrap().port();
        let captured = std::sync::Arc::new(tokio::sync::Mutex::new(String::new()));
        let captured_srv = captured.clone();
        let server = tokio::spawn(async move {
            let (mut sock, _) = token_listener.accept().await.unwrap();
            let mut req = vec![0u8; 8192];
            let n = sock.read(&mut req).await.unwrap();
            let text = String::from_utf8_lossy(&req[..n]).into_owned();
            *captured_srv.lock().await = text;
            let body = r#"{"access_token":"acc-123","refresh_token":"ref-456","expires_in":3600,"scope":"Files.ReadWrite User.Read offline_access"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });

        let cache = std::env::temp_dir().join(format!("bd-auth-pkce-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&cache);
        let auth = Authenticator::with_authority(&cache, &format!("http://127.0.0.1:{token_port}"));
        let login = auth
            .begin_browser_login("cid-test", DEFAULT_SCOPES, None)
            .await
            .unwrap();

        let parsed = Url::parse(&login.authorize_url).unwrap();
        let params: std::collections::HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(params.get("client_id").map(String::as_str), Some("cid-test"));
        assert_eq!(params.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(params.get("code_challenge_method").map(String::as_str), Some("S256"));
        assert_eq!(
            params.get("code_challenge").map(String::as_str),
            Some(pkce_challenge(&login.code_verifier).as_str())
        );
        assert_eq!(params.get("scope").map(String::as_str), Some(DEFAULT_SCOPES));
        let state = params.get("state").unwrap().clone();
        let redirect_uri = login.redirect_uri.clone();
        let port = Url::parse(&redirect_uri).unwrap().port().unwrap();

        let client_task = tokio::spawn(async move {
            // 1. Browser fetches /favicon.ico first — must be ignored.
            let mut fav = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            fav.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            let mut sink = Vec::new();
            let _ = fav.read_to_end(&mut sink).await;
            assert!(String::from_utf8_lossy(&sink).starts_with("HTTP/1.1 404"));

            // 2. Stray request with wrong state — must be ignored.
            let mut bad = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            bad.write_all(b"GET /?code=evil&state=wrong HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
            sink.clear();
            let _ = bad.read_to_end(&mut sink).await;
            assert!(String::from_utf8_lossy(&sink).starts_with("HTTP/1.1 400"));

            // 3. Valid callback from Microsoft.
            let mut ok = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let req = format!("GET /?code=auth-code-789&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            ok.write_all(req.as_bytes()).await.unwrap();
            sink.clear();
            let _ = ok.read_to_end(&mut sink).await;
            let reply = String::from_utf8_lossy(&sink);
            assert!(reply.starts_with("HTTP/1.1 200 OK"));
            assert!(reply.contains("Signed in to BetterDrive"));
        });

        auth.finish_browser_login("cid-test", login).await.unwrap();
        client_task.await.unwrap();
        server.await.unwrap();

        let token_req = captured.lock().await.clone();
        assert!(token_req.contains("grant_type=authorization_code"));
        assert!(token_req.contains("code=auth-code-789"));
        assert!(token_req.contains("code_verifier="));
        assert_eq!(auth.access_token().await.unwrap(), "acc-123");

        let _ = std::fs::remove_file(&cache);
        let _ = std::fs::remove_file(lock_file_path(&cache));
    }

    #[tokio::test]
    async fn browser_login_surfaces_oauth_error_from_callback() {
        let cache = std::env::temp_dir().join(format!("bd-auth-pkce-err-{}.json", std::process::id()));
        let auth = Authenticator::with_authority(&cache, "http://127.0.0.1:1");
        let login = auth
            .begin_browser_login("cid-test", DEFAULT_SCOPES, None)
            .await
            .unwrap();
        let state = Url::parse(&login.authorize_url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        let port = Url::parse(&login.redirect_uri).unwrap().port().unwrap();

        let client_task = tokio::spawn(async move {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let req = format!(
                "GET /?error=access_denied&error_description=Admin+approval+required&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n"
            );
            s.write_all(req.as_bytes()).await.unwrap();
            let mut sink = Vec::new();
            let _ = s.read_to_end(&mut sink).await;
            assert!(String::from_utf8_lossy(&sink).contains("access_denied"));
        });

        let err = auth.finish_browser_login("cid-test", login).await.unwrap_err();
        client_task.await.unwrap();
        match err {
            AuthError::Rejected { code, description } => {
                assert_eq!(code, "access_denied");
                assert!(description.contains("Admin approval required"));
            }
            other => panic!("expected Rejected, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn access_token_for_scope_caches_secondary_token_preserves_graph_token_and_cools_down_rejections() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let server = tokio::spawn(async move {
            // Serve two token requests: first succeeds for AllSites.Read (with rotated refresh_token),
            // second rejects for unconsented scope.
            for idx in 0..2 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req = vec![0u8; 8192];
                let _ = sock.read(&mut req).await.unwrap();
                hits_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (status, body) = if idx == 0 {
                    (
                        "200 OK",
                        r#"{"access_token":"sp-tok-1","refresh_token":"ref-rotated","expires_in":3600,"scope":"https://contoso.sharepoint.com/AllSites.Read"}"#,
                    )
                } else {
                    (
                        "400 Bad Request",
                        r#"{"error":"invalid_grant","error_description":"AADSTS65001: user has not consented"}"#,
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let cache = std::env::temp_dir().join(format!("bd-auth-scoped-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&cache);
        let auth = Authenticator::with_authority(&cache, &format!("http://127.0.0.1:{port}"));
        let initial = StoredToken {
            client_id: "cid-test".into(),
            refresh_token: "ref-initial".into(),
            scopes: "Files.ReadWrite User.Read offline_access".into(),
            access_token: Some("graph-tok-1".into()),
            access_expires_at: Some(now_unix() + 3600),
        };
        auth.save(&initial).unwrap();

        let sp_scope = "https://contoso.sharepoint.com/AllSites.Read";
        assert_eq!(auth.access_token_for_scope(sp_scope).await.unwrap(), "sp-tok-1");
        // Second call hits in-memory cache without another HTTP request.
        assert_eq!(auth.access_token_for_scope(sp_scope).await.unwrap(), "sp-tok-1");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);

        // On-disk Graph token and scopes are preserved while rotated refresh_token is saved.
        let saved = auth.load().unwrap();
        assert_eq!(saved.access_token.as_deref(), Some("graph-tok-1"));
        assert_eq!(saved.scopes, "Files.ReadWrite User.Read offline_access");
        assert_eq!(saved.refresh_token, "ref-rotated");
        assert_eq!(auth.access_token().await.unwrap(), "graph-tok-1");

        // Rejected secondary scope is placed on cooldown so repeated calls don't hammer /token.
        let denied_scope = "https://other.sharepoint.com/AllSites.Read";
        let err1 = auth.access_token_for_scope(denied_scope).await.unwrap_err();
        assert!(matches!(err1, AuthError::Rejected { .. }));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);

        let err2 = auth.access_token_for_scope(denied_scope).await.unwrap_err();
        assert!(matches!(err2, AuthError::Rejected { .. }));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);

        server.await.unwrap();
        let _ = std::fs::remove_file(&cache);
        let _ = std::fs::remove_file(lock_file_path(&cache));
    }

    #[tokio::test]
    async fn scope_consent_round_trip_caches_secondary_token_and_preserves_graph_token() {
        let token_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_port = token_listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            // First hit: silent refresh rejected (needs consent).
            // Second hit: authorization_code exchange after dynamic consent succeeds.
            for idx in 0..2 {
                let (mut sock, _) = token_listener.accept().await.unwrap();
                let mut req = vec![0u8; 8192];
                let _ = sock.read(&mut req).await.unwrap();
                let (status, body) = if idx == 0 {
                    (
                        "400 Bad Request",
                        r#"{"error":"invalid_grant","error_description":"AADSTS65001: consent required"}"#,
                    )
                } else {
                    (
                        "200 OK",
                        r#"{"access_token":"sp-consented-tok","refresh_token":"ref-after-consent","expires_in":3600,"scope":"https://contoso.sharepoint.com/AllSites.Read"}"#,
                    )
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let cache = std::env::temp_dir().join(format!("bd-auth-consent-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&cache);
        let auth = Authenticator::with_authority(&cache, &format!("http://127.0.0.1:{token_port}"));
        auth.save(&StoredToken {
            client_id: "cid-test".into(),
            refresh_token: "ref-initial".into(),
            scopes: "Files.ReadWrite.All Sites.ReadWrite.All User.Read offline_access".into(),
            access_token: Some("graph-tok-keep".into()),
            access_expires_at: Some(now_unix() + 3600),
        })
        .unwrap();

        let sp_scope = "https://contoso.sharepoint.com/AllSites.Read";
        // Silent probe fails and puts scope into cooldown.
        assert!(matches!(
            auth.access_token_for_scope(sp_scope).await,
            Err(AuthError::Rejected { .. })
        ));

        // Interactive dynamic consent runs with login_hint, clears cooldown, caches SP token,
        // updates refresh_token, and preserves the Graph token/scopes on disk.
        let login = auth
            .begin_scope_consent("cid-test", sp_scope, Some("alice@contoso.onmicrosoft.com"))
            .await
            .unwrap();
        let parsed = Url::parse(&login.authorize_url).unwrap();
        let params: HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            params.get("login_hint").map(String::as_str),
            Some("alice@contoso.onmicrosoft.com")
        );
        assert_eq!(
            params.get("scope").map(String::as_str),
            Some("https://contoso.sharepoint.com/AllSites.Read offline_access")
        );
        let state = params.get("state").unwrap().clone();
        let port = Url::parse(&login.redirect_uri).unwrap().port().unwrap();

        let browser = tokio::spawn(async move {
            let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let req = format!("GET /?code=consent-code-1&state={state} HTTP/1.1\r\nHost: localhost\r\n\r\n");
            s.write_all(req.as_bytes()).await.unwrap();
            let mut sink = Vec::new();
            let _ = s.read_to_end(&mut sink).await;
            assert!(String::from_utf8_lossy(&sink).starts_with("HTTP/1.1 200 OK"));
        });

        let never = AtomicBool::new(false);
        auth.finish_scope_consent_cancellable("cid-test", sp_scope, login, &never)
            .await
            .unwrap();
        browser.await.unwrap();
        server.await.unwrap();

        assert_eq!(auth.access_token_for_scope(sp_scope).await.unwrap(), "sp-consented-tok");
        assert_eq!(auth.access_token().await.unwrap(), "graph-tok-keep");
        let saved = auth.load().unwrap();
        assert_eq!(saved.refresh_token, "ref-after-consent");
        assert_eq!(saved.access_token.as_deref(), Some("graph-tok-keep"));
        assert_eq!(
            saved.scopes,
            "Files.ReadWrite.All Sites.ReadWrite.All User.Read offline_access"
        );

        let _ = std::fs::remove_file(&cache);
        let _ = std::fs::remove_file(lock_file_path(&cache));
    }

    #[test]
    fn scope_matching_normalizes_graph_prefix_and_ignores_offline_access() {
        assert!(has_all_scopes(
            "Files.ReadWrite.All Sites.ReadWrite.All User.Read",
            SHAREPOINT_SCOPES
        ));
        assert!(has_all_scopes(
            "https://graph.microsoft.com/Files.ReadWrite.All https://graph.microsoft.com/Sites.ReadWrite.All User.Read",
            SHAREPOINT_SCOPES
        ));
        assert!(!has_all_scopes("Files.ReadWrite User.Read", SHAREPOINT_SCOPES));
        assert!(!has_graph_api_scope("https://contoso.sharepoint.com/AllSites.Read"));
        assert_eq!(
            filter_graph_scopes("https://contoso.sharepoint.com/AllSites.Read Files.ReadWrite.All User.Read"),
            Some("Files.ReadWrite.All User.Read offline_access".into())
        );
    }

    #[tokio::test]
    async fn refresh_always_sends_explicit_graph_scopes_and_heals_corrupted_sharepoint_token() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let bodies = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
        let bodies_srv = bodies.clone();
        let server = tokio::spawn(async move {
            // Request 1: secondary SharePoint REST scope rotates refresh_token.
            // Request 2: Graph token refresh after expiry must send explicit Graph scopes.
            // Request 3: Heals a token.json whose cached scopes were polluted by a SharePoint URL.
            for idx in 0..3 {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req = vec![0u8; 8192];
                let n = sock.read(&mut req).await.unwrap();
                let raw = String::from_utf8_lossy(&req[..n]).into_owned();
                bodies_srv.lock().await.push(raw);
                let body = match idx {
                    0 => {
                        r#"{"access_token":"sp-tok","refresh_token":"ref-from-sp","expires_in":3600,"scope":"https://contoso.sharepoint.com/AllSites.Read"}"#
                    }
                    1 => {
                        r#"{"access_token":"graph-tok-2","refresh_token":"ref-graph-2","expires_in":3600,"scope":"Files.ReadWrite.All Sites.ReadWrite.All User.Read"}"#
                    }
                    _ => {
                        r#"{"access_token":"graph-tok-healed","refresh_token":"ref-healed","expires_in":3600,"scope":"Files.ReadWrite.All Sites.ReadWrite.All User.Read"}"#
                    }
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });

        let cache = std::env::temp_dir().join(format!("bd-auth-refresh-scope-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&cache);
        let auth = Authenticator::with_authority(&cache, &format!("http://127.0.0.1:{port}"))
            .with_required_scopes(SHAREPOINT_SCOPES);
        auth.save(&StoredToken {
            client_id: "cid-test".into(),
            refresh_token: "ref-1".into(),
            scopes: SHAREPOINT_SCOPES.into(),
            access_token: Some("graph-tok-expired".into()),
            access_expires_at: Some(1),
        })
        .unwrap();

        // 1. Secondary SharePoint REST call rotates refresh_token on disk.
        assert_eq!(
            auth.access_token_for_scope("https://contoso.sharepoint.com/AllSites.Read")
                .await
                .unwrap(),
            "sp-tok"
        );
        // 2. Subsequent Graph refresh must explicitly pass Graph scopes (never omit `scope`).
        assert_eq!(auth.access_token().await.unwrap(), "graph-tok-2");

        // 3. Simulate a corrupted token.json left behind by an older build where a SharePoint
        //    REST token/scope was persisted as the primary token: fresh_from_stored must reject it
        //    and refresh with SHAREPOINT_SCOPES instead.
        auth.evict_cached();
        auth.save(&StoredToken {
            client_id: "cid-test".into(),
            refresh_token: "ref-corrupted".into(),
            scopes: "https://contoso.sharepoint.com/AllSites.Read".into(),
            access_token: Some("wrong-audience-sp-tok".into()),
            access_expires_at: Some(now_unix() + 3600),
        })
        .unwrap();
        assert_eq!(auth.access_token().await.unwrap(), "graph-tok-healed");

        server.await.unwrap();
        let captured = bodies.lock().await;
        assert!(captured[1].contains("refresh_token=ref-from-sp"), "{}", captured[1]);
        assert!(
            captured[1].contains("scope="),
            "Graph refresh must pass scope: {}",
            captured[1]
        );
        assert!(captured[1].contains("Sites.ReadWrite.All"), "{}", captured[1]);
        assert!(!captured[1].contains("AllSites.Read"), "{}", captured[1]);
        assert!(captured[2].contains("Sites.ReadWrite.All"), "{}", captured[2]);
        assert!(captured[2].contains("Files.ReadWrite.All"), "{}", captured[2]);

        let _ = std::fs::remove_file(&cache);
        let _ = std::fs::remove_file(lock_file_path(&cache));
    }

    fn unique_cache_path(label: &str) -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        std::env::temp_dir().join(format!("bd-auth-{label}-{}-{n}.json", std::process::id()))
    }

    fn cleanup_cache(path: &Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(lock_file_path(path));
    }

    async fn spawn_mock_http(
        responses: Vec<(&'static str, &'static str)>,
    ) -> (
        u16,
        std::sync::Arc<tokio::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let captured_srv = captured.clone();
        let handle = tokio::spawn(async move {
            for (status, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req = vec![0u8; 8192];
                let n = sock.read(&mut req).await.unwrap();
                captured_srv
                    .lock()
                    .await
                    .push(String::from_utf8_lossy(&req[..n]).into_owned());
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
        });
        (port, captured, handle)
    }

    #[tokio::test]
    async fn refresh_reuses_fresh_on_disk_token_and_rotates_when_expired() {
        let (port, captured, server) = spawn_mock_http(vec![(
            "200 OK",
            r#"{"access_token":"acc-refreshed","refresh_token":"ref-rotated","expires_in":3600,"scope":"Files.ReadWrite User.Read offline_access"}"#,
        )])
        .await;

        let cache = unique_cache_path("refresh");
        cleanup_cache(&cache);
        let auth = Authenticator::with_authority(&cache, &format!("http://127.0.0.1:{port}"));

        // 1. Fresh on-disk token written by another process is reused without hitting /token.
        auth.save(&StoredToken {
            client_id: "cid".into(),
            refresh_token: "ref-1".into(),
            scopes: DEFAULT_SCOPES.into(),
            access_token: Some("acc-from-disk".into()),
            access_expires_at: Some(now_unix() + 3600),
        })
        .unwrap();
        let reused = auth.refresh().await.unwrap();
        assert_eq!(reused.access_token, "acc-from-disk");
        assert!(captured.lock().await.is_empty());

        // 2. Expired on-disk token triggers refresh_locked and persists rotated refresh_token.
        auth.save(&StoredToken {
            client_id: "cid".into(),
            refresh_token: "ref-1".into(),
            scopes: DEFAULT_SCOPES.into(),
            access_token: Some("acc-old".into()),
            access_expires_at: Some(1),
        })
        .unwrap();
        let fresh = auth.refresh().await.unwrap();
        assert_eq!(fresh.access_token, "acc-refreshed");
        server.await.unwrap();

        let saved = auth.load().unwrap();
        assert_eq!(saved.refresh_token, "ref-rotated");
        assert_eq!(saved.access_token.as_deref(), Some("acc-refreshed"));
        let reqs = captured.lock().await;
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].contains("grant_type=refresh_token"));
        assert!(reqs[0].contains("refresh_token=ref-1"));

        cleanup_cache(&cache);
    }

    #[tokio::test]
    async fn refresh_locked_does_not_resurrect_deleted_token_file() {
        let (port, _captured, server) = spawn_mock_http(vec![(
            "200 OK",
            r#"{"access_token":"acc-2","refresh_token":"ref-2","expires_in":3600,"scope":"Files.ReadWrite User.Read"}"#,
        )])
        .await;

        let cache = unique_cache_path("refresh-no-resurrect");
        cleanup_cache(&cache);
        let auth = Authenticator::with_authority(&cache, &format!("http://127.0.0.1:{port}"));
        let stored = StoredToken {
            client_id: "cid".into(),
            refresh_token: "ref-1".into(),
            scopes: DEFAULT_SCOPES.into(),
            access_token: None,
            access_expires_at: None,
        };
        // File does not exist (simulating logout before save): refresh_locked must not recreate it.
        let fresh = auth.refresh_locked(&stored, None).await.unwrap();
        assert_eq!(fresh.access_token, "acc-2");
        assert!(!cache.exists());
        server.await.unwrap();
        cleanup_cache(&cache);
    }

    #[tokio::test]
    async fn ensure_scopes_skips_when_satisfied_and_upgrades_when_missing() {
        let (port, captured, server) = spawn_mock_http(vec![(
            "200 OK",
            r#"{"access_token":"acc-sp","refresh_token":"ref-sp","expires_in":3600,"scope":"Files.ReadWrite.All Sites.ReadWrite.All User.Read offline_access"}"#,
        )])
        .await;

        let cache = unique_cache_path("ensure-scopes");
        cleanup_cache(&cache);
        let auth = Authenticator::with_authority(&cache, &format!("http://127.0.0.1:{port}"));
        auth.save(&StoredToken {
            client_id: "cid".into(),
            refresh_token: "ref-1".into(),
            scopes: DEFAULT_SCOPES.into(),
            access_token: Some("acc-1".into()),
            access_expires_at: Some(now_unix() + 3600),
        })
        .unwrap();

        // Already has DEFAULT_SCOPES: zero HTTP calls.
        auth.ensure_scopes(DEFAULT_SCOPES).await.unwrap();
        assert!(captured.lock().await.is_empty());

        // Missing SHAREPOINT_SCOPES: upgrades silently via /token.
        auth.ensure_scopes(SHAREPOINT_SCOPES).await.unwrap();
        server.await.unwrap();
        assert_eq!(auth.access_token().await.unwrap(), "acc-sp");
        let saved = auth.load().unwrap();
        assert!(has_all_scopes(&saved.scopes, SHAREPOINT_SCOPES));
        assert_eq!(saved.refresh_token, "ref-sp");

        cleanup_cache(&cache);
    }

    #[tokio::test]
    async fn invalidate_clears_matching_disk_token_and_preserves_newer_disk_token() {
        let (port, _captured, server) = spawn_mock_http(vec![(
            "200 OK",
            r#"{"access_token":"acc-new","refresh_token":"ref-new","expires_in":3600,"scope":"Files.ReadWrite User.Read"}"#,
        )])
        .await;

        let cache = unique_cache_path("invalidate");
        cleanup_cache(&cache);
        let auth = Authenticator::with_authority(&cache, &format!("http://127.0.0.1:{port}"));
        auth.save(&StoredToken {
            client_id: "cid".into(),
            refresh_token: "ref-1".into(),
            scopes: DEFAULT_SCOPES.into(),
            access_token: Some("acc-bad".into()),
            access_expires_at: Some(now_unix() + 3600),
        })
        .unwrap();

        assert_eq!(auth.access_token().await.unwrap(), "acc-bad");
        auth.invalidate().await;
        // On-disk token matching the invalidated one was cleared.
        assert!(auth.load().unwrap().access_token.is_none());
        // Next call refreshes from /token.
        assert_eq!(auth.access_token().await.unwrap(), "acc-new");
        server.await.unwrap();

        // If another process updated the on-disk token before invalidate(), don't wipe the newer one.
        auth.save(&StoredToken {
            client_id: "cid".into(),
            refresh_token: "ref-new".into(),
            scopes: DEFAULT_SCOPES.into(),
            access_token: Some("acc-other-process".into()),
            access_expires_at: Some(now_unix() + 3600),
        })
        .unwrap();
        auth.invalidate().await;
        assert_eq!(auth.load().unwrap().access_token.as_deref(), Some("acc-other-process"));

        cleanup_cache(&cache);
    }

    #[tokio::test]
    async fn parse_classifies_transient_and_rejected_errors() {
        let (port, _captured, server) = spawn_mock_http(vec![
            (
                "503 Service Unavailable",
                r#"{"error":"service_down","error_description":"try later"}"#,
            ),
            ("429 Too Many Requests", "rate limited"),
            ("408 Request Timeout", "timed out"),
            (
                "400 Bad Request",
                r#"{"error":"temporarily_unavailable","error_description":"busy"}"#,
            ),
            ("400 Bad Request", r#"{"error":"server_error","error_description":""}"#),
            (
                "400 Bad Request",
                r#"{"error":"invalid_grant","error_description":"revoked"}"#,
            ),
            ("401 Unauthorized", "unauthorized plain text"),
        ])
        .await;

        let http = build_http();
        let url = format!("http://127.0.0.1:{port}/token");

        for expected_status in [503u16, 429, 408, 400, 400] {
            let resp = http.post(&url).send().await.unwrap();
            let err = Authenticator::parse::<serde_json::Value>(resp).await.unwrap_err();
            assert!(
                !err.is_permanent_rejection(),
                "expected transient for {expected_status}, got {err:?}"
            );
            match err {
                AuthError::Transient { status, description } => {
                    assert_eq!(status, expected_status);
                    assert!(!description.is_empty());
                }
                other => panic!("expected Transient({expected_status}), got {other:?}"),
            }
        }

        let resp_grant = http.post(&url).send().await.unwrap();
        let err_grant = Authenticator::parse::<serde_json::Value>(resp_grant).await.unwrap_err();
        assert!(err_grant.is_permanent_rejection());
        assert!(matches!(err_grant, AuthError::Rejected { ref code, .. } if code == "invalid_grant"));

        let resp_401 = http.post(&url).send().await.unwrap();
        let err_401 = Authenticator::parse::<serde_json::Value>(resp_401).await.unwrap_err();
        assert!(err_401.is_permanent_rejection());
        assert!(matches!(err_401, AuthError::Rejected { ref code, .. } if code == "http_401"));

        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejected_or_expired_login_cannot_replace_the_active_session() {
        let cache = unique_cache_path("pending-login");
        cleanup_cache(&cache);
        let auth = Authenticator::with_authority(&cache, "http://127.0.0.1:1");
        let grant = |name: &str, expires_in| {
            LoginGrant::new(
                "test",
                TokenResponse {
                    access_token: name.into(),
                    refresh_token: Some(name.into()),
                    expires_in,
                    scope: DEFAULT_SCOPES.into(),
                },
            )
            .unwrap()
        };
        auth.accept_login(&grant("original", 3600)).await.unwrap();
        let candidate = grant("candidate", 3600);
        assert_eq!(candidate.access_token().await.unwrap(), "candidate");
        assert_eq!(auth.access_token().await.unwrap(), "original");
        candidate.invalidate().await;
        assert!(candidate.access_token().await.is_err());
        assert!(auth.accept_login(&candidate).await.is_err());
        assert!(auth.accept_login(&grant("expired", 0)).await.is_err());
        assert_eq!(auth.load().unwrap().refresh_token, "original");
        assert_eq!(auth.access_token().await.unwrap(), "original");
        cleanup_cache(&cache);
    }

    #[tokio::test]
    async fn logout_removes_token_clears_caches_and_is_idempotent() {
        let cache = unique_cache_path("logout");
        cleanup_cache(&cache);
        let auth = Authenticator::with_authority(&cache, "http://127.0.0.1:1");
        assert!(!auth.is_logged_in());

        auth.save(&StoredToken {
            client_id: "cid".into(),
            refresh_token: "ref-1".into(),
            scopes: DEFAULT_SCOPES.into(),
            access_token: Some("acc-1".into()),
            access_expires_at: Some(now_unix() + 3600),
        })
        .unwrap();
        assert!(auth.is_logged_in());
        assert_eq!(auth.access_token().await.unwrap(), "acc-1");

        auth.logout().unwrap();
        assert!(!auth.is_logged_in());
        assert!(!cache.exists());
        assert!(matches!(auth.access_token().await, Err(AuthError::NotLoggedIn)));

        // Second logout when already logged out succeeds cleanly.
        auth.logout().unwrap();
        cleanup_cache(&cache);
    }

    #[test]
    fn write_private_creates_parents_writes_bytes_and_restricts_unix_permissions() {
        let dir = std::env::temp_dir().join(format!("bd-auth-priv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("nested").join("secret.json");

        write_private(&target, b"{\"secret\":true}").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"{\"secret\":true}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "expected 0600 permissions, got {mode:o}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn device_code_flow_polls_until_confirmed_and_handles_cancel_and_expiration() {
        let (port, _captured, server) = spawn_mock_http(vec![
            (
                "200 OK",
                r#"{"device_code":"dev-1","user_code":"ABCD-1234","verification_uri":"https://example.invalid/device","expires_in":60,"interval":1}"#,
            ),
            ("400 Bad Request", r#"{"error":"authorization_pending","error_description":"waiting"}"#),
            (
                "200 OK",
                r#"{"access_token":"acc-dev","refresh_token":"ref-dev","expires_in":3600,"scope":"Files.ReadWrite User.Read offline_access"}"#,
            ),
            ("400 Bad Request", r#"{"error":"expired_token","error_description":"expired"}"#),
        ])
        .await;

        let cache = unique_cache_path("device-code");
        cleanup_cache(&cache);
        let auth = Authenticator::with_authority(&cache, &format!("http://127.0.0.1:{port}"));

        // 1. Happy path: begin_device_login -> authorization_pending -> 200 OK.
        let code = auth.begin_device_login("cid-dev", DEFAULT_SCOPES).await.unwrap();
        assert_eq!(code.user_code, "ABCD-1234");
        assert_eq!(code.interval, 1);

        let never = AtomicBool::new(false);
        auth.finish_device_login_cancellable("cid-dev", &code, &never)
            .await
            .unwrap();
        assert_eq!(auth.access_token().await.unwrap(), "acc-dev");

        // 2. Immediate cancellation returns AuthError::Cancelled without waiting for the poll interval.
        let cancelled = AtomicBool::new(true);
        let err_cancel = auth
            .finish_device_login_cancellable("cid-dev", &code, &cancelled)
            .await
            .unwrap_err();
        assert!(matches!(err_cancel, AuthError::Cancelled));

        // 3. Server returning `expired_token` surfaces AuthError::DeviceCodeExpired.
        let err_expired_srv = auth
            .finish_device_login_cancellable("cid-dev", &code, &never)
            .await
            .unwrap_err();
        assert!(matches!(err_expired_srv, AuthError::DeviceCodeExpired));

        // 4. Past-deadline device code (expires_in: 0) returns AuthError::DeviceCodeExpired without HTTP call.
        let expired_code = DeviceCode {
            device_code: "dev-old".into(),
            user_code: "OLD".into(),
            verification_uri: "https://example.invalid".into(),
            expires_in: 0,
            interval: 1,
            message: String::new(),
        };
        let err_deadline = auth
            .finish_device_login_cancellable("cid-dev", &expired_code, &never)
            .await
            .unwrap_err();
        assert!(matches!(err_deadline, AuthError::DeviceCodeExpired));

        server.await.unwrap();
        cleanup_cache(&cache);
    }

    #[tokio::test]
    async fn browser_login_sets_login_hint_or_select_account() {
        let cache = std::env::temp_dir().join(format!("bd-auth-hint-test-{}.json", std::process::id()));
        let auth = Authenticator::with_authority(&cache, "http://127.0.0.1:1");

        let with_hint = auth
            .begin_browser_login("cid-test", DEFAULT_SCOPES, Some("alice@contoso.com"))
            .await
            .unwrap();
        let params: std::collections::HashMap<String, String> = Url::parse(&with_hint.authorize_url)
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(params.get("login_hint").map(String::as_str), Some("alice@contoso.com"));
        assert!(!params.contains_key("prompt"));

        let without_hint = auth
            .begin_browser_login("cid-test", DEFAULT_SCOPES, None)
            .await
            .unwrap();
        let params: std::collections::HashMap<String, String> = Url::parse(&without_hint.authorize_url)
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(!params.contains_key("login_hint"));
        assert_eq!(params.get("prompt").map(String::as_str), Some("select_account"));
    }

    #[test]
    fn classifies_entra_id_rejection_codes() {
        assert_eq!(
            classify_rejection(
                "consent_required",
                "AADSTS65001: The user or administrator has not consented"
            ),
            AuthRejectionKind::AdminConsentRequired
        );
        assert_eq!(
            classify_rejection("access_denied", "AADSTS90094: Admin approval required"),
            AuthRejectionKind::AdminConsentRequired
        );
        assert_eq!(
            classify_rejection(
                "invalid_grant",
                "AADSTS53003: Access has been blocked by Conditional Access policies"
            ),
            AuthRejectionKind::ConditionalAccess
        );
        assert_eq!(
            classify_rejection(
                "unauthorized_client",
                "AADSTS700016: Application not found in directory"
            ),
            AuthRejectionKind::UnauthorizedClient
        );
        assert_eq!(
            classify_rejection("access_denied", "User cancelled"),
            AuthRejectionKind::AccessDenied
        );
        assert_eq!(
            classify_rejection("expired_token", "code expired"),
            AuthRejectionKind::Expired
        );
        assert_eq!(
            classify_rejection("server_error", "unexpected"),
            AuthRejectionKind::Other
        );
    }

    #[test]
    fn recognizes_sovereign_graph_scope_hosts() {
        assert!(is_graph_scope("https://graph.microsoft.us/Files.ReadWrite"));
        assert!(is_graph_scope("https://dod-graph.microsoft.us/User.Read"));
        assert!(is_graph_scope(
            "https://microsoftgraph.chinacloudapi.cn/Files.ReadWrite.All"
        ));
        assert_eq!(
            normalize_graph_scope("https://graph.microsoft.us/Files.ReadWrite"),
            "Files.ReadWrite"
        );
        assert_eq!(
            normalize_graph_scope("https://microsoftgraph.chinacloudapi.cn/User.Read"),
            "User.Read"
        );
    }

    #[tokio::test]
    async fn invalidate_handles_corrupt_unreadable_and_missing_token_files() {
        let dir = std::env::temp_dir().join(format!("bd-auth-invalidate-errors-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Corrupt token.json: invalidation evicts in-memory cache and leaves the file untouched.
        let corrupt_path = dir.join("corrupt-token.json");
        std::fs::write(&corrupt_path, b"{not valid json").unwrap();
        let auth = Authenticator::new(&corrupt_path);
        auth.set_cached(Some(Cached {
            access_token: "revoked-tok".into(),
            expires_at: now_unix() + 3600,
        }));
        auth.invalidate().await;
        assert!(auth.fresh_cached().is_none());
        assert_eq!(std::fs::read(&corrupt_path).unwrap(), b"{not valid json");

        // 2. Unreadable token path (directory instead of regular file): evicts cache without panicking.
        let unreadable_path = dir.join("token-as-dir.json");
        std::fs::create_dir_all(&unreadable_path).unwrap();
        let auth = Authenticator::new(&unreadable_path);
        auth.set_cached(Some(Cached {
            access_token: "revoked-tok".into(),
            expires_at: now_unix() + 3600,
        }));
        auth.invalidate().await;
        assert!(auth.fresh_cached().is_none());
        assert!(unreadable_path.is_dir());

        // 3. Missing token.json (NotFound): evicts cache cleanly.
        let missing_path = dir.join("missing-token.json");
        let auth = Authenticator::new(&missing_path);
        auth.set_cached(Some(Cached {
            access_token: "revoked-tok".into(),
            expires_at: now_unix() + 3600,
        }));
        auth.invalidate().await;
        assert!(auth.fresh_cached().is_none());
        assert!(!missing_path.exists());

        // 4. Valid token.json: clears matching on-disk access token while preserving refresh token.
        let valid_path = dir.join("valid-token.json");
        let auth = Authenticator::new(&valid_path);
        auth.save(&StoredToken {
            client_id: "cid".into(),
            refresh_token: "ref-keep".into(),
            scopes: DEFAULT_SCOPES.into(),
            access_token: Some("revoked-tok".into()),
            access_expires_at: Some(now_unix() + 3600),
        })
        .unwrap();
        auth.set_cached(Some(Cached {
            access_token: "revoked-tok".into(),
            expires_at: now_unix() + 3600,
        }));
        auth.invalidate().await;
        assert!(auth.fresh_cached().is_none());
        let saved = auth.load().unwrap();
        assert_eq!(saved.refresh_token, "ref-keep");
        assert!(saved.access_token.is_none());
        assert!(saved.access_expires_at.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
