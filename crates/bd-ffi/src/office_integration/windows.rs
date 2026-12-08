//! Windows native Microsoft Office AutoSave & Co-Authoring integration.
//!
//! 1. Registry registration under `HKCU\SOFTWARE\SyncEngines\Providers\BetterDrive`
//!    (matching BetterDrive's Cloud Files SyncRoot provider prefix `BetterDrive!...`,
//!    without ever touching or clobbering official OneDrive's `Providers\OneDrive\Handler`):
//!    - Per-account subkeys holding `MountPoint`, `UrlNamespace`, `WebUrl`, `GraphDriveId`,
//!      `IsOfficeSyncIntegrationEnabled = "1"`, `LibraryType`, `CID` (personal),
//!      `WOPIUserId`, `LastModifiedTime`, and `BetterDriveDataDir`.
//!    - Per-user COM server registration under `HKCU\Software\Classes\CLSID\{B3773D1E-...}`
//!      with `LocalServer32 = "\"<exe>\" --office-com-server"` (no admin privileges needed).
//!    - Automatically cleans up any legacy `BetterDrive_*` entries left under
//!      `Providers\OneDrive` from v0.3.14–v0.3.15 and restores OneDrive's original `Handler`.
//! 2. Out-of-proc COM LocalServer32 (`run_com_server()`):
//!    - Exposes `IStorageProviderHandler` (`{162C6FB5-44D3-435B-903D-E613FA093FB5}`) and
//!      `IStorageProviderPropertyHandler` (`{301DFBE5-524C-4B0F-8B2D-21C40B3A2988}`).
//!    - Uses `CLSID_InMemoryPropertyStoreMarshalByValue` (falling back to
//!      `PSCreateMemoryPropertyStore`) for cross-process `IPropertyStore` marshaling
//!      into Word, Excel, and PowerPoint.
//!    - Populates:
//!      - `PKEY_StorageProviderFileRemoteUri` (`VT_LPWSTR`)
//!      - `PKEY_StorageProviderFileChecksum` (`VT_VECTOR | VT_UI1`, 20-byte raw QuickXorHash)
//!      - `PKEY_StorageProviderFileIdentifier` (`VT_LPWSTR`, 32-char lowercase hex GUID)
//!    - Strictly zero network I/O; reads SQLite WAL directly.

use std::collections::HashMap;
use std::ffi::{c_void, OsStr};
use std::io::Write as _;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
use winreg::RegKey;

use crate::office_integration::core::{OfficeCore, OfficeError, OfficeFileProps, RootConfig};
use crate::office_integration::OfficeIntegration;

/// CLI helper flag passed to `LocalServer32` when Office instantiates our COM handler.
pub const OFFICE_COM_SERVER_FLAG: &str = "--office-com-server";
/// Experimental opt-in: register HKCU override for OneDrive's FileCoAuth CLSID
/// (`{71DCE5D6-4B57-496B-AC21-CD5B54EB93FD}`) + `Providers\OneDrive` entries so
/// double-clicking Office files in BetterDrive uses Office's first-party OneDrive path.
pub const OFFICE_TAKEOVER_ON_FLAG: &str = "--office-takeover-on";
/// Reverts `--office-takeover-on`, cleanly restoring official OneDrive's `FileCoAuth.exe`.
pub const OFFICE_TAKEOVER_OFF_FLAG: &str = "--office-takeover-off";

/// BetterDrive's COM CLSID implementing `IStorageProviderHandler`.
pub const BETTERDRIVE_HANDLER_CLSID: &str = "{B3773D1E-0FF1-4C0A-9A01-BE77E2D21FE0}";

const BETTERDRIVE_PROVIDER_KEY: &str = r"SOFTWARE\SyncEngines\Providers\BetterDrive";
const LEGACY_ONEDRIVE_PROVIDER_KEY: &str = r"SOFTWARE\SyncEngines\Providers\OneDrive";
const ONEDRIVE_BUSINESS1_SCOPE_KEY: &str =
    r"SOFTWARE\Microsoft\OneDrive\Accounts\Business1\ScopeIdToMountPointPathCache";
const ONEDRIVE_BUSINESS1_TENANTS_KEY: &str =
    r"SOFTWARE\Microsoft\OneDrive\Accounts\Business1\Tenants\BetterDrive";
const LEGACY_SUBKEY_PREFIX: &str = "BetterDrive_";
const LEGACY_ORIGINAL_HANDLER_VALUE: &str = "BetterDriveOriginalHandler";
const DATA_DIR_VALUE: &str = "BetterDriveDataDir";
const TAKEOVER_MARKER_VALUE: &str = "BetterDriveTakeover";
const OFFICIAL_ONEDRIVE_HANDLER: &str = "{71DCE5D6-4B57-496B-AC21-CD5B54EB93FD}";

/// All Office/SyncEngine COM CLSIDs hosted by OneDrive's `FileCoAuth.exe`.
/// Overriding all of them under HKCU during `--office-takeover-on` prevents Office
/// from launching `FileCoAuth.exe` via a secondary CLSID (which would immediately
/// re-register `{71DCE5D6-...}` in COM SCM and hijack calls back from BetterDrive).
const TAKEOVER_CLSIDS: &[(&str, &str, GUID)] = &[
    (
        "SyncEngineFileInfoProvider",
        "{71DCE5D6-4B57-496B-AC21-CD5B54EB93FD}",
        CLSID_ONEDRIVE_FILECOAUTH,
    ),
    (
        "SyncEngineEnumeratorProvider",
        "{3A308EFE-656D-46BB-9963-0A41C0D6BCA2}",
        GUID::from_u128(0x3A308EFE_656D_46BB_9963_0A41C0D6BCA2),
    ),
    (
        "FileCoAuthNotifyAPI",
        "{544C4C52-DE0B-4D14-9510-21745381D5CA}",
        GUID::from_u128(0x544C4C52_DE0B_4D14_9510_21745381D5CA),
    ),
    (
        "StorageProviderUriSource",
        "{9489FEB2-1925-4D01-B788-6D912C70F7F2}",
        GUID::from_u128(0x9489FEB2_1925_4D01_B788_6D912C70F7F2),
    ),
    (
        "FileCoAuthAux1",
        "{94269C4E-071A-4116-90E6-52E557067E4E}",
        GUID::from_u128(0x94269C4E_071A_4116_90E6_52E557067E4E),
    ),
    (
        "FileCoAuthAux2",
        "{9BE266B4-A97C-486E-B993-EAEBAA798D69}",
        GUID::from_u128(0x9BE266B4_A97C_486E_B993_EAEBAA798D69),
    ),
    (
        "FileCoAuthAux3",
        "{A926714B-7BFC-4D08-A035-80021395FFA8}",
        GUID::from_u128(0xA926714B_7BFC_4D08_A035_80021395FFA8),
    ),
];

/// Idle shutdown timeout for the out-of-proc COM server once all Office references are released.
const COM_IDLE_TIMEOUT_SECS: u64 = 45;

// ----- Public high-level helpers for `bd-mount` & `bd-app` -----

/// Registers (or updates) a BetterDrive account/library mount point for native Office co-authoring.
/// Safe to call repeatedly (idempotent). Does nothing if `UrlNamespace` is not yet cached.
pub fn register_betterdrive_root(data_dir: &Path, mount_point: &Path) -> Result<bool, OfficeError> {
    let Some(root) = RootConfig::from_data_dir(data_dir, mount_point.to_owned()) else {
        return Ok(false);
    };
    if root.url_namespace.as_deref().is_none_or(str::is_empty) {
        return Ok(false);
    }
    register_root_in_registry(&root)?;
    Ok(true)
}

/// Unregisters a BetterDrive account/library mount point from Office co-authoring.
/// Restores the original OneDrive `Handler` CLSID if no BetterDrive roots remain.
pub fn unregister_betterdrive_root(data_dir: &Path) -> Result<(), OfficeError> {
    let profile_num = crate::profiles::number(data_dir);
    let key = if let Some(lib) = crate::library::load(data_dir) {
        format!("lib_{}", lib.list_id.replace('-', ""))
    } else if profile_num <= 1 {
        "primary".to_owned()
    } else {
        format!("account_{profile_num}")
    };
    unregister_root_from_registry(&key)
}

