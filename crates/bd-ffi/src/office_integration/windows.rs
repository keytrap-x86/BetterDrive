//! Windows Microsoft Office AutoSave & Co-Authoring integration.
//!
//! BetterDrive opens synced Office documents (`.docx`, `.docm`, `.xlsx`, `.xlsm`,
//! `.xlsb`, `.pptx`, `.pptm`) directly in desktop Word, Excel, and PowerPoint via
//! Microsoft's documented Office URI scheme (`ms-word:ofe|u|https://...`,
//! `ms-excel:ofe|u|https://...`, `ms-powerpoint:ofe|u|https://...`).
//!
//! Why Office URI schemes instead of emulating OneDrive's private `FileCoAuth.exe` COM server:
//! - Office talks directly to SharePoint/OneDrive over HTTPS/Cobalt with AutoSave ON,
//!   instant saves, real-time co-authoring, comments, and Version History.
//! - Zero dependency on the official Microsoft OneDrive client (works with or without it).
//! - Zero interference with official OneDrive folders or undocumented Office COM GUIDs.
//! - Automatically falls back to opening locally when a file is a brand-new 0-byte file,
//!   has unsynced local edits, is not yet synced, or when the PC is offline.

use std::path::Path;

use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
use winreg::RegKey;

use crate::office_integration::core::{
    build_office_open_uri, build_office_view_uri, office_uri_scheme, OfficeCore, OfficeError, OfficeFileProps,
    RootConfig,
};
use crate::office_integration::OfficeIntegration;

/// Legacy CLI flag retained as a safe no-op for older COM registrations until cleaned up.
pub const OFFICE_COM_SERVER_FLAG: &str = "--office-com-server";
/// Legacy CLI flag retained so scripts/users can still invoke cleanup cleanly.
pub const OFFICE_TAKEOVER_OFF_FLAG: &str = "--office-takeover-off";

const BETTERDRIVE_HANDLER_CLSID: &str = "{B3773D1E-0FF1-4C0A-9A01-BE77E2D21FE0}";
const BETTERDRIVE_PROVIDER_KEY: &str = r"SOFTWARE\SyncEngines\Providers\BetterDrive";
const LEGACY_ONEDRIVE_PROVIDER_KEY: &str = r"SOFTWARE\SyncEngines\Providers\OneDrive";
const ONEDRIVE_BUSINESS1_SCOPE_KEY: &str =
    r"SOFTWARE\Microsoft\OneDrive\Accounts\Business1\ScopeIdToMountPointPathCache";
const ONEDRIVE_BUSINESS1_TENANTS_KEY: &str = r"SOFTWARE\Microsoft\OneDrive\Accounts\Business1\Tenants\BetterDrive";
const LEGACY_SUBKEY_PREFIX: &str = "BetterDrive_";
const LEGACY_ORIGINAL_HANDLER_VALUE: &str = "BetterDriveOriginalHandler";
const TAKEOVER_MARKER_VALUE: &str = "BetterDriveTakeover";
const OFFICIAL_ONEDRIVE_HANDLER: &str = "{71DCE5D6-4B57-496B-AC21-CD5B54EB93FD}";

const LEGACY_TAKEOVER_CLSIDS: &[&str] = &[
    "{71DCE5D6-4B57-496B-AC21-CD5B54EB93FD}",
    "{3A308EFE-656D-46BB-9963-0A41C0D6BCA2}",
    "{544C4C52-DE0B-4D14-9510-21745381D5CA}",
    "{9489FEB2-1925-4D01-B788-6D912C70F7F2}",
    "{94269C4E-071A-4116-90E6-52E557067E4E}",
    "{9BE266B4-A97C-486E-B993-EAEBAA798D69}",
    "{A926714B-7BFC-4D08-A035-80021395FFA8}",
];

/// Cloud Files attribute indicating a dehydrated (cloud-only) placeholder.
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

/// Decision returned by [`resolve_office_open_uri`] when opening an Office file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OfficeOpenDecision {
    /// Open directly in desktop Office with AutoSave ON via `ms-word:` / `ms-excel:` / `ms-powerpoint:`.
    OpenCloudUri(String),
    /// Open the local file directly, with a short diagnostic reason string.
    OpenLocal(&'static str),
}

