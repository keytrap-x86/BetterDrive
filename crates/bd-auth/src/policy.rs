//! Enterprise policy resolution for BetterDrive.
//!
//! Strict precedence order:
//! 1. OS managed policy:
//!    - Windows: `HKLM\Software\Policies\BetterDrive`, then `HKCU\Software\Policies\BetterDrive`
//!    - macOS: MDM managed preferences (`UserDefaults.standard`, bridged via [`set_os_policy_override`])
//!    - Linux: `/etc/betterdrive/policy.toml`
//! 2. Environment variables (`BD_CLIENT_ID`, `BD_TENANT_ID`, `BD_CLOUD`, `BD_AUTHORITY_URL`, `BD_GRAPH_BASE_URL`,
//!    plus `BETTERDRIVE_*` CLI aliases)
//! 3. Built-in defaults (commercial Microsoft cloud, `common` tenant, built-in public client ID).

use std::path::Path;
use std::sync::RwLock;

use serde::{Deserialize, Serialize};
use url::Url;

/// Built-in BetterDrive public Entra ID application ID (not a secret).
pub const DEFAULT_CLIENT_ID: &str = "d44c265c-4977-4f6f-8a7f-c953f443fa88";
/// Default multi-tenant / personal + work tenant segment.
pub const DEFAULT_TENANT_ID: &str = "common";
/// Linux machine-wide enterprise policy file path.
pub const LINUX_POLICY_PATH: &str = "/etc/betterdrive/policy.toml";
/// Windows GPO / Intune registry policy subkey under `HKLM` and `HKCU`.
pub const WINDOWS_POLICY_SUBKEY: &str = r"Software\Policies\BetterDrive";

/// Supported Microsoft cloud environments.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CloudPreset {
    #[default]
    Commercial,
    UsGovGccHigh,
    UsGovDod,
    China,
}

impl CloudPreset {
    /// Parses a cloud preset name (case-insensitive, accepts common aliases).
    pub fn parse(raw: &str) -> std::result::Result<Self, PolicyError> {
        let normalized = raw.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        match normalized.as_str() {
            "" | "commercial" | "global" | "public" | "worldwide" => Ok(Self::Commercial),
            "usgov" | "us-gov" | "gcchigh" | "gcc-high" | "usgovgcchigh" | "us-gov-gcc-high" => Ok(Self::UsGovGccHigh),
            "dod" | "usgovdod" | "us-gov-dod" | "us-dod" => Ok(Self::UsGovDod),
            "china" | "cn" | "21vianet" | "gallatin" => Ok(Self::China),
            other => Err(PolicyError::InvalidCloud(other.to_owned())),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Commercial => "commercial",
            Self::UsGovGccHigh => "us-gov-gcc-high",
            Self::UsGovDod => "us-gov-dod",
            Self::China => "china",
        }
    }

    /// OAuth 2.0 login host for this cloud.
    pub fn login_host(self) -> &'static str {
        match self {
            Self::Commercial => "https://login.microsoftonline.com",
            Self::UsGovGccHigh | Self::UsGovDod => "https://login.microsoftonline.us",
            Self::China => "https://login.chinacloudapi.cn",
        }
    }

    /// Full OAuth 2.0 v2.0 authority URL for `tenant_id` in this cloud.
    pub fn authority_for_tenant(self, tenant_id: &str) -> String {
        format!("{}/{}/oauth2/v2.0", self.login_host(), tenant_id)
    }

    /// Microsoft Graph v1.0 base URL for this cloud.
    pub fn graph_base_url(self) -> &'static str {
        match self {
            Self::Commercial => "https://graph.microsoft.com/v1.0",
            Self::UsGovGccHigh => "https://graph.microsoft.us/v1.0",
            Self::UsGovDod => "https://dod-graph.microsoft.us/v1.0",
            Self::China => "https://microsoftgraph.chinacloudapi.cn/v1.0",
        }
    }
}

/// Errors produced when loading or validating enterprise policy configuration.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    #[error("invalid cloud preset '{0}' (expected commercial, us-gov-gcc-high, us-gov-dod, or china)")]
    InvalidCloud(String),
    #[error("invalid tenant_id '{0}': must not contain whitespace or path characters")]
    InvalidTenantId(String),
    #[error("invalid {field} '{url}': {reason}")]
    InvalidUrl {
        field: &'static str,
        url: String,
        reason: &'static str,
    },
    #[error("failed to parse policy file '{path}': {detail}")]
    ParseFile { path: String, detail: String },
}