/// Resolves an offline `ms-word:` / `ms-excel:` / `ms-powerpoint:` co-authoring URI
/// for a local file inside any registered BetterDrive folder (zero network I/O).
pub fn office_open_uri_for_path(local_path: &Path) -> Option<String> {
    let name = local_path.file_name()?.to_str()?;
    crate::office_integration::core::office_uri_scheme(name)?;
    let core = load_registered_core_with_alg(Some(crate::office_integration::core::HashAlgorithm::QuickXorHash));
    let props = core.props_for_path(local_path).ok()??;
    crate::office_integration::core::build_office_open_uri(&props.remote_uri, name)
}

/// Returns `true` if experimental `--office-takeover-on` is currently active in HKCU.
fn is_office_takeover_enabled(hkcu: &RegKey) -> bool {
    let clsid_path = format!(r"Software\Classes\CLSID\{OFFICIAL_ONEDRIVE_HANDLER}");
    hkcu.open_subkey_with_flags(&clsid_path, KEY_READ)
        .is_ok_and(|k| k.get_value::<String, _>(TAKEOVER_MARKER_VALUE).is_ok())
}

fn write_takeover_subkey(
    hkcu: &RegKey,
    od_key: &RegKey,
    scope_id: &str,
    root: &RootConfig,
    seq_id: usize,
) -> Result<(), OfficeError> {
    let Some(url_ns) = root.url_namespace.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let mount_str = root.mount_point.to_string_lossy().into_owned();
    let (dst, _) = od_key.create_subkey(scope_id)?;
    dst.set_value("MountPoint", &mount_str)?;
    dst.set_value("UrlNamespace", &url_ns)?;
    dst.set_value("IsOfficeSyncIntegrationEnabled", &"1")?;
    dst.set_value("LibraryType", &root.library_type)?;
    dst.set_value("LastModifiedTime", &utc_iso_now())?;
    dst.set_value("OpcEnabled", &"0")?;
    dst.set_value("AIPIntegrationEnabled", &"0")?;
    dst.set_value("ZipItEnabled", &"1")?;
    dst.set_value("SequentialID", &seq_id.to_string())?;
    if !root.drive_remote_id.is_empty() {
        dst.set_value("GraphDriveId", &root.drive_remote_id)?;
    }
    if let Some(ref web) = root.web_url {
        if !web.is_empty() {
            dst.set_value("WebUrl", web)?;
        }
    }
    if root.library_type == "personal" {
        if let Some(ref cid) = root.cid {
            if !cid.is_empty() {
                dst.set_value("CID", cid)?;
            }
        }
    } else {
        // Business (`mysite`/`teamsite`) subkeys must NOT carry `CID` in the registry;
        // otherwise Office misinterprets the CID GUID as a Personal folder name.
        let _ = dst.delete_value("CID");
    }
    dst.set_value(DATA_DIR_VALUE, &root.data_dir.to_string_lossy().into_owned())?;
    dst.set_value(TAKEOVER_MARKER_VALUE, &"1")?;
    if let Ok((sc, _)) = hkcu.create_subkey(ONEDRIVE_BUSINESS1_SCOPE_KEY) {
        let _ = sc.set_value(scope_id, &mount_str);
    }
    if let Ok((tenants, _)) = hkcu.create_subkey(ONEDRIVE_BUSINESS1_TENANTS_KEY) {
        let _ = tenants.set_value(&mount_str, &0x2091u32);
    }
    Ok(())
}

/// Experimental opt-in (`BetterDrive.exe --office-takeover-on`): moves BetterDrive's
/// registered roots under `Providers\OneDrive` (with pure 32-char hex scope IDs) and
/// sets an HKCU per-user `LocalServer32` override for `{71DCE5D6-4B57-496B-AC21-CD5B54EB93FD}`
/// so double-clicking Office files hits Office's first-party OneDrive co-authoring path.
/// Fully reversible via [`disable_office_takeover`].
pub fn enable_office_takeover() -> Result<usize, OfficeError> {
    let exe = std::env::current_exe().map_err(OfficeError::Io)?;
    let cmd = format!("\"{}\" {OFFICE_COM_SERVER_FLAG}", exe.display());
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    // Collect BetterDrive roots from both `Providers\BetterDrive` and any existing takeover
    // subkeys under `Providers\OneDrive` so running `--office-takeover-on` is idempotent.
    let mut roots: Vec<(String, RootConfig)> = Vec::new();
    let mut collect_from = |provider_path: &str, require_marker: bool| {
        let Ok(pk) = hkcu.open_subkey_with_flags(provider_path, KEY_READ) else {
            return;
        };
        for name in pk.enum_keys().flatten() {
            let Ok(sub) = pk.open_subkey_with_flags(&name, KEY_READ) else {
                continue;
            };
            if require_marker && sub.get_value::<String, _>(TAKEOVER_MARKER_VALUE).is_err() {
                continue;
            }
            let Ok(mount) = sub.get_value::<String, _>("MountPoint") else {
                continue;
            };
            let Ok(data_dir) = sub.get_value::<String, _>(DATA_DIR_VALUE) else {
                continue;
            };
            let Some(mut cfg) = RootConfig::from_data_dir(Path::new(&data_dir), PathBuf::from(&mount)) else {
                continue;
            };
            if let Ok(ns) = sub.get_value::<String, _>("UrlNamespace") {
                if !ns.is_empty() {
                    cfg.url_namespace = Some(ns);
                }
            }
            let scope_id = hex_scope_id(&cfg.root_key);
            if !roots.iter().any(|(id, _)| id == &scope_id) {
                roots.push((scope_id, cfg));
            }
        }
    };
    collect_from(BETTERDRIVE_PROVIDER_KEY, false);
    collect_from(LEGACY_ONEDRIVE_PROVIDER_KEY, true);

    let (od_key, _) = hkcu.create_subkey(LEGACY_ONEDRIVE_PROVIDER_KEY)?;
    od_key.set_value("Handler", &OFFICIAL_ONEDRIVE_HANDLER)?;
    od_key.set_value("Version", &"1")?;
    od_key.set_value("Flags", &0u32)?;

    let count = roots.len();
    for (idx, (scope_id, cfg)) in roots.iter().enumerate() {
        write_takeover_subkey(&hkcu, &od_key, scope_id, cfg, idx)?;
    }

    // Per-user HKCU CLSID overrides for FileCoAuth's Office/SyncEngine CLSIDs — takes
    // precedence over HKLM without touching HKLM, so deleting these HKCU keys instantly
    // restores official OneDrive.
    for (_, clsid, _) in TAKEOVER_CLSIDS {
        let clsid_path = format!(r"Software\Classes\CLSID\{clsid}");
        let (clsid_key, _) = hkcu.create_subkey(&clsid_path)?;
        clsid_key.set_value(TAKEOVER_MARKER_VALUE, &"1")?;
        let (local_server, _) = clsid_key.create_subkey("LocalServer32")?;
        local_server.set_value("", &cmd)?;
    }

    // Stop any running Microsoft `FileCoAuth.exe` so COM SCM does not route calls to
    // its already-registered class factories instead of `BetterDrive.exe --office-com-server`.
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/IM", "FileCoAuth.exe"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
    }

    // Remove `Providers\BetterDrive` while takeover is active so Office unambiguously
    // matches `Providers\OneDrive` -> `{71DCE5D6-...}` instead of matching BetterDrive first.
    let _ = hkcu.delete_subkey_all(BETTERDRIVE_PROVIDER_KEY);

    com_log(&format!(
        "office-takeover ENABLED for {count} root(s) ({} CLSIDs)",
        TAKEOVER_CLSIDS.len()
    ));
    Ok(count)
}

