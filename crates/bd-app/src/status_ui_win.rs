//! Windows 11 File Explorer address-bar status icon integration via WinRT
//! `IStorageProviderStatusUISourceFactory` / `IStorageProviderStatusUISource`.
//!
//! Registers BetterDrive's COM local server under
//! `HKCU\Software\Classes\CLSID\{...}\LocalServer32` and attaches
//! `StorageProviderStatusUISourceFactory` to every `BetterDrive!*` sync root
//! key in `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager`.
//!
//! When the main BetterDrive app is running, it serves the COM class object
//! in-process and reports `InSync`, `Syncing`, `Paused`, or `Warning` status.
//! When BetterDrive is closed, Explorer COM-activates
//! `BetterDrive.exe --status-ui-server`, which returns `StorageProviderState::Offline`
//! with a strikethrough cloud icon and a `"Démarrer BetterDrive"` / `"Start BetterDrive"`
//! action.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rust_i18n::t;
use windows::core::{
    implement, AgileReference, Error, IInspectable, IUnknown, Interface, Ref, Result, BOOL, GUID, HSTRING,
};
use windows::Foundation::{TypedEventHandler, Uri};
use windows::Storage::Provider::{
    IStorageProviderStatusUISource, IStorageProviderStatusUISourceFactory, IStorageProviderStatusUISourceFactory_Impl,
    IStorageProviderStatusUISource_Impl, IStorageProviderUICommand, IStorageProviderUICommand_Impl,
    StorageProviderQuotaUI, StorageProviderState, StorageProviderStatusUI, StorageProviderUICommandState,
};
use windows::Win32::Foundation::{CLASS_E_NOAGGREGATION, E_POINTER};
use windows::Win32::System::Com::{
    CoRegisterClassObject, CoRevokeClassObject, IClassFactory, IClassFactory_Impl, CLSCTX_LOCAL_SERVER,
    REGCLS_MULTIPLEUSE,
};
use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateEventW, OpenMutexW, SetEvent, WaitForSingleObject, INFINITE, PROCESS_SYNCHRONIZE,
};
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE};
use winreg::RegKey;

/// CLI flag passed to `LocalServer32` when Explorer launches the out-of-proc status UI server.
pub const STATUS_UI_SERVER_FLAG: &str = "--status-ui-server";

const STATUS_UI_CLSID_STR: &str = "{B3773D1E-57A7-4B01-9D31-BE77E2D21FE1}";
const STATUS_UI_CLSID: GUID = GUID::from_u128(0xB3773D1E_57A7_4B01_9D31_BE77E2D21FE1);
const SYNC_ROOT_MANAGER_PATH: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Explorer\SyncRootManager";
const SYNC_ROOT_PREFIX: &str = "BetterDrive!";
const RUNNING_MUTEX_NAME: &str = "BetterDrive.Running";

const ICON_INSYNC_NAME: &str = "betterdrive-insync-v2.svg";
const ICON_SYNCING_NAME: &str = "betterdrive-syncing-v2.svg";
const ICON_PAUSED_NAME: &str = "betterdrive-paused-v2.svg";
const ICON_WARNING_NAME: &str = "betterdrive-warning-v2.svg";
const ICON_OFFLINE_NAME: &str = "betterdrive-offline-v2.svg";

const LEGACY_ICON_NAMES: &[&str] = &[
    "betterdrive-insync.svg",
    "betterdrive-syncing.svg",
    "betterdrive-paused.svg",
    "betterdrive-warning.svg",
    "betterdrive-offline.svg",
];