/// A partial policy layer from one source (OS policy, environment variables, or CLI flags).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyLayer {
    #[serde(default, alias = "ClientId", alias = "BDClientID")]
    pub client_id: Option<String>,
    #[serde(default, alias = "TenantId", alias = "BDTenantID")]
    pub tenant_id: Option<String>,
    #[serde(default, alias = "Cloud", alias = "BDCloud")]
    pub cloud: Option<String>,
    #[serde(default, alias = "AuthorityUrl", alias = "BDAuthorityURL")]
    pub authority_url: Option<String>,
    #[serde(default, alias = "GraphBaseUrl", alias = "BDGraphBaseURL")]
    pub graph_base_url: Option<String>,
}

impl PolicyLayer {
    pub fn is_empty(&self) -> bool {
        self.client_id.is_none()
            && self.tenant_id.is_none()
            && self.cloud.is_none()
            && self.authority_url.is_none()
            && self.graph_base_url.is_none()
    }

    /// Merges `lower` as fallback values for any fields unset or blank in `self`.
    pub fn with_fallback(self, lower: Self) -> Self {
        Self {
            client_id: clean_opt(self.client_id).or_else(|| clean_opt(lower.client_id)),
            tenant_id: clean_opt(self.tenant_id).or_else(|| clean_opt(lower.tenant_id)),
            cloud: clean_opt(self.cloud).or_else(|| clean_opt(lower.cloud)),
            authority_url: clean_opt(self.authority_url).or_else(|| clean_opt(lower.authority_url)),
            graph_base_url: clean_opt(self.graph_base_url).or_else(|| clean_opt(lower.graph_base_url)),
        }
    }
}

/// Resolved and validated enterprise configuration used by `Authenticator`, `GraphClient`,
/// `bd-ffi`, `bd-mount`, `bd-app`, and the `betterdrive` CLI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnterprisePolicy {
    pub client_id: String,
    pub tenant_id: String,
    pub cloud: CloudPreset,
    pub authority_url: String,
    pub graph_base_url: String,
}

impl Default for EnterprisePolicy {
    fn default() -> Self {
        let cloud = CloudPreset::Commercial;
        Self {
            client_id: DEFAULT_CLIENT_ID.to_owned(),
            tenant_id: DEFAULT_TENANT_ID.to_owned(),
            cloud,
            authority_url: cloud.authority_for_tenant(DEFAULT_TENANT_ID),
            graph_base_url: cloud.graph_base_url().to_owned(),
        }
    }
}

fn clean_opt(val: Option<String>) -> Option<String> {
    val.and_then(|s| {
        let trimmed = s.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    })
}

/// Validates that a configured authority or Graph base URL is a well-formed HTTPS endpoint
/// without embedded credentials, query strings, or fragments.
pub fn validate_https_url(field: &'static str, raw: &str) -> std::result::Result<String, PolicyError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PolicyError::InvalidUrl {
            field,
            url: raw.to_owned(),
            reason: "URL must not be empty",
        });
    }
    let parsed = Url::parse(trimmed).map_err(|_| PolicyError::InvalidUrl {
        field,
        url: raw.to_owned(),
        reason: "malformed URL",
    })?;
    if parsed.scheme() != "https" {
        return Err(PolicyError::InvalidUrl {
            field,
            url: bd_log::redact::sanitize_url(raw),
            reason: "HTTPS is required",
        });
    }
    if parsed.host_str().is_none_or(|h| h.is_empty()) {
        return Err(PolicyError::InvalidUrl {
            field,
            url: bd_log::redact::sanitize_url(raw),
            reason: "host is missing",
        });
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(PolicyError::InvalidUrl {
            field,
            url: bd_log::redact::sanitize_url(raw),
            reason: "embedded credentials are not allowed",
        });
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(PolicyError::InvalidUrl {
            field,
            url: bd_log::redact::sanitize_url(raw),
            reason: "query parameters and fragments are not allowed",
        });
    }
    Ok(trimmed.trim_end_matches('/').to_owned())
}

