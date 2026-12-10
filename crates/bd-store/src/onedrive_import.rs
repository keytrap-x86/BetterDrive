//! Strictly read-only bulk importer from Microsoft OneDrive's local
//! `SyncEngineDatabase.db` into BetterDrive's `state.db`.
//!
//! For SharePoint document libraries and OneDrive for Business accounts, every
//! Microsoft Graph `driveItem.id` is a deterministic 34-character string:
//!
//! ```text
//! "01" + RFC4648_BASE32_UPPER_NOPAD(prefix4 || uuid_le(resourceID_guid))
//! ```
//!
//! where `prefix4` is the 4-byte drive prefix extracted from `GET /root`'s `id`,
//! and `uuid_le` is the 16-byte Windows mixed-endian GUID of the 32-hex
//! `resourceID` (stripping any `+<n>` scope suffix).
//!
//! Combined with `GET /root` and `GET /root/delta?token=latest` (2 HTTP calls
//! total), this populates hundreds of thousands of folders, files, QuickXorHash
//! digests, eTags, sizes, and timestamps locally in a few seconds with zero
//! Graph enumeration calls.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use bd_model::{extract_etag_guid, normalize_guid, ItemPermissions, RemoteItem};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};

use crate::{Result, Store, StoreError};

/// Base64-encoded 20-byte zero QuickXorHash for 0-byte empty files on OneDrive/SharePoint.
const EMPTY_QUICK_XOR_HASH: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAA=";

/// QuickXorHash algorithm tag in OneDrive's `od_ClientFile_Records`.
const OD_HASH_ALGO_QUICK_XOR: i64 = 5;

/// Number of item rows committed per SQLite immediate transaction during bulk import.
const BULK_COMMIT_BATCH: usize = 20_000;

/// RFC 4648 Base32 uppercase alphabet.
const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// Criteria used to select the matching scope in `od_ScopeInfo_Records`.
#[derive(Debug, Default, Clone)]
pub struct OneDriveDbMatch<'a> {
    pub folder: Option<&'a Path>,
    pub list_id: Option<&'a str>,
    pub web_url: Option<&'a str>,
}

/// Summary of a successful local import from `SyncEngineDatabase.db`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OneDriveDbImportReport {
    pub scope_id: String,
    pub folders: u64,
    pub files: u64,
    pub total: u64,
}

/// Metadata describing a single synced OneDrive or SharePoint scope recorded
/// inside Microsoft OneDrive's `od_ScopeInfo_Records` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneDriveDbScope {
    pub scope_id: String,
    pub site_id: Option<String>,
    pub web_id: Option<String>,
    pub list_id: Option<String>,
    pub web_url: Option<String>,
    pub last_known_folder_path: Option<String>,
    pub has_sync_token: bool,
    pub is_sharepoint_library: bool,
}

struct ScopeRow {
    scope_id: String,
    list_id: Option<String>,
    web_url: Option<String>,
    last_known_folder_path: Option<String>,
    has_sync_token: bool,
}

struct RawFolder {
    resource_id: String,
    parent_resource_id: String,
    etag: Option<String>,
    name: String,
    shared: bool,
}

/// Decodes 32 unpadded RFC 4648 uppercase Base32 characters into 20 bytes.
fn decode_base32_20(s: &str) -> Option<[u8; 20]> {
    let bytes = s.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let mut out = [0u8; 20];
    for (chunk_idx, chunk) in bytes.as_chunks::<8>().0.iter().enumerate() {
        let mut acc: u64 = 0;
        for &b in chunk {
            let val = match b {
                b'A'..=b'Z' => (b - b'A') as u64,
                b'a'..=b'z' => (b - b'a') as u64,
                b'2'..=b'7' => (b - b'2' + 26) as u64,
                _ => return None,
            };
            acc = (acc << 5) | val;
        }
        let base = chunk_idx * 5;
        out[base] = (acc >> 32) as u8;
        out[base + 1] = (acc >> 24) as u8;
        out[base + 2] = (acc >> 16) as u8;
        out[base + 3] = (acc >> 8) as u8;
        out[base + 4] = acc as u8;
    }
    Some(out)
}

/// Encodes 20 bytes as 32 unpadded RFC 4648 uppercase Base32 characters.
fn encode_base32_20(input: &[u8; 20]) -> String {
    let mut out = String::with_capacity(32);
    for chunk in input.as_chunks::<5>().0 {
        let acc = ((chunk[0] as u64) << 32)
            | ((chunk[1] as u64) << 24)
            | ((chunk[2] as u64) << 16)
            | ((chunk[3] as u64) << 8)
            | (chunk[4] as u64);
        for shift in (0..8).rev() {
            let idx = ((acc >> (shift * 5)) & 0x1F) as usize;
            out.push(BASE32_ALPHABET[idx] as char);
        }
    }
    out
}

