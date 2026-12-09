//! Platform-independent core logic for Microsoft Office desktop integration.
//!
//! Wire format confirmed against real Microsoft OneDrive (`FileCoAuth.exe` 26.213.1101)
//! via `tools/probe-office-service-win`:
//! - Checksum (`PKEY_StorageProviderFileChecksum`): raw 20-byte `QuickXorHash`
//!   (directly decoded from `items.remote_hash` already stored in `state.db`).
//! - Remote URI (`PKEY_StorageProviderFileRemoteUri`): `UrlNamespace` + unencoded
//!   relative path (spaces & Unicode preserved, matching OneDrive byte-for-byte).
//! - File Identifier (`PKEY_StorageProviderFileIdentifier`): 32-char lowercase hex
//!   GUID extracted from SharePoint/OneDrive Business `eTag` (or `remote_id` fallback).
//! - Strictly zero network I/O on the metadata query path (`props_for_path` / `props_for_item`).
//! - Dirty-file safety: always returns the last synced hash (from SQLite `items.remote_hash`
//!   or `office-hashes.json`), never hashing unsynced local edits as synced.

use std::collections::HashMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::RwLock;
use std::time::UNIX_EPOCH;

use base64::Engine as _;
use bd_hash::QuickXor;
use bd_model::AccountKind;
use bd_store::{RemoteRow, Store};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};

/// Default client identifier reported to Office for telemetry/diagnostics.
pub const DEFAULT_SYNC_CLIENT_ID: &str = "BetterDrive";

/// Sidecar file inside each account's `data_dir` storing synced Office hashes
/// when a non-QuickXor algorithm is configured (or as an explicit override).
pub const OFFICE_HASHES_FILE: &str = "office-hashes.json";

/// Errors returned by the Office integration subsystem.
#[derive(Debug, thiserror::Error)]
pub enum OfficeError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("store: {0}")]
    Store(#[from] bd_store::StoreError),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("root not registered: {0}")]
    UnknownRoot(String),
    #[error("unsupported hash algorithm: {0}")]
    UnsupportedHashAlgorithm(String),
    #[error("platform error: {0}")]
    Platform(String),
}

/// Content hash algorithm negotiated with Microsoft Office.
///
/// Confirmed via `tools/probe-office-service-win`: native OneDrive (`FileCoAuth.exe`)
/// returns raw 20-byte `QuickXorHash` in `PKEY_StorageProviderFileChecksum`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HashAlgorithm {
    #[default]
    QuickXorHash,
    Sha512,
    Sha256,
    #[serde(other)]
    Unknown,
}

impl HashAlgorithm {
    /// Algorithm identifier string expected by Office.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::QuickXorHash => "QuickXorHash",
            Self::Sha512 => "SHA512",
            Self::Sha256 => "SHA256",
            Self::Unknown => "",
        }
    }

    pub fn from_name(name: &str) -> Self {
        match name.trim().to_ascii_uppercase().as_str() {
            "QUICKXORHASH" | "QUICKXOR" | "" => Self::QuickXorHash,
            "SHA512" | "SHA-512" => Self::Sha512,
            "SHA256" | "SHA-256" => Self::Sha256,
            _ => Self::Unknown,
        }
    }
}

/// Metadata returned to Microsoft Office when opening a synced document.
///
/// Maps directly to:
/// - Windows COM `IStorageProviderPropertyHandler::RetrieveProperties`:
///   - `PKEY_StorageProviderFileRemoteUri` (`remote_uri`, `VT_LPWSTR`)
///   - `PKEY_StorageProviderFileChecksum` (`hash`, `VT_VECTOR | VT_UI1`, 20-byte raw QuickXorHash)
///   - `PKEY_StorageProviderFileIdentifier` (`file_identifier`, `VT_LPWSTR`)
/// - macOS XPC `com.microsoft.office.CoauthoringService.v1` dictionary keys
///   (`wopiSrc`, `wopiUserId`, `wopiServiceId`, `hash`, `hashAlgorithm`,
///   `supportsCoauth`, `syncClientId`, `sessionId`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfficeFileProps {
    pub remote_uri: String,
    pub file_identifier: String,
    pub wopi_user_id: String,
    pub wopi_service_id: String,
    pub hash: Vec<u8>,
    pub hash_algorithm: String,
    pub supports_coauth: bool,
    pub sync_client_id: String,
    pub session_id: String,
    /// Exact local filesystem path (`PKEY_ParsingPath`).
    #[serde(default)]
    pub local_path: String,
    /// File size in bytes (`VT_UI8`).
    #[serde(default)]
    pub file_size: u64,
    /// Windows `FILETIME` (100-ns ticks since 1601-01-01 UTC) of last write (`VT_FILETIME`).
    #[serde(default)]
    pub last_write_filetime: u64,
    /// OneDrive instance type (`"mysite"`, `"teamsite"`, or `"personal"`).
    #[serde(default)]
    pub library_type: String,
    /// Numeric version extracted from SharePoint/OneDrive `eTag` (`"{guid},<ver>"`).
    #[serde(default)]
    pub etag_version: u64,
    /// Account/user CID GUID string.
    #[serde(default)]
    pub cid: String,
    /// True when the signed-in user does not have edit permission (or the file is locked).
    #[serde(default)]
    pub read_only: bool,
}

impl OfficeFileProps {
    /// True when the properties required by native Windows OneDrive/SharePoint
    /// Office integration (`PKEY_StorageProviderFileRemoteUri` + `FileChecksum`) are present.
    pub fn is_ready_for_windows(&self) -> bool {
        !self.remote_uri.is_empty() && !self.hash.is_empty()
    }

    /// True when every property required by the CSPP / macOS XPC protocol is populated.
    pub fn is_complete(&self) -> bool {
        !self.remote_uri.is_empty()
            && !self.wopi_user_id.is_empty()
            && !self.wopi_service_id.is_empty()
            && !self.hash.is_empty()
            && !self.hash_algorithm.is_empty()
    }
}

/// Configuration for one registered sync root (an account or SharePoint library).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RootConfig {
    /// Stable identifier for this root (e.g. `"onedrive"`, `"onedrive-2"`, or library id).
    pub root_key: String,
    /// Directory containing `state.db`, `account.json`, and optional `library.json`.
    pub data_dir: PathBuf,
    /// Local mount point root exposed to the OS (Explorer folder on Windows,
    /// `~/Library/CloudStorage/...` domain root on macOS).
    pub mount_point: PathBuf,
    pub account_kind: AccountKind,
    /// Remote Graph drive ID (`drives.remote_id`, written to `GraphDriveId`).
    pub drive_remote_id: String,
    /// Root cloud namespace URL ending with `/` (written to `UrlNamespace`).
    /// - Business: `https://<tenant>-my.sharepoint.com/personal/<user>/Documents/`
    /// - SharePoint library: `https://<tenant>.sharepoint.com/sites/<site>/<library>/`
    /// - Personal (ODSP-migrated): `https://my.microsoftpersonalcontent.com/personal/<cid>/Documents/`
    /// - Personal (legacy fallback): `https://d.docs.live.net/<16-hex-cid>/`
    pub url_namespace: Option<String>,
    /// Parent SharePoint site URL (written to `WebUrl` for `mysite` / `teamsite`).
    pub web_url: Option<String>,
    /// OneDrive `LibraryType`: `"mysite"`, `"teamsite"`, or `"personal"`.
    pub library_type: String,
    /// OneDrive `CID` (personal account CID or business account identifier).
    pub cid: Option<String>,
    /// Optional CSPP WOPI Service ID (not required for native Windows OneDrive/SharePoint).
    pub wopi_service_id: String,
    /// User identifier (email/UPN).
    pub wopi_user_id: String,
    pub hash_algorithm: HashAlgorithm,
}