/// Validates a Microsoft Entra ID tenant identifier (GUID, verified domain, `common`,
/// `organizations`, or `consumers`).
pub fn validate_tenant_id(raw: &str) -> std::result::Result<String, PolicyError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains("..")
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | '?' | '#' | '@' | ':'))
    {
        return Err(PolicyError::InvalidTenantId(raw.to_owned()));
    }
    Ok(trimmed.to_owned())
}

/// Resolves an [`EnterprisePolicy`] from explicit layers in strict precedence order:
/// `os_layer` (highest) -> `env_layer` -> built-in defaults (`default_client_id`, `common`, Commercial).
pub fn resolve_from_layers(
    os_layer: PolicyLayer,
    env_layer: PolicyLayer,
    default_client_id: &str,
) -> std::result::Result<EnterprisePolicy, PolicyError> {
    let merged = os_layer.with_fallback(env_layer);

    let client_id = merged.client_id.unwrap_or_else(|| default_client_id.trim().to_owned());

    let tenant_id = match merged.tenant_id {
        Some(t) => validate_tenant_id(&t)?,
        None => DEFAULT_TENANT_ID.to_owned(),
    };

    let cloud = match merged.cloud {
        Some(c) => CloudPreset::parse(&c)?,
        None => CloudPreset::Commercial,
    };

    let authority_url = match merged.authority_url {
        Some(raw) => validate_https_url("authority_url", &raw)?,
        None => cloud.authority_for_tenant(&tenant_id),
    };

    let graph_base_url = match merged.graph_base_url {
        Some(raw) => validate_https_url("graph_base_url", &raw)?,
        None => cloud.graph_base_url().to_owned(),
    };

    Ok(EnterprisePolicy {
        client_id,
        tenant_id,
        cloud,
        authority_url,
        graph_base_url,
    })
}

/// Process-wide OS policy override slot (used on macOS to bridge MDM `UserDefaults.standard`
/// values from Swift into Rust crates such as `bd-ffi` and `bd-app`).
static OS_POLICY_OVERRIDE: RwLock<Option<PolicyLayer>> = RwLock::new(None);

/// Registers an OS-managed policy layer for the current process (e.g. macOS MDM `UserDefaults`).
pub fn set_os_policy_override(layer: PolicyLayer) {
    if let Ok(mut slot) = OS_POLICY_OVERRIDE.write() {
        *slot = (!layer.is_empty()).then_some(layer);
    }
}

/// Clears any process-wide OS policy override.
pub fn clear_os_policy_override() {
    if let Ok(mut slot) = OS_POLICY_OVERRIDE.write() {
        *slot = None;
    }
}

fn current_os_override() -> Option<PolicyLayer> {
    OS_POLICY_OVERRIDE.read().ok().and_then(|g| g.clone())
}

/// Reads a Linux enterprise policy TOML file (e.g. `/etc/betterdrive/policy.toml`).
/// Returns `Ok(PolicyLayer::default())` if the file does not exist.
pub fn load_linux_policy_from(path: &Path) -> std::result::Result<PolicyLayer, PolicyError> {
    let text = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(PolicyLayer::default()),
        Err(e) => {
            return Err(PolicyError::ParseFile {
                path: path.display().to_string(),
                detail: e.to_string(),
            })
        }
    };
    toml::from_str::<PolicyLayer>(&text).map_err(|e| PolicyError::ParseFile {
        path: path.display().to_string(),
        detail: e.to_string(),
    })
}

/// Reads Windows GPO/Intune registry policies from `HKLM\Software\Policies\BetterDrive`
/// (highest precedence) with fallback to `HKCU\Software\Policies\BetterDrive`.
#[cfg(windows)]
pub fn load_windows_policy() -> PolicyLayer {
    use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    use winreg::RegKey;

    fn read_hive(hive: winreg::HKEY) -> PolicyLayer {
        let Ok(key) = RegKey::predef(hive).open_subkey(WINDOWS_POLICY_SUBKEY) else {
            return PolicyLayer::default();
        };
        let get = |names: &[&str]| -> Option<String> {
            for name in names {
                if let Ok(v) = key.get_value::<String, _>(name) {
                    let trimmed = v.trim();
                    if !trimmed.is_empty() {
                        return Some(trimmed.to_owned());
                    }
                }
            }
            None
        };
        PolicyLayer {
            client_id: get(&["ClientId", "client_id"]),
            tenant_id: get(&["TenantId", "tenant_id"]),
            cloud: get(&["Cloud", "cloud"]),
            authority_url: get(&["AuthorityUrl", "authority_url"]),
            graph_base_url: get(&["GraphBaseUrl", "graph_base_url"]),
        }
    }

    let hklm = read_hive(HKEY_LOCAL_MACHINE);
    let hkcu = read_hive(HKEY_CURRENT_USER);
    hklm.with_fallback(hkcu)
}