#[derive(Clone, Copy)]
enum CloudPalette {
    Color,
    Offline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LiveSyncState {
    Offline,
    InSync,
    Syncing,
    Paused,
    Alert,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct LiveSnapshot {
    summary: String,
    alert: bool,
    paused: bool,
}

static LIVE_SNAPSHOT: Mutex<LiveSnapshot> = Mutex::new(LiveSnapshot {
    summary: String::new(),
    alert: false,
    paused: false,
});

static IN_PROC_STARTED: AtomicBool = AtomicBool::new(false);
static IN_PROC_STOPPING: AtomicBool = AtomicBool::new(false);
static SHUTDOWN_EVENT: OnceLock<usize> = OnceLock::new();
static ACTIVE_OBJECTS: AtomicUsize = AtomicUsize::new(0);
static SERVER_LOCKS: AtomicUsize = AtomicUsize::new(0);
static NEXT_TOKEN: AtomicI64 = AtomicI64::new(1);

type StatusHandlers = Mutex<
    Vec<(
        i64,
        AgileReference<TypedEventHandler<IStorageProviderStatusUISource, IInspectable>>,
    )>,
>;
static STATUS_LISTENERS: OnceLock<Mutex<Vec<std::sync::Weak<StatusHandlers>>>> = OnceLock::new();

fn listeners_registry() -> &'static Mutex<Vec<std::sync::Weak<StatusHandlers>>> {
    STATUS_LISTENERS.get_or_init(|| Mutex::new(Vec::new()))
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Checks if the main BetterDrive application holds the single-instance mutex.
pub(crate) fn is_main_app_running() -> bool {
    if IN_PROC_STOPPING.load(Ordering::Acquire) {
        return false;
    }
    let name = wide(RUNNING_MUTEX_NAME);
    // SAFETY: `name` is a valid NUL-terminated UTF-16 string and the handle is closed immediately.
    let handle: HANDLE = unsafe { OpenMutexW(PROCESS_SYNCHRONIZE, 0, name.as_ptr()) };
    if handle.is_null() {
        false
    } else {
        // SAFETY: `handle` is a non-null Win32 handle opened above.
        unsafe {
            CloseHandle(handle);
        }
        true
    }
}

pub(crate) fn resolve_live_state(app_running: bool, alert: bool, paused: bool, active_tasks: bool) -> LiveSyncState {
    if !app_running {
        LiveSyncState::Offline
    } else if alert {
        LiveSyncState::Alert
    } else if paused {
        LiveSyncState::Paused
    } else if active_tasks {
        LiveSyncState::Syncing
    } else {
        LiveSyncState::InSync
    }
}

fn current_live_state() -> LiveSyncState {
    let running = is_main_app_running();
    let snap = LIVE_SNAPSHOT.lock().map(|g| g.clone()).unwrap_or_default();
    let active_tasks = running && !bd_activity::live_snapshot().running.is_empty();
    resolve_live_state(running, snap.alert, snap.paused, active_tasks)
}

fn cloud_defs_svg(palette: CloudPalette) -> &'static str {
    match palette {
        CloudPalette::Color => {
            "<defs>\
             <linearGradient id=\"bd-pink\" x1=\"10.0\" y1=\"5.2\" x2=\"17.4\" y2=\"15.2\" gradientUnits=\"userSpaceOnUse\">\
               <stop offset=\"0%\" stop-color=\"#F79AF2\"/>\
               <stop offset=\"52%\" stop-color=\"#EF61C9\"/>\
               <stop offset=\"100%\" stop-color=\"#DC3D9E\"/>\
             </linearGradient>\
             <linearGradient id=\"bd-pink-sheen\" x1=\"11.0\" y1=\"5.0\" x2=\"15.5\" y2=\"12.5\" gradientUnits=\"userSpaceOnUse\">\
               <stop offset=\"0%\" stop-color=\"#FFFFFF\" stop-opacity=\"0.55\"/>\
               <stop offset=\"55%\" stop-color=\"#FFFFFF\" stop-opacity=\"0.12\"/>\
               <stop offset=\"100%\" stop-color=\"#FFFFFF\" stop-opacity=\"0\"/>\
             </linearGradient>\
             <linearGradient id=\"bd-indigo\" x1=\"2.2\" y1=\"8.5\" x2=\"11.8\" y2=\"19.2\" gradientUnits=\"userSpaceOnUse\">\
               <stop offset=\"0%\" stop-color=\"#7E82FF\"/>\
               <stop offset=\"52%\" stop-color=\"#5F5AF0\"/>\
               <stop offset=\"100%\" stop-color=\"#5644E2\"/>\
             </linearGradient>\
             <linearGradient id=\"bd-ribbon\" x1=\"6.2\" y1=\"9.2\" x2=\"14.0\" y2=\"19.2\" gradientUnits=\"userSpaceOnUse\">\
               <stop offset=\"0%\" stop-color=\"#C799FA\" stop-opacity=\"0.88\"/>\
               <stop offset=\"52%\" stop-color=\"#9A6CE4\" stop-opacity=\"0.84\"/>\
               <stop offset=\"100%\" stop-color=\"#BD78D8\" stop-opacity=\"0.88\"/>\
             </linearGradient>\
             <linearGradient id=\"bd-apricot\" x1=\"10.2\" y1=\"19.0\" x2=\"22.4\" y2=\"11.4\" gradientUnits=\"userSpaceOnUse\">\
               <stop offset=\"0%\" stop-color=\"#E7929F\"/>\
               <stop offset=\"34%\" stop-color=\"#F79D6F\"/>\
               <stop offset=\"72%\" stop-color=\"#FDB065\"/>\
               <stop offset=\"100%\" stop-color=\"#FFD08F\"/>\
             </linearGradient>\
             <radialGradient id=\"bd-apricot-glow\" cx=\"18.8\" cy=\"15.0\" r=\"4.8\" gradientUnits=\"userSpaceOnUse\">\
               <stop offset=\"0%\" stop-color=\"#F48136\" stop-opacity=\"0.38\"/>\
               <stop offset=\"100%\" stop-color=\"#F48136\" stop-opacity=\"0\"/>\
             </radialGradient>\
             <linearGradient id=\"bd-rim\" x1=\"2.0\" y1=\"5.0\" x2=\"21.0\" y2=\"19.0\" gradientUnits=\"userSpaceOnUse\">\
               <stop offset=\"0%\" stop-color=\"#FFFFFF\" stop-opacity=\"0.78\"/>\
               <stop offset=\"60%\" stop-color=\"#FFFFFF\" stop-opacity=\"0.35\"/>\
               <stop offset=\"100%\" stop-color=\"#FFFFFF\" stop-opacity=\"0.12\"/>\
             </linearGradient>\
             </defs>"
        }
        CloudPalette::Offline => {
            "<defs>\
             <linearGradient id=\"bd-pink\" x1=\"10.0\" y1=\"5.2\" x2=\"17.4\" y2=\"15.2\" gradientUnits=\"userSpaceOnUse\">\
               <stop offset=\"0%\" stop-color=\"#A8ADB8\"/>\
               <stop offset=\"100%\" stop-color=\"#8C92A0\"/>\
             </linearGradient>\
             <linearGradient id=\"bd-indigo\" x1=\"2.2\" y1=\"8.5\" x2=\"11.8\" y2=\"19.2\" gradientUnits=\"userSpaceOnUse\">\
               <stop offset=\"0%\" stop-color=\"#8F95A4\"/>\
               <stop offset=\"100%\" stop-color=\"#727887\"/>\
             </linearGradient>\
             <linearGradient id=\"bd-ribbon\" x1=\"6.2\" y1=\"9.2\" x2=\"14.0\" y2=\"19.2\" gradientUnits=\"userSpaceOnUse\">\
               <stop offset=\"0%\" stop-color=\"#B2B7C2\" stop-opacity=\"0.78\"/>\
               <stop offset=\"100%\" stop-color=\"#858B99\" stop-opacity=\"0.78\"/>\
             </linearGradient>\
             <linearGradient id=\"bd-apricot\" x1=\"10.2\" y1=\"19.0\" x2=\"22.4\" y2=\"11.4\" gradientUnits=\"userSpaceOnUse\">\
               <stop offset=\"0%\" stop-color=\"#B6BBC6\"/>\
               <stop offset=\"100%\" stop-color=\"#959BA8\"/>\
             </linearGradient>\
             <linearGradient id=\"bd-rim\" x1=\"2.0\" y1=\"5.0\" x2=\"21.0\" y2=\"19.0\" gradientUnits=\"userSpaceOnUse\">\
               <stop offset=\"0%\" stop-color=\"#FFFFFF\" stop-opacity=\"0.55\"/>\
               <stop offset=\"100%\" stop-color=\"#FFFFFF\" stop-opacity=\"0.15\"/>\
             </linearGradient>\
             <clipPath id=\"bd-off-cut\">\
               <path d=\"M 2.6 0 H 24 V 21.4 Z M 0 2.6 V 24 H 21.4 Z\"/>\
             </clipPath>\
             </defs>"
        }
    }
}

fn cloud_layers_svg(palette: CloudPalette) -> String {
    let sheen_and_glow = match palette {
        CloudPalette::Color => (
            "<path d=\"M 9.1 7.6 A 5.3 5.3 0 0 1 17.8 6.8 C 16.0 9.6 13.8 11.4 10.6 12.1 Z\" fill=\"url(#bd-pink-sheen)\"/>",
            "<path d=\"M 9.2 19.2 C 12.2 19.2 14.1 16.5 15.2 13.8 C 16.0 11.8 17.2 10.4 18.9 10.4 A 4.4 4.4 0 0 1 18.9 19.2 Z\" fill=\"url(#bd-apricot-glow)\"/>",
            "stroke=\"#D93B98\" stroke-opacity=\"0.42\"",
            "stroke=\"#4B3ED1\" stroke-opacity=\"0.40\"",
            "stroke=\"#EE7D2C\" stroke-opacity=\"0.45\"",
        ),
        CloudPalette::Offline => (
            "",
            "",
            "stroke=\"#6B7180\" stroke-opacity=\"0.35\"",
            "stroke=\"#5B606E\" stroke-opacity=\"0.35\"",
            "stroke=\"#6E7482\" stroke-opacity=\"0.35\"",
        ),
    };
    let (pink_sheen, apricot_glow, pink_edge, indigo_edge, apricot_edge) = sheen_and_glow;
    format!(
        "<g>\
           <circle cx=\"13.5\" cy=\"10.4\" r=\"5.6\" fill=\"url(#bd-pink)\" {pink_edge} stroke-width=\"0.35\"/>\
           {pink_sheen}\
           <path d=\"M 8.8 8.7 A 5.2 5.2 0 0 1 17.6 6.8\" fill=\"none\" stroke=\"url(#bd-rim)\" stroke-width=\"0.6\" stroke-linecap=\"round\"/>\
           <path d=\"M 6.3 19.2 A 5.6 5.6 0 1 1 9.0 8.70 C 10.4 9.4 11.7 12.1 13.3 15.0 C 14.2 16.6 15.0 18.0 15.7 19.2 Z\" fill=\"url(#bd-indigo)\" {indigo_edge} stroke-width=\"0.35\"/>\
           <path d=\"M 5.4 19.2 C 8.3 17.4 8.5 13.9 8.7 9.1 C 8.72 8.72 8.92 8.66 9.18 8.82 C 10.5 9.6 11.8 12.2 13.3 15.0 C 14.2 16.6 15.0 18.0 15.7 19.2 Z\" fill=\"url(#bd-ribbon)\"/>\
           <path d=\"M 1.4 13.2 A 5.15 5.15 0 0 1 8.5 9.0\" fill=\"none\" stroke=\"url(#bd-rim)\" stroke-width=\"0.65\" stroke-linecap=\"round\"/>\
           <path d=\"M 5.4 19.2 C 8.3 17.4 8.5 13.9 8.7 9.1 C 8.72 8.72 8.92 8.66 9.18 8.82 C 10.5 9.6 11.8 12.2 13.3 15.0 C 14.2 16.6 15.0 18.0 15.7 19.2\" fill=\"none\" stroke=\"#FFFFFF\" stroke-opacity=\"0.46\" stroke-width=\"0.45\" stroke-linecap=\"round\"/>\
           <path d=\"M 9.2 19.2 C 12.2 19.2 14.1 16.5 15.2 13.8 C 16.0 11.8 17.2 10.4 18.9 10.4 A 4.4 4.4 0 0 1 18.9 19.2 Z\" fill=\"url(#bd-apricot)\" {apricot_edge} stroke-width=\"0.35\"/>\
           {apricot_glow}\
           <path d=\"M 9.6 19.1 C 12.4 19.0 14.2 16.4 15.3 13.8 C 16.1 11.9 17.3 10.6 18.9 10.6 A 4.1 4.1 0 0 1 22.6 13.0\" fill=\"none\" stroke=\"#FFFFFF\" stroke-opacity=\"0.58\" stroke-width=\"0.55\" stroke-linecap=\"round\"/>\
         </g>"
    )
}

fn svg_for_state(state: LiveSyncState) -> (&'static str, String) {
    match state {
        LiveSyncState::InSync => {
            let defs = cloud_defs_svg(CloudPalette::Color);
            let cloud = cloud_layers_svg(CloudPalette::Color);
            (
                ICON_INSYNC_NAME,
                format!("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\">{defs}{cloud}</svg>"),
            )
        }
        LiveSyncState::Syncing => {
            let defs = cloud_defs_svg(CloudPalette::Color);
            let cloud = cloud_layers_svg(CloudPalette::Color);
            (
                ICON_SYNCING_NAME,
                format!(
                    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\">\
                     {defs}{cloud}\
                     <circle cx=\"18.6\" cy=\"17.2\" r=\"4.6\" fill=\"#5D54EE\" stroke=\"#FFFFFF\" stroke-width=\"1.0\"/>\
                     <path d=\"M 16.4 16.8 A 2.3 2.3 0 0 1 20.5 15.8\" fill=\"none\" stroke=\"#FFFFFF\" stroke-width=\"1.1\" stroke-linecap=\"round\"/>\
                     <path d=\"M 20.7 14.7 L 20.7 16.3 L 19.1 16.2\" fill=\"none\" stroke=\"#FFFFFF\" stroke-width=\"1.1\" stroke-linecap=\"round\" stroke-linejoin=\"round\"/>\
                     <path d=\"M 20.8 17.6 A 2.3 2.3 0 0 1 16.7 18.6\" fill=\"none\" stroke=\"#FFFFFF\" stroke-width=\"1.1\" stroke-linecap=\"round\"/>\
                     <path d=\"M 16.5 19.7 L 16.5 18.1 L 18.1 18.2\" fill=\"none\" stroke=\"#FFFFFF\" stroke-width=\"1.1\" stroke-linecap=\"round\" stroke-linejoin=\"round\"/>\
                     </svg>"
                ),
            )
        }
        LiveSyncState::Paused => {
            let defs = cloud_defs_svg(CloudPalette::Color);
            let cloud = cloud_layers_svg(CloudPalette::Color);
            (
                ICON_PAUSED_NAME,
                format!(
                    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\">\
                     {defs}<g opacity=\"0.82\">{cloud}</g>\
                     <circle cx=\"18.6\" cy=\"17.2\" r=\"4.6\" fill=\"#F59E0B\" stroke=\"#FFFFFF\" stroke-width=\"1.0\"/>\
                     <rect x=\"16.9\" y=\"15.0\" width=\"1.2\" height=\"4.4\" rx=\"0.5\" fill=\"#FFFFFF\"/>\
                     <rect x=\"19.1\" y=\"15.0\" width=\"1.2\" height=\"4.4\" rx=\"0.5\" fill=\"#FFFFFF\"/>\
                     </svg>"
                ),
            )
        }
        LiveSyncState::Alert => {
            let defs = cloud_defs_svg(CloudPalette::Color);
            let cloud = cloud_layers_svg(CloudPalette::Color);
            (
                ICON_WARNING_NAME,
                format!(
                    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\">\
                     {defs}{cloud}\
                     <circle cx=\"18.6\" cy=\"17.2\" r=\"4.6\" fill=\"#EF4444\" stroke=\"#FFFFFF\" stroke-width=\"1.0\"/>\
                     <rect x=\"18.0\" y=\"14.6\" width=\"1.2\" height=\"3.1\" rx=\"0.5\" fill=\"#FFFFFF\"/>\
                     <circle cx=\"18.6\" cy=\"19.1\" r=\"0.7\" fill=\"#FFFFFF\"/>\
                     </svg>"
                ),
            )
        }
        LiveSyncState::Offline => {
            let defs = cloud_defs_svg(CloudPalette::Offline);
            let cloud = cloud_layers_svg(CloudPalette::Offline);
            (
                ICON_OFFLINE_NAME,
                format!(
                    "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\">\
                     {defs}\
                     <g clip-path=\"url(#bd-off-cut)\" opacity=\"0.88\">{cloud}</g>\
                     <line x1=\"3.4\" y1=\"3.4\" x2=\"20.6\" y2=\"20.6\" stroke=\"#9EA4B2\" stroke-width=\"1.9\" stroke-linecap=\"round\"/>\
                     </svg>"
                ),
            )
        }
    }
}

fn icons_dir() -> Option<PathBuf> {
    Some(dirs::data_local_dir()?.join("BetterDrive").join("icons"))
}

/// Writes BetterDrive's SVG status icons into `%LOCALAPPDATA%\BetterDrive\icons\`
/// when missing or outdated, and removes superseded v1 SVG files.
pub(crate) fn ensure_icons_in_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    for legacy_name in LEGACY_ICON_NAMES {
        match std::fs::remove_file(dir.join(legacy_name)) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    for state in [
        LiveSyncState::InSync,
        LiveSyncState::Syncing,
        LiveSyncState::Paused,
        LiveSyncState::Alert,
        LiveSyncState::Offline,
    ] {
        let (file_name, svg) = svg_for_state(state);
        let target = dir.join(file_name);
        let unchanged = std::fs::read_to_string(&target).is_ok_and(|existing| existing == svg);
        if !unchanged {
            std::fs::write(&target, svg)?;
        }
    }
    Ok(())
}

pub(crate) fn icon_file_uri(path: &Path) -> Option<String> {
    url::Url::from_file_path(path).ok().map(String::from)
}

fn state_icon_uri(state: LiveSyncState) -> Option<Uri> {
    let dir = icons_dir()?;
    let _ = ensure_icons_in_dir(&dir);
    let (file_name, _) = svg_for_state(state);
    let uri_str = icon_file_uri(&dir.join(file_name))?;
    Uri::CreateUri(&HSTRING::from(uri_str)).ok()
}

fn same_path_ci(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect()
    };
    norm(a) == norm(b)
}

