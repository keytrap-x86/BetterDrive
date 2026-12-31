//! Windows front end for local Known Folders. No OneDrive.exe dependency.
use std::path::Path;

use bd_ffi::known_folders::Folder;
use rust_i18n::t;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    IKnownFolderManager, KnownFolderManager, KF_REDIRECTION_CAPABILITIES_DENY_ALL,
    KF_REDIRECTION_CAPABILITIES_REDIRECTABLE,
};

use super::{
    known_folder_by_id, known_folder_path_api, notify_folder_changed, notify_shell_refresh, onedrive_accounts_raw,
    same_path, set_known_folder_path, sync_engine_mount_info, KnownFolderDef,
};
use crate::profile_import::{resolve_drive, Environment, LiveFolder};

pub(super) struct Apartment(bool);

impl Apartment {
    pub(super) fn enter() -> Result<Self, String> {
        // SAFETY: this worker uses COM objects synchronously on the calling thread only.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            return Ok(Self(false));
        }
        hr.ok().map_err(|e| e.to_string())?;
        Ok(Self(true))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances exactly one successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

fn manager() -> Result<IKnownFolderManager, String> {
    // SAFETY: callers hold an initialized COM apartment until the interface drops.
    unsafe { CoCreateInstance(&KnownFolderManager, None, CLSCTX_INPROC_SERVER) }.map_err(|e| e.to_string())
}

fn check_policy(manager: &IKnownFolderManager, def: &KnownFolderDef) -> Result<(), String> {
    let g = &def.guid;
    let guid = windows::core::GUID::from_values(g.data1, g.data2, g.data3, g.data4);
    // SAFETY: a valid known folder ID and COM interface are live for both calls.
    let result = unsafe { manager.GetFolder(&guid).and_then(|f| f.GetRedirectionCapabilities()) };
    let flags = result.map_err(|e| e.to_string())?;
    if flags & KF_REDIRECTION_CAPABILITIES_REDIRECTABLE.0 as u32 == 0
        || flags & KF_REDIRECTION_CAPABILITIES_DENY_ALL.0 as u32 != 0
    {
        return Err(t!("profile.policy").into_owned());
    }
    Ok(())
}

fn stored_drive(data_dir: &Path) -> Result<(String, String), String> {
    let unavailable = || t!("profile.unavailable").into_owned();
    let store = bd_store::Store::open_read_only(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
    let drives = store.list_drives().map_err(|e| e.to_string())?;
    let drive = drives.first().ok_or_else(unavailable)?;
    let id = store
        .drive_remote_id(drive.drive_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(unavailable)?;
    Ok((id, drive.username.replace('!', "_")))
}

pub(crate) enum Purpose {
    Measure,
    Import,
}

pub(crate) fn inspect(mounted: &crate::mounted_host::MountedHost, purpose: Purpose) -> Result<Environment, String> {
    let data_dir = mounted.data_dir();
    let configured = mounted.folder_path();
    let serving = mounted.folder_enabled() && mounted.is_engine_running();
    let _apartment = Apartment::enter()?;
    let manager = manager()?;
    let unavailable = || t!("profile.unavailable").into_owned();
    // Same drive and registration identity as bd-mount. A leftover directory
    // with the right name is not proof that the right account is serving it.
    let (root, drive_id, account) = if data_dir
        .join(bd_ffi::library::FILE)
        .try_exists()
        .map_err(|e| e.to_string())?
    {
        if !matches!(purpose, Purpose::Measure) {
            return Err(unavailable());
        }
        let library = bd_ffi::library::load(data_dir).ok_or_else(unavailable)?;
        let (id, account) = stored_drive(data_dir)?;
        if id != library.drive_id || library.list_id.is_empty() {
            return Err(unavailable());
        }
        let registration = format!("{account} {}", library.list_id).replace('!', "_");
        (configured.clone(), id, Some(registration))
    } else {
        let binding = bd_ffi::known_folders::binding(data_dir).map_err(|e| e.to_string())?;
        resolve_drive(&configured, stored_drive(data_dir), binding)?
    };
    let registered = bd_cloudfiles::takeover::list_sync_roots().map_err(|e| e.to_string())?;
    let active = serving
        && account.is_some_and(|account| {
            registered
                .iter()
                .any(|r| r.is_betterdrive() && r.account.eq_ignore_ascii_case(&account) && same_path(&r.path, &root))
        });
    let mut other_roots: Vec<_> = registered
        .into_iter()
        .filter(|r| !r.is_betterdrive() || !same_path(&r.path, &root))
        .map(|r| r.path)
        .collect();
    if !same_path(&configured, &root) {
        other_roots.push(configured);
    }
    let home = dirs::home_dir().ok_or_else(unavailable)?;
    let shared = bd_ffi::profiles::shared_dir(data_dir);
    for other in bd_ffi::profiles::all(&shared) {
        if !same_path(&other, data_dir) {
            other_roots.push(bd_mount::folder_path(&other, &home));
        }
    }
    // Include old OneDrive locations even after uninstall or while its sync
    // root is offline. An in-place takeover can legitimately use that path.
    for path in onedrive_accounts_raw()
        .into_iter()
        .map(|a| a.folder)
        .chain(sync_engine_mount_info().into_iter().map(|m| m.mount_point))
    {
        if path.is_absolute() && !same_path(&path, &root) {
            other_roots.push(path);
        }
    }
    let previous = super::read_migrated(data_dir)?;
    let folders = Folder::ALL
        .into_iter()
        .map(|folder| {
            let def = known_folder_by_id(folder.id()).ok_or_else(unavailable)?;
            Ok(LiveFolder {
                folder,
                path: known_folder_path_api(&def.guid),
                restriction: if previous.iter().any(|r| r.id == folder.id()) {
                    Some(t!("profile.provider").into_owned())
                } else {
                    check_policy(&manager, def).err()
                },
            })
        })
        .collect::<Result<_, String>>()?;
    Ok(Environment {
        active,
        data_dir: data_dir.to_owned(),
        drive_id,
        root,
        home,
        folders,
        other_roots,
    })
}

pub(crate) fn still_redirected(folder: Folder, target: &Path) -> bool {
    known_folder_by_id(folder.id())
        .and_then(|def| known_folder_path_api(&def.guid))
        .is_some_and(|p| same_path(&p, target))
}

pub(crate) fn redirect(folder: Folder, from: &Path, to: &Path) -> Result<(), String> {
    let _apartment = Apartment::enter()?;
    let def = known_folder_by_id(folder.id()).ok_or_else(|| t!("profile.no_location").into_owned())?;
    check_policy(&manager()?, def)?;
    if !to.is_dir() || !known_folder_path_api(&def.guid).is_some_and(|p| same_path(&p, from)) {
        return Err(t!("profile.changed").into_owned());
    }
    set_known_folder_path(&def.guid, to)?;
    if !known_folder_path_api(&def.guid).is_some_and(|p| same_path(&p, to)) {
        return Err(t!("profile.changed").into_owned());
    }
    notify_folder_changed(from, to);
    notify_shell_refresh();
    Ok(())
}
