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

const ICON_INSYNC_NAME: &str = "betterdrive-insync.svg";
const ICON_SYNCING_NAME: &str = "betterdrive-syncing.svg";
const ICON_PAUSED_NAME: &str = "betterdrive-paused.svg";
const ICON_WARNING_NAME: &str = "betterdrive-warning.svg";
const ICON_OFFLINE_NAME: &str = "betterdrive-offline.svg";

/// Crisp BetterDrive cloud silhouette path (from `assets/cloud.svg` 28x19 viewBox,
/// centered inside a 24x24 viewport via transform).
const CLOUD_PATH: &str = "M7.700 16.800 C5.397 16.800 3.321 15.415 2.437 13.288 C1.553 11.162 2.035 8.713 3.659 7.080 C5.282 5.448 7.729 4.953 9.860 5.825 C10.788 3.363 13.304 1.879 15.907 2.258 C18.510 2.637 20.499 4.777 20.686 7.401 C22.378 7.360 23.962 8.232 24.832 9.684 C25.702 11.136 25.724 12.944 24.889 14.417 C24.055 15.890 22.493 16.800 20.800 16.800 L7.700 16.800 Z";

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

fn svg_for_state(state: LiveSyncState) -> (&'static str, String) {
    match state {
        LiveSyncState::InSync => (
            ICON_INSYNC_NAME,
            format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\">\
                 <g transform=\"translate(1.5, 4.2) scale(0.75)\"><path fill=\"#635BFF\" d=\"{CLOUD_PATH}\"/></g>\
                 </svg>"
            ),
        ),
        LiveSyncState::Syncing => (
            ICON_SYNCING_NAME,
            format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\">\
                 <g transform=\"translate(1.5, 4.2) scale(0.75)\"><path fill=\"#635BFF\" d=\"{CLOUD_PATH}\"/></g>\
                 <circle cx=\"18.5\" cy=\"16.5\" r=\"4\" fill=\"#817AFF\" stroke=\"#FFFFFF\" stroke-width=\"1.2\"/>\
                 </svg>"
            ),
        ),
        LiveSyncState::Paused => (
            ICON_PAUSED_NAME,
            format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\">\
                 <g transform=\"translate(1.5, 4.2) scale(0.75)\"><path fill=\"#7C7894\" d=\"{CLOUD_PATH}\"/></g>\
                 <circle cx=\"18.5\" cy=\"16.5\" r=\"4.2\" fill=\"#F59E0B\" stroke=\"#FFFFFF\" stroke-width=\"1.1\"/>\
                 <rect x=\"16.9\" y=\"14.5\" width=\"1.1\" height=\"4\" rx=\"0.4\" fill=\"#FFFFFF\"/>\
                 <rect x=\"19.0\" y=\"14.5\" width=\"1.1\" height=\"4\" rx=\"0.4\" fill=\"#FFFFFF\"/>\
                 </svg>"
            ),
        ),
        LiveSyncState::Alert => (
            ICON_WARNING_NAME,
            format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\">\
                 <g transform=\"translate(1.5, 4.2) scale(0.75)\"><path fill=\"#635BFF\" d=\"{CLOUD_PATH}\"/></g>\
                 <circle cx=\"18.5\" cy=\"16.5\" r=\"4.2\" fill=\"#EF4444\" stroke=\"#FFFFFF\" stroke-width=\"1.1\"/>\
                 <rect x=\"18.0\" y=\"14.1\" width=\"1.1\" height=\"2.9\" rx=\"0.4\" fill=\"#FFFFFF\"/>\
                 <circle cx=\"18.55\" cy=\"18.2\" r=\"0.65\" fill=\"#FFFFFF\"/>\
                 </svg>"
            ),
        ),
        LiveSyncState::Offline => (
            ICON_OFFLINE_NAME,
            format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\" viewBox=\"0 0 24 24\">\
                 <g transform=\"translate(1.5, 4.2) scale(0.75)\"><path fill=\"#8E8B9E\" opacity=\"0.78\" d=\"{CLOUD_PATH}\"/></g>\
                 <line x1=\"4.2\" y1=\"19.8\" x2=\"19.8\" y2=\"4.2\" stroke=\"#FFFFFF\" stroke-width=\"3.2\" stroke-linecap=\"round\"/>\
                 <line x1=\"4.2\" y1=\"19.8\" x2=\"19.8\" y2=\"4.2\" stroke=\"#6E6B7D\" stroke-width=\"1.8\" stroke-linecap=\"round\"/>\
                 </svg>"
            ),
        ),
    }
}

fn icons_dir() -> Option<PathBuf> {
    Some(dirs::data_local_dir()?.join("BetterDrive").join("icons"))
}

/// Writes BetterDrive's SVG status icons into `%LOCALAPPDATA%\BetterDrive\icons\`
/// when missing or outdated, returning the folder path.
pub(crate) fn ensure_icons_in_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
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

/// Registers BetterDrive's `StorageProviderStatusUISourceFactory` COM server in HKCU
/// and attaches its CLSID to every `BetterDrive!*` key in HKLM `SyncRootManager`.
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
        ensure_icons_in_dir(dir.path()).expect("write icons");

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
                icon_file_uri(&path).is_some_and(|u| u.starts_with("file:///")),
                "{name} must map to a valid file:/// URI"
            );
        }

        let offline = std::fs::read_to_string(dir.path().join(ICON_OFFLINE_NAME)).unwrap();
        assert!(
            offline.contains("<line "),
            "offline icon must contain strikethrough line"
        );
    }

    #[test]
    fn refuses_empty_or_invalid_sync_root_id_in_quota_lookup() {
        assert_eq!(lookup_quota_for_sync_root("BetterDrive!S-1-5-21!"), None);
        assert_eq!(lookup_quota_for_sync_root("MalformedId"), None);
    }
}