fn sync_root_has_active_paths(sub_key: &RegKey) -> bool {
    let Ok(user_roots) = sub_key.open_subkey_with_flags("UserSyncRoots", KEY_READ) else {
        return false;
    };
    user_roots
        .enum_values()
        .flatten()
        .any(|(_, val)| !val.to_string().trim().is_empty())
}

fn classify_sync_root_orphaned(
    has_active_paths: bool,
    has_display_name: bool,
    has_flags: bool,
    has_namespace_clsid: bool,
) -> bool {
    !has_active_paths && !has_display_name && !has_flags && !has_namespace_clsid
}

fn sync_root_is_orphaned(sub_key: &RegKey) -> bool {
    let has_active_paths = sync_root_has_active_paths(sub_key);
    let has_display_name = sub_key.get_value::<String, _>("DisplayNameResource").is_ok();
    let has_flags = sub_key.get_value::<u32, _>("Flags").is_ok();
    let has_namespace_clsid = sub_key.get_value::<String, _>("NamespaceCLSID").is_ok();
    classify_sync_root_orphaned(has_active_paths, has_display_name, has_flags, has_namespace_clsid)
}

/// Removes `StorageProviderStatusUISourceFactory` from any `BetterDrive!*` SyncRoot
/// whose `UserSyncRoots` matches `folder`, before Windows unregisters the root.
pub fn detach_for_folder(folder: &Path) {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let Ok(root_mgr) = hklm.open_subkey_with_flags(SYNC_ROOT_MANAGER_PATH, KEY_READ) else {
        return;
    };
    for sub_name in root_mgr.enum_keys().flatten() {
        if !sub_name.starts_with(SYNC_ROOT_PREFIX) {
            continue;
        }
        let Ok(sub_key) = root_mgr.open_subkey_with_flags(&sub_name, KEY_READ | KEY_SET_VALUE) else {
            continue;
        };
        let Ok(user_roots) = sub_key.open_subkey_with_flags("UserSyncRoots", KEY_READ) else {
            continue;
        };
        let matches = user_roots.enum_values().flatten().any(|(_, val)| {
            let raw = val.to_string();
            let trimmed = raw.trim();
            !trimmed.is_empty() && same_path_ci(Path::new(trimmed), folder)
        });
        if matches {
            let _ = sub_key.delete_value("StorageProviderStatusUISourceFactory");
        }
    }
}