/// Decides whether `local_path` (inside `mount_point`, backed by `data_dir`) can be
/// safely opened directly in desktop Word/Excel/PowerPoint via the Office URI scheme
/// with AutoSave ON, or must fall back to opening locally.
///
/// Strictly zero network I/O: reads only `state.db`, `account.json`, `library.json`,
/// and (for hydrated files) hashes the local file to protect unsynced local edits.
pub fn resolve_office_open_uri(data_dir: &Path, mount_point: &Path, local_path: &Path) -> OfficeOpenDecision {
    resolve_office_open_uri_with_sync_state(data_dir, mount_point, local_path, false)
}

/// Same as [`resolve_office_open_uri`], accepting `cloud_in_sync` from Windows Cloud Files
/// (`CF_IN_SYNC_STATE_IN_SYNC && ModifiedDataSize == 0`) so hydrated placeholders with zero
/// local modifications open directly in cloud AutoSave mode even when SharePoint's server-side
/// OOXML property promotion changed the remote size/hash after upload.
pub fn resolve_office_open_uri_with_sync_state(
    data_dir: &Path,
    mount_point: &Path,
    local_path: &Path,
    cloud_in_sync: bool,
) -> OfficeOpenDecision {
    let Some(name) = local_path.file_name().and_then(|n| n.to_str()) else {
        return OfficeOpenDecision::OpenLocal("no_filename");
    };
    if office_uri_scheme(name).is_none() {
        return OfficeOpenDecision::OpenLocal("not_office_ext");
    }

    let Ok(meta) = std::fs::symlink_metadata(local_path) else {
        return OfficeOpenDecision::OpenLocal("missing_local");
    };
    if !meta.is_file() {
        return OfficeOpenDecision::OpenLocal("not_file");
    }

    use std::os::windows::fs::MetadataExt as _;
    let dehydrated = meta.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0;
    // Newly created 0-byte Explorer files (`Right-click → New → Word/Excel/PowerPoint`)
    // are not valid OOXML archives yet and fail in SharePoint Cobalt: open locally first.
    if !dehydrated && meta.len() == 0 {
        return OfficeOpenDecision::OpenLocal("zero_bytes_local");
    }

    let Some(root) = RootConfig::from_data_dir(data_dir, mount_point.to_path_buf()) else {
        return OfficeOpenDecision::OpenLocal("no_root_config");
    };
    let core = OfficeCore::new();
    core.register_root(root);

    let Ok(Some(target)) = core.open_target_for_path(local_path) else {
        return OfficeOpenDecision::OpenLocal("not_in_db");
    };
    if target.file_size == 0 {
        return OfficeOpenDecision::OpenLocal("zero_bytes_remote");
    }

    // For hydrated files not already verified in-sync by Windows Cloud Files, verify
    // the bytes on disk match the last synced server QuickXorHash so unsynced offline
    // edits are NEVER bypassed or lost.
    if !dehydrated && !cloud_in_sync {
        let Some(expected_b64) = target.quick_xor_hash_b64.as_deref() else {
            return OfficeOpenDecision::OpenLocal("missing_remote_hash");
        };
        if !bd_hash::hash_file(local_path).is_ok_and(|actual| actual == expected_b64) {
            return OfficeOpenDecision::OpenLocal("unsynced_local_edits");
        }
    }

    let uri = if target.read_only {
        build_office_view_uri(&target.remote_uri, name)
    } else {
        build_office_open_uri(&target.remote_uri, name)
    };
    match uri {
        Some(uri) => OfficeOpenDecision::OpenCloudUri(uri),
        None => OfficeOpenDecision::OpenLocal("uri_build_failed"),
    }
}