/// Reverts [`enable_office_takeover`], removing our HKCU FileCoAuth CLSID overrides and
/// any takeover subkeys we added under `Providers\OneDrive`, and restoring BetterDrive's
/// isolated `Providers\BetterDrive` registration.
pub fn disable_office_takeover() -> Result<(), OfficeError> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    for (_, clsid, _) in TAKEOVER_CLSIDS {
        let clsid_path = format!(r"Software\Classes\CLSID\{clsid}");
        if let Ok(k) = hkcu.open_subkey_with_flags(&clsid_path, KEY_READ) {
            if k.get_value::<String, _>(TAKEOVER_MARKER_VALUE).is_ok() {
                drop(k);
                let _ = hkcu.delete_subkey_all(&clsid_path);
            }
        }
    }
    let scope_cache = hkcu
        .open_subkey_with_flags(ONEDRIVE_BUSINESS1_SCOPE_KEY, KEY_READ | KEY_WRITE)
        .ok();
    let _ = hkcu.delete_subkey_all(ONEDRIVE_BUSINESS1_TENANTS_KEY);
    let mut restored: Vec<(PathBuf, PathBuf)> = Vec::new();
    if let Ok(od) = hkcu.open_subkey_with_flags(LEGACY_ONEDRIVE_PROVIDER_KEY, KEY_READ | KEY_WRITE) {
        let ours: Vec<String> = od
            .enum_keys()
            .flatten()
            .filter(|sub| {
                od.open_subkey_with_flags(sub, KEY_READ)
                    .is_ok_and(|k| k.get_value::<String, _>(TAKEOVER_MARKER_VALUE).is_ok())
            })
            .collect();
        for sub in ours {
            if let Ok(k) = od.open_subkey_with_flags(&sub, KEY_READ) {
                if let (Ok(dd), Ok(mp)) = (
                    k.get_value::<String, _>(DATA_DIR_VALUE),
                    k.get_value::<String, _>("MountPoint"),
                ) {
                    restored.push((PathBuf::from(dd), PathBuf::from(mp)));
                }
            }
            let _ = od.delete_subkey_all(&sub);
            if let Some(ref sc) = scope_cache {
                let _ = sc.delete_value(&sub);
            }
        }
    }
    for (data_dir, mount_point) in restored {
        let _ = register_betterdrive_root(&data_dir, &mount_point);
    }
    com_log("office-takeover DISABLED");
    Ok(())
}