/// Deletes leftover empty `BetterDrive!*` keys in `SyncRootManager` that have no
/// `UserSyncRoots` and no Cloud Files metadata (`DisplayNameResource`, `Flags`,
/// `NamespaceCLSID`).
pub fn cleanup_orphaned_sync_roots() -> usize {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let Ok(root_mgr) = hklm.open_subkey_with_flags(SYNC_ROOT_MANAGER_PATH, KEY_READ) else {
        return 0;
    };
    let mut cleaned = 0usize;
    for sub_name in root_mgr.enum_keys().flatten() {
        if !sub_name.starts_with(SYNC_ROOT_PREFIX) {
            continue;
        }
        let Ok(sub_key) = root_mgr.open_subkey_with_flags(&sub_name, KEY_READ | KEY_SET_VALUE) else {
            continue;
        };
        if !sync_root_is_orphaned(&sub_key) {
            continue;
        }
        let _ = sub_key.delete_value("StorageProviderStatusUISourceFactory");
        drop(sub_key);
        if root_mgr
            .delete_subkey_all(&sub_name)
            .or_else(|_| root_mgr.delete_subkey(&sub_name))
            .is_ok()
        {
            cleaned += 1;
        }
    }
    if cleaned > 0 {
        tracing::info!(
            target: "bd::status_ui",
            cleaned,
            "removed orphaned BetterDrive SyncRootManager keys"
        );
    }
    cleaned
}