/// Extracts the constant 4-byte SharePoint/OneDrive-for-Business drive prefix from
/// a 34-character `"01..."` Graph `driveItem.id`.
///
/// Returns `None` for Personal OneDrive IDs (`"ABCDEF123456!101"`) or any
/// unexpected ID format so callers fall back cleanly.
pub fn extract_spo_drive_prefix4(root_id: &str) -> Option<[u8; 4]> {
    if root_id.len() != 34 || !root_id.starts_with("01") {
        return None;
    }
    let decoded = decode_base32_20(&root_id[2..])?;
    Some([decoded[0], decoded[1], decoded[2], decoded[3]])
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses a 32-hex GUID string (optionally containing hyphens/braces or a `+<n>` suffix)
/// into its 16-byte Windows mixed-endian `GUID` representation (`bytes_le`).
fn resource_id_to_guid_le(resource_id: &str) -> Option<[u8; 16]> {
    let raw = resource_id.split('+').next()?;
    let norm = normalize_guid(raw)?;
    let hex = norm.as_bytes();
    let mut be = [0u8; 16];
    for i in 0..16 {
        let hi = hex_nibble(hex[i * 2])?;
        let lo = hex_nibble(hex[i * 2 + 1])?;
        be[i] = (hi << 4) | lo;
    }
    // Windows GUID layout: Data1 (u32 LE), Data2 (u16 LE), Data3 (u16 LE), Data4 (8 bytes BE).
    Some([
        be[3], be[2], be[1], be[0], be[5], be[4], be[7], be[6], be[8], be[9], be[10], be[11], be[12], be[13], be[14],
        be[15],
    ])
}

/// Computes the exact 34-character Microsoft Graph `driveItem.id` for an item in
/// OneDrive's `SyncEngineDatabase.db` given the drive's 4-byte prefix.
pub fn compute_spo_drive_item_id(prefix4: [u8; 4], resource_id: &str) -> Option<String> {
    let guid_le = resource_id_to_guid_le(resource_id)?;
    let mut buf = [0u8; 20];
    buf[..4].copy_from_slice(&prefix4);
    buf[4..].copy_from_slice(&guid_le);
    let mut id = String::with_capacity(34);
    id.push_str("01");
    id.push_str(&encode_base32_20(&buf));
    Some(id)
}

/// Formats a UTC Unix timestamp in seconds as ISO-8601 `"YYYY-MM-DDTHH:MM:SSZ"`.
/// Uses Howard Hinnant's civil-from-days algorithm (zero external dependencies).
pub fn unix_secs_to_rfc3339(secs: i64) -> Option<String> {
    if secs < 0 {
        return None;
    }
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let m = if mp < 10 { mp + 3 } else { mp - 9 }; // [1, 12]
    let year = y + i64::from(m <= 2);
    if !(1970..=9999).contains(&year) {
        return None;
    }
    Some(format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z"))
}

fn normalize_path_key(raw: &str) -> String {
    raw.trim().replace('\\', "/").trim_end_matches('/').to_ascii_lowercase()
}

fn normalize_url_key(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn leaf_name_ci(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches(['/', '\\']);
    let leaf = trimmed.rsplit(['/', '\\']).next()?.trim();
    (!leaf.is_empty()).then(|| leaf.to_lowercase())
}

fn normalize_optional_id(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(|s| normalize_guid(&s).unwrap_or(s))
}

fn infer_is_sharepoint_library(web_url: Option<&str>, last_known_folder_path: Option<&str>) -> bool {
    if let Some(url) = web_url.map(str::trim).filter(|u| !u.is_empty()) {
        let lower = url.to_ascii_lowercase();
        if lower.contains("-my.sharepoint.com/personal/")
            || lower.contains("/personal/")
            || lower.contains("onedrive.live.com")
        {
            return false;
        }
        if lower.contains(".sharepoint.com") {
            return true;
        }
    }
    last_known_folder_path
        .and_then(leaf_name_ci)
        .is_some_and(|leaf| !leaf.starts_with("onedrive"))
}

fn value_ref_has_nonempty_token(val: rusqlite::types::ValueRef<'_>) -> bool {
    match val {
        rusqlite::types::ValueRef::Null => false,
        rusqlite::types::ValueRef::Text(bytes) => {
            std::str::from_utf8(bytes).map_or(!bytes.is_empty(), |s| !s.trim().is_empty())
        }
        rusqlite::types::ValueRef::Blob(bytes) => !bytes.is_empty(),
        rusqlite::types::ValueRef::Integer(n) => n != 0,
        rusqlite::types::ValueRef::Real(f) => f != 0.0,
    }
}

/// Lists every scope recorded in Microsoft OneDrive's local `SyncEngineDatabase.db`
/// (`od_ScopeInfo_Records`), opening the database strictly read-only.
pub fn inspect_onedrive_db_scopes(od_db_path: &Path) -> Result<Vec<OneDriveDbScope>> {
    if !od_db_path.is_file() {
        return Ok(Vec::new());
    }
    let od_conn = Connection::open_with_flags(
        od_db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = od_conn.busy_timeout(Duration::from_secs(5));
    let _ = od_conn.pragma_update(None, "query_only", true);

    let mut stmt = od_conn.prepare(
        "SELECT scopeID, siteID, webID, listID, webURL, lastKnownFolderPath, syncTokenData
         FROM od_ScopeInfo_Records",
    )?;
    let rows = stmt.query_map([], |r| {
        let scope_id: String = r.get(0)?;
        let site_id = normalize_optional_id(r.get(1)?);
        let web_id = normalize_optional_id(r.get(2)?);
        let list_id = normalize_optional_id(r.get(3)?);
        let web_url: Option<String> = r
            .get::<_, Option<String>>(4)?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let last_known_folder_path: Option<String> = r
            .get::<_, Option<String>>(5)?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let has_sync_token = value_ref_has_nonempty_token(r.get_ref(6)?);
        let is_sharepoint_library = infer_is_sharepoint_library(web_url.as_deref(), last_known_folder_path.as_deref());
        Ok(OneDriveDbScope {
            scope_id,
            site_id,
            web_id,
            list_id,
            web_url,
            last_known_folder_path,
            has_sync_token,
            is_sharepoint_library,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(Into::into)
}

/// Finds the scope in `SyncEngineDatabase.db` matching `folder` by exact
/// `lastKnownFolderPath` first, or by unique folder leaf name when moved/renamed.
pub fn find_scope_for_folder(od_db_path: &Path, folder: &Path) -> Result<Option<OneDriveDbScope>> {
    let scopes = inspect_onedrive_db_scopes(od_db_path)?;
    if scopes.is_empty() {
        return Ok(None);
    }

    let wanted_path = normalize_path_key(&folder.to_string_lossy());
    if !wanted_path.is_empty() {
        let exact: Vec<&OneDriveDbScope> = scopes
            .iter()
            .filter(|s| {
                s.last_known_folder_path.as_deref().map(normalize_path_key).as_deref() == Some(wanted_path.as_str())
            })
            .collect();
        if let Some(preferred) = exact.iter().find(|s| s.has_sync_token).or_else(|| exact.first()) {
            return Ok(Some((*preferred).clone()));
        }
    }

    if let Some(wanted_leaf) = leaf_name_ci(&folder.to_string_lossy()) {
        let leaf_matches: Vec<&OneDriveDbScope> = scopes
            .iter()
            .filter(|s| {
                s.last_known_folder_path.as_deref().and_then(leaf_name_ci).as_deref() == Some(wanted_leaf.as_str())
            })
            .collect();
        if leaf_matches.len() == 1 {
            return Ok(Some(leaf_matches[0].clone()));
        }
        if leaf_matches.len() > 1 {
            let synced: Vec<&OneDriveDbScope> = leaf_matches.into_iter().filter(|s| s.has_sync_token).collect();
            if synced.len() == 1 {
                return Ok(Some(synced[0].clone()));
            }
        }
    }

    Ok(None)
}

fn select_matching_scope<'a>(scopes: &'a [ScopeRow], criteria: &OneDriveDbMatch<'_>) -> Option<&'a ScopeRow> {
    // 1. Exact SharePoint ListId GUID match (unambiguous across libraries on the same site).
    if let Some(wanted_list) = criteria.list_id.and_then(normalize_guid) {
        if let Some(found) = scopes
            .iter()
            .find(|s| s.list_id.as_deref().and_then(normalize_guid).as_deref() == Some(wanted_list.as_str()))
        {
            return found.has_sync_token.then_some(found);
        }
    }

    // 2. Exact local mount folder match (`lastKnownFolderPath`).
    if let Some(wanted_folder) = criteria.folder {
        let wanted = normalize_path_key(&wanted_folder.to_string_lossy());
        if !wanted.is_empty() {
            if let Some(found) = scopes.iter().find(|s| {
                s.last_known_folder_path.as_deref().map(normalize_path_key).as_deref() == Some(wanted.as_str())
            }) {
                return found.has_sync_token.then_some(found);
            }
        }
    }

    // 3. Fallback: unique webURL match (only when unambiguous across scopes).
    if let Some(wanted_url) = criteria.web_url.map(normalize_url_key).filter(|u| !u.is_empty()) {
        let matches: Vec<&ScopeRow> = scopes
            .iter()
            .filter(|s| s.web_url.as_deref().map(normalize_url_key).as_deref() == Some(wanted_url.as_str()))
            .collect();
        if matches.len() == 1 && matches[0].has_sync_token {
            return Some(matches[0]);
        }
    }

    None
}

fn extract_quick_xor_hash(
    server_algo: Option<i64>,
    server_digest: Option<&[u8]>,
    local_algo: Option<i64>,
    local_digest: Option<&[u8]>,
    size: u64,
) -> Option<String> {
    if server_algo == Some(OD_HASH_ALGO_QUICK_XOR) {
        if let Some(bytes) = server_digest.filter(|b| b.len() == 20) {
            return Some(base64::engine::general_purpose::STANDARD.encode(bytes));
        }
    }
    if local_algo == Some(OD_HASH_ALGO_QUICK_XOR) {
        if let Some(bytes) = local_digest.filter(|b| b.len() == 20) {
            return Some(base64::engine::general_purpose::STANDARD.encode(bytes));
        }
    }
    if size == 0 {
        Some(EMPTY_QUICK_XOR_HASH.to_owned())
    } else {
        None
    }
}

/// Strips a trailing `.url` extension (case-insensitive) from OneDrive's OneNote shortcut filename
/// so the imported package row matches Graph's notebook name.
fn strip_onenote_url_suffix(name: &str) -> &str {
    if name.len() > 4 && name[name.len() - 4..].eq_ignore_ascii_case(".url") {
        &name[..name.len() - 4]
    } else {
        name
    }
}

/// Optional cross-check against `od_GraphMetadata_Records.spoCompositeID`: finds the first
/// live file belonging to `valid_parents` (typically row #1–#300, <1 ms) and looks up its
/// `spoCompositeID` by PRIMARY KEY. When present, confirms its trailing 34-char Graph ID
/// equals our computed ID so we can never import a mismatched drive or wrong prefix.
fn verify_graph_metadata_prefix(
    od_conn: &Connection,
    prefix4: [u8; 4],
    valid_parents: &HashMap<String, String>,
) -> bool {
    let Ok(mut meta_stmt) = od_conn.prepare(
        "SELECT spoCompositeID FROM od_GraphMetadata_Records
         WHERE resourceID = ?1 AND spoCompositeID IS NOT NULL AND length(spoCompositeID) >= 35",
    ) else {
        // Older OneDrive versions may omit `od_GraphMetadata_Records`; skip check gracefully.
        return true;
    };
    let Ok(mut file_stmt) = od_conn.prepare(
        "SELECT resourceID, parentResourceID
         FROM od_ClientFile_Records
         WHERE COALESCE(serverDeleted, 0) = 0 AND COALESCE(locallyDeleted, 0) = 0",
    ) else {
        return true;
    };
    let Ok(mut rows) = file_stmt.query([]) else {
        return true;
    };
    let mut checked = 0usize;
    while let Ok(Some(row)) = rows.next() {
        let Some(parent_res) = row.get_ref(1).ok().and_then(|v| v.as_str().ok()) else {
            continue;
        };
        if !valid_parents.contains_key(parent_res) {
            continue;
        }
        let Some(res_id) = row.get_ref(0).ok().and_then(|v| v.as_str().ok()) else {
            continue;
        };
        checked += 1;
        if let Ok(Some(composite)) = meta_stmt.query_row([res_id], |r| r.get::<_, String>(0)).optional() {
            if let Some(graph_id) = composite.rsplit('_').next() {
                if graph_id.len() == 34 && graph_id.starts_with("01") {
                    return compute_spo_drive_item_id(prefix4, res_id).as_deref() == Some(graph_id);
                }
            }
        }
        if checked >= 8 {
            break;
        }
    }
    true
}

/// Restores BetterDrive's compact 1 MiB SQLite page cache after a bulk import.
fn restore_compact_cache(conn: &Connection) {
    let _ = conn.pragma_update(None, "cache_size", -1024_i64);
    let _ = conn.execute_batch("PRAGMA shrink_memory;");
}

const BULK_INSERT_ITEM_SQL: &str = "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder,
                        remote_size, remote_etag, remote_ctag, remote_hash,
                        remote_modified, package, shared, checked_out_by, unique_id,
                        perms, read_only, remote_drive_id, remote_item_id,
                        remote_deleted, dirty, change_seq, remote_epoch, children_loaded)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?9, ?10, ?11, NULL, ?12,
             ?13, ?14, NULL, NULL, 0, 1, ?15, ?16, 1)
     ON CONFLICT (drive_id, remote_id) DO UPDATE SET
        remote_parent_id = excluded.remote_parent_id,
        name             = excluded.name,
        is_folder        = excluded.is_folder,
        remote_size      = excluded.remote_size,
        remote_etag      = excluded.remote_etag,
        remote_hash      = excluded.remote_hash,
        remote_modified  = excluded.remote_modified,
        package          = excluded.package,
        shared           = excluded.shared,
        unique_id        = COALESCE(excluded.unique_id, unique_id),
        remote_deleted   = 0,
        dirty            = 1,
        change_seq       = excluded.change_seq,
        remote_epoch     = excluded.remote_epoch,
        children_loaded  = 1";

impl Store {
    /// Attempts a strictly read-only bulk import of one OneDrive Business or SharePoint
    /// scope from Microsoft OneDrive's local `SyncEngineDatabase.db` into `state.db`.
    ///
    /// Returns:
    /// - `Ok(Some(report))` when the scope matched, imported cleanly, and `delta_link` was committed.
    /// - `Ok(None)` when the drive format is unsupported (e.g. Personal OneDrive), the database is
    ///   absent/locked/unreadable, no synced scope matches `criteria`, or the optional metadata
    ///   cross-check disagrees — callers should transparently fall back to normal Graph bootstrap.
    /// - `Err(StoreError::Cancelled)` if `cancel` was signalled mid-import (leaving `delta_link`
    ///   unset so a subsequent sync retries cleanly).
    #[allow(clippy::too_many_arguments)]
    pub fn import_from_onedrive_db(
        &mut self,
        drive_id: i64,
        root: &RemoteItem,
        delta_link: &str,
        od_db_path: &Path,
        criteria: &OneDriveDbMatch<'_>,
        cancel: Option<&AtomicBool>,
        on_progress: impl FnMut(u64, u64),
    ) -> Result<Option<OneDriveDbImportReport>> {
        let started = Instant::now();
        let _ = self.conn.pragma_update(None, "cache_size", -32_768_i64);
        let res =
            self.import_from_onedrive_db_inner(drive_id, root, delta_link, od_db_path, criteria, cancel, on_progress);
        restore_compact_cache(&self.conn);
        if matches!(res, Ok(Some(_))) {
            self.checkpoint_wal();
        }
        let duration_ms = started.elapsed().as_millis() as u64;
        match &res {
            Ok(Some(rep)) => {
                tracing::info!(
                    target: "bd::store",
                    drive_id,
                    scope_id = %rep.scope_id,
                    folders = rep.folders,
                    files = rep.files,
                    total = rep.total,
                    duration_ms,
                    "imported items from OneDrive SyncEngineDatabase"
                );
            }
            Ok(None) => {
                tracing::debug!(
                    target: "bd::store",
                    drive_id,
                    duration_ms,
                    "OneDrive SyncEngineDatabase import skipped; falling back to Graph"
                );
            }
            Err(StoreError::Cancelled) => {
                tracing::debug!(
                    target: "bd::store",
                    drive_id,
                    duration_ms,
                    "OneDrive SyncEngineDatabase import cancelled"
                );
            }
            Err(err) => {
                tracing::warn!(
                    target: "bd::store",
                    drive_id,
                    duration_ms,
                    err = %err,
                    "OneDrive SyncEngineDatabase import failed"
                );
            }
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn import_from_onedrive_db_inner(
        &mut self,
        drive_id: i64,
        root: &RemoteItem,
        delta_link: &str,
        od_db_path: &Path,
        criteria: &OneDriveDbMatch<'_>,
        cancel: Option<&AtomicBool>,
        mut on_progress: impl FnMut(u64, u64),
    ) -> Result<Option<OneDriveDbImportReport>> {
        let is_cancelled = || cancel.is_some_and(|flag| flag.load(Ordering::Relaxed));
        if is_cancelled() {
            return Err(StoreError::Cancelled);
        }

        let Some(prefix4) = extract_spo_drive_prefix4(&root.id) else {
            tracing::debug!(
                target: "bd::store",
                drive_id,
                reason = "no_spo_prefix4",
                "skipping OneDrive DB import"
            );
            return Ok(None);
        };
        if !od_db_path.is_file() {
            tracing::debug!(
                target: "bd::store",
                drive_id,
                reason = "db_not_found",
                "skipping OneDrive DB import"
            );
            return Ok(None);
        }

        // Open OneDrive's SQLite database strictly read-only (safe even while OneDrive.exe
        // is actively writing in WAL mode). Any open/schema failure degrades to Ok(None).
        let od_conn = match Connection::open_with_flags(
            od_db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            Ok(c) => c,
            Err(err) => {
                tracing::warn!(
                    target: "bd::store",
                    drive_id,
                    reason = "open_failed",
                    err = %err,
                    "skipping OneDrive DB import"
                );
                return Ok(None);
            }
        };
        let _ = od_conn.busy_timeout(Duration::from_secs(5));
        let _ = od_conn.pragma_update(None, "query_only", true);
        let _ = od_conn.pragma_update(None, "cache_size", -8_192_i64);

        // 1. Load scopes and find the matching scope.
        let scopes: Vec<ScopeRow> = {
            let mut stmt = match od_conn.prepare(
                "SELECT scopeID, listID, webURL, lastKnownFolderPath, syncTokenData
                 FROM od_ScopeInfo_Records",
            ) {
                Ok(s) => s,
                Err(err) => {
                    tracing::warn!(
                        target: "bd::store",
                        drive_id,
                        reason = "scope_prepare_failed",
                        err = %err,
                        "skipping OneDrive DB import"
                    );
                    return Ok(None);
                }
            };
            let rows = match stmt.query_map([], |r| {
                Ok(ScopeRow {
                    scope_id: r.get(0)?,
                    list_id: r.get(1)?,
                    web_url: r.get(2)?,
                    last_known_folder_path: r.get(3)?,
                    has_sync_token: value_ref_has_nonempty_token(r.get_ref(4)?),
                })
            }) {
                Ok(r) => r,
                Err(err) => {
                    tracing::warn!(
                        target: "bd::store",
                        drive_id,
                        reason = "scope_query_failed",
                        err = %err,
                        "skipping OneDrive DB import"
                    );
                    return Ok(None);
                }
            };
            match rows.collect::<rusqlite::Result<Vec<_>>>() {
                Ok(c) => c,
                Err(err) => {
                    tracing::warn!(
                        target: "bd::store",
                        drive_id,
                        reason = "scope_collect_failed",
                        err = %err,
                        "skipping OneDrive DB import"
                    );
                    return Ok(None);
                }
            }
        };

        let Some(matched_scope) = select_matching_scope(&scopes, criteria) else {
            tracing::debug!(
                target: "bd::store",
                drive_id,
                reason = "no_matching_scope",
                scopes_checked = scopes.len(),
                "skipping OneDrive DB import"
            );
            return Ok(None);
        };
        let scope_id = matched_scope.scope_id.clone();

        // 2. Read all live folders belonging to this scope and topologically order them
        //    from `scope_id` so every folder has a verified live ancestor and parents precede children.
        let raw_folders: Vec<RawFolder> = {
            let mut stmt = match od_conn.prepare(
                "SELECT resourceID, parentResourceID, eTag, folderName, sharedItem
                 FROM od_ClientFolder_Records
                 WHERE parentScopeID = ?1
                   AND COALESCE(serverDeleted, 0) = 0
                   AND COALESCE(locallyDeleted, 0) = 0",
            ) {
                Ok(s) => s,
                Err(err) => {
                    tracing::warn!(
                        target: "bd::store",
                        drive_id,
                        reason = "folder_prepare_failed",
                        err = %err,
                        "skipping OneDrive DB import"
                    );
                    return Ok(None);
                }
            };
            let rows = match stmt.query_map([scope_id.as_str()], |r| {
                let shared: Option<i64> = r.get(4)?;
                Ok(RawFolder {
                    resource_id: r.get(0)?,
                    parent_resource_id: r.get(1)?,
                    etag: r.get(2)?,
                    name: r.get(3)?,
                    shared: shared.unwrap_or(0) != 0,
                })
            }) {
                Ok(r) => r,
                Err(err) => {
                    tracing::warn!(
                        target: "bd::store",
                        drive_id,
                        reason = "folder_query_failed",
                        err = %err,
                        "skipping OneDrive DB import"
                    );
                    return Ok(None);
                }
            };
            match rows.collect::<rusqlite::Result<Vec<_>>>() {
                Ok(c) => c,
                Err(err) => {
                    tracing::warn!(
                        target: "bd::store",
                        drive_id,
                        reason = "folder_collect_failed",
                        err = %err,
                        "skipping OneDrive DB import"
                    );
                    return Ok(None);
                }
            }
        };

        if is_cancelled() {
            return Err(StoreError::Cancelled);
        }

        let mut children_by_parent: HashMap<&str, Vec<usize>> = HashMap::with_capacity(raw_folders.len());
        for (idx, folder) in raw_folders.iter().enumerate() {
            if folder.resource_id == scope_id {
                continue;
            }
            children_by_parent
                .entry(folder.parent_resource_id.as_str())
                .or_default()
                .push(idx);
        }

        let mut valid_parents: HashMap<String, String> = HashMap::with_capacity(raw_folders.len() + 1);
        valid_parents.insert(scope_id.clone(), root.id.clone());

        let mut ordered_folders: Vec<(usize, String, String)> = Vec::with_capacity(raw_folders.len());
        let mut queue: VecDeque<String> = VecDeque::new();
        queue.push_back(scope_id.clone());
        while let Some(parent_res_id) = queue.pop_front() {
            let Some(parent_graph_id) = valid_parents.get(&parent_res_id).cloned() else {
                continue;
            };
            if let Some(child_indices) = children_by_parent.get(parent_res_id.as_str()) {
                for &idx in child_indices {
                    let f = &raw_folders[idx];
                    let Some(graph_id) = compute_spo_drive_item_id(prefix4, &f.resource_id) else {
                        continue;
                    };
                    if valid_parents.contains_key(&f.resource_id) {
                        continue;
                    }
                    valid_parents.insert(f.resource_id.clone(), graph_id.clone());
                    ordered_folders.push((idx, graph_id, parent_graph_id.clone()));
                    queue.push_back(f.resource_id.clone());
                }
            }
        }

        // 3. Optional O(1) cross-check against `od_GraphMetadata_Records.spoCompositeID`.
        if !verify_graph_metadata_prefix(&od_conn, prefix4, &valid_parents) {
            tracing::warn!(
                target: "bd::store",
                drive_id,
                reason = "graph_metadata_prefix_mismatch",
                "skipping OneDrive DB import"
            );
            return Ok(None);
        }

        // Estimate total rows for determinate UI progress when unambiguous (single scope).
        let estimated_total: u64 = if scopes.len() == 1 {
            let live_files: u64 = od_conn
                .query_row(
                    "SELECT COUNT(*) FROM od_ClientFile_Records
                     WHERE COALESCE(serverDeleted, 0) = 0 AND COALESCE(locallyDeleted, 0) = 0",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .ok()
                .map(|n| n.max(0) as u64)
                .unwrap_or(0);
            (ordered_folders.len() as u64).saturating_add(live_files)
        } else {
            0
        };

        // 4. Bulk-write root, folders, and files into BetterDrive's `state.db` in chunked
        //    immediate transactions (outer wrapper widens and restores the page cache).
        let (mut seq, mut remote_epoch, force_checkout): (i64, i64, bool) = self.conn.query_row(
            "SELECT change_seq, remote_epoch, force_checkout FROM drives WHERE drive_id = ?1",
            [drive_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        remote_epoch += 1;
        let default_perms = if force_checkout {
            ItemPermissions::FULL.with(ItemPermissions::REQUIRE_CHECKOUT)
        } else {
            ItemPermissions::FULL
        };
        let perms_bits = default_perms.bits() as i64;
        let folder_ro = default_perms.is_read_only(true);
        let file_ro = default_perms.is_read_only(false);

        // Insert root + folders in batches.
        let mut folders_written = 0u64;
        {
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE drives SET remote_epoch = ?2 WHERE drive_id = ?1",
                params![drive_id, remote_epoch],
            )?;
            let root_unique_id = root.etag.as_deref().and_then(extract_etag_guid);
            seq += 1;
            tx.execute(
                BULK_INSERT_ITEM_SQL,
                params![
                    drive_id,
                    root.id,
                    Option::<&str>::None,
                    root.name,
                    true,
                    0_i64,
                    root.etag,
                    Option::<&str>::None,
                    root.modified,
                    false,
                    root.shared,
                    root_unique_id,
                    perms_bits,
                    folder_ro,
                    seq,
                    remote_epoch,
                ],
            )?;
            tx.execute(
                "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                params![drive_id, seq],
            )?;
            tx.commit()?;
        }

        for chunk in ordered_folders.chunks(BULK_COMMIT_BATCH) {
            if is_cancelled() {
                return Err(StoreError::Cancelled);
            }
            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            {
                let mut insert = tx.prepare_cached(BULK_INSERT_ITEM_SQL)?;
                for &(idx, ref graph_id, ref parent_graph_id) in chunk {
                    let f = &raw_folders[idx];
                    let unique_id = f
                        .etag
                        .as_deref()
                        .and_then(extract_etag_guid)
                        .or_else(|| f.resource_id.split('+').next().and_then(normalize_guid));
                    seq += 1;
                    insert.execute(params![
                        drive_id,
                        graph_id,
                        parent_graph_id,
                        f.name,
                        true,
                        0_i64,
                        f.etag,
                        Option::<&str>::None,
                        Option::<&str>::None,
                        false,
                        f.shared,
                        unique_id,
                        perms_bits,
                        folder_ro,
                        seq,
                        remote_epoch,
                    ])?;
                    folders_written += 1;
                }
            }
            tx.execute(
                "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                params![drive_id, seq],
            )?;
            let commit_started = Instant::now();
            tx.commit()?;
            let commit_ms = commit_started.elapsed().as_millis() as u64;
            if commit_ms >= 500 {
                tracing::warn!(
                    target: "bd::store",
                    drive_id,
                    phase = "folders",
                    batch = chunk.len(),
                    duration_ms = commit_ms,
                    "slow OneDrive DB import commit"
                );
            }
            on_progress(folders_written, estimated_total);
        }

        // Release folder metadata vector before streaming files (only `valid_parents` stays live).
        drop(children_by_parent);
        drop(ordered_folders);
        drop(raw_folders);

        // 5. Stream `od_ClientFile_Records` row-by-row and commit in `BULK_COMMIT_BATCH` chunks.
        let mut files_written = 0u64;
        let Ok(mut file_stmt) = od_conn.prepare(
            "SELECT resourceID, parentResourceID, eTag, fileName, size, lastChange,
                    isOneNoteShortcut, sharedItem,
                    localHashDigest, localHashAlgorithm,
                    serverHashDigest, serverHashAlgorithm
             FROM od_ClientFile_Records
             WHERE COALESCE(serverDeleted, 0) = 0
               AND COALESCE(locallyDeleted, 0) = 0",
        ) else {
            return Ok(None);
        };

        let mut rows = file_stmt.query([])?;
        let mut tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut in_batch = 0usize;

        while let Some(row) = rows.next()? {
            let Ok(parent_res_id) = row.get_ref(1)?.as_str() else {
                continue;
            };
            let Some(parent_graph_id) = valid_parents.get(parent_res_id) else {
                continue;
            };
            let Ok(res_id) = row.get_ref(0)?.as_str() else {
                continue;
            };
            let Some(graph_id) = compute_spo_drive_item_id(prefix4, res_id) else {
                continue;
            };
            let etag: Option<String> = row.get(2)?;
            let raw_name: String = row.get(3)?;
            let raw_size: Option<i64> = row.get(4)?;
            let last_change: Option<i64> = row.get(5)?;
            let is_onenote: bool = row.get::<_, Option<i64>>(6)?.unwrap_or(0) != 0;
            let shared: bool = row.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0;
            let local_digest: Option<Vec<u8>> = row.get(8)?;
            let local_algo: Option<i64> = row.get(9)?;
            let server_digest: Option<Vec<u8>> = row.get(10)?;
            let server_algo: Option<i64> = row.get(11)?;

            let (name, is_folder, package, size, hash, modified, ro) = if is_onenote {
                (
                    strip_onenote_url_suffix(&raw_name),
                    true,
                    true,
                    0_i64,
                    None,
                    last_change.and_then(unix_secs_to_rfc3339),
                    folder_ro,
                )
            } else {
                let sz = raw_size.unwrap_or(0).max(0) as u64;
                let h = extract_quick_xor_hash(
                    server_algo,
                    server_digest.as_deref(),
                    local_algo,
                    local_digest.as_deref(),
                    sz,
                );
                (
                    raw_name.as_str(),
                    false,
                    false,
                    sz as i64,
                    h,
                    last_change.and_then(unix_secs_to_rfc3339),
                    file_ro,
                )
            };
            let unique_id = etag
                .as_deref()
                .and_then(extract_etag_guid)
                .or_else(|| res_id.split('+').next().and_then(normalize_guid));

            seq += 1;
            {
                let mut insert = tx.prepare_cached(BULK_INSERT_ITEM_SQL)?;
                insert.execute(params![
                    drive_id,
                    graph_id,
                    parent_graph_id,
                    name,
                    is_folder,
                    size,
                    etag,
                    hash,
                    modified,
                    package,
                    shared,
                    unique_id,
                    perms_bits,
                    ro,
                    seq,
                    remote_epoch,
                ])?;
            }
            files_written += 1;
            in_batch += 1;

            if in_batch >= BULK_COMMIT_BATCH {
                tx.execute(
                    "UPDATE drives SET change_seq = ?2 WHERE drive_id = ?1",
                    params![drive_id, seq],
                )?;
                let commit_started = Instant::now();
                tx.commit()?;
                let commit_ms = commit_started.elapsed().as_millis() as u64;
                if commit_ms >= 500 {
                    tracing::warn!(
                        target: "bd::store",
                        drive_id,
                        phase = "files",
                        batch = in_batch,
                        duration_ms = commit_ms,
                        "slow OneDrive DB import commit"
                    );
                }
                in_batch = 0;
                on_progress(folders_written + files_written, estimated_total);
                if is_cancelled() {
                    return Err(StoreError::Cancelled);
                }
                tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            }
        }

        // Final commit: write change_seq + delta_link atomically so initial sync is complete.
        tx.execute(
            "UPDATE drives SET change_seq = ?2, delta_link = ?3, resume_link = NULL, active_epoch = NULL
             WHERE drive_id = ?1",
            params![drive_id, seq, delta_link],
        )?;
        tx.commit()?;

        let total = folders_written + files_written;
        on_progress(total, total);

        Ok(Some(OneDriveDbImportReport {
            scope_id,
            folders: folders_written,
            files: files_written,
            total,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bd_model::AccountKind;

    fn create_sample_od_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE od_ScopeInfo_Records (
                scopeID TEXT PRIMARY KEY,
                siteID TEXT,
                webID TEXT,
                listID TEXT,
                webURL TEXT,
                lastKnownFolderPath TEXT,
                syncTokenData TEXT
             );
             CREATE TABLE od_ClientFolder_Records (
                resourceID TEXT PRIMARY KEY,
                parentResourceID TEXT,
                parentScopeID TEXT,
                eTag TEXT,
                folderName TEXT,
                locallyDeleted INTEGER,
                serverDeleted INTEGER,
                sharedItem INTEGER
             );
             CREATE TABLE od_ClientFile_Records (
                resourceID TEXT PRIMARY KEY,
                parentResourceID TEXT,
                eTag TEXT,
                fileName TEXT,
                size INTEGER,
                lastChange INTEGER,
                locallyDeleted INTEGER,
                serverDeleted INTEGER,
                isOneNoteShortcut INTEGER,
                sharedItem INTEGER,
                localHashDigest BLOB,
                localHashAlgorithm INTEGER,
                serverHashDigest BLOB,
                serverHashAlgorithm INTEGER
             );
             CREATE TABLE od_GraphMetadata_Records (
                resourceID TEXT PRIMARY KEY,
                spoCompositeID TEXT
             );",
        )
        .unwrap();
    }

    fn dummy_root(id: &str) -> RemoteItem {
        RemoteItem {
            id: id.to_owned(),
            parent_id: None,
            name: "root".to_owned(),
            is_folder: true,
            size: 0,
            etag: None,
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: false,
            checked_out_by: None,
            remote_drive_id: None,
            remote_item_id: None,
        }
    }

    #[test]
    fn spo_drive_item_id_matches_real_onedrive_vectors() {
        // Real verified vectors from OneDrive Business and SharePoint Document Library.
        let biz_root = "01J6GTDE56Y2GOVW7725BZO354PWSELRRZ";
        let biz_prefix = extract_spo_drive_prefix4(biz_root).unwrap();
        assert_eq!(biz_prefix, [0x4f, 0x8d, 0x31, 0x93]);
        // Real file resourceID from Business1 -> verified against Graph state.db
        assert_eq!(
            compute_spo_drive_item_id(biz_prefix, "113f0a0abbb24b37b835e658f32c1334").as_deref(),
            Some("01J6GTDEYKBI7RDMV3G5F3QNPGLDZSYEZU")
        );
        // Real OneNote item from Business1 -> verified against Graph state.db
        assert_eq!(
            compute_spo_drive_item_id(biz_prefix, "87d3c68006124afe9ee48f5ceeb3ecc0").as_deref(),
            Some("01J6GTDE4AY3JYOEQG7ZFJ5ZEPLTXLH3GA")
        );

        let sp_root = "01KEQ7SAN6Y2GOVW7725BZO354PWSELRRZ";
        let sp_prefix = extract_spo_drive_prefix4(sp_root).unwrap();
        assert_eq!(sp_prefix, [0x51, 0x21, 0xf9, 0x01]);
        // SharePoint resourceID with `+1` scope suffix strips cleanly
        let without_plus = compute_spo_drive_item_id(sp_prefix, "51b0289903a444af88c8274d0c519e6b").unwrap();
        let with_plus = compute_spo_drive_item_id(sp_prefix, "51b0289903a444af88c8274d0c519e6b+1").unwrap();
        assert_eq!(without_plus, with_plus);
        assert_eq!(with_plus.len(), 34);
        assert!(with_plus.starts_with("01KEQ7SA"));

        // Personal OneDrive IDs must return None so caller falls back gracefully.
        assert_eq!(extract_spo_drive_prefix4("ABCDEF1234567890!101"), None);
        assert_eq!(extract_spo_drive_prefix4("too-short"), None);
    }

    #[test]
    fn formats_unix_timestamps_to_rfc3339_utc() {
        assert_eq!(unix_secs_to_rfc3339(0).as_deref(), Some("1970-01-01T00:00:00Z"));
        assert_eq!(
            unix_secs_to_rfc3339(1_700_000_000).as_deref(),
            Some("2023-11-14T22:13:20Z")
        );
        // Leap day 2024-02-29T12:34:56Z
        assert_eq!(
            unix_secs_to_rfc3339(1_709_210_096).as_deref(),
            Some("2024-02-29T12:34:56Z")
        );
        assert_eq!(unix_secs_to_rfc3339(-1), None);
    }

    #[test]
    fn imports_scope_folders_files_hashes_and_onenote_packages() {
        let dir = tempfile::tempdir().unwrap();
        let od_db = dir.path().join("SyncEngineDatabase.db");
        create_sample_od_db(&od_db);

        let sp_root_id = "01KEQ7SAN6Y2GOVW7725BZO354PWSELRRZ";
        let sp_prefix = extract_spo_drive_prefix4(sp_root_id).unwrap();
        let scope_id = "51b0289903a444af88c8274d0c519e6b+1";
        let other_scope_id = "34e7653267ad44229f6c732c8cb40220";
        let folder_a = "11111111222233334444555555555555+1";
        let folder_b = "22222222333344445555666666666666+1";
        let orphan_folder = "33333333444455556666777777777777+1";
        let file_1 = "44444444555566667777888888888888+1";
        let file_empty = "55555555666677778888999999999999+1";
        let file_onenote = "66666666777788889999aaaaaaaaaaaa+1";
        let file_deleted = "7777777788889999aaaabbbbbbbbbbbb+1";
        let file_other_scope = "888888889999aaaabbbbcccccccccccc";

        let digest: Vec<u8> = (1u8..=20u8).collect();
        let expected_hash = base64::engine::general_purpose::STANDARD.encode(&digest);
        let file_1_graph_id = compute_spo_drive_item_id(sp_prefix, file_1).unwrap();

        {
            let conn = Connection::open(&od_db).unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES (?1, 's1', 'w1', 'ce0610eba18c4b68a283c393fe477748', 'https://contoso.sharepoint.com/sites/Team', 'C:\\Users\\Alice\\Contoso\\Team - Documents', '1;3;tok')",
                [scope_id],
            ).unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES (?1, 's2', 'w2', '5e040453f2094b33a1d855d46940ca96', 'https://contoso-my.sharepoint.com/personal/alice', 'C:\\Users\\Alice\\OneDrive - Contoso', '1;3;tok2')",
                [other_scope_id],
            ).unwrap();

            // Live nested folders: root -> folder_a -> folder_b
            conn.execute(
                "INSERT INTO od_ClientFolder_Records VALUES (?1, ?2, ?2, '\"{11111111-2222-3333-4444-555555555555},2\"', 'Projects', 0, 0, 1)",
                params![folder_a, scope_id],
            ).unwrap();
            conn.execute(
                "INSERT INTO od_ClientFolder_Records VALUES (?1, ?2, ?3, '\"{22222222-3333-4444-5555-666666666666},1\"', '2026', NULL, NULL, NULL)",
                params![folder_b, folder_a, scope_id],
            ).unwrap();
            // Orphan folder whose parent doesn't exist -> must be skipped
            conn.execute(
                "INSERT INTO od_ClientFolder_Records VALUES (?1, 'deadbeefdeadbeefdeadbeefdeadbeef+1', ?2, NULL, 'Orphan', 0, 0, 0)",
                params![orphan_folder, scope_id],
            ).unwrap();

            // Files
            conn.execute(
                "INSERT INTO od_ClientFile_Records VALUES (?1, ?2, '\"{44444444-5555-6666-7777-888888888888},7\"', 'Spec.docx', 4096, 1700000000, 0, 0, NULL, 1, ?3, 5, NULL, NULL)",
                params![file_1, folder_b, digest],
            ).unwrap();
            conn.execute(
                "INSERT INTO od_ClientFile_Records VALUES (?1, ?2, '\"{55555555-6666-7777-8888-999999999999},1\"', 'empty.txt', NULL, 1700000001, 0, 0, NULL, NULL, NULL, 5, NULL, NULL)",
                params![file_empty, scope_id],
            ).unwrap();
            conn.execute(
                "INSERT INTO od_ClientFile_Records VALUES (?1, ?2, '\"{66666666-7777-8888-9999-AAAAAAAAAAAA},3\"', 'Team Notes.url', 227, 1700000002, 0, 0, 1, NULL, NULL, 5, NULL, NULL)",
                params![file_onenote, scope_id],
            ).unwrap();
            // Deleted file -> must be skipped
            conn.execute(
                "INSERT INTO od_ClientFile_Records VALUES (?1, ?2, NULL, 'gone.txt', 10, 1700000003, 0, 1, NULL, NULL, NULL, 5, NULL, NULL)",
                params![file_deleted, scope_id],
            ).unwrap();
            // File in other scope -> must be skipped
            conn.execute(
                "INSERT INTO od_ClientFile_Records VALUES (?1, ?2, NULL, 'personal.txt', 10, 1700000004, 0, 0, NULL, NULL, NULL, 5, NULL, NULL)",
                params![file_other_scope, other_scope_id],
            ).unwrap();
            // Graph metadata cross-check row matching sp_prefix
            conn.execute(
                "INSERT INTO od_GraphMetadata_Records VALUES (?1, ?2)",
                params![file_1, format!("SPO_abc_{file_1_graph_id}")],
            )
            .unwrap();
        }

        let mut store = Store::open_in_memory().unwrap();
        let acc = store
            .upsert_account(AccountKind::Business, Some("t"), "alice@contoso.com")
            .unwrap();
        let drive = store.upsert_drive(acc, "b!sharepoint-drive").unwrap();
        let root = dummy_root(sp_root_id);

        let criteria = OneDriveDbMatch {
            folder: Some(Path::new(r"C:\Users\Alice\Contoso\Team - Documents\")),
            list_id: Some("{CE0610EB-A18C-4B68-A283-C393FE477748}"),
            web_url: None,
        };
        let mut last_progress = (0, 0);
        let report = store
            .import_from_onedrive_db(
                drive,
                &root,
                "https://graph.microsoft.com/v1.0/drives/b!sp/root/delta?token=latest",
                &od_db,
                &criteria,
                None,
                |done, total| last_progress = (done, total),
            )
            .unwrap()
            .expect("should import matching SharePoint scope");

        assert_eq!(report.folders, 2);
        assert_eq!(report.files, 3);
        assert_eq!(report.total, 5);
        assert_eq!(last_progress, (5, 5));
        assert!(store.has_completed_initial_sync(drive).unwrap());
        assert_eq!(store.unloaded_folder_count(drive).unwrap(), 0);

        // Verify Spec.docx metadata matches Graph bit-for-bit.
        let spec = store.remote_get(drive, &file_1_graph_id).unwrap().unwrap();
        assert_eq!(spec.name, "Spec.docx");
        assert!(!spec.is_folder);
        assert!(!spec.package);
        assert!(spec.shared);
        assert_eq!(spec.size, 4096);
        assert_eq!(spec.hash.as_deref(), Some(expected_hash.as_str()));
        assert_eq!(spec.modified.as_deref(), Some("2023-11-14T22:13:20Z"));
        assert_eq!(
            spec.parent_id.as_deref(),
            compute_spo_drive_item_id(sp_prefix, folder_b).as_deref()
        );

        // Verify 0-byte file gets standard empty QuickXorHash.
        let empty_id = compute_spo_drive_item_id(sp_prefix, file_empty).unwrap();
        let empty = store.remote_get(drive, &empty_id).unwrap().unwrap();
        assert_eq!(empty.size, 0);
        assert_eq!(empty.hash.as_deref(), Some(EMPTY_QUICK_XOR_HASH));
        assert_eq!(empty.parent_id.as_deref(), Some(sp_root_id));

        // Verify OneNote shortcut is stored as a package folder (stripped `.url`) so Provider hides it.
        let onenote_id = compute_spo_drive_item_id(sp_prefix, file_onenote).unwrap();
        let onenote = store.remote_get(drive, &onenote_id).unwrap().unwrap();
        assert_eq!(onenote.name, "Team Notes");
        assert!(onenote.is_folder);
        assert!(onenote.package);

        // Verify orphan, deleted, and other-scope items were NOT imported.
        assert!(store
            .remote_get(drive, &compute_spo_drive_item_id(sp_prefix, orphan_folder).unwrap())
            .unwrap()
            .is_none());
        assert!(store
            .remote_get(drive, &compute_spo_drive_item_id(sp_prefix, file_deleted).unwrap())
            .unwrap()
            .is_none());
        assert!(store
            .remote_get(drive, &compute_spo_drive_item_id(sp_prefix, file_other_scope).unwrap())
            .unwrap()
            .is_none());
    }

    #[test]
    fn rejects_mismatched_graph_metadata_prefix_safely() {
        let dir = tempfile::tempdir().unwrap();
        let od_db = dir.path().join("SyncEngineDatabase.db");
        create_sample_od_db(&od_db);

        let scope_id = "34e7653267ad44229f6c732c8cb40220";
        let file_1 = "113f0a0abbb24b37b835e658f32c1334";
        {
            let conn = Connection::open(&od_db).unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES (?1, 's1', 'w1', 'l1', 'https://x', 'C:\\Users\\Alice\\OD', 'tok')",
                [scope_id],
            ).unwrap();
            conn.execute(
                "INSERT INTO od_ClientFile_Records VALUES (?1, ?2, NULL, 'a.txt', 5, 1700000000, 0, 0, NULL, NULL, NULL, 5, NULL, NULL)",
                params![file_1, scope_id],
            ).unwrap();
            // Wrong prefix (`01J6GTDE...` when caller passes `01KEQ7SA...` root)
            conn.execute(
                "INSERT INTO od_GraphMetadata_Records VALUES (?1, 'SPO_xyz_01J6GTDEYKBI7RDMV3G5F3QNPGLDZSYEZU')",
                [file_1],
            )
            .unwrap();
        }

        let mut store = Store::open_in_memory().unwrap();
        let acc = store.upsert_account(AccountKind::Business, None, "a@b.com").unwrap();
        let drive = store.upsert_drive(acc, "drive-wrong").unwrap();
        let wrong_root = dummy_root("01KEQ7SAN6Y2GOVW7725BZO354PWSELRRZ");
        let criteria = OneDriveDbMatch {
            folder: Some(Path::new(r"C:\Users\Alice\OD")),
            ..Default::default()
        };

        let res = store
            .import_from_onedrive_db(drive, &wrong_root, "delta", &od_db, &criteria, None, |_, _| {})
            .unwrap();
        assert!(res.is_none());
        assert!(!store.has_completed_initial_sync(drive).unwrap());
    }

    #[test]
    fn falls_back_cleanly_for_personal_missing_db_unsynced_scope_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let od_db = dir.path().join("SyncEngineDatabase.db");
        create_sample_od_db(&od_db);

        let mut store = Store::open_in_memory().unwrap();
        let acc = store.upsert_account(AccountKind::Business, None, "a@b.com").unwrap();
        let drive = store.upsert_drive(acc, "drive-fallback").unwrap();
        let sp_root = dummy_root("01KEQ7SAN6Y2GOVW7725BZO354PWSELRRZ");
        let personal_root = dummy_root("ABCDEF1234567890!101");

        // 1. Personal OneDrive root ID -> Ok(None)
        assert!(store
            .import_from_onedrive_db(
                drive,
                &personal_root,
                "delta",
                &od_db,
                &OneDriveDbMatch::default(),
                None,
                |_, _| {}
            )
            .unwrap()
            .is_none());

        // 2. Missing DB path -> Ok(None)
        let missing = dir.path().join("does-not-exist.db");
        assert!(store
            .import_from_onedrive_db(
                drive,
                &sp_root,
                "delta",
                &missing,
                &OneDriveDbMatch::default(),
                None,
                |_, _| {}
            )
            .unwrap()
            .is_none());

        // 3. Unsynced scope (NULL syncTokenData) -> Ok(None)
        {
            let conn = Connection::open(&od_db).unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES ('34e7653267ad44229f6c732c8cb40220', 's1', 'w1', 'l1', 'https://x', 'C:\\Users\\Alice\\OD', NULL)",
                [],
            )
            .unwrap();
        }
        let criteria = OneDriveDbMatch {
            folder: Some(Path::new(r"C:\Users\Alice\OD")),
            ..Default::default()
        };
        assert!(store
            .import_from_onedrive_db(drive, &sp_root, "delta", &od_db, &criteria, None, |_, _| {})
            .unwrap()
            .is_none());

        // 4. Pre-cancelled flag -> Err(StoreError::Cancelled), initial sync remains incomplete
        let cancelled = AtomicBool::new(true);
        let err = store
            .import_from_onedrive_db(drive, &sp_root, "delta", &od_db, &criteria, Some(&cancelled), |_, _| {})
            .unwrap_err();
        assert!(matches!(err, StoreError::Cancelled));
        assert!(!store.has_completed_initial_sync(drive).unwrap());
    }

    #[test]
    fn prefers_server_quickxor_hash_when_present() {
        let dir = tempfile::tempdir().unwrap();
        let od_db = dir.path().join("SyncEngineDatabase.db");
        create_sample_od_db(&od_db);

        let sp_root_id = "01KEQ7SAN6Y2GOVW7725BZO354PWSELRRZ";
        let sp_prefix = extract_spo_drive_prefix4(sp_root_id).unwrap();
        let scope_id = "34e7653267ad44229f6c732c8cb40220";
        let file_id = "113f0a0abbb24b37b835e658f32c1334";
        let local_bytes = vec![1u8; 20];
        let server_bytes = vec![2u8; 20];
        let expected_server = base64::engine::general_purpose::STANDARD.encode(&server_bytes);

        {
            let conn = Connection::open(&od_db).unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES (?1, 's1', 'w1', 'l1', 'https://contoso.sharepoint.com/sites/A', 'C:\\OD', 'tok')",
                [scope_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO od_ClientFile_Records VALUES (?1, ?2, NULL, 'doc.pdf', 123, 1700000000, 0, 0, NULL, NULL, ?3, 5, ?4, 5)",
                params![file_id, scope_id, local_bytes, server_bytes],
            )
            .unwrap();
        }

        let mut store = Store::open_in_memory().unwrap();
        let acc = store.upsert_account(AccountKind::Business, None, "a@b.com").unwrap();
        let drive = store.upsert_drive(acc, "drive-hash").unwrap();
        let criteria = OneDriveDbMatch {
            web_url: Some("https://contoso.sharepoint.com/sites/A/"),
            ..Default::default()
        };
        let report = store
            .import_from_onedrive_db(
                drive,
                &dummy_root(sp_root_id),
                "delta",
                &od_db,
                &criteria,
                None,
                |_, _| {},
            )
            .unwrap()
            .unwrap();
        assert_eq!(report.files, 1);

        let graph_id = compute_spo_drive_item_id(sp_prefix, file_id).unwrap();
        let row = store.remote_get(drive, &graph_id).unwrap().unwrap();
        assert_eq!(row.hash.as_deref(), Some(expected_server.as_str()));
    }

    #[test]
    fn inspect_onedrive_db_scopes_distinguishes_sharepoint_and_business() {
        let dir = tempfile::tempdir().unwrap();
        let od_db = dir.path().join("SyncEngineDatabase.db");
        create_sample_od_db(&od_db);
        {
            let conn = Connection::open(&od_db).unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES ('s_sp+1', '{11111111-2222-3333-4444-555555555555}', '{AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}', 'ce0610eba18c4b68a283c393fe477748', 'https://contoso.sharepoint.com/sites/CodexCloud/Documents partages', 'C:\\Users\\Alice\\CODEXTIME\\Codex Cloud - Documents', '1;3;tok')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES ('s_biz', '22222222-3333-4444-5555-666666666666', 'bbbbbbbb-cccc-dddd-eeee-ffffffffffff', '5e040453f2094b33a1d855d46940ca96', 'https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents', 'C:\\Users\\Alice\\OneDrive - CODEXTIME', '1;3;tok2')",
                [],
            )
            .unwrap();
        }

        let scopes = inspect_onedrive_db_scopes(&od_db).unwrap();
        assert_eq!(scopes.len(), 2);

        let sp = scopes.iter().find(|s| s.scope_id == "s_sp+1").unwrap();
        assert!(sp.is_sharepoint_library);
        assert!(sp.has_sync_token);
        assert_eq!(sp.site_id.as_deref(), Some("11111111222233334444555555555555"));
        assert_eq!(sp.list_id.as_deref(), Some("ce0610eba18c4b68a283c393fe477748"));

        let biz = scopes.iter().find(|s| s.scope_id == "s_biz").unwrap();
        assert!(!biz.is_sharepoint_library);
        assert!(biz.has_sync_token);
    }

    #[test]
    fn find_scope_for_folder_matches_exact_path_and_moved_leaf_name() {
        let dir = tempfile::tempdir().unwrap();
        let od_db = dir.path().join("SyncEngineDatabase.db");
        create_sample_od_db(&od_db);
        {
            let conn = Connection::open(&od_db).unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES ('sp1+1', 's1', 'w1', 'list1', 'https://contoso.sharepoint.com/sites/Alpha/Documents', 'C:\\OldUser\\CODEXTIME\\Alpha - Documents', 'tok1')",
                [],
            )
            .unwrap();
            // Two synced scopes sharing the same leaf name "Shared" -> ambiguous.
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES ('dup1+1', 's2', 'w2', 'list2', 'https://contoso.sharepoint.com/sites/Beta/Shared', 'C:\\OldUser\\Contoso\\Beta\\Shared', 'tok2')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES ('dup2+1', 's3', 'w3', 'list3', 'https://contoso.sharepoint.com/sites/Gamma/Shared', 'C:\\OldUser\\Contoso\\Gamma\\Shared', 'tok3')",
                [],
            )
            .unwrap();
        }

        // Exact match (case-insensitive / slash-insensitive).
        let exact = find_scope_for_folder(&od_db, Path::new(r"c:/olduser/codextime/alpha - documents/"))
            .unwrap()
            .unwrap();
        assert_eq!(exact.scope_id, "sp1+1");

        // Moved parent directory falls back to unique leaf match.
        let moved = find_scope_for_folder(&od_db, Path::new(r"D:\Archived\Alpha - Documents"))
            .unwrap()
            .unwrap();
        assert_eq!(moved.scope_id, "sp1+1");

        // Exact match on duplicate leaf resolves the specific path.
        let dup_exact = find_scope_for_folder(&od_db, Path::new(r"C:\OldUser\Contoso\Gamma\Shared"))
            .unwrap()
            .unwrap();
        assert_eq!(dup_exact.scope_id, "dup2+1");

        // Moved duplicate leaf rejects ambiguity cleanly.
        assert!(find_scope_for_folder(&od_db, Path::new(r"D:\Archived\Shared"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn handles_blob_sync_token_data_for_inspect_and_import() {
        let dir = tempfile::tempdir().unwrap();
        let od_db = dir.path().join("SyncEngineDatabase.db");
        create_sample_od_db(&od_db);

        let sp_root_id = "01KEQ7SAN6Y2GOVW7725BZO354PWSELRRZ";
        let sp_prefix = extract_spo_drive_prefix4(sp_root_id).unwrap();
        let scope_id = "51b0289903a444af88c8274d0c519e6b+1";
        let folder_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa+1";
        let file_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb+1";
        let blob_token: &[u8] = &[0x01u8, 0x02, 0x80, 0xff];

        {
            let conn = Connection::open(&od_db).unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES (?1, '2d65029ea8e24d31b2e58eb37d312047', '3d41072b82f2431db09fa28e449bd790', 'ce0610eba18c4b68a283c393fe477748', 'https://visionic76.sharepoint.com/sites/CodexCloud', 'C:\\Users\\Keytrap\\CODEXTIME\\Codex Cloud - Documents', ?2)",
                params![scope_id, blob_token],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO od_ClientFolder_Records VALUES (?1, ?2, ?2, NULL, 'Docs', 0, 0, NULL)",
                params![folder_id, scope_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO od_ClientFile_Records VALUES (?1, ?2, NULL, 'plan.pdf', 42, 1700000000, 0, 0, NULL, NULL, NULL, NULL, NULL, NULL)",
                params![file_id, folder_id],
            )
            .unwrap();
        }

        let scopes = inspect_onedrive_db_scopes(&od_db).unwrap();
        assert_eq!(scopes.len(), 1);
        assert!(scopes[0].has_sync_token);
        assert!(scopes[0].is_sharepoint_library);

        let found = find_scope_for_folder(&od_db, Path::new(r"C:\Users\Keytrap\CODEXTIME\Codex Cloud - Documents"))
            .unwrap()
            .unwrap();
        assert_eq!(found.scope_id, scope_id);
        assert!(found.has_sync_token);

        let mut store = Store::open_in_memory().unwrap();
        let acc = store.upsert_account(AccountKind::Business, None, "a@b.com").unwrap();
        let drive = store.upsert_drive(acc, "drive-hash").unwrap();
        let criteria = OneDriveDbMatch {
            list_id: found.list_id.as_deref(),
            web_url: found.web_url.as_deref(),
            ..Default::default()
        };
        let report = store
            .import_from_onedrive_db(
                drive,
                &dummy_root(sp_root_id),
                "delta",
                &od_db,
                &criteria,
                None,
                |_, _| {},
            )
            .unwrap()
            .unwrap();
        assert_eq!(report.scope_id, scope_id);
        assert_eq!(report.folders, 1);
        assert_eq!(report.files, 1);

        let graph_file_id = compute_spo_drive_item_id(sp_prefix, file_id).unwrap();
        assert!(store.remote_get(drive, &graph_file_id).unwrap().is_some());
    }
}