/// Cleans up all legacy COM/SyncEngines registry keys left behind by experimental
/// v0.3.14–v0.3.22 builds (including `Providers\BetterDrive`, `Providers\OneDrive`
/// takeover subkeys, `ScopeIdToMountPointPathCache`, `Tenants\BetterDrive`, and
/// HKCU CLSID overrides), safely restoring official OneDrive if present.
pub fn cleanup_legacy_office_registries() {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);

    // 1. Remove BetterDrive's standalone COM CLSID and SyncEngines provider hive.
    let _ = hkcu.delete_subkey_all(BETTERDRIVE_PROVIDER_KEY);
    let _ = hkcu.delete_subkey_all(format!(r"Software\Classes\CLSID\{BETTERDRIVE_HANDLER_CLSID}"));

    // 2. Remove any HKCU FileCoAuth CLSID overrides marked by BetterDrive.
    for clsid in LEGACY_TAKEOVER_CLSIDS {
        let clsid_path = format!(r"Software\Classes\CLSID\{clsid}");
        if let Ok(k) = hkcu.open_subkey_with_flags(&clsid_path, KEY_READ) {
            if k.get_value::<String, _>(TAKEOVER_MARKER_VALUE).is_ok() {
                drop(k);
                let _ = hkcu.delete_subkey_all(&clsid_path);
            }
        }
    }

    // 3. Remove BetterDrive subkeys under `Providers\OneDrive`, `ScopeIdToMountPointPathCache`,
    //    and `Tenants\BetterDrive`, and restore official OneDrive's `Handler` if overwritten.
    let _ = hkcu.delete_subkey_all(ONEDRIVE_BUSINESS1_TENANTS_KEY);
    let scope_cache = hkcu
        .open_subkey_with_flags(ONEDRIVE_BUSINESS1_SCOPE_KEY, KEY_READ | KEY_WRITE)
        .ok();
    if let Ok(od) = hkcu.open_subkey_with_flags(LEGACY_ONEDRIVE_PROVIDER_KEY, KEY_READ | KEY_WRITE) {
        let ours: Vec<String> = od
            .enum_keys()
            .flatten()
            .filter(|sub| {
                sub.starts_with(LEGACY_SUBKEY_PREFIX)
                    || od
                        .open_subkey_with_flags(sub, KEY_READ)
                        .is_ok_and(|k| k.get_value::<String, _>(TAKEOVER_MARKER_VALUE).is_ok())
            })
            .collect();
        for sub in ours {
            let _ = od.delete_subkey_all(&sub);
            if let Some(ref sc) = scope_cache {
                let _ = sc.delete_value(&sub);
            }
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
}

fn account_json_has_web_url(data_dir: &Path) -> bool {
    std::fs::read(data_dir.join(crate::ACCOUNT_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| v["webUrl"].as_str().map(|s| !s.trim().is_empty()))
        .unwrap_or(false)
}

/// Ensures legacy COM takeover keys are cleaned up when a BetterDrive root mounts.
/// Returns `Ok(false)` when `account.json` lacks a cached `webUrl` (e.g. upgraded
/// pre-coauthoring profiles, including Personal OneDrive accounts migrated to
/// `my.microsoftpersonalcontent.com`) so the mount engine refreshes `drive_info()` once.
pub fn register_betterdrive_root(data_dir: &Path, mount_point: &Path) -> Result<bool, OfficeError> {
    cleanup_legacy_office_registries();
    let has_ns = RootConfig::from_data_dir(data_dir, mount_point.to_owned())
        .and_then(|r| r.url_namespace)
        .is_some_and(|ns| !ns.is_empty());
    Ok(has_ns && account_json_has_web_url(data_dir))
}

/// Cleans up legacy Office COM registry entries when a BetterDrive root unmounts.
pub fn unregister_betterdrive_root(_data_dir: &Path) -> Result<(), OfficeError> {
    cleanup_legacy_office_registries();
    Ok(())
}

/// Legacy `--office-takeover-off` entry point: cleans up all legacy COM registry overrides.
pub fn disable_office_takeover() -> Result<(), OfficeError> {
    cleanup_legacy_office_registries();
    Ok(())
}

/// Legacy `--office-com-server` entry point: immediately cleans up stale COM keys and exits.
pub fn run_com_server() {
    cleanup_legacy_office_registries();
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
        Self {
            core: OfficeCore::new(),
        }
    }

    pub fn core(&self) -> &OfficeCore {
        &self.core
    }
}

impl OfficeIntegration for WindowsOfficeIntegration {
    fn register_root(&self, root: &RootConfig) -> Result<(), OfficeError> {
        self.core.register_root(root.clone());
        cleanup_legacy_office_registries();
        Ok(())
    }

    fn unregister_root(&self, root_key: &str) -> Result<(), OfficeError> {
        self.core.unregister_root(root_key);
        Ok(())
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use bd_model::{AccountKind, RemoteChange, RemoteItem};
    use bd_store::Store;

    fn setup_fixture(
        dir: &Path,
        filename: &str,
        local_bytes: &[u8],
        remote_bytes: Option<&[u8]>,
    ) -> (PathBuf, PathBuf) {
        let mount = dir.join("mount");
        let sub = mount.join("Répertoires partagés").join("Éléna Moreau");
        std::fs::create_dir_all(&sub).unwrap();
        let file_path = sub.join(filename);
        std::fs::write(&file_path, local_bytes).unwrap();

        std::fs::write(
            dir.join(crate::ACCOUNT_FILE),
            serde_json::json!({
                "driveId": "b!drive-sp",
                "name": "Codex Cloud - Documents",
                "email": "alice@contoso.com",
                "driveType": "documentLibrary",
                "webUrl": "https://contoso.sharepoint.com/sites/Codex/Documents%20partages"
            })
            .to_string(),
        )
        .unwrap();

        let mut store = Store::open(&dir.join("state.db")).unwrap();
        let acc = store
            .upsert_account(AccountKind::Business, Some("tenant-1"), "alice@contoso.com")
            .unwrap();
        let drive = store.upsert_drive(acc, "b!drive-sp").unwrap();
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
                remote_drive_id: None,
                remote_item_id: None,
            }),
            RemoteChange::Upsert(RemoteItem {
                id: "DIR1".into(),
                parent_id: Some("ROOT".into()),
                name: "Répertoires partagés".into(),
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
            }),
            RemoteChange::Upsert(RemoteItem {
                id: "DIR2".into(),
                parent_id: Some("DIR1".into()),
                name: "Éléna Moreau".into(),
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
            }),
        ];
        if let Some(remote) = remote_bytes {
            changes.push(RemoteChange::Upsert(RemoteItem {
                id: "FILE1".into(),
                parent_id: Some("DIR2".into()),
                name: filename.into(),
                is_folder: false,
                size: remote.len() as u64,
                etag: Some("\"{C24F0B0E-5DCB-4EB6-8946-8F30F7604D5D},1\"".into()),
                ctag: None,
                quick_xor_hash: Some(bd_hash::hash_bytes(remote)),
                modified: Some("2026-12-08T14:00:00Z".into()),
                package: false,
                shared: false,
                checked_out_by: None,
                remote_drive_id: None,
                remote_item_id: None,
            }));
        }
        store.apply_delta_page(drive, &changes, None, Some("delta-1")).unwrap();
        (mount, file_path)
    }

    #[test]
    fn resolve_office_open_uri_handles_local_guards_and_sharepoint_promotion() {
        let dir = tempfile::tempdir().unwrap();
        let (mount, file) = setup_fixture(dir.path(), "Rapport Final.docx", b"ooxml-bytes", Some(b"ooxml-bytes"));

        // Exact hash match opens cloud URI with percent-encoded spaces & Unicode.
        assert_eq!(
            resolve_office_open_uri(dir.path(), &mount, &file),
            OfficeOpenDecision::OpenCloudUri(
                "ms-word:ofe|u|https://contoso.sharepoint.com/sites/Codex/Documents%20partages/R%C3%A9pertoires%20partag%C3%A9s/%C3%89l%C3%A9na%20Moreau/Rapport%20Final.docx"
                    .into()
            )
        );

        // Non-Office extension always opens locally.
        let txt = file.with_file_name("notes.txt");
        std::fs::write(&txt, b"hello").unwrap();
        assert_eq!(
            resolve_office_open_uri(dir.path(), &mount, &txt),
            OfficeOpenDecision::OpenLocal("not_office_ext")
        );

        // Unsynced local edits (not marked in-sync by Cloud Files) open locally.
        std::fs::write(&file, b"ooxml-bytes-edited-offline").unwrap();
        assert_eq!(
            resolve_office_open_uri_with_sync_state(dir.path(), &mount, &file, false),
            OfficeOpenDecision::OpenLocal("unsynced_local_edits")
        );

        // SharePoint OOXML property promotion (remote hash/size differs from pre-promotion
        // local copy, but Cloud Files confirms InSync && ModifiedDataSize == 0) opens cloud URI.
        assert!(matches!(
            resolve_office_open_uri_with_sync_state(dir.path(), &mount, &file, true),
            OfficeOpenDecision::OpenCloudUri(uri) if uri.starts_with("ms-word:ofe|u|https://")
        ));

        // Brand-new 0-byte local file opens locally even if cloud_in_sync were true.
        std::fs::write(&file, b"").unwrap();
        assert_eq!(
            resolve_office_open_uri_with_sync_state(dir.path(), &mount, &file, true),
            OfficeOpenDecision::OpenLocal("zero_bytes_local")
        );
    }

    #[test]
    fn resolve_office_open_uri_rejects_not_in_db_and_zero_byte_remote() {
        let dir1 = tempfile::tempdir().unwrap();
        let (mount1, file1) = setup_fixture(dir1.path(), "BrandNew.xlsx", b"local-xlsx", None);
        assert_eq!(
            resolve_office_open_uri(dir1.path(), &mount1, &file1),
            OfficeOpenDecision::OpenLocal("not_in_db")
        );

        let dir2 = tempfile::tempdir().unwrap();
        let (mount2, file2) = setup_fixture(dir2.path(), "ZeroRemote.pptx", b"local-pptx", Some(b""));
        assert_eq!(
            resolve_office_open_uri_with_sync_state(dir2.path(), &mount2, &file2, true),
            OfficeOpenDecision::OpenLocal("zero_bytes_remote")
        );
    }

    #[test]
    fn resolve_office_open_uri_uses_odsp_url_on_personal_and_allows_missing_hash_when_in_sync() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().join("mount");
        let docs = mount.join("Documents");
        std::fs::create_dir_all(&docs).unwrap();
        let file = docs.join("Nouveau Feuille de calcul Microsoft Excel.xlsx");
        std::fs::write(&file, b"xlsx-bytes").unwrap();

        std::fs::write(
            dir.path().join(crate::ACCOUNT_FILE),
            serde_json::json!({
                "driveId": "0123456789ABCDEF",
                "name": "Alex Mercer",
                "email": "alex@example.com",
                "driveType": "personal",
                "webUrl": "https://my.microsoftpersonalcontent.com/personal/0123456789abcdef/Documents"
            })
            .to_string(),
        )
        .unwrap();

        let mut store = Store::open(&dir.path().join("state.db")).unwrap();
        let acc = store
            .upsert_account(AccountKind::Personal, None, "alex@example.com")
            .unwrap();
        let drive = store.upsert_drive(acc, "0123456789ABCDEF").unwrap();
        store
            .apply_delta_page(
                drive,
                &[
                    RemoteChange::Upsert(RemoteItem {
                        id: "0123456789ABCDEF!101".into(),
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
                        remote_drive_id: None,
                        remote_item_id: None,
                    }),
                    RemoteChange::Upsert(RemoteItem {
                        id: "0123456789ABCDEF!200".into(),
                        parent_id: Some("0123456789ABCDEF!101".into()),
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
                        remote_drive_id: None,
                        remote_item_id: None,
                    }),
                    RemoteChange::Upsert(RemoteItem {
                        id: "0123456789ABCDEF!300".into(),
                        parent_id: Some("0123456789ABCDEF!200".into()),
                        name: "Nouveau Feuille de calcul Microsoft Excel.xlsx".into(),
                        is_folder: false,
                        size: 10,
                        etag: Some("etag-1".into()),
                        ctag: None,
                        // Simulate Graph omitting quickXorHash on Personal OneDrive.
                        quick_xor_hash: None,
                        modified: Some("2026-12-08T22:35:00Z".into()),
                        package: false,
                        shared: false,
                        checked_out_by: None,
                        remote_drive_id: None,
                        remote_item_id: None,
                    }),
                ],
                None,
                Some("delta-1"),
            )
            .unwrap();

        // Without Cloud Files in-sync confirmation, missing remote hash safely falls back to local.
        assert_eq!(
            resolve_office_open_uri_with_sync_state(dir.path(), &mount, &file, false),
            OfficeOpenDecision::OpenLocal("missing_remote_hash")
        );

        // With Cloud Files confirming InSync && ModifiedDataSize == 0, opens the ODSP URL directly.
        assert_eq!(
            resolve_office_open_uri_with_sync_state(dir.path(), &mount, &file, true),
            OfficeOpenDecision::OpenCloudUri(
                "ms-excel:ofe|u|https://my.microsoftpersonalcontent.com/personal/0123456789abcdef/Documents/Documents/Nouveau%20Feuille%20de%20calcul%20Microsoft%20Excel.xlsx"
                    .into()
            )
        );
    }
}