/// Registers BetterDrive's `StorageProviderStatusUISourceFactory` COM server in HKCU
/// and attaches its CLSID to every active `BetterDrive!*` key in HKLM `SyncRootManager`.
pub fn register() {
    if let Some(dir) = icons_dir() {
        if let Err(err) = ensure_icons_in_dir(&dir) {
            tracing::warn!(target: "bd::status_ui", error = %err, "failed to write status UI SVG icons");
        }
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let clsid_key_path = format!(r"Software\Classes\CLSID\{STATUS_UI_CLSID_STR}");
    match hkcu.create_subkey(&clsid_key_path) {
        Ok((key, _)) => {
            let _ = key.set_value("", &"BetterDrive StorageProviderStatusUISourceFactory");
            match key.create_subkey("LocalServer32") {
                Ok((server_key, _)) => {
                    let cmd = format!("\"{}\" {STATUS_UI_SERVER_FLAG}", exe.display());
                    if let Err(err) = server_key.set_value("", &cmd) {
                        tracing::warn!(target: "bd::status_ui", error = %err, "failed to write StatusUI LocalServer32");
                    }
                }
                Err(err) => {
                    tracing::warn!(target: "bd::status_ui", error = %err, "failed to create StatusUI LocalServer32 key");
                }
            }
        }
        Err(err) => {
            tracing::warn!(target: "bd::status_ui", error = %err, "failed to create StatusUI CLSID key");
        }
    }

    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let Ok(root_mgr) = hklm.open_subkey_with_flags(SYNC_ROOT_MANAGER_PATH, KEY_READ) else {
        return;
    };
    let mut attached = 0usize;
    for sub_name in root_mgr.enum_keys().flatten() {
        if !sub_name.starts_with(SYNC_ROOT_PREFIX) {
            continue;
        }
        match root_mgr.open_subkey_with_flags(&sub_name, KEY_READ | KEY_SET_VALUE) {
            Ok(sub_key) => {
                if !sync_root_has_active_paths(&sub_key) {
                    continue;
                }
                let already_set = sub_key
                    .get_value::<String, _>("StorageProviderStatusUISourceFactory")
                    .is_ok_and(|v| v.eq_ignore_ascii_case(STATUS_UI_CLSID_STR));
                if !already_set {
                    if let Err(err) = sub_key.set_value("StorageProviderStatusUISourceFactory", &STATUS_UI_CLSID_STR) {
                        tracing::warn!(
                            target: "bd::status_ui",
                            sync_root = %sub_name,
                            error = %err,
                            "failed to write StorageProviderStatusUISourceFactory on SyncRoot"
                        );
                    } else {
                        attached += 1;
                    }
                }
            }
            Err(err) => {
                tracing::debug!(
                    target: "bd::status_ui",
                    sync_root = %sub_name,
                    error = %err,
                    "cannot open BetterDrive SyncRoot key for StatusUI registration"
                );
            }
        }
    }
    if attached > 0 {
        tracing::info!(
            target: "bd::status_ui",
            attached,
            clsid = STATUS_UI_CLSID_STR,
            "attached StorageProviderStatusUISourceFactory to BetterDrive SyncRoots"
        );
    }
    let _ = cleanup_orphaned_sync_roots();
}

/// Removes BetterDrive's Status UI COM registration and SyncRootManager entries (uninstall cleanup).
pub fn unregister() {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let _ = hkcu.delete_subkey_all(format!(r"Software\Classes\CLSID\{STATUS_UI_CLSID_STR}"));

    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    if let Ok(root_mgr) = hklm.open_subkey_with_flags(SYNC_ROOT_MANAGER_PATH, KEY_READ) {
        for sub_name in root_mgr.enum_keys().flatten() {
            if !sub_name.starts_with(SYNC_ROOT_PREFIX) {
                continue;
            }
            if let Ok(sub_key) = root_mgr.open_subkey_with_flags(&sub_name, KEY_READ | KEY_SET_VALUE) {
                let _ = sub_key.delete_value("StorageProviderStatusUISourceFactory");
            }
        }
    }
    let _ = cleanup_orphaned_sync_roots();
}

/// Updates the cached tray/sync state and notifies any Explorer listeners of status changes.
pub fn update_live_state(summary: &str, alert: bool, paused: bool) {
    let changed = {
        let mut guard = LIVE_SNAPSHOT.lock().unwrap_or_else(|p| p.into_inner());
        let next = LiveSnapshot {
            summary: summary.to_owned(),
            alert,
            paused,
        };
        if *guard == next {
            false
        } else {
            *guard = next;
            true
        }
    };
    if changed {
        notify_status_changed();
    }
}

fn notify_status_changed() {
    let handlers: Vec<AgileReference<TypedEventHandler<IStorageProviderStatusUISource, IInspectable>>> = {
        let mut reg = listeners_registry().lock().unwrap_or_else(|p| p.into_inner());
        let mut out = Vec::new();
        reg.retain(|weak| {
            let Some(arc) = weak.upgrade() else {
                return false;
            };
            if let Ok(list) = arc.lock() {
                for (_, handler) in list.iter() {
                    out.push(handler.clone());
                }
            }
            true
        });
        out
    };
    for agile in handlers {
        if let Ok(handler) = agile.resolve() {
            let _ = handler.Invoke(None, None);
        }
    }
}

fn launch_main_app() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = std::process::Command::new(exe).spawn();
}

