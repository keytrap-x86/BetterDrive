//! Microsoft identity platform authentication for a public application
//! (no secret), personal and work accounts through the `common` endpoint.
//!
//! Prototype: device code flow only, and a token cache in a file with
//! restricted permissions. The target is PKCE + loopback and the OS keychain.

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

pub const DEFAULT_AUTHORITY: &str = "https://login.microsoftonline.com/common/oauth2/v2.0";

/// `Sites.ReadWrite.All` does not exist for personal accounts: it is only
/// requested when a SharePoint library is added.
pub const DEFAULT_SCOPES: &str = "Files.ReadWrite.All User.Read offline_access";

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
    #[error("the sign-in code expired before it was confirmed")]
    DeviceCodeExpired,
    #[error("no account signed in: run `betterdrive login`")]
    NotLoggedIn,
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
    expires_at: Instant,
}

pub struct Authenticator {
    http: reqwest::Client,
    authority: String,
    cache_path: PathBuf,
    cached: std::sync::Mutex<Option<Cached>>,
    refresh_lock: Mutex<()>,
}

const EXPIRY_MARGIN: Duration = Duration::from_secs(120);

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
        (c.expires_at > Instant::now() + EXPIRY_MARGIN).then(|| c.access_token.clone())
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
        let deadline = Instant::now() + Duration::from_secs(code.expires_in);
        let mut interval = code.interval.max(1);
        loop {
            tokio::time::sleep(Duration::from_secs(interval)).await;
            if Instant::now() > deadline {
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
                    let refresh = tok.refresh_token.clone().ok_or_else(|| AuthError::Rejected {
                        code: "no_refresh_token".into(),
                        description: "the offline_access scope was not granted".into(),
                    })?;
                    self.save(&StoredToken {
                        client_id: client_id.to_owned(),
                        refresh_token: refresh,
                        scopes: tok.scope.clone(),
                    })?;
                    self.set_cached(Some(Cached {
                        access_token: tok.access_token,
                        expires_at: Instant::now() + Duration::from_secs(tok.expires_in),
                    }));
                    return Ok(());
                }
                Err(AuthError::Rejected { code, .. }) if code == "authorization_pending" => {}
                Err(AuthError::Rejected { code, .. }) if code == "slow_down" => interval += 5,
                Err(AuthError::Rejected { code, .. }) if code == "expired_token" => {
                    return Err(AuthError::DeviceCodeExpired)
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub fn logout(&self) -> Result<()> {
        self.set_cached(None);
        match std::fs::remove_file(&self.cache_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    async fn refresh(&self) -> Result<Cached> {
        let stored = self.load()?;
        let resp = self
            .http
            .post(format!("{}/token", self.authority))
            .form(&[
                ("grant_type", "refresh_token"),
                ("client_id", stored.client_id.as_str()),
                ("refresh_token", stored.refresh_token.as_str()),
            ])
            .send()
            .await?;
        let tok: TokenResponse = Self::parse(resp).await?;
        // Microsoft rotates the refresh token: keep the most recent one.
        if let Some(new_refresh) = tok.refresh_token {
            if new_refresh != stored.refresh_token {
                self.save(&StoredToken {
                    refresh_token: new_refresh,
                    ..stored
                })?;
            }
        }
        Ok(Cached {
            access_token: tok.access_token,
            expires_at: Instant::now() + Duration::from_secs(tok.expires_in),
        })
    }

    async fn parse<T: for<'de> Deserialize<'de>>(resp: reqwest::Response) -> Result<T> {
        let status = resp.status();
        let body = resp.bytes().await?;
        if status.is_success() {
            return Ok(serde_json::from_slice(&body)?);
        }
        match serde_json::from_slice::<ErrorResponse>(&body) {
            Ok(e) => Err(AuthError::Rejected {
                code: e.error,
                description: e.error_description,
            }),
            Err(_) => Err(AuthError::Rejected {
                code: format!("http_{}", status.as_u16()),
                description: String::from_utf8_lossy(&body).chars().take(200).collect(),
            }),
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
        self.set_cached(None);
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