fn hex_scope_id(name: &str) -> String {
    use sha2::{Digest as _, Sha256};
    let clean: String = name.trim_start_matches("lib_").chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if clean.len() == 32 {
        return clean.to_ascii_lowercase();
    }
    let digest = Sha256::digest(format!("betterdrive:{name}").as_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

// ----- Trait implementation -----

pub struct WindowsOfficeIntegration {
    core: OfficeCore,
}

impl Default for WindowsOfficeIntegration {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsOfficeIntegration {
    pub fn new() -> Self {
        Self { core: OfficeCore::new() }
    }

    pub fn core(&self) -> &OfficeCore {
        &self.core
    }
}

impl OfficeIntegration for WindowsOfficeIntegration {
    fn register_root(&self, root: &RootConfig) -> Result<(), OfficeError> {
        self.core.register_root(root.clone());
        register_root_in_registry(root)
    }

    fn unregister_root(&self, root_key: &str) -> Result<(), OfficeError> {
        self.core.unregister_root(root_key);
        unregister_root_from_registry(root_key)
    }

    fn on_file_synced(
        &self,
        root_key: &str,
        remote_id: &str,
        local_path: &Path,
        etag: Option<&str>,
    ) -> Result<(), OfficeError> {
        self.core.on_file_synced(root_key, remote_id, local_path, etag)
    }

    fn on_file_deleted(&self, root_key: &str, remote_id: &str) -> Result<(), OfficeError> {
        self.core.on_file_deleted(root_key, remote_id)
    }

    fn props_for_path(&self, local_path: &Path) -> Result<Option<OfficeFileProps>, OfficeError> {
        self.core.props_for_path(local_path)
    }

    fn props_for_item(
        &self,
        root_key: &str,
        remote_id: &str,
        local_path: Option<&Path>,
    ) -> Result<Option<OfficeFileProps>, OfficeError> {
        self.core.props_for_item(root_key, remote_id, local_path)
    }
}

// ----- Registry management -----

fn subkey_name(root_key: &str) -> String {
    root_key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect()
}

/// Cleans up legacy v0.3.14–v0.3.15 registrations under `Providers\OneDrive` and restores
/// official OneDrive's `Handler` CLSID so both clients never interfere.
fn cleanup_legacy_onedrive_entries(hkcu: &RegKey) {
    let Ok(od) = hkcu.open_subkey_with_flags(LEGACY_ONEDRIVE_PROVIDER_KEY, KEY_READ | KEY_WRITE) else {
        return;
    };
    let legacy_subs: Vec<String> = od
        .enum_keys()
        .flatten()
        .filter(|k| k.starts_with(LEGACY_SUBKEY_PREFIX))
        .collect();
    for sub in legacy_subs {
        let _ = od.delete_subkey_all(&sub);
    }
    if let Ok(orig) = od.get_value::<String, _>(LEGACY_ORIGINAL_HANDLER_VALUE) {
        if !orig.is_empty() && !orig.eq_ignore_ascii_case(BETTERDRIVE_HANDLER_CLSID) {
            let _ = od.set_value("Handler", &orig);
        }
        let _ = od.delete_value(LEGACY_ORIGINAL_HANDLER_VALUE);
    } else if od
        .get_value::<String, _>("Handler")
        .is_ok_and(|h| h.eq_ignore_ascii_case(BETTERDRIVE_HANDLER_CLSID))
    {
        let _ = od.set_value("Handler", &OFFICIAL_ONEDRIVE_HANDLER);
    }
}

fn ensure_com_clsid_registered() -> Result<(), OfficeError> {
    let exe = std::env::current_exe().map_err(OfficeError::Io)?;
    let cmd = format!("\"{}\" {OFFICE_COM_SERVER_FLAG}", exe.display());
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let clsid_path = format!(r"Software\Classes\CLSID\{BETTERDRIVE_HANDLER_CLSID}");
    let (clsid_key, _) = hkcu.create_subkey(&clsid_path)?;
    clsid_key.set_value("", &"BetterDrive Office Sync Handler")?;
    let (local_server, _) = clsid_key.create_subkey("LocalServer32")?;
    local_server.set_value("", &cmd)?;
    Ok(())
}

fn utc_iso_now() -> String {
    // Lightweight UTC `YYYY-MM-DDTHH:MM:SS` formatter (no chrono dependency needed in bd-ffi).
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}T{hour:02}:{min:02}:{sec:02}")
}

fn register_root_in_registry(root: &RootConfig) -> Result<(), OfficeError> {
    let Some(url_ns) = root.url_namespace.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    ensure_com_clsid_registered()?;

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    cleanup_legacy_onedrive_entries(&hkcu);

    // If experimental takeover is active, register directly under `Providers\OneDrive`
    // rather than recreating a competing `Providers\BetterDrive` hive.
    if is_office_takeover_enabled(&hkcu) {
        let (od_key, _) = hkcu.create_subkey(LEGACY_ONEDRIVE_PROVIDER_KEY)?;
        let scope_id = hex_scope_id(&root.root_key);
        let existing_count = od_key
            .enum_keys()
            .flatten()
            .filter(|k| k != &scope_id)
            .count();
        write_takeover_subkey(&hkcu, &od_key, &scope_id, root, existing_count)?;
        return Ok(());
    }

    let (provider_key, _) = hkcu.create_subkey(BETTERDRIVE_PROVIDER_KEY)?;
    provider_key.set_value("Handler", &BETTERDRIVE_HANDLER_CLSID)?;
    provider_key.set_value("HashAlgorithm", &"SHA512")?;
    provider_key.set_value("Version", &"1")?;
    provider_key.set_value("Flags", &0u32)?;

    let sub_name = subkey_name(&root.root_key);
    let existing_count = provider_key
        .enum_keys()
        .flatten()
        .filter(|k| k != &sub_name)
        .count();
    let (sub, _) = provider_key.create_subkey(&sub_name)?;
    let mount_str = root.mount_point.to_string_lossy().into_owned();
    sub.set_value("MountPoint", &mount_str)?;
    sub.set_value("UrlNamespace", &url_ns)?;
    sub.set_value("IsOfficeSyncIntegrationEnabled", &"1")?;
    sub.set_value("LibraryType", &root.library_type)?;
    sub.set_value("LastModifiedTime", &utc_iso_now())?;
    sub.set_value("OpcEnabled", &"0")?;
    sub.set_value("AIPIntegrationEnabled", &"0")?;
    sub.set_value("ZipItEnabled", &"1")?;
    sub.set_value("SequentialID", &existing_count.to_string())?;
    if !root.drive_remote_id.is_empty() {
        sub.set_value("GraphDriveId", &root.drive_remote_id)?;
    }
    if let Some(ref web) = root.web_url {
        if !web.is_empty() {
            sub.set_value("WebUrl", web)?;
        }
    }
    if root.library_type == "personal" {
        if let Some(ref cid) = root.cid {
            if !cid.is_empty() {
                sub.set_value("CID", cid)?;
            }
        }
    } else {
        let _ = sub.delete_value("CID");
    }
    if !root.wopi_user_id.is_empty() {
        sub.set_value("WOPIUserId", &root.wopi_user_id)?;
    }
    sub.set_value(DATA_DIR_VALUE, &root.data_dir.to_string_lossy().into_owned())?;
    Ok(())
}

fn unregister_root_from_registry(root_key: &str) -> Result<(), OfficeError> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    cleanup_legacy_onedrive_entries(&hkcu);
    if is_office_takeover_enabled(&hkcu) {
        let scope_id = hex_scope_id(root_key);
        if let Ok(od) = hkcu.open_subkey_with_flags(LEGACY_ONEDRIVE_PROVIDER_KEY, KEY_READ | KEY_WRITE) {
            if let Ok(sub) = od.open_subkey_with_flags(&scope_id, KEY_READ) {
                if let Ok(mp) = sub.get_value::<String, _>("MountPoint") {
                    if let Ok(tenants) = hkcu.open_subkey_with_flags(ONEDRIVE_BUSINESS1_TENANTS_KEY, KEY_WRITE) {
                        let _ = tenants.delete_value(&mp);
                    }
                }
                drop(sub);
                let _ = od.delete_subkey_all(&scope_id);
            }
        }
        if let Ok(sc) = hkcu.open_subkey_with_flags(ONEDRIVE_BUSINESS1_SCOPE_KEY, KEY_WRITE) {
            let _ = sc.delete_value(&scope_id);
        }
    }
    let Ok(provider_key) = hkcu.open_subkey_with_flags(BETTERDRIVE_PROVIDER_KEY, KEY_READ | KEY_WRITE) else {
        return Ok(());
    };
    let sub_name = subkey_name(root_key);
    let _ = provider_key.delete_subkey_all(&sub_name);

    let still_has_roots = provider_key.enum_keys().flatten().next().is_some();
    if !still_has_roots {
        drop(provider_key);
        let _ = hkcu.delete_subkey_all(BETTERDRIVE_PROVIDER_KEY);
        let _ = hkcu.delete_subkey_all(format!(r"Software\Classes\CLSID\{BETTERDRIVE_HANDLER_CLSID}"));
    }
    Ok(())
}

/// Loads all currently registered BetterDrive roots from HKCU into an [`OfficeCore`].
/// Fast (<0.2 ms), strictly offline, and automatically reflects newly mounted accounts.
fn load_registered_core() -> OfficeCore {
    load_registered_core_with_alg(None)
}

fn load_registered_core_with_alg(forced_alg: Option<crate::office_integration::core::HashAlgorithm>) -> OfficeCore {
    let core = OfficeCore::new();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    for (provider_path, default_alg) in [
        (BETTERDRIVE_PROVIDER_KEY, crate::office_integration::core::HashAlgorithm::Sha512),
        (
            LEGACY_ONEDRIVE_PROVIDER_KEY,
            crate::office_integration::core::HashAlgorithm::QuickXorHash,
        ),
    ] {
        let Ok(provider_key) = hkcu.open_subkey_with_flags(provider_path, KEY_READ) else {
            continue;
        };
        let effective_alg = forced_alg.clone().unwrap_or_else(|| {
            provider_key
                .get_value::<String, _>("HashAlgorithm")
                .ok()
                .map(|s| crate::office_integration::core::HashAlgorithm::from_name(&s))
                .filter(|a| *a != crate::office_integration::core::HashAlgorithm::Unknown)
                .unwrap_or(default_alg)
        });
        for name in provider_key.enum_keys().flatten() {
            let Ok(sub) = provider_key.open_subkey_with_flags(&name, KEY_READ) else {
                continue;
            };
            let Ok(mount) = sub.get_value::<String, _>("MountPoint") else {
                continue;
            };
            let Ok(data_dir) = sub.get_value::<String, _>(DATA_DIR_VALUE) else {
                continue;
            };
            if let Some(mut cfg) = RootConfig::from_data_dir(Path::new(&data_dir), PathBuf::from(&mount)) {
                if let Ok(ns) = sub.get_value::<String, _>("UrlNamespace") {
                    if !ns.is_empty() {
                        cfg.url_namespace = Some(ns);
                    }
                }
                cfg.hash_algorithm = effective_alg.clone();
                core.register_root(cfg);
            }
        }
    }
    core
}

// ----- Out-of-proc COM LocalServer32 (`IStorageProviderHandler` + `IStorageProviderPropertyHandler`) -----

#[allow(clippy::upper_case_acronyms)]
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GUID {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

impl GUID {
    const fn from_u128(v: u128) -> Self {
        Self {
            data1: (v >> 96) as u32,
            data2: (v >> 80) as u16,
            data3: (v >> 64) as u16,
            data4: (v as u64).to_be_bytes(),
        }
    }

    fn format(&self) -> String {
        format!(
            "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
            self.data1,
            self.data2,
            self.data3,
            self.data4[0],
            self.data4[1],
            self.data4[2],
            self.data4[3],
            self.data4[4],
            self.data4[5],
            self.data4[6],
            self.data4[7],
        )
    }
}

/// Appends a timestamped trace line to `%LOCALAPPDATA%\BetterDrive\office-com.log`
/// (capped at ~256 KB) for diagnosing Office COM calls without blocking.
fn com_log(msg: &str) {
    let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let dir = PathBuf::from(local_app_data).join("BetterDrive");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("office-com.log");
    let truncate = std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    if let Ok(mut f) = opts.open(&path) {
        let _ = writeln!(f, "{} [pid={}] {msg}", utc_iso_now(), std::process::id());
    }
}

#[allow(clippy::upper_case_acronyms)]
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct PROPERTYKEY {
    fmtid: GUID,
    pid: u32,
}

#[allow(clippy::upper_case_acronyms)]
#[repr(C)]
struct PROPVARIANT {
    vt: u16,
    reserved1: u16,
    reserved2: u16,
    reserved3: u16,
    data1: usize,
    data2: usize,
}

impl PROPVARIANT {
    const fn empty() -> Self {
        Self {
            vt: 0,
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            data1: 0,
            data2: 0,
        }
    }

    fn from_lpwstr(wide: &[u16]) -> Self {
        Self {
            vt: 31, // VT_LPWSTR
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            data1: wide.as_ptr() as usize,
            data2: 0,
        }
    }

    fn from_u32(val: u32) -> Self {
        Self {
            vt: 19, // VT_UI4
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            data1: val as usize,
            data2: 0,
        }
    }

    fn from_bool(val: bool) -> Self {
        Self {
            vt: 11, // VT_BOOL
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            data1: if val { 0xFFFF } else { 0 },
            data2: 0,
        }
    }

    fn from_u64(val: u64) -> Self {
        Self::from_64bit(21, val) // VT_UI8
    }

    fn from_filetime(ft: u64) -> Self {
        Self::from_64bit(64, ft) // VT_FILETIME
    }

    fn from_64bit(vt: u16, val: u64) -> Self {
        #[cfg(target_pointer_width = "64")]
        let (data1, data2) = (val as usize, 0);
        #[cfg(target_pointer_width = "32")]
        let (data1, data2) = ((val & 0xFFFF_FFFF) as usize, (val >> 32) as usize);
        Self {
            vt,
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            data1,
            data2,
        }
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        Self {
            vt: 0x1000 | 17, // VT_VECTOR | VT_UI1
            reserved1: 0,
            reserved2: 0,
            reserved3: 0,
            data1: (bytes.len() as u32) as usize,
            data2: bytes.as_ptr() as usize,
        }
    }
}

const CLSID_BETTERDRIVE_HANDLER: GUID = GUID::from_u128(0xB3773D1E_0FF1_4C0A_9A01_BE77E2D21FE0);
const CLSID_ONEDRIVE_FILECOAUTH: GUID = GUID::from_u128(0x71DCE5D6_4B57_496B_AC21_CD5B54EB93FD);
const CLSID_IN_MEMORY_PROPERTY_STORE_MARSHAL_BY_VALUE: GUID =
    GUID::from_u128(0xD4CA0E2D_6DA7_4B75_A97C_5F306F0EAEDC);
const IID_IUNKNOWN: GUID = GUID::from_u128(0x00000000_0000_0000_C000_000000000046);
const IID_ICLASS_FACTORY: GUID = GUID::from_u128(0x00000001_0000_0000_C000_000000000046);
const IID_ISTORAGE_PROVIDER_HANDLER: GUID = GUID::from_u128(0x162C6FB5_44D3_435B_903D_E613FA093FB5);
const IID_ISTORAGE_PROVIDER_PROPERTY_HANDLER: GUID = GUID::from_u128(0x301DFBE5_524C_4B0F_8B2D_21C40B3A2988);
const IID_IPROPERTY_STORE: GUID = GUID::from_u128(0x886D8EEB_8CF2_4446_8D02_CDBA1DBDCF99);

const FMTID_STORAGE_PROVIDER_1: GUID = GUID::from_u128(0xB2F9B9D6_FEC4_4DD5_94D7_8957488C807B);
const FMTID_STORAGE_PROVIDER_2: GUID = GUID::from_u128(0xFCEFF153_E839_4CF3_A9E7_EA22832094B8);
const FMTID_SHELL_PARSING: GUID = GUID::from_u128(0x28636AA6_953D_11D2_B5D6_00C04FD918D0);
const FMTID_OD_HANDSHAKE: GUID = GUID::from_u128(0x5B72E028_5CD4_4425_BD1D_8CA8B6E720D3);

const PKEY_FILE_IDENTIFIER: PROPERTYKEY = PROPERTYKEY {
    fmtid: FMTID_STORAGE_PROVIDER_1,
    pid: 3,
};
const PKEY_FILE_CHECKSUM: PROPERTYKEY = PROPERTYKEY {
    fmtid: FMTID_STORAGE_PROVIDER_1,
    pid: 5,
};
const PKEY_FILE_VERSION_BLOB: PROPERTYKEY = PROPERTYKEY {
    fmtid: FMTID_STORAGE_PROVIDER_1,
    pid: 6,
};
const PKEY_FILE_FLAGS: PROPERTYKEY = PROPERTYKEY {
    fmtid: FMTID_STORAGE_PROVIDER_1,
    pid: 8,
};
const PKEY_FILE_REMOTE_URI: PROPERTYKEY = PROPERTYKEY {
    fmtid: FMTID_STORAGE_PROVIDER_2,
    pid: 112,
};
const PKEY_PARSING_PATH: PROPERTYKEY = PROPERTYKEY {
    fmtid: FMTID_SHELL_PARSING,
    pid: 30,
};
// OneDrive first-party FileCoAuth PKEYs confirmed via live probe of `FileCoAuth.exe` 26.213.1101:
const PKEY_OD_APP_INFO_JSON: PROPERTYKEY = PROPERTYKEY {
    fmtid: FMTID_OD_HANDSHAKE,
    pid: 1,
};
const PKEY_OD_PROTOCOL_FLAG: PROPERTYKEY = PROPERTYKEY {
    fmtid: FMTID_OD_HANDSHAKE,
    pid: 2,
};
const PKEY_OD_CLOCK_JSON: PROPERTYKEY = PROPERTYKEY {
    fmtid: FMTID_OD_HANDSHAKE,
    pid: 3,
};
const PKEY_OD_HASH_AUX_1: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xA8D2AC82_B4D2_4D60_98A8_AC9B00FBD6FC),
    pid: 1,
};
const PKEY_OD_HASH_AUX_2: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xB9285BE3_CA48_45AD_A704_EE1BE2F676EB),
    pid: 1,
};
const PKEY_OD_BOOL_1: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xD774C16C_8EB7_4A9F_A197_701002F8219F),
    pid: 1,
};
const PKEY_OD_BOOL_2: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x84B7C5B5_123B_4A78_852D_C10184221311),
    pid: 1,
};
const PKEY_OD_BOOL_3: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x2F238CF3_64DB_469F_92F9_8D27DE06CE76),
    pid: 1,
};
const PKEY_OD_SYNC_STATE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x423D1B42_350D_4EF9_BAAC_EAD8B8BD1D81),
    pid: 1,
};
const PKEY_OD_CAPABILITIES: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x6082746C_9097_4A48_9775_6305CFD24ABE),
    pid: 1,
};
const PKEY_OD_FILE_GUID_VER: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x485FCA84_ED66_4761_BE8C_AA361750A450),
    pid: 1,
};
const PKEY_OD_LAST_WRITE_FT: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x58D1A70F_14A7_41AE_BFC5_75E9AD92B38B),
    pid: 1,
};
const PKEY_OD_FILE_SIZE: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x3655E475_24A7_434B_85D9_5C4DCABF16A7),
    pid: 1,
};
const PKEY_OD_EMPTY_STR_1: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xD4D0EE20_BE44_4E86_AD1D_5AF1C47817CB),
    pid: 1,
};
const PKEY_OD_ACCOUNT_CID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x95EF34FA_6E53_4D1C_9AFE_50AE76887253),
    pid: 3,
};
const PKEY_OD_EMPTY_STR_2: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x8A257434_D20D_4E35_8E7F_E9F5A7139F56),
    pid: 3,
};