fn lookup_quota_for_sync_root(sync_root_id: &str) -> Option<(u64, u64)> {
    let account_part = sync_root_id.split('!').nth(2)?.trim();
    if account_part.is_empty() {
        return None;
    }
    let root = dirs::data_local_dir()?.join("BetterDrive");
    for dir in bd_ffi::profiles::all(&root) {
        let Ok(bytes) = std::fs::read(dir.join("account.json")) else {
            continue;
        };
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let email = val["email"].as_str().unwrap_or_default().trim();
        let drive_id = val["driveId"].as_str().unwrap_or_default().trim();
        let matches =
            email.eq_ignore_ascii_case(account_part) || (!drive_id.is_empty() && account_part.contains(drive_id));
        if matches {
            let total = val["quotaTotal"].as_u64().unwrap_or(0);
            let used = val["quotaUsed"].as_u64().unwrap_or(0);
            if total > 0 {
                return Some((used, total));
            }
        }
    }
    None
}

#[implement(IStorageProviderUICommand)]
struct BetterDriveUICommand {
    label: String,
    description: String,
    icon_state: LiveSyncState,
}

impl IStorageProviderUICommand_Impl for BetterDriveUICommand_Impl {
    fn Label(&self) -> Result<HSTRING> {
        Ok(HSTRING::from(&self.label))
    }

    fn Description(&self) -> Result<HSTRING> {
        Ok(HSTRING::from(&self.description))
    }

    fn Icon(&self) -> Result<Uri> {
        state_icon_uri(self.icon_state)
            .ok_or_else(|| Error::new(windows::core::HRESULT(-2147467259), "status UI icon URI unavailable"))
    }

    fn State(&self) -> Result<StorageProviderUICommandState> {
        Ok(StorageProviderUICommandState::Enabled)
    }

    fn Invoke(&self) -> Result<()> {
        tracing::info!(target: "bd::status_ui", label = %self.label, "Explorer invoked StatusUI command");
        launch_main_app();
        Ok(())
    }
}

#[implement(IStorageProviderStatusUISource)]
struct BetterDriveStatusUISource {
    sync_root_id: String,
    handlers: Arc<StatusHandlers>,
}

impl BetterDriveStatusUISource {
    fn new(sync_root_id: String) -> Self {
        let handlers = Arc::new(Mutex::new(Vec::new()));
        if let Ok(mut reg) = listeners_registry().lock() {
            reg.push(Arc::downgrade(&handlers));
        }
        Self { sync_root_id, handlers }
    }
}