/// Loads the native OS managed policy layer for the current platform.
pub fn load_os_policy() -> std::result::Result<PolicyLayer, PolicyError> {
    if let Some(overridden) = current_os_override() {
        return Ok(overridden);
    }
    #[cfg(windows)]
    {
        Ok(load_windows_policy())
    }
    #[cfg(target_os = "linux")]
    {
        load_linux_policy_from(Path::new(LINUX_POLICY_PATH))
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        Ok(PolicyLayer::default())
    }
}

fn env_first(keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Ok(val) = std::env::var(key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Reads enterprise policy overrides from process environment variables.
pub fn load_env_policy() -> PolicyLayer {
    PolicyLayer {
        client_id: env_first(&["BD_CLIENT_ID", "BETTERDRIVE_CLIENT_ID"]),
        tenant_id: env_first(&["BD_TENANT_ID", "BETTERDRIVE_TENANT_ID"]),
        cloud: env_first(&["BD_CLOUD", "BETTERDRIVE_CLOUD"]),
        authority_url: env_first(&["BD_AUTHORITY_URL", "BETTERDRIVE_AUTHORITY_URL"]),
        graph_base_url: env_first(&["BD_GRAPH_BASE_URL", "BETTERDRIVE_GRAPH_BASE_URL"]),
    }
}

impl EnterprisePolicy {
    /// Loads and validates the effective enterprise policy using strict precedence:
    /// OS managed policy -> environment variables -> built-in defaults.
    pub fn load() -> std::result::Result<Self, PolicyError> {
        let os = load_os_policy()?;
        let env = load_env_policy();
        resolve_from_layers(os, env, DEFAULT_CLIENT_ID)
    }

    /// Loads the effective enterprise policy, logging a warning and falling back to
    /// built-in defaults if a managed policy or environment variable is malformed.
    pub fn load_or_default() -> Self {
        match Self::load() {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!("invalid enterprise policy, falling back to defaults: {e}");
                Self::default()
            }
        }
    }

    /// Resolves policy with an explicit OS-managed layer (for example macOS `UserDefaults`)
    /// taking precedence over environment variables and built-in defaults.
    pub fn resolve_with_os_layer(os_layer: PolicyLayer) -> std::result::Result<Self, PolicyError> {
        resolve_from_layers(os_layer, load_env_policy(), DEFAULT_CLIENT_ID)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_commercial_common() {
        let p = resolve_from_layers(PolicyLayer::default(), PolicyLayer::default(), DEFAULT_CLIENT_ID).unwrap();
        assert_eq!(p.client_id, DEFAULT_CLIENT_ID);
        assert_eq!(p.tenant_id, "common");
        assert_eq!(p.cloud, CloudPreset::Commercial);
        assert_eq!(p.authority_url, "https://login.microsoftonline.com/common/oauth2/v2.0");
        assert_eq!(p.graph_base_url, "https://graph.microsoft.com/v1.0");
    }

    #[test]
    fn os_policy_beats_env_which_beats_defaults() {
        let os = PolicyLayer {
            client_id: Some("os-client".into()),
            tenant_id: Some("contoso.onmicrosoft.com".into()),
            cloud: None,
            authority_url: None,
            graph_base_url: None,
        };
        let env = PolicyLayer {
            client_id: Some("env-client".into()),
            tenant_id: Some("env-tenant".into()),
            cloud: Some("gcc-high".into()),
            authority_url: None,
            graph_base_url: None,
        };
        let p = resolve_from_layers(os, env, DEFAULT_CLIENT_ID).unwrap();
        assert_eq!(p.client_id, "os-client");
        assert_eq!(p.tenant_id, "contoso.onmicrosoft.com");
        assert_eq!(p.cloud, CloudPreset::UsGovGccHigh);
        assert_eq!(
            p.authority_url,
            "https://login.microsoftonline.us/contoso.onmicrosoft.com/oauth2/v2.0"
        );
        assert_eq!(p.graph_base_url, "https://graph.microsoft.us/v1.0");
    }

    #[test]
    fn sovereign_cloud_presets_resolve_expected_endpoints() {
        let cases = [
            (
                "commercial",
                CloudPreset::Commercial,
                "https://login.microsoftonline.com/tenant-1/oauth2/v2.0",
                "https://graph.microsoft.com/v1.0",
            ),
            (
                "us-gov-gcc-high",
                CloudPreset::UsGovGccHigh,
                "https://login.microsoftonline.us/tenant-1/oauth2/v2.0",
                "https://graph.microsoft.us/v1.0",
            ),
            (
                "us-gov-dod",
                CloudPreset::UsGovDod,
                "https://login.microsoftonline.us/tenant-1/oauth2/v2.0",
                "https://dod-graph.microsoft.us/v1.0",
            ),
            (
                "china",
                CloudPreset::China,
                "https://login.chinacloudapi.cn/tenant-1/oauth2/v2.0",
                "https://microsoftgraph.chinacloudapi.cn/v1.0",
            ),
        ];
        for (raw, expected_cloud, expected_auth, expected_graph) in cases {
            let os = PolicyLayer {
                tenant_id: Some("tenant-1".into()),
                cloud: Some(raw.into()),
                ..Default::default()
            };
            let p = resolve_from_layers(os, PolicyLayer::default(), DEFAULT_CLIENT_ID).unwrap();
            assert_eq!(p.cloud, expected_cloud);
            assert_eq!(p.authority_url, expected_auth);
            assert_eq!(p.graph_base_url, expected_graph);
        }
    }

    #[test]
    fn rejects_non_https_and_malformed_urls() {
        assert!(validate_https_url("authority_url", "http://login.microsoftonline.com/common/oauth2/v2.0").is_err());
        assert!(validate_https_url("graph_base_url", "not-a-url").is_err());
        assert!(validate_https_url("graph_base_url", "https://user:pass@graph.microsoft.com/v1.0").is_err());
        assert!(validate_https_url("graph_base_url", "https://graph.microsoft.com/v1.0?foo=bar").is_err());
        assert!(validate_https_url("graph_base_url", "https://graph.microsoft.com/v1.0#frag").is_err());
        assert_eq!(
            validate_https_url("graph_base_url", "https://graph.microsoft.us/v1.0/").unwrap(),
            "https://graph.microsoft.us/v1.0"
        );
    }

    #[test]
    fn rejects_invalid_tenant_id_and_cloud() {
        assert!(validate_tenant_id("contoso/evil").is_err());
        assert!(validate_tenant_id("..").is_err());
        assert!(validate_tenant_id("tenant with spaces").is_err());
        assert!(CloudPreset::parse("mars-cloud").is_err());
    }

    #[test]
    fn loads_linux_toml_policy_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("policy.toml");
        std::fs::write(
            &path,
            r#"
client_id = "11111111-2222-3333-4444-555555555555"
tenant_id = "contoso.gov"
cloud = "us-gov-dod"
"#,
        )
        .unwrap();
        let os = load_linux_policy_from(&path).unwrap();
        let resolved = resolve_from_layers(os, PolicyLayer::default(), DEFAULT_CLIENT_ID).unwrap();
        assert_eq!(resolved.client_id, "11111111-2222-3333-4444-555555555555");
        assert_eq!(resolved.tenant_id, "contoso.gov");
        assert_eq!(resolved.cloud, CloudPreset::UsGovDod);
        assert_eq!(
            resolved.authority_url,
            "https://login.microsoftonline.us/contoso.gov/oauth2/v2.0"
        );
        assert_eq!(resolved.graph_base_url, "https://dod-graph.microsoft.us/v1.0");
    }

    #[test]
    fn missing_linux_policy_file_returns_empty_layer() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.toml");
        let layer = load_linux_policy_from(&missing).unwrap();
        assert!(layer.is_empty());
    }
}