impl RootConfig {
    /// Builds a [`RootConfig`] purely from local files in `data_dir` (`state.db`,
    /// `account.json`, `library.json`), performing zero network I/O.
    pub fn from_data_dir(data_dir: &Path, mount_point: PathBuf) -> Option<Self> {
        let store = Store::open(&data_dir.join("state.db")).ok()?;
        let summary = store.list_drives().ok()?.into_iter().next()?;
        let account_kind = if summary.kind == "personal" {
            AccountKind::Personal
        } else {
            AccountKind::Business
        };

        let account_json: Option<serde_json::Value> = std::fs::read(data_dir.join(crate::ACCOUNT_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        let lib = crate::library::load(data_dir);

        let drive_remote_id = lib
            .as_ref()
            .map(|l| l.drive_id.clone())
            .or_else(|| {
                account_json
                    .as_ref()
                    .and_then(|v| v["driveId"].as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| drive_remote_id_from_store(&store, summary.drive_id))
            .unwrap_or_default();

        let raw_drive_web_url = account_json
            .as_ref()
            .and_then(|v| v["webUrl"].as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let (library_type, url_namespace, web_url, mut cid) = if let Some(ref library) = lib {
            let ns = raw_drive_web_url
                .as_deref()
                .map(normalize_url_namespace)
                .filter(|s| !s.is_empty());
            (
                "teamsite".to_owned(),
                ns,
                Some(library.web_url.clone()),
                None,
            )
        } else if account_kind == AccountKind::Personal {
            let cid_val = (!drive_remote_id.is_empty()).then(|| normalize_personal_cid(&drive_remote_id));
            // Modern Personal OneDrive accounts migrated to SharePoint Personal Content return a
            // real ODSP Cobalt namespace in Graph `drive.webUrl` (e.g.
            // `https://my.microsoftpersonalcontent.com/personal/<cid>/Documents`).
            // Using legacy `https://d.docs.live.net/<cid>/` on those accounts triggers a broken
            // NTLM credential prompt in desktop Office, so prefer the ODSP `webUrl` whenever
            // present and fall back to `d.docs.live.net` only for legacy unmigrated accounts.
            let (ns, site_url) = match personal_content_namespace(raw_drive_web_url.as_deref()) {
                Some(content_ns) => {
                    let parent = parent_site_url(&content_ns);
                    (Some(content_ns), parent)
                }
                None => {
                    let legacy = cid_val.as_deref().map(|c| format!("https://d.docs.live.net/{c}/"));
                    (legacy.clone(), legacy)
                }
            };
            ("personal".to_owned(), ns, site_url, cid_val)
        } else {
            let ns = raw_drive_web_url
                .as_deref()
                .map(normalize_url_namespace)
                .filter(|s| !s.is_empty());
            let site_url = ns.as_deref().and_then(parent_site_url);
            ("mysite".to_owned(), ns, site_url, None)
        };
        if cid.is_none() {
            cid = extract_jwt_oid_for_data_dir(data_dir, lib.as_ref());
        }

        let profile_num = crate::profiles::number(data_dir);
        let root_key = if let Some(ref library) = lib {
            format!("lib_{}", library.list_id.replace('-', ""))
        } else if profile_num <= 1 {
            "primary".to_owned()
        } else {
            format!("account_{profile_num}")
        };

        Some(Self {
            root_key,
            data_dir: data_dir.to_owned(),
            mount_point,
            account_kind,
            drive_remote_id,
            url_namespace,
            web_url,
            library_type,
            cid,
            wopi_service_id: String::new(),
            wopi_user_id: summary.username,
            hash_algorithm: HashAlgorithm::QuickXorHash,
        })
    }
}

fn drive_remote_id_from_store(store: &Store, drive_id: i64) -> Option<String> {
    if let Ok(Some(remote_id)) = store.drive_remote_id(drive_id) {
        return Some(remote_id);
    }
    let root = store.remote_root(drive_id).ok().flatten()?;
    root.split_once('!').map(|(cid, _)| cid.to_owned())
}

/// Normalizes a Personal OneDrive CID to lowercase hex, zero-padding short hex CIDs
/// (1–15 hex chars when Graph omits leading zeros) to the 16-char form expected by `d.docs.live.net`.
fn normalize_personal_cid(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if !trimmed.is_empty() && trimmed.len() < 16 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("{trimmed:0>16}")
    } else {
        trimmed
    }
}

/// Extracts a direct ODSP/SharePoint document namespace from a Personal OneDrive drive's `webUrl`
/// (e.g. `https://my.microsoftpersonalcontent.com/personal/<cid>/Documents` -> `...Documents/`),
/// ignoring web-portal URLs (`onedrive.live.com`, `1drv.ms`, or query-string URLs).
fn personal_content_namespace(raw_web_url: Option<&str>) -> Option<String> {
    let raw = raw_web_url?.trim();
    let rest = raw.strip_prefix("https://")?;
    if rest.contains('?') || rest.contains('#') {
        return None;
    }
    let (host, path) = rest.split_once('/')?;
    if host.is_empty()
        || path.trim_matches('/').is_empty()
        || host.eq_ignore_ascii_case("onedrive.live.com")
        || host.eq_ignore_ascii_case("1drv.ms")
    {
        return None;
    }
    let ns = normalize_url_namespace(raw);
    (!ns.is_empty()).then_some(ns)
}

/// Decodes percent-encoding (e.g. `Documents%20partages` → `Documents partages`) and
/// guarantees a trailing `/`, matching OneDrive's `UrlNamespace` registry value.
pub fn normalize_url_namespace(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let decoded = percent_decode_str(trimmed);
    if decoded.ends_with('/') {
        decoded
    } else {
        format!("{decoded}/")
    }
}

/// Derives the site `WebUrl` from a `UrlNamespace` by dropping the trailing library segment
/// (e.g. `https://tenant-my.sharepoint.com/personal/u/Documents/` → `https://tenant-my.sharepoint.com/personal/u`).
pub fn parent_site_url(url_namespace: &str) -> Option<String> {
    let trimmed = url_namespace.trim_end_matches('/');
    let (parent, _) = trimmed.rsplit_once('/')?;
    if parent.contains("://") && parent.len() > "https://".len() {
        Some(parent.to_owned())
    } else {
        None
    }
}

fn percent_decode_str(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_owned())
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Extracts `PKEY_StorageProviderFileIdentifier` matching `FileCoAuth.exe`:
/// SharePoint/OneDrive Business `eTag` has the form `"{c24f0b0e-5dcb-4eb6-8946-8f30f7604d5d},5"`
/// (or `"\"..."`). Strips `{`, `}`, `-` to produce the 32-char lowercase hex GUID;
/// falls back to `row.id` for Personal accounts or non-GUID eTags.
pub fn extract_file_identifier(row: &RemoteRow) -> String {
    if let Some(etag) = row.etag.as_deref() {
        if let Some(start) = etag.find('{') {
            if let Some(end_rel) = etag[start + 1..].find('}') {
                let inside = &etag[start + 1..start + 1 + end_rel];
                let compact: String = inside.chars().filter(|&c| c != '-').collect();
                if compact.len() == 32 && compact.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return compact.to_ascii_lowercase();
                }
            }
        }
    }
    row.id.clone()
}

/// Extracts the trailing numeric version from a SharePoint/OneDrive `eTag`
/// such as `"{c24f0b0e-5dcb-4eb6-8946-8f30f7604d5d},5"` → `5`.
pub fn extract_etag_version(etag: Option<&str>) -> u64 {
    let Some(raw) = etag else {
        return 1;
    };
    let trimmed = raw.trim().trim_matches('"');
    trimmed
        .rsplit_once(',')
        .and_then(|(_, tail)| tail.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(1)
}

/// Converts a 32-char hex GUID (`c24f0b0e5dcb4eb689468f30f7604d5d`) into its
/// 16-byte Windows mixed-endian `GUID` representation, falling back to a
/// deterministic SHA-256 hash when `id` is not a 32-char hex GUID.
pub fn file_guid_bytes(id: &str) -> [u8; 16] {
    let hex: String = id.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() == 32 {
        let mut raw = [0u8; 16];
        for (i, slot) in raw.iter_mut().enumerate() {
            let hi = hex_nibble(hex.as_bytes()[i * 2]).unwrap_or(0);
            let lo = hex_nibble(hex.as_bytes()[i * 2 + 1]).unwrap_or(0);
            *slot = (hi << 4) | lo;
        }
        // Windows GUID binary layout: data1 (LE u32), data2 (LE u16), data3 (LE u16), data4 (BE [u8;8]).
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]).to_le_bytes());
        out[4..6].copy_from_slice(&u16::from_be_bytes([raw[4], raw[5]]).to_le_bytes());
        out[6..8].copy_from_slice(&u16::from_be_bytes([raw[6], raw[7]]).to_le_bytes());
        out[8..16].copy_from_slice(&raw[8..16]);
        return out;
    }
    let digest = Sha256::digest(id.as_bytes());
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

/// Extracts the signed-in Microsoft Entra ID `oid` (user GUID) from the cached
/// OAuth JWT `access_token` in `token.json` (zero network I/O, no OneDrive dependency).
pub fn extract_jwt_oid_for_data_dir(data_dir: &Path, lib: Option<&crate::library::Library>) -> Option<String> {
    if let Some(oid) = extract_jwt_oid_from_dir(data_dir) {
        return Some(oid);
    }
    // SharePoint libraries live under `<root>/accounts/<N>` and share the token of their
    // parent account profile (`account_profile = Some(1)` → `<root>`, `Some(k)` → `<root>/accounts/<k>`).
    if let Some(parent) = data_dir.parent().filter(|p| p.file_name().is_some_and(|n| n == "accounts")) {
        if let Some(root) = parent.parent() {
            if let Some(profile) = lib.and_then(|l| l.account_profile) {
                let owner_dir = if profile <= 1 {
                    root.to_path_buf()
                } else {
                    parent.join(profile.to_string())
                };
                if let Some(oid) = extract_jwt_oid_from_dir(&owner_dir) {
                    return Some(oid);
                }
            }
            if let Some(oid) = extract_jwt_oid_from_dir(root) {
                return Some(oid);
            }
        }
    }
    None
}

fn extract_jwt_oid_from_dir(dir: &Path) -> Option<String> {
    let bytes = std::fs::read(dir.join("token.json")).ok()?;
    let val: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let token = val["access_token"].as_str()?;
    extract_jwt_oid(token)
}

/// Decodes the unverified payload of a JWT and returns its lowercase `"oid"` claim if present.
pub fn extract_jwt_oid(jwt: &str) -> Option<String> {
    let payload_b64 = jwt.split('.').nth(1)?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(payload_b64))
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    claims["oid"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

/// Formats a deterministic lowercase UUID (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`) from `seed`.
pub fn deterministic_uuid(seed: &str) -> String {
    let d = Sha256::digest(seed.as_bytes());
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        d[0], d[1], d[2], d[3], d[4], d[5], (d[6] & 0x0f) | 0x40, d[7], (d[8] & 0x3f) | 0x80, d[9],
        d[10], d[11], d[12], d[13], d[14], d[15],
    )
}

/// Last known synced hash of a file on disk, updated after download or upload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncedFileHash {
    /// Base64-encoded raw hash bytes.
    pub hash_b64: String,
    pub algorithm: String,
    pub size: u64,
    pub mtime_ns: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
}

impl SyncedFileHash {
    pub fn decode_bytes(&self) -> Option<Vec<u8>> {
        base64::engine::general_purpose::STANDARD.decode(&self.hash_b64).ok()
    }
}

/// File extensions that support Microsoft Office real-time co-authoring & AutoSave.
const COAUTH_EXTENSIONS: &[&str] = &[
    "docx", "docm", "dotx", "dotm", "xlsx", "xlsm", "xlsb", "xltx", "xltm", "pptx", "pptm", "ppsx", "ppsm", "potx",
    "potm",
];

/// Returns `true` if `name` is an Office temp/lock artifact that must stay local
/// and never participate in co-authoring or conflict generation.
pub fn is_office_temp_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("~$")
        || lower.starts_with(".~")
        || lower.ends_with(".tmp")
        || lower.starts_with("~wrl")
        || (lower.starts_with('~') && lower.ends_with(".tmp"))
}

