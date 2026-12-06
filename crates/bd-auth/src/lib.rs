//! Microsoft identity platform authentication for a public application
//! (no secret), personal and work accounts through the `common` endpoint.
//!
//! Prototype: device code flow only, and a token cache in a file with
//! restricted permissions. The target is PKCE + loopback and the OS keychain.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

pub const DEFAULT_AUTHORITY: &str = "https://login.microsoftonline.com/common/oauth2/v2.0";

/// `Sites.ReadWrite.All` does not exist for personal accounts: it is only
/// requested when a SharePoint library is added.
pub const DEFAULT_SCOPES: &str = "Files.ReadWrite.All User.Read offline_access";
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
    #[error("sign-in was cancelled")]
    Cancelled,
    #[error("no account signed in: run `betterdrive login`")]
    NotLoggedIn,
}

impl AuthError {
    /// True when the stored credentials are definitively invalid and the user
    /// must sign in again (as opposed to a transient network/5xx/429 glitch).
    pub fn is_permanent_rejection(&self) -> bool {
        matches!(self, AuthError::NotLoggedIn | AuthError::Rejected { .. })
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
    cached: std::sync::Mutex<Option<Cached>>,
    refresh_lock: Mutex<()>,
}

const EXPIRY_MARGIN_SECS: u64 = 120;

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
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
        std::fs::create_dir_all(dir)?;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    file.lock()?;
    Ok(file)
}

fn has_all_scopes(granted: &str, wanted: &str) -> bool {
    wanted.split_whitespace().all(|req| {
        granted
            .split_whitespace()
            .any(|have| have.eq_ignore_ascii_case(req))
    })
}

fn build_http() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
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
            cached: std::sync::Mutex::new(None),
            refresh_lock: Mutex::new(()),
        }
    }

    pub fn is_logged_in(&self) -> bool {
        self.load().is_ok_and(|t| !t.refresh_token.is_empty())
    }

    fn set_cached(&self, value: Option<Cached>) {
        *self.cached.lock().unwrap_or_else(|p| p.into_inner()) = value;
    }

    fn fresh_cached(&self) -> Option<String> {
        let guard = self.cached.lock().unwrap_or_else(|p| p.into_inner());
        let c = guard.as_ref()?;
        (c.expires_at > now_unix().saturating_add(EXPIRY_MARGIN_SECS)).then(|| c.access_token.clone())
    }

    fn fresh_from_stored(stored: &StoredToken) -> Option<Cached> {
        let token = stored.access_token.as_ref().filter(|t| !t.is_empty())?;
        let expires_at = stored.access_expires_at?;
        (expires_at > now_unix().saturating_add(EXPIRY_MARGIN_SECS)).then(|| Cached {
            access_token: token.clone(),
            expires_at,
        })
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
        let deadline = now_unix().saturating_add(code.expires_in);
        let mut interval = code.interval.max(1);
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
                return Err(AuthError::DeviceCodeExpired);
            }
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
                    let refresh = tok.refresh_token.clone().ok_or_else(|| AuthError::Rejected {
                        code: "no_refresh_token".into(),
                        description: "the offline_access scope was not granted".into(),
                    })?;
                    let expires_at = now_unix().saturating_add(tok.expires_in);
                    let stored = StoredToken {
                        client_id: client_id.to_owned(),
                        refresh_token: refresh,
                        scopes: tok.scope.clone(),
                        access_token: Some(tok.access_token.clone()),
                        access_expires_at: Some(expires_at),
                    };
                    let lock_path = self.cache_path.clone();
                    let _file_lock = tokio::task::spawn_blocking(move || lock_token_file(&lock_path))
                        .await
                        .map_err(std::io::Error::other)??;
                    self.save(&stored)?;
                    self.set_cached(Some(Cached {
                        access_token: tok.access_token,
                        expires_at,
                    }));
                    return Ok(());
                }
                Err(AuthError::Rejected { code, .. }) if code == "authorization_pending" => {}
                Err(AuthError::Rejected { code, .. }) if code == "slow_down" => interval += 5,
                Err(AuthError::Rejected { code, .. }) if code == "expired_token" => {
                    return Err(AuthError::DeviceCodeExpired)
                }
                Err(AuthError::Transient { .. }) => {}
                Err(e) => return Err(e),
            }
        }
    }

    pub fn logout(&self) -> Result<()> {
        let _file_lock = lock_token_file(&self.cache_path)?;
        self.set_cached(None);
        match std::fs::remove_file(&self.cache_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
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
        let lock_path = self.cache_path.clone();
        let _file_lock = tokio::task::spawn_blocking(move || lock_token_file(&lock_path))
            .await
            .map_err(std::io::Error::other)??;
        let stored = self.load()?;
        // Another process may have already refreshed the token while we waited for the lock.
        if let Some(fresh) = Self::fresh_from_stored(&stored) {
            return Ok(fresh);
        }
        self.refresh_locked(&stored, None).await
    }

    async fn refresh_locked(&self, stored: &StoredToken, scope_override: Option<&str>) -> Result<Cached> {
        let mut form: Vec<(&str, &str)> = vec![
            ("grant_type", "refresh_token"),
            ("client_id", stored.client_id.as_str()),
            ("refresh_token", stored.refresh_token.as_str()),
        ];
        if let Some(scope) = scope_override {
            form.push(("scope", scope));
        }
        let resp = self
            .http
            .post(format!("{}/token", self.authority))
            .form(&form)
            .send()
            .await?;
        let tok: TokenResponse = Self::parse(resp).await?;
        let expires_at = now_unix().saturating_add(tok.expires_in);
        let updated = StoredToken {
            client_id: stored.client_id.clone(),
            refresh_token: tok
                .refresh_token
                .unwrap_or_else(|| stored.refresh_token.clone()),
            scopes: if tok.scope.is_empty() {
                stored.scopes.clone()
            } else {
                tok.scope
            },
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
                if transient_status
                    || matches!(e.error.as_str(), "temporarily_unavailable" | "server_error")
                {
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
        match std::fs::read(&self.cache_path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(AuthError::NotLoggedIn),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, token: &StoredToken) -> Result<()> {
        write_private(&self.cache_path, &serde_json::to_vec(token)?)?;
        Ok(())
    }
}

/// Writes a file readable by the current user only, atomically.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Unique name: several threads or processes (the app and the system extension)
    // can renew the token at the same moment without clobbering each other.
    static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{serial}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        use std::io::Write;
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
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
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(_lock) = lock_token_file(&path) else { return };
            let Ok(bytes) = std::fs::read(&path) else { return };
            let Ok(mut stored) = serde_json::from_slice::<StoredToken>(&bytes) else { return };
            if evicted.is_none() || stored.access_token == evicted {
                stored.access_token = None;
                stored.access_expires_at = None;
                if let Ok(encoded) = serde_json::to_vec(&stored) {
                    let _ = write_private(&path, &encoded);
                }
            }
        })
        .await;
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