const S_OK: i32 = 0;
const E_NOINTERFACE: i32 = -2147467262; // 0x80004002
const E_POINTER: i32 = -2147467261; // 0x80004003
const E_FAIL: i32 = -2147467259; // 0x80004005
const E_NOTIMPL: i32 = -2147467263; // 0x80004001
const CLASS_E_NOAGGREGATION: i32 = -2147221232; // 0x80040110
const HRESULT_FILE_NOT_FOUND: i32 = -2147024894; // 0x80070002

const COINIT_MULTITHREADED: u32 = 0x0;
const CLSCTX_INPROC_SERVER: u32 = 0x1;
const CLSCTX_LOCAL_SERVER: u32 = 0x4;
const REGCLS_MULTIPLEUSE: u32 = 0x1;

#[repr(C)]
struct IUnknownVtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

#[repr(C)]
struct IClassFactoryVtbl {
    base: IUnknownVtbl,
    create_instance: unsafe extern "system" fn(*mut c_void, *mut c_void, *const GUID, *mut *mut c_void) -> i32,
    lock_server: unsafe extern "system" fn(*mut c_void, i32) -> i32,
}

#[repr(C)]
struct IStorageProviderHandlerVtbl {
    base: IUnknownVtbl,
    get_property_handler_from_path: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32,
    get_property_handler_from_uri: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32,
    get_property_handler_from_file_id: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32,
}

#[repr(C)]
struct IStorageProviderPropertyHandlerVtbl {
    base: IUnknownVtbl,
    retrieve_properties: unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, u32, *mut *mut c_void) -> i32,
    save_properties: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32,
}

#[repr(C)]
struct IPropertyStoreVtbl {
    base: IUnknownVtbl,
    get_count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32,
    get_at: unsafe extern "system" fn(*mut c_void, u32, *mut PROPERTYKEY) -> i32,
    get_value: unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, *mut PROPVARIANT) -> i32,
    set_value: unsafe extern "system" fn(*mut c_void, *const PROPERTYKEY, *const PROPVARIANT) -> i32,
    commit: unsafe extern "system" fn(*mut c_void) -> i32,
}

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
    fn CoUninitialize();
    fn CoRegisterClassObject(
        rclsid: *const GUID,
        punk: *mut c_void,
        clsctx: u32,
        flags: u32,
        cookie: *mut u32,
    ) -> i32;
    fn CoRevokeClassObject(cookie: u32) -> i32;
    fn CoCreateInstance(
        rclsid: *const GUID,
        outer: *mut c_void,
        clsctx: u32,
        riid: *const GUID,
        ppv: *mut *mut c_void,
    ) -> i32;
    fn PropVariantClear(pvar: *mut PROPVARIANT) -> i32;
}

#[link(name = "propsys")]
extern "system" {
    fn PSCreateMemoryPropertyStore(riid: *const GUID, ppv: *mut *mut c_void) -> i32;
}

static ACTIVE_OBJECTS: AtomicUsize = AtomicUsize::new(0);
static LAST_ACTIVITY_SECS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
enum SavedProp {
    Empty,
    Str(String),
    Bool(bool),
    U32(u32),
    U64(u64),
    FileTime(u64),
    Bytes(Vec<u8>),
}

impl SavedProp {
    fn describe(&self) -> String {
        match self {
            Self::Empty => "EMPTY".into(),
            Self::Str(s) => format!("\"{s}\""),
            Self::Bool(b) => format!("bool({b})"),
            Self::U32(v) => format!("u32({v})"),
            Self::U64(v) => format!("u64({v})"),
            Self::FileTime(v) => format!("ft({v})"),
            Self::Bytes(b) => {
                let preview: String = b.iter().take(24).map(|x| format!("{x:02x}")).collect();
                let suffix = if b.len() > 24 { "..." } else { "" };
                format!("bytes({}:{preview}{suffix})", b.len())
            }
        }
    }