/// Returns `true` if `name` is a non-temporary Office document format eligible for co-authoring.
pub fn is_coauth_supported_filename(name: &str) -> bool {
    if name.is_empty() || is_office_temp_file(name) {
        return false;
    }
    let Some(ext) = Path::new(name).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    COAUTH_EXTENSIONS.iter().any(|allowed| ext.eq_ignore_ascii_case(allowed))
}

/// Computes the raw digest bytes of `data` using `algorithm`.
pub fn compute_bytes_hash(algorithm: &HashAlgorithm, data: &[u8]) -> Result<Vec<u8>, OfficeError> {
    match algorithm {
        HashAlgorithm::QuickXorHash => {
            let mut h = QuickXor::new();
            h.update(data);
            Ok(h.finalize().to_vec())
        }
        HashAlgorithm::Sha512 => Ok(Sha512::digest(data).to_vec()),
        HashAlgorithm::Sha256 => Ok(Sha256::digest(data).to_vec()),
        HashAlgorithm::Unknown => Err(OfficeError::UnsupportedHashAlgorithm(algorithm.as_str().into())),
    }
}

/// Computes the raw digest bytes of `path` using streaming I/O (constant memory).
pub fn compute_file_hash(algorithm: &HashAlgorithm, path: &Path) -> Result<Vec<u8>, OfficeError> {
    let mut file = std::fs::File::open(path)?;
    let mut buf = [0u8; 64 * 1024];
    match algorithm {
        HashAlgorithm::QuickXorHash => {
            let mut hasher = QuickXor::new();
            stream_into(&mut file, &mut buf, |chunk| hasher.update(chunk))?;
            Ok(hasher.finalize().to_vec())
        }
        HashAlgorithm::Sha512 => {
            let mut hasher = Sha512::new();
            stream_into(&mut file, &mut buf, |chunk| hasher.update(chunk))?;
            Ok(hasher.finalize().to_vec())
        }
        HashAlgorithm::Sha256 => {
            let mut hasher = Sha256::new();
            stream_into(&mut file, &mut buf, |chunk| hasher.update(chunk))?;
            Ok(hasher.finalize().to_vec())
        }
        HashAlgorithm::Unknown => Err(OfficeError::UnsupportedHashAlgorithm(algorithm.as_str().into())),
    }
}