impl Drop for BetterDriveStatusUISource {
    fn drop(&mut self) {
        ACTIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl IStorageProviderStatusUISource_Impl for BetterDriveStatusUISource_Impl {
    fn GetStatusUI(&self) -> Result<StorageProviderStatusUI> {
        let live_state = current_live_state();
        let ui = StorageProviderStatusUI::new()?;
        let (provider_state, state_label, cmd_label, cmd_desc) = match live_state {
            LiveSyncState::Offline => (
                StorageProviderState::Offline,
                t!("explorer_status.offline").into_owned(),
                t!("explorer_status.start_app").into_owned(),
                t!("explorer_status.start_app_desc").into_owned(),
            ),
            LiveSyncState::InSync => (
                StorageProviderState::InSync,
                t!("explorer_status.up_to_date").into_owned(),
                t!("explorer_status.open_app").into_owned(),
                t!("explorer_status.open_app_desc").into_owned(),
            ),
            LiveSyncState::Syncing => (
                StorageProviderState::Syncing,
                t!("explorer_status.syncing").into_owned(),
                t!("explorer_status.open_app").into_owned(),
                t!("explorer_status.open_app_desc").into_owned(),
            ),
            LiveSyncState::Paused => (
                StorageProviderState::Paused,
                t!("explorer_status.paused").into_owned(),
                t!("explorer_status.open_app").into_owned(),
                t!("explorer_status.open_app_desc").into_owned(),
            ),
            LiveSyncState::Alert => (
                StorageProviderState::Warning,
                t!("explorer_status.attention").into_owned(),
                t!("explorer_status.open_app").into_owned(),
                t!("explorer_status.open_app_desc").into_owned(),
            ),
        };
        ui.SetProviderState(provider_state)?;
        ui.SetProviderStateLabel(&HSTRING::from(&state_label))?;
        if let Some(uri) = state_icon_uri(live_state) {
            let _ = ui.SetProviderStateIcon(&uri);
        }
        let primary_cmd: IStorageProviderUICommand = BetterDriveUICommand {
            label: cmd_label.clone(),
            description: cmd_desc.clone(),
            icon_state: live_state,
        }
        .into();
        let sync_cmd: IStorageProviderUICommand = BetterDriveUICommand {
            label: cmd_label,
            description: cmd_desc,
            icon_state: live_state,
        }
        .into();
        let _ = ui.SetSyncStatusCommand(&sync_cmd);
        let _ = ui.SetProviderPrimaryCommand(&primary_cmd);

        if let Some((used, total)) = lookup_quota_for_sync_root(&self.sync_root_id) {
            if let Ok(quota) = StorageProviderQuotaUI::new() {
                let _ = quota.SetQuotaTotalInBytes(total);
                let _ = quota.SetQuotaUsedInBytes(used);
                let label = t!(
                    "explorer_status.quota_label",
                    used = crate::state::human_size(used),
                    total = crate::state::human_size(total)
                )
                .into_owned();
                let _ = quota.SetQuotaUsedLabel(&HSTRING::from(&label));
                let _ = ui.SetQuotaUI(&quota);
            }
        }
        Ok(ui)
    }

    fn StatusUIChanged(
        &self,
        handler: Ref<'_, TypedEventHandler<IStorageProviderStatusUISource, IInspectable>>,
    ) -> Result<i64> {
        let handler = handler.ok()?;
        let agile = AgileReference::new(handler)?;
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut list) = self.handlers.lock() {
            list.push((token, agile));
        }
        Ok(token)
    }

    fn RemoveStatusUIChanged(&self, token: i64) -> Result<()> {
        if let Ok(mut list) = self.handlers.lock() {
            list.retain(|(t, _)| *t != token);
        }
        Ok(())
    }
}

#[implement(IStorageProviderStatusUISourceFactory)]
struct BetterDriveStatusUISourceFactory;

impl Drop for BetterDriveStatusUISourceFactory {
    fn drop(&mut self) {
        ACTIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
    }
}

impl IStorageProviderStatusUISourceFactory_Impl for BetterDriveStatusUISourceFactory_Impl {
    fn GetStatusUISource(&self, sync_root_id: &HSTRING) -> Result<IStorageProviderStatusUISource> {
        let id = sync_root_id.to_string();
        tracing::info!(
            target: "bd::status_ui",
            sync_root_id = %id,
            app_running = is_main_app_running(),
            "Explorer requested StatusUISource"
        );
        ACTIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        Ok(BetterDriveStatusUISource::new(id).into())
    }
}

#[implement(IClassFactory)]
struct StatusUiClassFactory;

impl IClassFactory_Impl for StatusUiClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Ref<'_, IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        if ppvobject.is_null() || riid.is_null() {
            return Err(Error::from(E_POINTER));
        }
        if !punkouter.is_null() {
            return Err(Error::from(CLASS_E_NOAGGREGATION));
        }
        ACTIVE_OBJECTS.fetch_add(1, Ordering::AcqRel);
        let obj: IUnknown = BetterDriveStatusUISourceFactory.into();
        // SAFETY: `riid` and `ppvobject` were validated non-null above; `obj` is a valid COM object.
        let hr = unsafe { obj.query(riid, ppvobject) };
        if hr.is_err() {
            ACTIVE_OBJECTS.fetch_sub(1, Ordering::AcqRel);
        }
        hr.ok()
    }

    fn LockServer(&self, flock: BOOL) -> Result<()> {
        if flock.as_bool() {
            SERVER_LOCKS.fetch_add(1, Ordering::AcqRel);
        } else {
            SERVER_LOCKS.fetch_sub(1, Ordering::AcqRel);
        }
        Ok(())
    }
}

fn shutdown_event_handle() -> HANDLE {
    let raw = *SHUTDOWN_EVENT.get_or_init(|| {
        // SAFETY: creates an unnamed manual-reset Win32 event kept for process lifetime.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        handle as usize
    });
    raw as HANDLE
}

/// Starts the in-process COM class object for `StorageProviderStatusUISourceFactory`
/// on a dedicated MTA background thread when the main BetterDrive process boots.
pub fn start_in_process_server() {
    if IN_PROC_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    IN_PROC_STOPPING.store(false, Ordering::Release);
    let _ = shutdown_event_handle();
    std::thread::Builder::new()
        .name("bd-status-ui".into())
        .spawn(|| {
            // SAFETY: initializes WinRT MTA on this dedicated thread; balanced by `RoUninitialize`.
            if let Err(err) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
                tracing::warn!(target: "bd::status_ui", error = %err, "RoInitialize failed in status UI thread");
                return;
            }
            let factory: IUnknown = StatusUiClassFactory.into();
            // SAFETY: registers `CLSID` local server class object for this process until revoked below.
            let cookie = unsafe {
                CoRegisterClassObject(
                    &STATUS_UI_CLSID,
                    &factory,
                    CLSCTX_LOCAL_SERVER,
                    REGCLS_MULTIPLEUSE,
                )
            };
            match cookie {
                Ok(cookie) => {
                    tracing::debug!(target: "bd::status_ui", clsid = STATUS_UI_CLSID_STR, "registered in-proc StatusUI COM server");
                    let ev = shutdown_event_handle();
                    if !ev.is_null() {
                        // SAFETY: `ev` is a valid Win32 event handle created by `shutdown_event_handle`.
                        unsafe { WaitForSingleObject(ev, INFINITE) };
                    }
                    // SAFETY: `cookie` was returned by `CoRegisterClassObject` on this thread.
                    let _ = unsafe { CoRevokeClassObject(cookie) };
                }
                Err(err) => {
                    tracing::warn!(target: "bd::status_ui", error = %err, "CoRegisterClassObject failed for StatusUI");
                }
            }
            // SAFETY: matches the `RoInitialize` call on this thread.
            unsafe { RoUninitialize() };
        })
        .ok();
}