    unsafe fn write_to_store(&self, store: *mut c_void, ps_vtbl: &IPropertyStoreVtbl, key: &PROPERTYKEY) {
        match self {
            Self::Empty => {
                let pv = PROPVARIANT::empty();
                let _ = (ps_vtbl.set_value)(store, key, &pv);
            }
            Self::Str(s) => {
                let w = wide(s);
                let pv = PROPVARIANT::from_lpwstr(&w);
                let _ = (ps_vtbl.set_value)(store, key, &pv);
            }
            Self::Bool(b) => {
                let pv = PROPVARIANT::from_bool(*b);
                let _ = (ps_vtbl.set_value)(store, key, &pv);
            }
            Self::U32(v) => {
                let pv = PROPVARIANT::from_u32(*v);
                let _ = (ps_vtbl.set_value)(store, key, &pv);
            }
            Self::U64(v) => {
                let pv = PROPVARIANT::from_u64(*v);
                let _ = (ps_vtbl.set_value)(store, key, &pv);
            }
            Self::FileTime(v) => {
                let pv = PROPVARIANT::from_filetime(*v);
                let _ = (ps_vtbl.set_value)(store, key, &pv);
            }
            Self::Bytes(b) => {
                let pv = PROPVARIANT::from_bytes(b);
                let _ = (ps_vtbl.set_value)(store, key, &pv);
            }
        }
    }

    unsafe fn from_propvariant(pv: &PROPVARIANT) -> Option<Self> {
        match pv.vt {
            0 => Some(Self::Empty),
            11 => Some(Self::Bool((pv.data1 as i16) != 0)),
            3 | 19 => Some(Self::U32(pv.data1 as u32)),
            20 | 21 => Some(Self::U64(read_64bit(pv))),
            64 => Some(Self::FileTime(read_64bit(pv))),
            8 | 31 => Some(Self::Str(from_lpcwstr(pv.data1 as *const u16).unwrap_or_default())),
            0x1011 | 65 => {
                let len = (pv.data1 as u32) as usize;
                let ptr = pv.data2 as *const u8;
                if ptr.is_null() || len == 0 {
                    Some(Self::Bytes(Vec::new()))
                } else {
                    Some(Self::Bytes(std::slice::from_raw_parts(ptr, len).to_vec()))
                }
            }
            _ => None,
        }
    }
}

fn read_64bit(pv: &PROPVARIANT) -> u64 {
    #[cfg(target_pointer_width = "64")]
    {
        pv.data1 as u64
    }
    #[cfg(target_pointer_width = "32")]
    {
        (pv.data1 as u64) | ((pv.data2 as u64) << 32)
    }
}

type SavedPropMap = HashMap<String, HashMap<PROPERTYKEY, SavedProp>>;

fn saved_props() -> &'static RwLock<SavedPropMap> {
    static MAP: OnceLock<RwLock<SavedPropMap>> = OnceLock::new();
    MAP.get_or_init(|| RwLock::new(HashMap::new()))
}

fn cache_key_for_props(props: &OfficeFileProps) -> String {
    if !props.local_path.is_empty() {
        props.local_path.to_ascii_lowercase()
    } else {
        props.remote_uri.to_ascii_lowercase()
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn touch_activity() {
    LAST_ACTIVITY_SECS.store(now_secs(), Ordering::Relaxed);
}

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

unsafe fn from_lpcwstr(ptr: *const u16) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    Some(String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len)))
}

// ----- PropertyHandler COM object -----

#[repr(C)]
struct PropertyHandlerObj {
    vtbl: *const IStorageProviderPropertyHandlerVtbl,
    refs: AtomicU32,
    props: OfficeFileProps,
}

static PROPERTY_HANDLER_VTBL: IStorageProviderPropertyHandlerVtbl = IStorageProviderPropertyHandlerVtbl {
    base: IUnknownVtbl {
        query_interface: ph_query_interface,
        add_ref: ph_add_ref,
        release: ph_release,
    },
    retrieve_properties: ph_retrieve_properties,
    save_properties: ph_save_properties,
};

impl PropertyHandlerObj {
    fn into_raw(props: OfficeFileProps) -> *mut c_void {
        ACTIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
        touch_activity();
        Box::into_raw(Box::new(Self {
            vtbl: &PROPERTY_HANDLER_VTBL,
            refs: AtomicU32::new(1),
            props,
        }))
        .cast()
    }
}