fn stream_into(reader: &mut impl Read, buf: &mut [u8], mut update: impl FnMut(&[u8])) -> std::io::Result<()> {
    loop {
        match reader.read(buf) {
            Ok(0) => return Ok(()),
            Ok(n) => update(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Cohabitation check: returns `true` when the local file on disk already has the exact
/// same content as `remote_quick_xor_hash` (base64 QuickXorHash from Graph), meaning
/// an upload performed directly by Office matches the local disk copy and must not be
/// flagged as a sync conflict.
pub fn cohabit_matches_remote(local_path: &Path, remote_quick_xor_hash: Option<&str>) -> bool {
    let Some(expected) = remote_quick_xor_hash.filter(|h| !h.is_empty()) else {
        return false;
    };
    bd_hash::hash_file(local_path).is_ok_and(|actual| actual == expected)
}

/// Builds `PKEY_StorageProviderFileRemoteUri` matching `FileCoAuth.exe` byte-for-byte:
/// `UrlNamespace` (without double slash) + unencoded relative path with `/` separators
/// (keeping spaces and Unicode characters like `é` unencoded).
pub fn build_remote_uri(root: &RootConfig, row: &RemoteRow, rel_path: &str) -> Option<String> {
    let base = root.url_namespace.as_deref()?.trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let clean_rel = rel_path.replace('\\', "/");
    let clean_rel = clean_rel.trim_matches('/');
    if clean_rel.is_empty() {
        Some(format!("{base}/{}", row.name))
    } else {
        Some(format!("{base}/{clean_rel}"))
    }
}

/// Returns the Microsoft Office URI scheme (`ms-word:`, `ms-excel:`, `ms-powerpoint:`)
/// for an Office document filename, or `None` for non-Office files.
pub fn office_uri_scheme(name: &str) -> Option<&'static str> {
    if name.is_empty() || is_office_temp_file(name) {
        return None;
    }
    let ext = Path::new(name).extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("docx")
        || ext.eq_ignore_ascii_case("docm")
        || ext.eq_ignore_ascii_case("dotx")
        || ext.eq_ignore_ascii_case("dotm")
    {
        Some("ms-word")
    } else if ext.eq_ignore_ascii_case("xlsx")
        || ext.eq_ignore_ascii_case("xlsm")
        || ext.eq_ignore_ascii_case("xlsb")
        || ext.eq_ignore_ascii_case("xltx")
        || ext.eq_ignore_ascii_case("xltm")
    {
        Some("ms-excel")
    } else if ext.eq_ignore_ascii_case("pptx")
        || ext.eq_ignore_ascii_case("pptm")
        || ext.eq_ignore_ascii_case("ppsx")
        || ext.eq_ignore_ascii_case("ppsm")
        || ext.eq_ignore_ascii_case("potx")
        || ext.eq_ignore_ascii_case("potm")
    {
        Some("ms-powerpoint")
    } else {
        None
    }
}

/// Builds an Office URI (`ms-word:ofe|u|https://...`) that opens a SharePoint/OneDrive
/// document directly in desktop Word/Excel/PowerPoint with native AutoSave & Co-Authoring.
pub fn build_office_open_uri(remote_url: &str, name: &str) -> Option<String> {
    let scheme = office_uri_scheme(name)?;
    if !remote_url.starts_with("https://") {
        return None;
    }
    let encoded = percent_encode_url_path(remote_url);
    Some(format!("{scheme}:ofe|u|{encoded}"))
}

/// Builds a read-only Office URI (`ms-word:ofv|u|https://...`) for files where the
/// signed-in user only has View/Read permission (or the file is checked out/locked).
pub fn build_office_view_uri(remote_url: &str, name: &str) -> Option<String> {
    let scheme = office_uri_scheme(name)?;
    if !remote_url.starts_with("https://") {
        return None;
    }
    let encoded = percent_encode_url_path(remote_url);
    Some(format!("{scheme}:ofv|u|{encoded}"))
}

fn percent_encode_url_path(url: &str) -> String {
    let Some((scheme_rest, path)) = url.split_once("://").and_then(|(s, r)| {
        r.find('/').map(|idx| (format!("{s}://{}", &r[..idx]), &r[idx..]))
    }) else {
        return url.to_owned();
    };
    let mut out = String::with_capacity(url.len() + 16);
    out.push_str(&scheme_rest);
    for seg in path.split('/') {
        if !out.ends_with('/') {
            out.push('/');
        }
        if seg.is_empty() {
            continue;
        }
        // Decode first so already-encoded segments (like `%20`) are never double-encoded.
        let decoded = percent_decode_str(seg);
        for &b in decoded.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                out.push(b as char);
            } else {
                use std::fmt::Write as _;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

/// Lightweight offline metadata for launching a synced Office file via `ms-word:` /
/// `ms-excel:` / `ms-powerpoint:` URI schemes without requiring a non-null `quickXorHash`
/// when Cloud Files already guarantees the placeholder is in sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfficeOpenTarget {
    pub name: String,
    pub remote_uri: String,
    pub file_size: u64,
    /// Base64 `QuickXorHash` from SQLite, if Graph populated it.
    pub quick_xor_hash_b64: Option<String>,
    pub read_only: bool,
}

/// Decision returned when resolving whether an Office file can be opened directly
/// via its cloud Office URI (`ms-word:` / `ms-excel:` / `ms-powerpoint:`) or must
/// fall back to opening locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfficeOpenDecision {
    /// Open directly in desktop Office with AutoSave ON via `ms-word:` / `ms-excel:` / `ms-powerpoint:`.
    OpenCloudUri(String),
    /// Open the local file directly, with a short diagnostic reason string.
    OpenLocal(&'static str),
}

/// Resolves whether a synced Office file (identified by `item_id` and/or `local_path`)
/// can be safely opened via the Office URI scheme (`ms-word:` / `ms-excel:` / `ms-powerpoint:`)
/// with AutoSave ON, or must fall back to opening locally.
///
/// Strictly zero network I/O: reads only `state.db`, `account.json`, `library.json`,
/// and (when materialized and not already verified in-sync) hashes `local_path` to
/// protect unsynced local edits and 0-byte files from data loss.
pub fn resolve_office_open_uri_for_item(
    data_dir: &Path,
    mount_point: &Path,
    item_id: Option<&str>,
    local_path: Option<&Path>,
    is_dehydrated: bool,
    cloud_in_sync: bool,
) -> OfficeOpenDecision {
    let item_id = item_id.filter(|s| !s.is_empty());

    // Inspect the local file on disk when provided (without hydrating dataless placeholders).
    let mut local_exists = false;
    if let Some(path) = local_path {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if office_uri_scheme(name).is_none() {
                return OfficeOpenDecision::OpenLocal("not_office_ext");
            }
        } else if item_id.is_none() {
            return OfficeOpenDecision::OpenLocal("no_filename");
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) => {
                if !meta.is_file() {
                    return OfficeOpenDecision::OpenLocal("not_file");
                }
                if !is_dehydrated && meta.len() == 0 {
                    return OfficeOpenDecision::OpenLocal("zero_bytes_local");
                }
                local_exists = true;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && item_id.is_some() => {
                // Not materialized locally; safe to resolve from state.db by item_id.
            }
            Err(_) => {
                return OfficeOpenDecision::OpenLocal("missing_local");
            }
        }
    } else if item_id.is_none() {
        return OfficeOpenDecision::OpenLocal("no_filename");
    }

    let Some(root) = RootConfig::from_data_dir(data_dir, mount_point.to_path_buf()) else {
        return OfficeOpenDecision::OpenLocal("no_root_config");
    };
    let core = OfficeCore::new();
    core.register_root(root.clone());

    let row_and_rel = match item_id {
        Some(rid) => core.lookup_row_for_remote_id(&root, rid),
        None => match local_path {
            Some(path) => core.lookup_row_for_path(path),
            None => Ok(None),
        },
    };
    let Ok(Some((row, rel_path))) = row_and_rel else {
        return OfficeOpenDecision::OpenLocal("not_in_db");
    };

    if office_uri_scheme(&row.name).is_none() {
        return OfficeOpenDecision::OpenLocal("not_office_ext");
    }
    if row.size == 0 {
        return OfficeOpenDecision::OpenLocal("zero_bytes_remote");
    }

    // For materialized local files not already confirmed in-sync, verify the bytes on disk
    // match the last synced server QuickXorHash so unsynced local edits are NEVER lost.
    if local_exists && !is_dehydrated && !cloud_in_sync {
        if let Some(path) = local_path {
            let Some(expected_b64) = row.hash.as_deref().filter(|h| !h.is_empty()) else {
                return OfficeOpenDecision::OpenLocal("missing_remote_hash");
            };
            if !bd_hash::hash_file(path).is_ok_and(|actual| actual == expected_b64) {
                return OfficeOpenDecision::OpenLocal("unsynced_local_edits");
            }
        }
    }

    let Some(remote_uri) = build_remote_uri(&root, &row, &rel_path) else {
        return OfficeOpenDecision::OpenLocal("missing_url_namespace");
    };
    let read_only = row.read_only || row.perms.is_read_only(false);
    let uri = if read_only {
        build_office_view_uri(&remote_uri, &row.name)
    } else {
        build_office_open_uri(&remote_uri, &row.name)
    };
    match uri {
        Some(uri) => OfficeOpenDecision::OpenCloudUri(uri),
        None => OfficeOpenDecision::OpenLocal("uri_build_failed"),
    }
}

/// Shared, thread-safe Office integration engine used by platform adapters.
pub struct OfficeCore {
    roots: RwLock<HashMap<String, RootConfig>>,
    session_counter: AtomicU64,
    sync_client_id: String,
}

impl Default for OfficeCore {
    fn default() -> Self {
        Self::new()
    }
}

impl OfficeCore {
    pub fn new() -> Self {
        Self {
            roots: RwLock::new(HashMap::new()),
            session_counter: AtomicU64::new(1),
            sync_client_id: DEFAULT_SYNC_CLIENT_ID.to_owned(),
        }
    }

    pub fn register_root(&self, root: RootConfig) {
        let mut guard = self.roots.write().unwrap_or_else(|p| p.into_inner());
        guard.insert(root.root_key.clone(), root);
    }

    pub fn unregister_root(&self, root_key: &str) -> Option<RootConfig> {
        let mut guard = self.roots.write().unwrap_or_else(|p| p.into_inner());
        guard.remove(root_key)
    }

    pub fn root(&self, root_key: &str) -> Option<RootConfig> {
        let guard = self.roots.read().unwrap_or_else(|p| p.into_inner());
        guard.get(root_key).cloned()
    }

    /// Finds the registered root whose `mount_point` is the deepest prefix of `local_path`,
    /// returning `(RootConfig, relative_segments)`.
    pub fn match_root(&self, local_path: &Path) -> Option<(RootConfig, Vec<String>)> {
        let guard = self.roots.read().unwrap_or_else(|p| p.into_inner());
        let mut best: Option<(usize, RootConfig, Vec<String>)> = None;
        for root in guard.values() {
            if let Some((depth, rel)) = strip_mount_prefix(&root.mount_point, local_path) {
                if best.as_ref().is_none_or(|(best_depth, _, _)| depth > *best_depth) {
                    best = Some((depth, root.clone(), rel));
                }
            }
        }
        best.map(|(_, root, rel)| (root, rel))
    }

    /// Finds the registered root whose `url_namespace` matches `uri`, returning
    /// `(RootConfig, relative_segments)`.
    pub fn match_uri(&self, uri: &str) -> Option<(RootConfig, Vec<String>)> {
        let decoded = percent_decode_str(uri.trim());
        let lower_uri = decoded.to_ascii_lowercase();
        let guard = self.roots.read().unwrap_or_else(|p| p.into_inner());
        let mut best: Option<(usize, RootConfig, Vec<String>)> = None;
        for root in guard.values() {
            let Some(ns) = root.url_namespace.as_deref() else {
                continue;
            };
            let norm_ns = normalize_url_namespace(ns);
            let lower_ns = norm_ns.to_ascii_lowercase();
            if lower_uri.starts_with(&lower_ns) && decoded.len() > norm_ns.len() {
                let tail = &decoded[norm_ns.len()..];
                let segs: Vec<String> = tail
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                if !segs.is_empty() && best.as_ref().is_none_or(|(len, _, _)| norm_ns.len() > *len) {
                    best = Some((norm_ns.len(), root.clone(), segs));
                }
            }
        }
        best.map(|(_, root, segs)| (root, segs))
    }

    /// Records the hash of a synced file (after server download or successful upload).
    pub fn on_file_synced(
        &self,
        root_key: &str,
        remote_id: &str,
        local_path: &Path,
        etag: Option<&str>,
    ) -> Result<(), OfficeError> {
        let root = self
            .root(root_key)
            .ok_or_else(|| OfficeError::UnknownRoot(root_key.to_owned()))?;
        Self::record_synced_file(&root, remote_id, local_path, etag)
    }

    /// Records the synced hash directly against `root`.
    pub fn record_synced_file(
        root: &RootConfig,
        remote_id: &str,
        local_path: &Path,
        etag: Option<&str>,
    ) -> Result<(), OfficeError> {
        let meta = std::fs::metadata(local_path)?;
        let digest = compute_file_hash(&root.hash_algorithm, local_path)?;
        let record = SyncedFileHash {
            hash_b64: base64::engine::general_purpose::STANDARD.encode(&digest),
            algorithm: root.hash_algorithm.as_str().to_owned(),
            size: meta.len(),
            mtime_ns: mtime_ns(&meta),
            etag: etag.map(str::to_owned),
        };
        let mut map = load_hash_map(&root.data_dir);
        map.insert(remote_id.to_owned(), record);
        save_hash_map(&root.data_dir, &map)
    }

    pub fn on_file_deleted(&self, root_key: &str, remote_id: &str) -> Result<(), OfficeError> {
        let Some(root) = self.root(root_key) else {
            return Ok(());
        };
        let mut map = load_hash_map(&root.data_dir);
        if map.remove(remote_id).is_some() {
            save_hash_map(&root.data_dir, &map)?;
        }
        Ok(())
    }

    fn lookup_row_for_path(&self, local_path: &Path) -> Result<Option<(RemoteRow, String)>, OfficeError> {
        let Some((root, rel_segments)) = self.match_root(local_path) else {
            return Ok(None);
        };
        if rel_segments.is_empty() {
            return Ok(None);
        }
        let Some(last) = rel_segments.last() else {
            return Ok(None);
        };
        if is_office_temp_file(last) {
            return Ok(None);
        }
        let db_path = root.data_dir.join("state.db");
        if !db_path.is_file() {
            return Ok(None);
        }
        let store = Store::open(&db_path)?;
        let Some(drive_id) = resolve_drive_id(&store)? else {
            return Ok(None);
        };
        let Some(mut current_id) = store.remote_root(drive_id)? else {
            return Ok(None);
        };
        let mut found: Option<RemoteRow> = None;
        for segment in &rel_segments {
            match store.remote_child(drive_id, &current_id, segment)? {
                Some(child) if !child.deleted && !child.package => {
                    current_id = child.id.clone();
                    found = Some(child);
                }
                _ => return Ok(None),
            }
        }
        let Some(row) = found else {
            return Ok(None);
        };
        if row.is_folder || row.deleted || row.package {
            return Ok(None);
        }
        Ok(Some((row, rel_segments.join("/"))))
    }

    fn lookup_row_for_remote_id(
        &self,
        root: &RootConfig,
        remote_id: &str,
    ) -> Result<Option<(RemoteRow, String)>, OfficeError> {
        let db_path = root.data_dir.join("state.db");
        if !db_path.is_file() {
            return Ok(None);
        }
        let store = Store::open(&db_path)?;
        let Some(drive_id) = resolve_drive_id(&store)? else {
            return Ok(None);
        };
        let Some(row) = store.remote_get(drive_id, remote_id)? else {
            return Ok(None);
        };
        if row.is_folder || row.deleted || row.package || is_office_temp_file(&row.name) {
            return Ok(None);
        }
        let rel_path = store.path_of(drive_id, remote_id)?.unwrap_or_else(|| row.name.clone());
        Ok(Some((row, rel_path)))
    }

    /// Resolves the cloud URI target for `local_path` purely from local SQLite + root config
    /// without failing when `items.remote_hash` (`quickXorHash`) is `NULL` (e.g. Personal OneDrive
    /// before async hash indexing). Strictly zero network I/O.
    pub fn open_target_for_path(&self, local_path: &Path) -> Result<Option<OfficeOpenTarget>, OfficeError> {
        let Some((root, _)) = self.match_root(local_path) else {
            return Ok(None);
        };
        let Some((row, rel_path)) = self.lookup_row_for_path(local_path)? else {
            return Ok(None);
        };
        let Some(remote_uri) = build_remote_uri(&root, &row, &rel_path) else {
            return Ok(None);
        };
        let read_only = row.read_only || row.perms.is_read_only(false);
        let quick_xor_hash_b64 = row.hash.filter(|h| !h.is_empty());
        Ok(Some(OfficeOpenTarget {
            name: row.name,
            remote_uri,
            file_size: row.size,
            quick_xor_hash_b64,
            read_only,
        }))
    }

    /// Resolves the cloud URI target by `remote_id` purely from local SQLite + root config.
    /// Strictly zero network I/O.
    pub fn open_target_for_remote_id(
        &self,
        root: &RootConfig,
        remote_id: &str,
    ) -> Result<Option<OfficeOpenTarget>, OfficeError> {
        let Some((row, rel_path)) = self.lookup_row_for_remote_id(root, remote_id)? else {
            return Ok(None);
        };
        let Some(remote_uri) = build_remote_uri(root, &row, &rel_path) else {
            return Ok(None);
        };
        let read_only = row.read_only || row.perms.is_read_only(false);
        let quick_xor_hash_b64 = row.hash.filter(|h| !h.is_empty());
        Ok(Some(OfficeOpenTarget {
            name: row.name,
            remote_uri,
            file_size: row.size,
            quick_xor_hash_b64,
            read_only,
        }))
    }

    /// Resolves Office properties for `local_path` purely from local SQLite + sidecar hash store.
    /// Strictly zero network I/O.
    pub fn props_for_path(&self, local_path: &Path) -> Result<Option<OfficeFileProps>, OfficeError> {
        let Some((root, rel_segments)) = self.match_root(local_path) else {
            return Ok(None);
        };
        if rel_segments.is_empty() {
            return Ok(None);
        }
        self.props_for_relative_path(&root, &rel_segments, Some(local_path))
    }

    /// Resolves Office properties for a remote URI (`https://...`) offline.
    pub fn props_for_uri(&self, uri: &str) -> Result<Option<OfficeFileProps>, OfficeError> {
        let Some((root, rel_segments)) = self.match_uri(uri) else {
            return Ok(None);
        };
        let mut local_path = root.mount_point.clone();
        for seg in &rel_segments {
            local_path.push(seg);
        }
        self.props_for_relative_path(&root, &rel_segments, Some(&local_path))
    }

    /// Resolves Office properties by `remote_id` purely from local SQLite + sidecar hash store.
    /// Strictly zero network I/O.
    pub fn props_for_item(
        &self,
        root_key: &str,
        remote_id: &str,
        local_path: Option<&Path>,
    ) -> Result<Option<OfficeFileProps>, OfficeError> {
        let Some(root) = self.root(root_key) else {
            return Ok(None);
        };
        self.props_for_remote_id(&root, remote_id, local_path)
    }

    /// Direct offline lookup from `root` and relative path segments.
    pub fn props_for_relative_path(
        &self,
        root: &RootConfig,
        rel_segments: &[String],
        local_path: Option<&Path>,
    ) -> Result<Option<OfficeFileProps>, OfficeError> {
        if rel_segments.is_empty() {
            return Ok(None);
        }
        let Some(last) = rel_segments.last() else {
            return Ok(None);
        };
        if is_office_temp_file(last) {
            return Ok(None);
        }
        let db_path = root.data_dir.join("state.db");
        if !db_path.is_file() {
            return Ok(None);
        }
        let store = Store::open(&db_path)?;
        let Some(drive_id) = resolve_drive_id(&store)? else {
            return Ok(None);
        };
        let Some(mut current_id) = store.remote_root(drive_id)? else {
            return Ok(None);
        };
        let mut found: Option<RemoteRow> = None;
        for segment in rel_segments {
            match store.remote_child(drive_id, &current_id, segment)? {
                Some(child) if !child.deleted && !child.package => {
                    current_id = child.id.clone();
                    found = Some(child);
                }
                _ => return Ok(None),
            }
        }
        let Some(row) = found else {
            return Ok(None);
        };
        let rel_path = rel_segments.join("/");
        self.assemble_props(root, &row, &rel_path, local_path)
    }

    /// Direct offline lookup from `root` and `remote_id`.
    pub fn props_for_remote_id(
        &self,
        root: &RootConfig,
        remote_id: &str,
        local_path: Option<&Path>,
    ) -> Result<Option<OfficeFileProps>, OfficeError> {
        let db_path = root.data_dir.join("state.db");
        if !db_path.is_file() {
            return Ok(None);
        }
        let store = Store::open(&db_path)?;
        let Some(drive_id) = resolve_drive_id(&store)? else {
            return Ok(None);
        };
        let Some(row) = store.remote_get(drive_id, remote_id)? else {
            return Ok(None);
        };
        if row.deleted || row.is_folder || row.package || is_office_temp_file(&row.name) {
            return Ok(None);
        }
        let rel_path = store.path_of(drive_id, remote_id)?.unwrap_or_else(|| row.name.clone());
        self.assemble_props(root, &row, &rel_path, local_path)
    }

    fn assemble_props(
        &self,
        root: &RootConfig,
        row: &RemoteRow,
        rel_path: &str,
        local_path: Option<&Path>,
    ) -> Result<Option<OfficeFileProps>, OfficeError> {
        if row.is_folder || row.deleted || row.package {
            return Ok(None);
        }
        let Some(remote_uri) = build_remote_uri(root, row, rel_path) else {
            return Ok(None);
        };
        let (hash, hash_algorithm) = match resolve_synced_hash(root, row, local_path) {
            Some(pair) => pair,
            None => return Ok(None),
        };
        let file_identifier = extract_file_identifier(row);
        let etag_version = extract_etag_version(row.etag.as_deref());
        let read_only = row.read_only || row.perms.is_read_only(false);
        let supports_coauth = !read_only && is_coauth_supported_filename(&row.name);
        let session_id = self.next_session_id();
        let (local_path_str, file_size, last_write_filetime) = match local_path {
            Some(p) => {
                let meta = std::fs::metadata(p).ok();
                let size = meta.as_ref().map_or(row.size, std::fs::Metadata::len);
                let ft = meta
                    .as_ref()
                    .map(filetime_from_meta)
                    .filter(|&v| v > 0)
                    .unwrap_or(0);
                let cleaned = p
                    .to_string_lossy()
                    .strip_prefix(r"\\?\")
                    .map_or_else(|| p.to_string_lossy().into_owned(), str::to_owned);
                (cleaned, size, ft)
            }
            None => (String::new(), row.size, 0),
        };
        let cid = root
            .cid
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| deterministic_uuid(&format!("cid:{}", root.wopi_user_id)));
        let props = OfficeFileProps {
            remote_uri,
            file_identifier,
            wopi_user_id: root.wopi_user_id.clone(),
            wopi_service_id: root.wopi_service_id.clone(),
            hash,
            hash_algorithm,
            supports_coauth,
            sync_client_id: self.sync_client_id.clone(),
            session_id,
            local_path: local_path_str,
            file_size,
            last_write_filetime,
            library_type: root.library_type.clone(),
            etag_version,
            cid,
            read_only,
        };
        Ok(props.is_ready_for_windows().then_some(props))
    }

    fn next_session_id(&self) -> String {
        let seq = self.session_counter.fetch_add(1, Ordering::Relaxed);
        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        format!("bd-{}-{seq:x}-{now:x}", std::process::id())
    }
}

/// Resolves the last-synced content hash to hand back to Office.
///
/// Priority:
/// 1. For `QuickXorHash` (the native OneDrive algorithm confirmed via Windows probe):
///    decode `row.hash` (Graph's `file.hashes.quickXorHash`) directly from SQLite!
///    This is always the authoritative last-synced server hash and works even for
///    cloud-only placeholders before hydration.
/// 2. Recorded synced hash from `office-hashes.json` matching the configured algorithm
///    and current `etag`.
/// 3. For non-QuickXor algorithms, if `local_path` exists and its QuickXorHash matches
///    `row.hash` (unmodified relative to server), compute and cache the digest.
///
/// If the file on disk was locally modified and we do not have the synced hash,
/// returns `None` so Office safely opens the file locally.
fn resolve_synced_hash(root: &RootConfig, row: &RemoteRow, local_path: Option<&Path>) -> Option<(Vec<u8>, String)> {
    let wanted_alg = root.hash_algorithm.as_str();
    if wanted_alg.is_empty() {
        return None;
    }
    if root.hash_algorithm == HashAlgorithm::QuickXorHash {
        if let Some(b64) = row.hash.as_deref() {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                if !bytes.is_empty() {
                    return Some((bytes, wanted_alg.to_owned()));
                }
            }
        }
    }
    let map = load_hash_map(&root.data_dir);
    if let Some(rec) = map.get(&row.id) {
        let alg_matches = rec.algorithm.eq_ignore_ascii_case(wanted_alg);
        let etag_matches = match (&rec.etag, &row.etag) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        if alg_matches && etag_matches {
            if let Some(bytes) = rec.decode_bytes() {
                if !bytes.is_empty() {
                    return Some((bytes, wanted_alg.to_owned()));
                }
            }
        }
    }
    if let Some(path) = local_path {
        if path.is_file() && cohabit_matches_remote(path, row.hash.as_deref()) {
            if let Ok(bytes) = compute_file_hash(&root.hash_algorithm, path) {
                let _ = OfficeCore::record_synced_file(root, &row.id, path, row.etag.as_deref());
                return Some((bytes, wanted_alg.to_owned()));
            }
        }
    }
    None
}

fn resolve_drive_id(store: &Store) -> Result<Option<i64>, OfficeError> {
    Ok(store.list_drives()?.first().map(|d| d.drive_id))
}

fn strip_mount_prefix(mount_point: &Path, candidate: &Path) -> Option<(usize, Vec<String>)> {
    let mp = normalized_components(mount_point);
    let cand = normalized_components(candidate);
    if mp.is_empty() || cand.len() <= mp.len() {
        return None;
    }
    let case_insensitive = cfg!(any(target_os = "windows", target_os = "macos"));
    for (a, b) in mp.iter().zip(cand.iter()) {
        let eq = if case_insensitive {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        };
        if !eq {
            return None;
        }
    }
    Some((mp.len(), cand[mp.len()..].to_vec()))
}

fn normalized_components(path: &Path) -> Vec<String> {
    // Strip Windows extended-length prefixes (`\\?\C:\...` → `C:\...`) so paths
    // passed by Office COM callers match the registered `MountPoint`.
    let raw = path.to_string_lossy();
    let stripped: PathBuf = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    };
    stripped
        .components()
        .filter_map(|c| match c {
            Component::Prefix(p) => Some(p.as_os_str().to_string_lossy().into_owned()),
            Component::RootDir => Some("/".to_owned()),
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            Component::CurDir | Component::ParentDir => None,
        })
        .collect()
}

fn mtime_ns(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos().min(i64::MAX as u128) as i64)
}