/// Signals the in-process COM server to revoke its class object when BetterDrive quits,
/// so Explorer activates the out-of-proc offline server cleanly.
pub fn shutdown_in_process_server() {
    IN_PROC_STOPPING.store(true, Ordering::Release);
    notify_status_changed();
    if let Some(&raw) = SHUTDOWN_EVENT.get() {
        let ev = raw as HANDLE;
        if !ev.is_null() {
            // SAFETY: `ev` is a valid manual-reset Win32 event handle.
            unsafe { SetEvent(ev) };
        }
    }
}

/// Entrypoint for `BetterDrive.exe --status-ui-server` when Explorer COM-activates
/// the offline/closed status provider.
pub fn run_out_of_proc_server() {
    // SAFETY: initializes WinRT MTA on the main thread of `--status-ui-server`.
    if let Err(err) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
        tracing::warn!(target: "bd::status_ui", error = %err, "RoInitialize failed in out-of-proc status UI server");
        return;
    }
    let factory: IUnknown = StatusUiClassFactory.into();
    // SAFETY: registers the COM local server class object for Explorer activation.
    let cookie = unsafe { CoRegisterClassObject(&STATUS_UI_CLSID, &factory, CLSCTX_LOCAL_SERVER, REGCLS_MULTIPLEUSE) };
    match cookie {
        Ok(cookie) => {
            tracing::info!(
                target: "bd::status_ui",
                clsid = STATUS_UI_CLSID_STR,
                app_running = is_main_app_running(),
                "started out-of-proc StatusUI server"
            );
            let mut idle_ticks = 0u32;
            let ev = shutdown_event_handle();
            loop {
                let signaled = if !ev.is_null() {
                    // SAFETY: `ev` is a valid Win32 event handle.
                    unsafe { WaitForSingleObject(ev, 1000) == WAIT_OBJECT_0 }
                } else {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                    false
                };
                if signaled {
                    break;
                }
                let refs = ACTIVE_OBJECTS.load(Ordering::Acquire) + SERVER_LOCKS.load(Ordering::Acquire);
                if refs == 0 {
                    idle_ticks += 1;
                    if idle_ticks >= 20 {
                        break;
                    }
                } else {
                    idle_ticks = 0;
                }
            }
            // SAFETY: revokes the COM class object registered above.
            let _ = unsafe { CoRevokeClassObject(cookie) };
        }
        Err(err) => {
            tracing::warn!(target: "bd::status_ui", error = %err, "CoRegisterClassObject failed in out-of-proc server");
        }
    }
    // SAFETY: balances `RoInitialize` above.
    unsafe { RoUninitialize() };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_live_sync_state_priorities() {
        assert_eq!(resolve_live_state(false, true, true, true), LiveSyncState::Offline);
        assert_eq!(resolve_live_state(true, true, true, true), LiveSyncState::Alert);
        assert_eq!(resolve_live_state(true, false, true, true), LiveSyncState::Paused);
        assert_eq!(resolve_live_state(true, false, false, true), LiveSyncState::Syncing);
        assert_eq!(resolve_live_state(true, false, false, false), LiveSyncState::InSync);
    }

    #[test]
    fn writes_all_five_status_svgs_including_offline_strikethrough() {
        let dir = tempfile::tempdir().unwrap();
        for legacy in LEGACY_ICON_NAMES {
            std::fs::write(dir.path().join(legacy), "<svg />").unwrap();
        }
        ensure_icons_in_dir(dir.path()).expect("write icons");

        for legacy in LEGACY_ICON_NAMES {
            assert!(!dir.path().join(legacy).exists(), "legacy {legacy} must be cleaned up");
        }

        for name in [
            ICON_INSYNC_NAME,
            ICON_SYNCING_NAME,
            ICON_PAUSED_NAME,
            ICON_WARNING_NAME,
            ICON_OFFLINE_NAME,
        ] {
            let path = dir.path().join(name);
            let content = std::fs::read_to_string(&path).expect("read svg");
            assert!(content.starts_with("<svg "), "{name} must be valid SVG");
            assert!(
                content.contains("<linearGradient"),
                "{name} must use Direct2D-safe multi-tone linear gradients"
            );
            assert!(
                !content.contains("<filter") && !content.contains("<image"),
                "{name} must not contain unsupported <filter> or <image> tags"
            );
            assert!(
                icon_file_uri(&path).is_some_and(|u| u.starts_with("file:///")),
                "{name} must map to a valid file:/// URI"
            );
        }

        let insync = std::fs::read_to_string(dir.path().join(ICON_INSYNC_NAME)).unwrap();
        for stop in ["#5F5AF0", "#EF61C9", "#FDB065"] {
            assert!(insync.contains(stop), "InSync icon must contain stop {stop}");
        }

        let offline = std::fs::read_to_string(dir.path().join(ICON_OFFLINE_NAME)).unwrap();
        assert!(
            offline.contains("<clipPath") && offline.contains("<line "),
            "offline icon must contain transparent clip cutout and strikethrough line"
        );
    }

    #[test]
    fn refuses_empty_or_invalid_sync_root_id_in_quota_lookup() {
        assert_eq!(lookup_quota_for_sync_root("BetterDrive!S-1-5-21!"), None);
        assert_eq!(lookup_quota_for_sync_root("MalformedId"), None);
    }

    #[test]
    fn classifies_active_vs_orphaned_sync_roots_and_paths() {
        assert!(same_path_ci(
            Path::new(r"C:\Users\Keytrap\CODEXTIME\Codex Cloud - Documents"),
            Path::new(r"c:\users\keytrap\codextime\codex cloud - documents")
        ));
        assert!(!same_path_ci(
            Path::new(r"C:\Users\Keytrap\BetterDrive"),
            Path::new(r"C:\Users\Keytrap\Other")
        ));

        // Only a key with no UserSyncRoots and no Cloud Files metadata is orphaned.
        assert!(classify_sync_root_orphaned(false, false, false, false));
        assert!(!classify_sync_root_orphaned(true, false, false, false));
        assert!(!classify_sync_root_orphaned(false, true, false, false));
        assert!(!classify_sync_root_orphaned(false, false, true, false));
        assert!(!classify_sync_root_orphaned(false, false, false, true));
    }
}