unsafe extern "system" fn ph_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    *ppv = std::ptr::null_mut();
    if riid.is_null() {
        return E_POINTER;
    }
    let iid = *riid;
    if iid == IID_IUNKNOWN || iid == IID_ISTORAGE_PROVIDER_PROPERTY_HANDLER {
        ph_add_ref(this);
        *ppv = this;
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn ph_add_ref(this: *mut c_void) -> u32 {
    let obj = &*(this as *const PropertyHandlerObj);
    obj.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn ph_release(this: *mut c_void) -> u32 {
    let obj = &*(this as *const PropertyHandlerObj);
    let prev = obj.refs.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        drop(Box::from_raw(this as *mut PropertyHandlerObj));
        ACTIVE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
        touch_activity();
    }
    prev - 1
}

unsafe extern "system" fn ph_retrieve_properties(
    this: *mut c_void,
    keys: *const PROPERTYKEY,
    count: u32,
    pp_store: *mut *mut c_void,
) -> i32 {
    touch_activity();
    if pp_store.is_null() {
        return E_POINTER;
    }
    *pp_store = std::ptr::null_mut();

    let mut store: *mut c_void = std::ptr::null_mut();
    let mut hr = CoCreateInstance(
        &CLSID_IN_MEMORY_PROPERTY_STORE_MARSHAL_BY_VALUE,
        std::ptr::null_mut(),
        CLSCTX_INPROC_SERVER,
        &IID_IPROPERTY_STORE,
        &mut store,
    );
    if hr < 0 || store.is_null() {
        hr = PSCreateMemoryPropertyStore(&IID_IPROPERTY_STORE, &mut store);
    }
    if hr < 0 || store.is_null() {
        com_log(&format!("RetrieveProperties: failed to create property store hr=0x{:08x}", hr as u32));
        return if hr < 0 { hr } else { E_FAIL };
    }

    let obj = &*(this as *const PropertyHandlerObj);
    let ps_vtbl = &*(*(store as *const *const IPropertyStoreVtbl));
    let requested: &[PROPERTYKEY] = if !keys.is_null() && count > 0 {
        std::slice::from_raw_parts(keys, count as usize)
    } else {
        &[PKEY_FILE_REMOTE_URI, PKEY_FILE_CHECKSUM, PKEY_FILE_IDENTIFIER, PKEY_FILE_FLAGS]
    };

    let cache_key = cache_key_for_props(&obj.props);
    let cached_file_props: HashMap<PROPERTYKEY, SavedProp> = saved_props()
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .get(&cache_key)
        .cloned()
        .unwrap_or_default();

    let mut summary = Vec::with_capacity(requested.len());
    for key in requested {
        if let Some(saved) = cached_file_props.get(key) {
            saved.write_to_store(store, ps_vtbl, key);
            summary.push(format!("SAVED({},{})={}", key.fmtid.format(), key.pid, saved.describe()));
        } else if *key == PKEY_FILE_REMOTE_URI && !obj.props.remote_uri.is_empty() {
            let w = wide(&obj.props.remote_uri);
            let pv = PROPVARIANT::from_lpwstr(&w);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push(format!("RemoteUri={}", obj.props.remote_uri));
        } else if *key == PKEY_FILE_CHECKSUM && !obj.props.hash.is_empty() {
            let pv = PROPVARIANT::from_bytes(&obj.props.hash);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push(format!("Checksum({}B,{})", obj.props.hash.len(), obj.props.hash_algorithm));
        } else if *key == PKEY_FILE_IDENTIFIER && !obj.props.file_identifier.is_empty() {
            let w = wide(&obj.props.file_identifier);
            let pv = PROPVARIANT::from_lpwstr(&w);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push(format!("FileId={}", obj.props.file_identifier));
        } else if *key == PKEY_FILE_VERSION_BLOB {
            // Never fabricate a fake SharePoint Cobalt waterline — leave EMPTY until
            // Office itself persists a real waterline via `SaveProperties`.
            let empty = PROPVARIANT::empty();
            let _ = (ps_vtbl.set_value)(store, key, &empty);
            summary.push("VerBlob=EMPTY".into());
        } else if *key == PKEY_FILE_FLAGS {
            let flags = u32::from(obj.props.supports_coauth);
            let pv = PROPVARIANT::from_u32(flags);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push(format!("Flags=0x{flags:x}"));
        } else if *key == PKEY_PARSING_PATH && !obj.props.local_path.is_empty() {
            let w = wide(&obj.props.local_path);
            let pv = PROPVARIANT::from_lpwstr(&w);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push("ParsingPath".into());
        } else if *key == PKEY_OD_PROTOCOL_FLAG {
            let pv = PROPVARIANT::from_u32(1);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push("OdProto=1".into());
        } else if *key == PKEY_OD_APP_INFO_JSON {
            let inst_type = if obj.props.library_type.is_empty() {
                "mysite"
            } else {
                obj.props.library_type.as_str()
            };
            let dev_id = crate::office_integration::core::deterministic_uuid("betterdrive-device-id");
            let orig_id = crate::office_integration::core::deterministic_uuid(&format!("orig:{}", obj.props.cid));
            let office_orig_id =
                crate::office_integration::core::deterministic_uuid(&format!("office-orig:{}", obj.props.cid));
            let json = format!(
                "{{\"app_binary_version\" : \"26.213.1101.0009\",\"app_name\" : \"onedrive.exe\",\"app_protocol_version\" : 10,\"reserved-OfficeOriginatorId\" : \"{{{office_orig_id}}}\",\"reserved-deviceid\" : \"{{{dev_id}}}\",\"reserved-instancetype\" : \"{inst_type}\",\"reserved-isOfflineHandler\" : 1,\"reserved-ocsramp\" : 1,\"reserved-originatorid\" : \"{{{orig_id}}}\"}}"
            );
            let w = wide(&json);
            let pv = PROPVARIANT::from_lpwstr(&w);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push(format!("OdJson({inst_type})"));
        } else if *key == PKEY_OD_HASH_AUX_1 || *key == PKEY_OD_HASH_AUX_2 {
            let zeros = [0u8; 20];
            let pv = PROPVARIANT::from_bytes(&zeros);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push("AuxHash(20B)".into());
        } else if *key == PKEY_OD_BOOL_1 || *key == PKEY_OD_BOOL_2 || *key == PKEY_OD_BOOL_3 {
            let pv = PROPVARIANT::from_bool(false);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push("Bool=false".into());
        } else if *key == PKEY_OD_SYNC_STATE {
            let pv = PROPVARIANT::from_u32(1);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push("SyncState=1".into());
        } else if *key == PKEY_OD_CAPABILITIES {
            let pv = PROPVARIANT::from_u32(7);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push("Caps=7".into());
        } else if *key == PKEY_OD_FILE_GUID_VER {
            let mut blob = [0u8; 24];
            blob[..16].copy_from_slice(&crate::office_integration::core::file_guid_bytes(
                &obj.props.file_identifier,
            ));
            let ui_ver = obj.props.etag_version.max(1).saturating_mul(512);
            blob[16..24].copy_from_slice(&ui_ver.to_le_bytes());
            let pv = PROPVARIANT::from_bytes(&blob);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push(format!("GuidVer(24B,v={})", obj.props.etag_version));
        } else if *key == PKEY_OD_LAST_WRITE_FT && obj.props.last_write_filetime > 0 {
            let pv = PROPVARIANT::from_filetime(obj.props.last_write_filetime);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push(format!("FT={}", obj.props.last_write_filetime));
        } else if *key == PKEY_OD_FILE_SIZE {
            let pv = PROPVARIANT::from_u64(obj.props.file_size);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push(format!("Size={}", obj.props.file_size));
        } else if *key == PKEY_OD_ACCOUNT_CID && !obj.props.cid.is_empty() {
            let w = wide(&obj.props.cid);
            let pv = PROPVARIANT::from_lpwstr(&w);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push(format!("Cid={}", obj.props.cid));
        } else if *key == PKEY_OD_EMPTY_STR_1 || *key == PKEY_OD_EMPTY_STR_2 {
            let w = wide("");
            let pv = PROPVARIANT::from_lpwstr(&w);
            let _ = (ps_vtbl.set_value)(store, key, &pv);
            summary.push("EmptyStr".into());
        } else {
            let empty = PROPVARIANT::empty();
            let _ = (ps_vtbl.set_value)(store, key, &empty);
            summary.push(format!("EMPTY({},{})", key.fmtid.format(), key.pid));
        }
    }
    com_log(&format!("RetrieveProperties(count={count}) => [{}]", summary.join(", ")));

    *pp_store = store;
    S_OK
}

unsafe extern "system" fn ph_save_properties(this: *mut c_void, store: *mut c_void) -> i32 {
    touch_activity();
    if store.is_null() {
        com_log("SaveProperties(null) => S_OK");
        return S_OK;
    }
    let obj = &*(this as *const PropertyHandlerObj);
    let ps_vtbl = &*(*(store as *const *const IPropertyStoreVtbl));
    let mut count = 0u32;
    let hr = (ps_vtbl.get_count)(store, &mut count);
    if hr < 0 {
        com_log(&format!("SaveProperties: GetCount failed hr=0x{:08x}", hr as u32));
        return S_OK;
    }
    let cache_key = cache_key_for_props(&obj.props);
    let mut logged = Vec::with_capacity(count as usize);
    let mut map = saved_props().write().unwrap_or_else(|p| p.into_inner());
    let entry = map.entry(cache_key).or_default();
    for i in 0..count {
        let mut pkey = PROPERTYKEY {
            fmtid: GUID::from_u128(0),
            pid: 0,
        };
        if (ps_vtbl.get_at)(store, i, &mut pkey) < 0 {
            continue;
        }
        let mut pv = PROPVARIANT::empty();
        if (ps_vtbl.get_value)(store, &pkey, &mut pv) >= 0 {
            if let Some(saved) = SavedProp::from_propvariant(&pv) {
                logged.push(format!("({},{}={})", pkey.fmtid.format(), pkey.pid, saved.describe()));
                // Only cache round-trip metadata properties (never overwrite the bidirectional
                // `PKEY_OD_APP_INFO_JSON` handshake where Office sends `excel.exe`/`winword.exe`
                // and expects back `onedrive.exe` capabilities on `RetrieveProperties`).
                let should_cache = pkey == PKEY_OD_CLOCK_JSON
                    || pkey == PKEY_FILE_VERSION_BLOB
                    || pkey == PKEY_OD_FILE_GUID_VER;
                if should_cache && !matches!(saved, SavedProp::Empty) {
                    entry.insert(pkey, saved);
                }
            } else {
                logged.push(format!("({},{}=vt:0x{:x})", pkey.fmtid.format(), pkey.pid, pv.vt));
            }
            let _ = PropVariantClear(&mut pv);
        }
    }
    com_log(&format!("SaveProperties(count={count}) => [{}]", logged.join(", ")));
    S_OK
}

// ----- StorageProviderHandler COM object -----

#[repr(C)]
struct StorageProviderHandlerObj {
    vtbl: *const IStorageProviderHandlerVtbl,
    refs: AtomicU32,
    /// `true` when instantiated via OneDrive's first-party FileCoAuth CLSID
    /// (`{71DCE5D6-...}`), which uses raw 20-byte `QuickXorHash`.
    onedrive_mode: bool,
}

static HANDLER_VTBL: IStorageProviderHandlerVtbl = IStorageProviderHandlerVtbl {
    base: IUnknownVtbl {
        query_interface: h_query_interface,
        add_ref: h_add_ref,
        release: h_release,
    },
    get_property_handler_from_path: h_from_path,
    get_property_handler_from_uri: h_from_uri,
    get_property_handler_from_file_id: h_from_file_id,
};

impl StorageProviderHandlerObj {
    fn into_raw(onedrive_mode: bool) -> *mut c_void {
        ACTIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
        touch_activity();
        Box::into_raw(Box::new(Self {
            vtbl: &HANDLER_VTBL,
            refs: AtomicU32::new(1),
            onedrive_mode,
        }))
        .cast()
    }
}

unsafe extern "system" fn h_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    *ppv = std::ptr::null_mut();
    if riid.is_null() {
        return E_POINTER;
    }
    let iid = *riid;
    if iid == IID_IUNKNOWN || iid == IID_ISTORAGE_PROVIDER_HANDLER {
        h_add_ref(this);
        *ppv = this;
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn h_add_ref(this: *mut c_void) -> u32 {
    let obj = &*(this as *const StorageProviderHandlerObj);
    obj.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn h_release(this: *mut c_void) -> u32 {
    let obj = &*(this as *const StorageProviderHandlerObj);
    let prev = obj.refs.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        drop(Box::from_raw(this as *mut StorageProviderHandlerObj));
        ACTIVE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
        touch_activity();
    }
    prev - 1
}

unsafe extern "system" fn h_from_path(
    this: *mut c_void,
    path: *const u16,
    pp_handler: *mut *mut c_void,
) -> i32 {
    touch_activity();
    if pp_handler.is_null() {
        return E_POINTER;
    }
    *pp_handler = std::ptr::null_mut();
    let Some(path_str) = from_lpcwstr(path) else {
        return E_POINTER;
    };
    let obj = &*(this as *const StorageProviderHandlerObj);
    let local = Path::new(&path_str);
    let core = if obj.onedrive_mode {
        load_registered_core_with_alg(Some(crate::office_integration::core::HashAlgorithm::QuickXorHash))
    } else {
        load_registered_core()
    };
    let tag = if obj.onedrive_mode { "OneDriveCLSID" } else { "BetterDriveCLSID" };
    match core.props_for_path(local) {
        Ok(Some(props)) => {
            com_log(&format!("[{tag}] FromPath(\"{path_str}\") => S_OK uri=\"{}\"", props.remote_uri));
            *pp_handler = PropertyHandlerObj::into_raw(props);
            S_OK
        }
        Ok(None) => {
            com_log(&format!(
                "[{tag}] FromPath(\"{path_str}\") => NOT_FOUND (matched_root={})",
                core.match_root(local).is_some()
            ));
            HRESULT_FILE_NOT_FOUND
        }
        Err(e) => {
            com_log(&format!("[{tag}] FromPath(\"{path_str}\") => ERR {e}"));
            HRESULT_FILE_NOT_FOUND
        }
    }
}

unsafe extern "system" fn h_from_uri(
    this: *mut c_void,
    uri: *const u16,
    pp_handler: *mut *mut c_void,
) -> i32 {
    touch_activity();
    if pp_handler.is_null() {
        return E_POINTER;
    }
    *pp_handler = std::ptr::null_mut();
    let Some(uri_str) = from_lpcwstr(uri) else {
        return E_POINTER;
    };
    let obj = &*(this as *const StorageProviderHandlerObj);
    let core = if obj.onedrive_mode {
        load_registered_core_with_alg(Some(crate::office_integration::core::HashAlgorithm::QuickXorHash))
    } else {
        load_registered_core()
    };
    let tag = if obj.onedrive_mode { "OneDriveCLSID" } else { "BetterDriveCLSID" };
    match core.props_for_uri(&uri_str) {
        Ok(Some(props)) => {
            com_log(&format!("[{tag}] FromUri(\"{uri_str}\") => S_OK"));
            *pp_handler = PropertyHandlerObj::into_raw(props);
            S_OK
        }
        Ok(None) => {
            com_log(&format!("[{tag}] FromUri(\"{uri_str}\") => NOT_FOUND"));
            HRESULT_FILE_NOT_FOUND
        }
        Err(e) => {
            com_log(&format!("[{tag}] FromUri(\"{uri_str}\") => ERR {e}"));
            HRESULT_FILE_NOT_FOUND
        }
    }
}

unsafe extern "system" fn h_from_file_id(
    _this: *mut c_void,
    file_id: *const u16,
    pp_handler: *mut *mut c_void,
) -> i32 {
    touch_activity();
    if pp_handler.is_null() {
        return E_POINTER;
    }
    *pp_handler = std::ptr::null_mut();
    let id_str = from_lpcwstr(file_id).unwrap_or_default();
    com_log(&format!("FromFileId(\"{id_str}\") => E_NOTIMPL"));
    E_NOTIMPL
}

// ----- ClassFactory COM object -----

#[repr(C)]
struct ClassFactoryObj {
    vtbl: *const IClassFactoryVtbl,
    refs: AtomicU32,
    onedrive_mode: bool,
    clsid_label: &'static str,
}

static CLASS_FACTORY_VTBL: IClassFactoryVtbl = IClassFactoryVtbl {
    base: IUnknownVtbl {
        query_interface: cf_query_interface,
        add_ref: cf_add_ref,
        release: cf_release,
    },
    create_instance: cf_create_instance,
    lock_server: cf_lock_server,
};

unsafe extern "system" fn cf_query_interface(
    this: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    *ppv = std::ptr::null_mut();
    if riid.is_null() {
        return E_POINTER;
    }
    let iid = *riid;
    if iid == IID_IUNKNOWN || iid == IID_ICLASS_FACTORY {
        cf_add_ref(this);
        *ppv = this;
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn cf_add_ref(this: *mut c_void) -> u32 {
    let obj = &*(this as *const ClassFactoryObj);
    obj.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn cf_release(this: *mut c_void) -> u32 {
    let obj = &*(this as *const ClassFactoryObj);
    let prev = obj.refs.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        drop(Box::from_raw(this as *mut ClassFactoryObj));
    }
    prev - 1
}

unsafe extern "system" fn cf_create_instance(
    this: *mut c_void,
    outer: *mut c_void,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> i32 {
    if ppv.is_null() {
        return E_POINTER;
    }
    *ppv = std::ptr::null_mut();
    if !outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    let cf = &*(this as *const ClassFactoryObj);
    let iid = if riid.is_null() {
        GUID::from_u128(0)
    } else {
        *riid
    };
    if cf.clsid_label != "BetterDrive" && cf.clsid_label != "SyncEngineFileInfoProvider" {
        com_log(&format!("CreateInstance clsid={} riid={}", cf.clsid_label, iid.format()));
    }
    let handler = StorageProviderHandlerObj::into_raw(cf.onedrive_mode);
    let hr = h_query_interface(handler, riid, ppv);
    h_release(handler);
    hr
}

unsafe extern "system" fn cf_lock_server(_this: *mut c_void, lock: i32) -> i32 {
    if lock != 0 {
        ACTIVE_OBJECTS.fetch_add(1, Ordering::Relaxed);
    } else {
        ACTIVE_OBJECTS.fetch_sub(1, Ordering::Relaxed);
    }
    touch_activity();
    S_OK
}

/// Entry point for `betterdrive-app.exe --office-com-server`.
///
/// Registers our `IStorageProviderHandler` class factory with COM (`LocalServer32`)
/// and serves Office metadata requests until idle for [`COM_IDLE_TIMEOUT_SECS`].
pub fn run_com_server() {
    touch_activity();
    com_log("COM server starting");
    unsafe {
        let hr = CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED);
        if hr < 0 {
            com_log(&format!("CoInitializeEx failed hr=0x{:08x}", hr as u32));
            return;
        }
        let mut registered: Vec<(*mut ClassFactoryObj, u32)> = Vec::new();
        let specs: Vec<(&'static str, GUID, bool)> = std::iter::once(("BetterDrive", CLSID_BETTERDRIVE_HANDLER, false))
            .chain(TAKEOVER_CLSIDS.iter().map(|(label, _, guid)| (*label, *guid, true)))
            .collect();
        let mut status_parts = Vec::with_capacity(specs.len());
        for (label, clsid, onedrive_mode) in specs {
            let factory = Box::into_raw(Box::new(ClassFactoryObj {
                vtbl: &CLASS_FACTORY_VTBL,
                refs: AtomicU32::new(1),
                onedrive_mode,
                clsid_label: label,
            }));
            let mut cookie = 0u32;
            let reg = CoRegisterClassObject(
                &clsid,
                factory.cast(),
                CLSCTX_LOCAL_SERVER,
                REGCLS_MULTIPLEUSE,
                &mut cookie,
            );
            status_parts.push(format!("{label}=0x{:08x}({cookie})", reg as u32));
            if reg >= 0 {
                registered.push((factory, cookie));
            } else {
                cf_release(factory.cast());
            }
        }
        com_log(&format!("CoRegisterClassObject [{}]", status_parts.join(", ")));
        if !registered.is_empty() {
            loop {
                std::thread::sleep(Duration::from_millis(500));
                if ACTIVE_OBJECTS.load(Ordering::Acquire) == 0
                    && now_secs().saturating_sub(LAST_ACTIVITY_SECS.load(Ordering::Relaxed)) >= COM_IDLE_TIMEOUT_SECS
                {
                    break;
                }
            }
            for (factory, cookie) in registered {
                let _ = CoRevokeClassObject(cookie);
                cf_release(factory.cast());
            }
        }
        CoUninitialize();
        com_log("COM server exiting (idle)");
    }
}