/// Converts `Metadata` last-write time to a Windows `FILETIME` (100-ns ticks since 1601-01-01 UTC).
fn filetime_from_meta(meta: &std::fs::Metadata) -> u64 {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        meta.last_write_time()
    }
    #[cfg(not(windows))]
    {
        const EPOCH_DIFF_SECS: u64 = 11_644_473_600;
        meta.modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| {
                (d.as_secs().saturating_add(EPOCH_DIFF_SECS))
                    .saturating_mul(10_000_000)
                    .saturating_add(u64::from(d.subsec_nanos() / 100))
            })
    }
}

fn load_hash_map(data_dir: &Path) -> HashMap<String, SyncedFileHash> {
    let path = data_dir.join(OFFICE_HASHES_FILE);
    std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_hash_map(data_dir: &Path, map: &HashMap<String, SyncedFileHash>) -> Result<(), OfficeError> {
    let path = data_dir.join(OFFICE_HASHES_FILE);
    let bytes = serde_json::to_vec(map)?;
    crate::write_atomic_file(&path, &bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bd_model::{RemoteChange, RemoteItem};

    fn setup_store(dir: &Path, content: &[u8]) -> (PathBuf, RootConfig) {
        let mount = dir.join("mount");
        std::fs::create_dir_all(mount.join("Bureau").join("CONGES")).unwrap();
        let local_file = mount.join("Bureau").join("CONGES").join("Congés.xlsx");
        std::fs::write(&local_file, content).unwrap();
        let qxor = bd_hash::hash_bytes(content);

        let mut store = Store::open(&dir.join("state.db")).unwrap();
        let acc = store
            .upsert_account(AccountKind::Business, Some("tenant-1"), "alice@contoso.com")
            .unwrap();
        let drive = store.upsert_drive(acc, "b!drive1").unwrap();
        store
            .apply_delta_page(
                drive,
                &[
                    RemoteChange::Upsert(RemoteItem {
                        id: "ROOT".into(),
                        parent_id: None,
                        name: "root".into(),
                        is_folder: true,
                        size: 0,
                        etag: None,
                        ctag: None,
                        quick_xor_hash: None,
                        modified: None,
                        package: false,
                        shared: false,
                        checked_out_by: None,
                    }),
                    RemoteChange::Upsert(RemoteItem {
                        id: "BUREAU".into(),
                        parent_id: Some("ROOT".into()),
                        name: "Bureau".into(),
                        is_folder: true,
                        size: 0,
                        etag: Some("e-bureau".into()),
                        ctag: None,
                        quick_xor_hash: None,
                        modified: None,
                        package: false,
                        shared: false,
                        checked_out_by: None,
                    }),
                    RemoteChange::Upsert(RemoteItem {
                        id: "CONGES".into(),
                        parent_id: Some("BUREAU".into()),
                        name: "CONGES".into(),
                        is_folder: true,
                        size: 0,
                        etag: Some("e-conges".into()),
                        ctag: None,
                        quick_xor_hash: None,
                        modified: None,
                        package: false,
                        shared: false,
                        checked_out_by: None,
                    }),
                    RemoteChange::Upsert(RemoteItem {
                        id: "FILE1".into(),
                        parent_id: Some("CONGES".into()),
                        name: "Congés.xlsx".into(),
                        is_folder: false,
                        size: content.len() as u64,
                        etag: Some("\"{C24F0B0E-5DCB-4EB6-8946-8F30F7604D5D},5\"".into()),
                        ctag: None,
                        quick_xor_hash: Some(qxor),
                        modified: Some("2026-12-08T08:00:00Z".into()),
                        package: false,
                        shared: false,
                        checked_out_by: None,
                    }),
                ],
                None,
                Some("delta-1"),
            )
            .unwrap();

        let root = RootConfig {
            root_key: "primary".into(),
            data_dir: dir.to_owned(),
            mount_point: mount,
            account_kind: AccountKind::Business,
            drive_remote_id: "b!drive1".into(),
            url_namespace: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents/".into()),
            web_url: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com".into()),
            library_type: "mysite".into(),
            cid: None,
            wopi_service_id: String::new(),
            wopi_user_id: "alice@contoso.com".into(),
            hash_algorithm: HashAlgorithm::QuickXorHash,
        };
        (local_file, root)
    }

    #[test]
    fn matches_probed_onedrive_business_wire_format() {
        let dir = tempfile::tempdir().unwrap();
        let content = b"hello office coauthoring";
        let (local_file, root) = setup_store(dir.path(), content);

        let core = OfficeCore::new();
        core.register_root(root);

        let props = core.props_for_path(&local_file).unwrap().expect("props expected");
        assert_eq!(
            props.remote_uri,
            "https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents/Bureau/CONGES/Congés.xlsx"
        );
        assert_eq!(props.file_identifier, "c24f0b0e5dcb4eb689468f30f7604d5d");
        assert_eq!(props.hash_algorithm, "QuickXorHash");
        assert_eq!(props.hash.len(), 20);
        assert_eq!(props.hash, compute_bytes_hash(&HashAlgorithm::QuickXorHash, content).unwrap());
        assert!(props.supports_coauth);
        assert!(props.is_ready_for_windows());

        // URI reverse lookup matches the same item.
        let by_uri = core.props_for_uri(&props.remote_uri).unwrap().expect("props by uri");
        assert_eq!(by_uri.file_identifier, props.file_identifier);
        assert_eq!(by_uri.hash, props.hash);

        // Local modification without syncing keeps returning the LAST SYNCED hash
        // from SQLite so Office detects the mismatch and opens locally.
        std::fs::write(&local_file, b"unsynced local edit").unwrap();
        let after_edit = core.props_for_path(&local_file).unwrap().expect("props after edit");
        assert_eq!(after_edit.hash, props.hash);
        assert!(!cohabit_matches_remote(
            &local_file,
            Some(&bd_hash::hash_bytes(content))
        ));
    }

    #[test]
    fn builds_root_config_from_data_dir_for_business_library_and_personal() {
        // SharePoint document library (teamsite) with percent-encoded space in webUrl.
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("state.db")).unwrap();
        let acc = store
            .upsert_account(AccountKind::Business, None, "alice@contoso.com")
            .unwrap();
        store.upsert_drive(acc, "b!libdrive").unwrap();
        let lib = crate::library::Library {
            drive_id: "b!libdrive".into(),
            list_id: "99999999-8888-7777-6666-555555555555".into(),
            title: "Team - Documents".into(),
            web_url: "https://contoso.sharepoint.com/sites/Team".into(),
            email: "alice@contoso.com".into(),
            account_profile: Some(1),
        };
        std::fs::write(dir.path().join(crate::library::FILE), serde_json::to_vec(&lib).unwrap()).unwrap();
        std::fs::write(
            dir.path().join(crate::ACCOUNT_FILE),
            serde_json::json!({
                "driveId": "b!libdrive",
                "driveType": "documentLibrary",
                "webUrl": "https://contoso.sharepoint.com/sites/Team/Documents%20partages",
            })
            .to_string(),
        )
        .unwrap();

        let cfg = RootConfig::from_data_dir(dir.path(), dir.path().join("mount")).unwrap();
        assert_eq!(cfg.library_type, "teamsite");
        assert_eq!(
            cfg.url_namespace.as_deref(),
            Some("https://contoso.sharepoint.com/sites/Team/Documents partages/")
        );
        assert_eq!(cfg.web_url.as_deref(), Some("https://contoso.sharepoint.com/sites/Team"));

        // Personal OneDrive (legacy without ODSP webUrl -> falls back to d.docs.live.net)
        let pdir = tempfile::tempdir().unwrap();
        let pstore = Store::open(&pdir.path().join("state.db")).unwrap();
        let pacc = pstore
            .upsert_account(AccountKind::Personal, None, "bob@outlook.com")
            .unwrap();
        pstore.upsert_drive(pacc, "8F3A12B4C5D6E7F8").unwrap();
        std::fs::write(
            pdir.path().join(crate::ACCOUNT_FILE),
            serde_json::json!({
                "driveId": "8F3A12B4C5D6E7F8",
                "driveType": "personal",
            })
            .to_string(),
        )
        .unwrap();
        let pcfg = RootConfig::from_data_dir(pdir.path(), pdir.path().join("mount")).unwrap();
        assert_eq!(pcfg.library_type, "personal");
        assert_eq!(pcfg.cid.as_deref(), Some("8f3a12b4c5d6e7f8"));
        assert_eq!(
            pcfg.url_namespace.as_deref(),
            Some("https://d.docs.live.net/8f3a12b4c5d6e7f8/")
        );

        // Personal OneDrive (modern ODSP-migrated with my.microsoftpersonalcontent.com webUrl)
        let mdir = tempfile::tempdir().unwrap();
        let mstore = Store::open(&mdir.path().join("state.db")).unwrap();
        let macc = mstore
            .upsert_account(AccountKind::Personal, None, "alex@example.com")
            .unwrap();
        mstore.upsert_drive(macc, "0123456789ABCDEF").unwrap();
        std::fs::write(
            mdir.path().join(crate::ACCOUNT_FILE),
            serde_json::json!({
                "driveId": "0123456789ABCDEF",
                "driveType": "personal",
                "webUrl": "https://my.microsoftpersonalcontent.com/personal/0123456789abcdef/Documents",
            })
            .to_string(),
        )
        .unwrap();
        let mcfg = RootConfig::from_data_dir(mdir.path(), mdir.path().join("mount")).unwrap();
        assert_eq!(mcfg.library_type, "personal");
        assert_eq!(mcfg.cid.as_deref(), Some("0123456789abcdef"));
        assert_eq!(
            mcfg.url_namespace.as_deref(),
            Some("https://my.microsoftpersonalcontent.com/personal/0123456789abcdef/Documents/")
        );
        assert_eq!(
            mcfg.web_url.as_deref(),
            Some("https://my.microsoftpersonalcontent.com/personal/0123456789abcdef")
        );

        // Personal OneDrive without account.json (upgraded install) reads drives.remote_id
        // directly from SQLite and zero-pads short hex CIDs to 16 chars.
        let udir = tempfile::tempdir().unwrap();
        let ustore = Store::open(&udir.path().join("state.db")).unwrap();
        let uacc = ustore
            .upsert_account(AccountKind::Personal, None, "legacy@outlook.com")
            .unwrap();
        ustore.upsert_drive(uacc, "1234567890abcde").unwrap();
        let ucfg = RootConfig::from_data_dir(udir.path(), udir.path().join("mount")).unwrap();
        assert_eq!(ucfg.cid.as_deref(), Some("01234567890abcde"));
        assert_eq!(
            ucfg.url_namespace.as_deref(),
            Some("https://d.docs.live.net/01234567890abcde/")
        );
    }

    #[test]
    fn skips_temp_files_and_cohabits_with_office_uploads() {
        assert!(is_office_temp_file("~$Report.docx"));
        assert!(is_office_temp_file("~WRL0001.tmp"));
        assert!(!is_coauth_supported_filename("~$Report.docx"));
        assert!(is_coauth_supported_filename("Budget.XLSX"));
        assert!(!is_coauth_supported_filename("notes.txt"));

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.docx");
        std::fs::write(&file, b"uploaded by office directly").unwrap();
        let qxor = bd_hash::hash_bytes(b"uploaded by office directly");
        assert!(cohabit_matches_remote(&file, Some(&qxor)));
        assert!(!cohabit_matches_remote(&file, Some("wrong-hash")));
    }

    #[test]
    fn builds_office_open_uris_without_double_encoding() {
        assert_eq!(office_uri_scheme("Report.DOCX"), Some("ms-word"));
        assert_eq!(office_uri_scheme("Budget.xlsx"), Some("ms-excel"));
        assert_eq!(office_uri_scheme("Deck.pptx"), Some("ms-powerpoint"));
        assert_eq!(office_uri_scheme("~$Deck.pptx"), None);
        assert_eq!(office_uri_scheme("readme.pdf"), None);

        assert_eq!(
            build_office_open_uri(
                "https://contoso.sharepoint.com/sites/Team/Documents partages/Multiscan 2.0.pptx",
                "Multiscan 2.0.pptx",
            )
            .as_deref(),
            Some("ms-powerpoint:ofe|u|https://contoso.sharepoint.com/sites/Team/Documents%20partages/Multiscan%202.0.pptx"),
        );
        // Already percent-encoded `%20` must not be double-encoded into `%2520`.
        assert_eq!(
            build_office_open_uri(
                "https://contoso.sharepoint.com/sites/Team/Documents%20partages/Congés.xlsx",
                "Congés.xlsx",
            )
            .as_deref(),
            Some("ms-excel:ofe|u|https://contoso.sharepoint.com/sites/Team/Documents%20partages/Cong%C3%A9s.xlsx"),
        );
        assert_eq!(build_office_open_uri("http://insecure/a.docx", "a.docx"), None);
        assert_eq!(
            build_office_view_uri(
                "https://contoso.sharepoint.com/sites/Team/Documents%20partages/Policy Guide.docx",
                "Policy Guide.docx",
            )
            .as_deref(),
            Some("ms-word:ofv|u|https://contoso.sharepoint.com/sites/Team/Documents%20partages/Policy%20Guide.docx"),
        );
    }

    #[test]
    fn encodes_file_guid_and_etag_version_matching_filecoauth() {
        let guid = file_guid_bytes("c24f0b0e5dcb4eb689468f30f7604d5d");
        assert_eq!(
            guid,
            [
                0x0E, 0x0B, 0x4F, 0xC2, 0xCB, 0x5D, 0xB6, 0x4E, 0x89, 0x46, 0x8F, 0x30, 0xF7, 0x60, 0x4D, 0x5D,
            ]
        );
        assert_eq!(
            extract_etag_version(Some("\"{C24F0B0E-5DCB-4EB6-8946-8F30F7604D5D},10\"")),
            10
        );
        assert_eq!(extract_etag_version(None), 1);

        // JWT `oid` extraction for Business CID (zero network / zero OneDrive dependency).
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"oid":"88203CE3-4A08-4099-8D14-79D9FF58D50C","upn":"alice@contoso.com"}"#);
        let fake_jwt = format!("eyJhbGciOiJSUzI1NiJ9.{payload}.sig");
        assert_eq!(
            extract_jwt_oid(&fake_jwt).as_deref(),
            Some("88203ce3-4a08-4099-8d14-79d9ff58d50c")
        );
    }

    fn setup_macos_office_fixture(
        dir: &Path,
        account_kind: AccountKind,
        account_json: serde_json::Value,
        filename: &str,
        local_bytes: Option<&[u8]>,
        remote_bytes: Option<&[u8]>,
        read_only: bool,
    ) -> (PathBuf, PathBuf) {
        let mount = dir.join("CloudStorage").join("BetterDrive");
        let sub = mount.join("Documents").join("Équipe");
        std::fs::create_dir_all(&sub).unwrap();
        let file_path = sub.join(filename);
        if let Some(bytes) = local_bytes {
            std::fs::write(&file_path, bytes).unwrap();
        }
        std::fs::write(dir.join(crate::ACCOUNT_FILE), account_json.to_string()).unwrap();

        let drive_remote_id = account_json["driveId"].as_str().unwrap_or("b!drive-mac");
        let email = account_json["email"].as_str().unwrap_or("alice@contoso.com");

        let mut store = Store::open(&dir.join("state.db")).unwrap();
        let acc = store
            .upsert_account(
                account_kind,
                (account_kind == AccountKind::Business).then_some("tenant-1"),
                email,
            )
            .unwrap();
        let drive = store.upsert_drive(acc, drive_remote_id).unwrap();
        let mut changes = vec![
            RemoteChange::Upsert(RemoteItem {
                id: "ROOT".into(),
                parent_id: None,
                name: "root".into(),
                is_folder: true,
                size: 0,
                etag: None,
                ctag: None,
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: None,
            }),
            RemoteChange::Upsert(RemoteItem {
                id: "DOCS".into(),
                parent_id: Some("ROOT".into()),
                name: "Documents".into(),
                is_folder: true,
                size: 0,
                etag: None,
                ctag: None,
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: None,
            }),
            RemoteChange::Upsert(RemoteItem {
                id: "EQUIPE".into(),
                parent_id: Some("DOCS".into()),
                name: "Équipe".into(),
                is_folder: true,
                size: 0,
                etag: None,
                ctag: None,
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: None,
            }),
        ];
        if let Some(remote) = remote_bytes {
            changes.push(RemoteChange::Upsert(RemoteItem {
                id: "ITEM-OFFICE-1".into(),
                parent_id: Some("EQUIPE".into()),
                name: filename.into(),
                is_folder: false,
                size: remote.len() as u64,
                etag: Some("\"{C24F0B0E-5DCB-4EB6-8946-8F30F7604D5D},2\"".into()),
                ctag: None,
                quick_xor_hash: (!remote.is_empty()).then(|| bd_hash::hash_bytes(remote)),
                modified: Some("2026-12-08T14:00:00Z".into()),
                package: false,
                shared: false,
                checked_out_by: None,
            }));
        }
        store.apply_delta_page(drive, &changes, None, Some("delta-1")).unwrap();
        if read_only && remote_bytes.is_some() {
            store.remote_set_read_only(drive, "ITEM-OFFICE-1", true).unwrap();
        }
        (mount, file_path)
    }

    #[test]
    fn resolves_macos_office_uris_by_item_id_and_path_for_business_and_personal() {
        // Business / SharePoint library with spaces & Unicode, resolved by item ID and by path.
        let dir = tempfile::tempdir().unwrap();
        let (mount, file) = setup_macos_office_fixture(
            dir.path(),
            AccountKind::Business,
            serde_json::json!({
                "driveId": "b!drive-sp",
                "email": "alice@contoso.com",
                "driveType": "business",
                "webUrl": "https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents"
            }),
            "Rapport Q4.docx",
            Some(b"synced-ooxml-bytes"),
            Some(b"synced-ooxml-bytes"),
            false,
        );

        let expected = OfficeOpenDecision::OpenCloudUri(
            "ms-word:ofe|u|https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents/Documents/%C3%89quipe/Rapport%20Q4.docx"
                .into(),
        );
        assert_eq!(
            resolve_office_open_uri_for_item(dir.path(), &mount, Some("ITEM-OFFICE-1"), Some(&file), false, false),
            expected
        );
        assert_eq!(
            resolve_office_open_uri_for_item(dir.path(), &mount, None, Some(&file), false, false),
            expected
        );
        // Cloud-only (no local path) resolves cleanly by item ID.
        assert_eq!(
            resolve_office_open_uri_for_item(dir.path(), &mount, Some("ITEM-OFFICE-1"), None, true, false),
            expected
        );

        // Personal OneDrive (ODSP-migrated) resolved by item ID.
        let pdir = tempfile::tempdir().unwrap();
        let (pmount, pfile) = setup_macos_office_fixture(
            pdir.path(),
            AccountKind::Personal,
            serde_json::json!({
                "driveId": "0123456789ABCDEF",
                "email": "alex@outlook.com",
                "driveType": "personal",
                "webUrl": "https://my.microsoftpersonalcontent.com/personal/0123456789abcdef/Documents"
            }),
            "Budget 2026.xlsx",
            Some(b"xlsx-data"),
            Some(b"xlsx-data"),
            false,
        );
        assert_eq!(
            resolve_office_open_uri_for_item(pdir.path(), &pmount, Some("ITEM-OFFICE-1"), Some(&pfile), false, false),
            OfficeOpenDecision::OpenCloudUri(
                "ms-excel:ofe|u|https://my.microsoftpersonalcontent.com/personal/0123456789abcdef/Documents/Documents/%C3%89quipe/Budget%202026.xlsx"
                    .into()
            )
        );

        // Read-only item produces `ofv` (open for view) URI.
        let rdir = tempfile::tempdir().unwrap();
        let (rmount, rfile) = setup_macos_office_fixture(
            rdir.path(),
            AccountKind::Business,
            serde_json::json!({
                "driveId": "b!drive-ro",
                "email": "alice@contoso.com",
                "driveType": "business",
                "webUrl": "https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents"
            }),
            "Roadmap.pptx",
            Some(b"pptx-data"),
            Some(b"pptx-data"),
            true,
        );
        assert_eq!(
            resolve_office_open_uri_for_item(rdir.path(), &rmount, Some("ITEM-OFFICE-1"), Some(&rfile), false, false),
            OfficeOpenDecision::OpenCloudUri(
                "ms-powerpoint:ofv|u|https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents/Documents/%C3%89quipe/Roadmap.pptx"
                    .into()
            )
        );
    }

    #[test]
    fn protects_dirty_local_edits_and_zero_byte_files_on_macos() {
        let dir = tempfile::tempdir().unwrap();
        let (mount, file) = setup_macos_office_fixture(
            dir.path(),
            AccountKind::Business,
            serde_json::json!({
                "driveId": "b!drive-sp",
                "email": "alice@contoso.com",
                "driveType": "business",
                "webUrl": "https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents"
            }),
            "Proposal.docx",
            Some(b"unsynced local modification"),
            Some(b"original server content"),
            false,
        );

        // Locally modified (dirty) file must NEVER open stale cloud URI.
        assert_eq!(
            resolve_office_open_uri_for_item(dir.path(), &mount, Some("ITEM-OFFICE-1"), Some(&file), false, false),
            OfficeOpenDecision::OpenLocal("unsynced_local_edits")
        );

        // Even if UrlNamespace is NOT cached yet, dirty local file is still caught before
        // missing_url_namespace so callers never fall back to web_url and lose edits.
        std::fs::write(
            dir.path().join(crate::ACCOUNT_FILE),
            serde_json::json!({
                "driveId": "b!drive-sp",
                "email": "alice@contoso.com",
                "driveType": "business"
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(
            resolve_office_open_uri_for_item(dir.path(), &mount, Some("ITEM-OFFICE-1"), Some(&file), false, false),
            OfficeOpenDecision::OpenLocal("unsynced_local_edits")
        );

        // Once local bytes match remote again, missing UrlNamespace is reported cleanly.
        std::fs::write(&file, b"original server content").unwrap();
        assert_eq!(
            resolve_office_open_uri_for_item(dir.path(), &mount, Some("ITEM-OFFICE-1"), Some(&file), false, false),
            OfficeOpenDecision::OpenLocal("missing_url_namespace")
        );

        // Brand-new 0-byte local file must open locally (not cloud URI).
        std::fs::write(&file, b"").unwrap();
        assert_eq!(
            resolve_office_open_uri_for_item(dir.path(), &mount, Some("ITEM-OFFICE-1"), Some(&file), false, false),
            OfficeOpenDecision::OpenLocal("zero_bytes_local")
        );

        // Dehydrated placeholder (cloud-only, 0 local bytes on disk) skips local checks,
        // and with UrlNamespace restored resolves directly to the cloud URI.
        std::fs::write(
            dir.path().join(crate::ACCOUNT_FILE),
            serde_json::json!({
                "driveId": "b!drive-sp",
                "email": "alice@contoso.com",
                "driveType": "business",
                "webUrl": "https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents"
            })
            .to_string(),
        )
        .unwrap();
        assert!(matches!(
            resolve_office_open_uri_for_item(dir.path(), &mount, Some("ITEM-OFFICE-1"), Some(&file), true, false),
            OfficeOpenDecision::OpenCloudUri(uri) if uri.starts_with("ms-word:ofe|u|https://")
        ));

        // 0-byte remote file must open locally even if dehydrated.
        let zdir = tempfile::tempdir().unwrap();
        let (zmount, zfile) = setup_macos_office_fixture(
            zdir.path(),
            AccountKind::Business,
            serde_json::json!({
                "driveId": "b!drive-z",
                "email": "alice@contoso.com",
                "driveType": "business",
                "webUrl": "https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents"
            }),
            "Empty.xlsx",
            None,
            Some(b""),
            false,
        );
        assert_eq!(
            resolve_office_open_uri_for_item(zdir.path(), &zmount, Some("ITEM-OFFICE-1"), Some(&zfile), true, false),
            OfficeOpenDecision::OpenLocal("zero_bytes_remote")
        );

        // Non-Office file and unknown item ID are rejected cleanly.
        let txt = file.with_file_name("notes.txt");
        std::fs::write(&txt, b"plain text").unwrap();
        assert_eq!(
            resolve_office_open_uri_for_item(dir.path(), &mount, Some("ITEM-OFFICE-1"), Some(&txt), false, false),
            OfficeOpenDecision::OpenLocal("not_office_ext")
        );
        assert_eq!(
            resolve_office_open_uri_for_item(dir.path(), &mount, Some("UNKNOWN-ID"), None, true, false),
            OfficeOpenDecision::OpenLocal("not_in_db")
        );
    }
}
