//! macOS host: system services are written in Swift in the app
//! (mac/App/Host.swift) and registered once at startup via `bd_app_register_host`.

use std::ffi::{c_char, c_void, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use rust_i18n::t;

use crate::host::{Host, MenuLabels, OneDriveFound, TaskProgress};
use crate::mac_ffi::{
    BdAppCommand, BdFolderState, BdHostVTable, BdLoginItemAction, BdLoginItemStatus, BdOneDriveAction,
};

const ONEDRIVE_INSTALLED: i32 = 1;
const ONEDRIVE_RUNNING: i32 = 2;

static HOST_VTABLE: OnceLock<BdHostVTable> = OnceLock::new();

fn host_vtable() -> Option<&'static BdHostVTable> {
    HOST_VTABLE.get()
}

fn init_mac_logging(process: &'static str) {
    // SAFETY: `host.data_dir` takes no arguments and returns an owned C string freed by `take`.
    let Some(root) = host_vtable()
        .and_then(|host| take(unsafe { (host.data_dir)() }))
        .map(PathBuf::from)
    else {
        return;
    };
    let default_spec = std::env::var("BETTERDRIVE_LOG").unwrap_or_else(|_| "info".to_owned());
    bd_log::init(bd_log::LogConfig {
        logs_dir: bd_ffi::profiles::shared_dir(&root).join("logs"),
        process,
        version: env!("CARGO_PKG_VERSION"),
        default_spec,
        stderr: false,
    });
}

fn log_ffi_panic(fn_name: &'static str, payload: Box<dyn std::any::Any + Send>) {
    let msg = bd_log::crash::format_panic_payload(&*payload);
    tracing::error!(target: "bd_app::panic", fn_name, panic = %msg, "panic caught at macOS FFI boundary");
    bd_log::flush();
    eprintln!("BetterDrive: panic in {fn_name}: {msg}");
}

/// Registers the macOS host callback vtable. Must be called once at process startup
/// before `bd_app_daemon_start`, `bd_app_daemon_leave_link`, `bd_app_open_link`, or `bd_app_main`.
///
/// # Safety
/// `vtable` must be a valid non-NULL pointer to a fully initialized `BdHostVTable`.
#[no_mangle]
pub unsafe extern "C" fn bd_app_register_host(vtable: *const BdHostVTable) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        if vtable.is_null() {
            eprintln!("BetterDrive: bd_app_register_host called with null vtable");
            return;
        }
        // SAFETY: Caller guarantees `vtable` points to a valid, initialized `BdHostVTable`.
        let _ = HOST_VTABLE.set(unsafe { *vtable });
    })) {
        log_ffi_panic("bd_app_register_host", payload);
    }
}

pub(crate) fn launched_at_login() -> bool {
    let Some(host) = host_vtable() else { return false };
    // SAFETY: `host.launched_at_login` is a stateless C host query with no pointer arguments.
    unsafe { (host.launched_at_login)() }
}

/// True when this macOS process was spawned on demand (`--ui-window`) by the
/// resident menu-bar host process to display the GPUI window.
pub(crate) fn is_ui_child() -> bool {
    std::env::var_os("BD_UI_CHILD").is_some() || std::env::args().any(|a| a == "--ui-window")
}

/// Takes ownership of a string Swift allocated with `strdup`, and frees it.
fn take(raw: *mut c_char) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: Swift returns a valid C string allocated by malloc and hands it over.
    let text = unsafe { CStr::from_ptr(raw) }.to_string_lossy().into_owned();
    // SAFETY: `raw` was allocated by Swift via `strdup`/`malloc` and is owned exclusively by `take`.
    unsafe { libc::free(raw.cast()) };
    Some(text)
}

fn c_string(text: &str) -> CString {
    if text.as_bytes().contains(&0) {
        CString::new(text.replace('\0', "")).unwrap_or_default()
    } else {
        CString::new(text).unwrap_or_default()
    }
}

fn info(key: &str) -> String {
    let Some(host) = host_vtable() else {
        return String::new();
    };
    let key = c_string(key);
    // SAFETY: `key` is a valid NUL-terminated C string; the returned pointer is freed by `take`.
    take(unsafe { (host.info)(key.as_ptr()) }).unwrap_or_default()
}

/// # Safety
/// - `ctx`, if non-null, must be a valid, aligned pointer to a live `TaskProgress` that outlives this callback.
/// - `name`, if non-null, must point to a valid NUL-terminated C string for the duration of this callback.
unsafe extern "C" fn on_progress(
    ctx: *mut c_void,
    files: u64,
    bytes: u64,
    total_files: u64,
    total_bytes: u64,
    name: *const c_char,
) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        if ctx.is_null() {
            return;
        }
        let progress = &*(ctx as *const TaskProgress);
        if total_files > 0 || total_bytes > 0 {
            progress.set_totals(total_files, total_bytes);
        }
        let name_str = if name.is_null() {
            std::borrow::Cow::Borrowed("")
        } else {
            CStr::from_ptr(name).to_string_lossy()
        };
        progress.update(files, bytes, &name_str);
    })) {
        log_ffi_panic("on_progress", payload);
    }
}

/// # Safety
/// `ctx`, if non-null, must be a valid, aligned pointer to a live `AtomicBool` that outlives this callback.
unsafe extern "C" fn is_cancelled(ctx: *mut c_void) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if ctx.is_null() {
            return 0;
        }
        let cancel = &*(ctx as *const AtomicBool);
        i32::from(cancel.load(Ordering::Relaxed))
    }))
    .unwrap_or_else(|payload| {
        log_ffi_panic("is_cancelled", payload);
        0
    })
}

/// Present while OneDrive is stopped at BetterDrive's request.
const STOPPED_FILE: &str = "onedrive-stopped";

fn sanitize_domain_name(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '/' | '\\' | ':' => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

struct MacHost {
    data_dir: Option<PathBuf>,
    domain_id: String,
    primary: bool,
}

impl MacHost {
    fn primary() -> Self {
        // SAFETY: `host.data_dir` takes no arguments and returns an owned C string freed by `take`.
        let data_dir = host_vtable()
            .and_then(|host| take(unsafe { (host.data_dir)() }))
            .map(PathBuf::from);
        Self {
            data_dir,
            domain_id: bd_ffi::profiles::PRIMARY_DOMAIN_ID.to_owned(),
            primary: true,
        }
    }

    fn domain_c(&self) -> CString {
        c_string(&self.domain_id)
    }

    /// Finder domain display name. Account 1 keeps `"OneDrive"` for backwards
    /// compatibility; additional accounts use their library title or email so each
    /// Finder sidebar entry is distinct.
    fn domain_display_name(&self) -> String {
        if self.primary {
            return "OneDrive".to_owned();
        }
        if let Some(dir) = &self.data_dir {
            if let Some(lib) = bd_ffi::library::load(dir) {
                let clean = sanitize_domain_name(&lib.title);
                if !clean.is_empty() {
                    return clean;
                }
            }
            if let Ok(bytes) = std::fs::read(dir.join(bd_ffi::ACCOUNT_FILE)) {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    for key in ["email", "name"] {
                        if let Some(raw) = val[key].as_str() {
                            let clean = sanitize_domain_name(raw);
                            if !clean.is_empty() {
                                return clean;
                            }
                        }
                    }
                }
            }
            return bd_ffi::profiles::default_domain_display_name(&self.domain_id);
        }
        bd_ffi::profiles::default_domain_display_name(&self.domain_id)
    }
}

impl Host for MacHost {
    fn data_dir(&self) -> Result<PathBuf, String> {
        if let Some(dir) = &self.data_dir {
            return Ok(dir.clone());
        }
        // SAFETY: `host.data_dir` takes no arguments and returns an owned C string freed by `take`.
        host_vtable()
            .and_then(|host| take(unsafe { (host.data_dir)() }))
            .map(PathBuf::from)
            .ok_or_else(|| t!("error.no_data_dir").into_owned())
    }
    fn client_id(&self) -> String {
        self.policy().client_id
    }
    fn policy(&self) -> bd_auth::policy::EnterprisePolicy {
        let opt = |key: &str| {
            let v = info(key);
            let trimmed = v.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        let os_layer = bd_auth::policy::PolicyLayer {
            client_id: opt("client_id_managed"),
            tenant_id: opt("tenant_id"),
            cloud: opt("cloud"),
            authority_url: opt("authority_url"),
            graph_base_url: opt("graph_base_url"),
        };
        bd_auth::policy::set_os_policy_override(os_layer.clone());
        let bundle_client_id = opt("client_id").unwrap_or_else(|| crate::CLIENT_ID.to_owned());
        let env = bd_auth::policy::load_env_policy();
        bd_auth::policy::resolve_from_layers(os_layer, env, &bundle_client_id)
            .unwrap_or_else(|_| bd_auth::policy::EnterprisePolicy::default())
    }
    fn version(&self) -> String {
        info("version")
    }
    fn file_manager(&self) -> &'static str {
        "Finder"
    }
    fn supports_multiple_accounts(&self) -> bool {
        true
    }
    fn for_account(&self, data_dir: &Path) -> Option<Arc<dyn Host>> {
        Some(Arc::new(MacHost {
            data_dir: Some(data_dir.to_owned()),
            domain_id: bd_ffi::profiles::domain_id(data_dir),
            primary: false,
        }))
    }
    fn is_primary(&self) -> bool {
        self.primary
    }
    fn folder_enabled(&self) -> Option<bool> {
        let host = host_vtable()?;
        let domain = self.domain_c();
        // SAFETY: `domain` is a valid NUL-terminated C string living through the call.
        match unsafe { (host.folder_state)(domain.as_ptr()) } {
            BdFolderState::Disabled => Some(false),
            BdFolderState::Enabled => Some(true),
            BdFolderState::Unknown => None,
        }
    }
    fn set_folder(&self, enabled: bool) -> Result<(), String> {
        let Some(host) = host_vtable() else {
            return Err(t!("error.folder_unavailable").into_owned());
        };
        let domain = self.domain_c();
        let display = c_string(&self.domain_display_name());
        // SAFETY: `domain` and `display` are valid NUL-terminated C strings; any returned error string is freed by `take`.
        match take(unsafe { (host.set_folder)(domain.as_ptr(), display.as_ptr(), enabled) }) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    fn signal(&self) {
        let Some(host) = host_vtable() else { return };
        let domain = self.domain_c();
        // SAFETY: `domain` is a valid NUL-terminated C string living through the call.
        unsafe { (host.signal)(domain.as_ptr()) }
    }
    fn folder_path(&self) -> Option<PathBuf> {
        let host = host_vtable()?;
        let domain = self.domain_c();
        // SAFETY: `domain` is a valid NUL-terminated C string; the returned pointer is freed by `take`.
        take(unsafe { (host.folder_path)(domain.as_ptr()) }).map(PathBuf::from)
    }
    fn open_folder(&self) -> bool {
        let Some(host) = host_vtable() else { return false };
        let domain = self.domain_c();
        // SAFETY: `domain` is a valid NUL-terminated C string living through the call.
        unsafe { (host.open_folder)(domain.as_ptr()) };
        true
    }
    fn open_item(&self, what: &str) -> bool {
        if !bd_model::names::is_safe_relative_path(what) {
            return false;
        }
        let Some(host) = host_vtable() else { return false };
        let domain = self.domain_c();
        let rel = c_string(what);
        // SAFETY: `domain` and `rel` are valid NUL-terminated C strings living through the call.
        unsafe { (host.open_item)(domain.as_ptr(), rel.as_ptr()) }
    }
    fn open_office_item(&self, what: &str, office_uri: &str, web_url: &str) -> bool {
        if !bd_model::names::is_safe_relative_path(what) {
            return false;
        }
        let Some(host) = host_vtable() else { return false };
        let domain = self.domain_c();
        let rel = c_string(what);
        let uri = c_string(office_uri);
        let web = c_string(web_url);
        // SAFETY: `domain`, `rel`, `uri`, and `web` are valid NUL-terminated C strings living through the call.
        unsafe { (host.open_office_item)(domain.as_ptr(), rel.as_ptr(), uri.as_ptr(), web.as_ptr()) }
    }
    fn reveal_item(&self, what: &str) -> bool {
        if !bd_model::names::is_safe_relative_path(what) {
            return false;
        }
        let Some(host) = host_vtable() else { return false };
        let domain = self.domain_c();
        let rel = c_string(what);
        // SAFETY: `domain` and `rel` are valid NUL-terminated C strings living through the call.
        unsafe { (host.reveal_item)(domain.as_ptr(), rel.as_ptr()) }
    }
    fn set_window_visible(&self, visible: bool) {
        let Some(host) = host_vtable() else { return };
        // SAFETY: `host.window_visible` takes a plain boolean flag with no pointer arguments.
        unsafe { (host.window_visible)(visible) }
    }
    fn on_demand_actions(&self) -> bool {
        true
    }
    fn free_space(&self, progress: &TaskProgress) -> Result<u64, String> {
        let Some(host) = host_vtable() else {
            return Err(t!("error.folder_unavailable").into_owned());
        };
        let domain = self.domain_c();
        let mut bytes = 0u64;
        // SAFETY: `progress` lives for the entire synchronous FFI call; `bytes` is a valid out-pointer.
        let err = take(unsafe {
            (host.free_space)(
                domain.as_ptr(),
                on_progress,
                (progress as *const TaskProgress).cast_mut().cast(),
                &mut bytes,
            )
        });
        match err {
            Some(msg) => Err(msg),
            None => Ok(bytes),
        }
    }
    fn frees_files(&self) -> bool {
        true
    }
    fn free_file(&self, path: &Path) -> Result<u64, String> {
        let Some(host) = host_vtable() else {
            return Err(t!("error.folder_unavailable").into_owned());
        };
        let Some(root) = self.folder_path() else {
            return Err(t!("error.folder_unavailable").into_owned());
        };
        let Ok(rel) = path.strip_prefix(&root) else {
            return Ok(0);
        };
        let rel_str = rel.to_string_lossy();
        let domain = self.domain_c();
        let rel_c = c_string(&rel_str);
        let mut bytes = 0u64;
        // SAFETY: `bytes` is a valid writable local.
        let err = take(unsafe { (host.free_file)(domain.as_ptr(), rel_c.as_ptr(), &mut bytes) });
        match err {
            Some(msg) => Err(msg),
            None => Ok(bytes),
        }
    }
    fn download_all(&self, cancel: &AtomicBool, progress: &TaskProgress) -> Result<u64, String> {
        let Some(host) = host_vtable() else {
            return Err(t!("error.folder_unavailable").into_owned());
        };
        let domain = self.domain_c();
        let mut bytes = 0u64;
        // SAFETY: `cancel` and `progress` live for the entire synchronous FFI call.
        let err = take(unsafe {
            (host.download_all)(
                domain.as_ptr(),
                is_cancelled,
                (cancel as *const AtomicBool).cast_mut().cast(),
                on_progress,
                (progress as *const TaskProgress).cast_mut().cast(),
                &mut bytes,
            )
        });
        match err {
            Some(msg) => Err(msg),
            None => Ok(bytes),
        }
    }
    fn available_disk_space(&self) -> Option<u64> {
        // SAFETY: `host.available_disk_space` is a host query with no pointer arguments.
        let bytes = host_vtable().map_or(0, |host| unsafe { (host.available_disk_space)() });
        if bytes > 0 {
            Some(bytes)
        } else {
            self.data_dir()
                .ok()
                .and_then(|p| crate::host::available_disk_space_at(&p))
        }
    }
    fn local_disk_usage(&self) -> Option<(u64, u64)> {
        let host = host_vtable()?;
        let domain = self.domain_c();
        let (mut files, mut bytes) = (0u64, 0u64);
        // SAFETY: both pointers are valid writable locals.
        let ok = unsafe { (host.disk_usage)(domain.as_ptr(), &mut files, &mut bytes) };
        ok.then_some((files, bytes))
    }

    // macOS keeps OneDrive's private settings out of reach under App Sandbox;
    // CloudStorage folders are discovered through a user-consented read-only
    // security-scoped bookmark and audited metadata-only (zero hydration).
    fn find_onedrive(&self) -> Option<OneDriveFound> {
        let host = host_vtable()?;
        // SAFETY: `host.onedrive` takes an action enum value with no pointer arguments.
        let state = unsafe { (host.onedrive)(BdOneDriveAction::Status) };
        if state & ONEDRIVE_INSTALLED == 0 {
            return None;
        }
        // SAFETY: `host.onedrive_inventory` returns an owned C string freed by `take`.
        let raw_inv = take(unsafe { (host.onedrive_inventory)() }).unwrap_or_default();
        let inventory = crate::onedrive_mac::parse_inventory_json(&raw_inv);
        let (drives, folders) = crate::onedrive_mac::build_detected_drives(&inventory);
        Some(OneDriveFound {
            running: state & ONEDRIVE_RUNNING != 0,
            folders,
            drives,
            needs_folder_access: !inventory.granted,
            settings_import_unavailable: true,
            ..OneDriveFound::default()
        })
    }
    fn request_onedrive_folder_access(&self) -> Result<Option<OneDriveFound>, String> {
        let Some(host) = host_vtable() else {
            return Ok(None);
        };
        let prompt = c_string(&t!("wizard.macos_grant_prompt"));
        let message = c_string(&t!("wizard.macos_grant_message"));
        // SAFETY: Both pointers come from valid `CString` instances alive across the call.
        let _granted = unsafe { (host.request_cloud_storage_access)(prompt.as_ptr(), message.as_ptr()) };
        Ok(self.find_onedrive())
    }
    fn audit_onedrive_unsynced(
        &self,
        account_data_dir: &Path,
        target_folders: &[PathBuf],
    ) -> Result<Vec<(PathBuf, Vec<String>)>, String> {
        if target_folders.is_empty() {
            return Ok(Vec::new());
        }
        let Some(host) = host_vtable() else {
            return Err(t!("error.folder_unavailable").into_owned());
        };
        // SAFETY: `host.onedrive_inventory` returns an owned C string freed by `take`.
        let raw_inv = take(unsafe { (host.onedrive_inventory)() }).unwrap_or_default();
        let inventory = crate::onedrive_mac::parse_inventory_json(&raw_inv);
        if !inventory.granted {
            return Err("CloudStorage security-scoped access unavailable".to_owned());
        }
        let selected_drives = crate::onedrive_mac::filter_inventory_drives(&inventory, target_folders);
        if selected_drives.is_empty() {
            return Err("selected OneDrive folder is not available in CloudStorage".to_owned());
        }

        struct AuditCtx<'a> {
            drives: &'a [&'a crate::onedrive_mac::ScannedOneDriveFolder],
            data_dir: &'a Path,
            result: Result<Vec<(PathBuf, Vec<String>)>, String>,
        }

        unsafe extern "C" fn run_audit(ctx: *mut c_void, _root_path: *const c_char) -> i32 {
            catch_unwind(AssertUnwindSafe(|| {
                if ctx.is_null() {
                    return -1;
                }
                // SAFETY: `ctx` is a valid, exclusively borrowed `&mut AuditCtx` passed from `audit_onedrive_unsynced`.
                let audit = unsafe { &mut *(ctx as *mut AuditCtx<'_>) };
                let mut out = Vec::new();
                for scanned in audit.drives {
                    let folder = PathBuf::from(&scanned.path);
                    match crate::onedrive_mac::audit_materialized_files_against_state_db(
                        &folder,
                        &scanned.materialized_files,
                        audit.data_dir,
                    ) {
                        Ok(unsynced) => out.push((folder, unsynced)),
                        Err(e) => {
                            audit.result = Err(e);
                            return -1;
                        }
                    }
                }
                audit.result = Ok(out);
                0
            }))
            .unwrap_or_else(|payload| {
                log_ffi_panic("run_audit", payload);
                -1
            })
        }

        let mut ctx = AuditCtx {
            drives: &selected_drives,
            data_dir: account_data_dir,
            result: Ok(Vec::new()),
        };
        // SAFETY: `ctx` lives on this stack frame for the duration of the synchronous callback invocation.
        let status = unsafe { (host.with_cloud_storage_access)(run_audit, (&mut ctx as *mut AuditCtx<'_>).cast()) };
        if status < 0 && ctx.result.is_ok() {
            return Err("CloudStorage security-scoped access unavailable".to_owned());
        }
        ctx.result
    }
    fn copy_onedrive_unsynced(
        &self,
        source_root: &Path,
        rel_paths: &[String],
    ) -> Result<crate::host::UnsyncedCopyReport, String> {
        if rel_paths.is_empty() {
            return Ok(crate::host::UnsyncedCopyReport::default());
        }
        let Some(host) = host_vtable() else {
            return Err(t!("error.folder_unavailable").into_owned());
        };
        let src = c_string(&source_root.to_string_lossy());
        let domain = self.domain_c();
        let json = serde_json::to_string(rel_paths).map_err(|e| e.to_string())?;
        let json_c = c_string(&json);
        // SAFETY: All three pointers reference live null-terminated `CString` buffers.
        // `host.copy_unsynced_files` returns an owned malloc-allocated JSON C string freed by `take`.
        let raw = take(unsafe { (host.copy_unsynced_files)(src.as_ptr(), domain.as_ptr(), json_c.as_ptr()) })
            .ok_or_else(|| t!("error.folder_unavailable").into_owned())?;
        crate::onedrive_mac::parse_copy_report_json(&raw)
    }
    fn take_sync_links(&self) {
        if self.primary {
            if let Some(host) = host_vtable() {
                // SAFETY: `host.take_sync_links` takes no arguments and claims the `odopen` URL scheme.
                let _ = unsafe { (host.take_sync_links)() };
            }
        }
    }
    fn stop_onedrive(&self) -> Result<(), String> {
        let Some(host) = host_vtable() else {
            return Err(t!("error.onedrive_running").into_owned());
        };
        let marker = self.data_dir()?.join(STOPPED_FILE);
        // SAFETY: `host.onedrive` takes an action enum value with no pointer arguments.
        if unsafe { (host.onedrive)(BdOneDriveAction::Quit) } != 1 {
            return Err(t!("error.onedrive_running").into_owned());
        }
        std::fs::write(&marker, b"").map_err(|e| e.to_string())?;
        Ok(())
    }
    fn open_login_items(&self) -> bool {
        let Some(host) = host_vtable() else { return false };
        // SAFETY: `host.onedrive` takes an action enum value with no pointer arguments.
        unsafe { (host.onedrive)(BdOneDriveAction::OpenLoginItems) == 1 }
    }
    fn restore_onedrive(&self) -> Result<(), String> {
        let marker = self.data_dir()?.join(STOPPED_FILE);
        if let Some(host) = host_vtable() {
            // SAFETY: `host.restore_sync_links` takes no pointer arguments.
            let _ = unsafe { (host.restore_sync_links)() };
        }
        // SAFETY: `host.onedrive` takes an action enum value with no pointer arguments.
        let launched = host_vtable().is_some_and(|host| unsafe { (host.onedrive)(BdOneDriveAction::Launch) == 1 });
        match std::fs::remove_file(marker) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => {}
        }
        if !launched && self.find_onedrive().is_some() {
            return Err(t!("error.not_on_this_system").into_owned());
        }
        Ok(())
    }
    fn onedrive_stopped(&self) -> bool {
        let marker = self.data_dir().ok().map(|dir| dir.join(STOPPED_FILE));
        let Some(marker) = marker else { return false };
        if !marker.is_file() {
            return false;
        }
        // If OneDrive was started again (e.g. after reboot), clear the stale marker so
        // About accurately shows it as active instead of stuck on "Stopped".
        let running = host_vtable().is_some_and(|host| {
            // SAFETY: `host.onedrive` takes an action enum value with no pointer arguments.
            let status = unsafe { (host.onedrive)(BdOneDriveAction::Status) };
            status & ONEDRIVE_RUNNING != 0
        });
        if running {
            let _ = std::fs::remove_file(&marker);
            return false;
        }
        true
    }

    fn notify(&self, title: &str, body: &str) {
        let Some(host) = host_vtable() else { return };
        let (title, body) = (c_string(title), c_string(body));
        // SAFETY: `title` and `body` are valid NUL-terminated C strings living through the call.
        unsafe { (host.notify)(title.as_ptr(), body.as_ptr()) }
    }

    fn updates_available(&self) -> bool {
        info("updates") == "1"
    }
    fn check_updates(&self) {
        let Some(host) = host_vtable() else { return };
        // SAFETY: `host.check_updates` takes no arguments and delegates to the Swift host.
        unsafe { (host.check_updates)() }
    }
    fn launch_at_login(&self) -> bool {
        let Some(host) = host_vtable() else { return false };
        // SAFETY: `host.login_item` takes an enum action with no pointer arguments.
        unsafe { (host.login_item)(BdLoginItemAction::Query) == BdLoginItemStatus::Enabled }
    }
    fn set_launch_at_login(&self, wanted: bool) -> Result<bool, String> {
        let Some(host) = host_vtable() else {
            return Err(t!("error.login_item").into_owned());
        };
        let action = if wanted {
            BdLoginItemAction::Enable
        } else {
            BdLoginItemAction::Disable
        };
        // SAFETY: `host.login_item` takes an enum action with no pointer arguments.
        match unsafe { (host.login_item)(action) } {
            BdLoginItemStatus::Disabled => Ok(false),
            BdLoginItemStatus::Enabled => Ok(true),
            BdLoginItemStatus::Refused => Err(t!("error.login_item").into_owned()),
        }
    }
    fn set_menu(&self, summary: &str, alert: bool, paused: bool) {
        if !self.primary {
            return;
        }
        let Some(host) = host_vtable() else { return };
        let summary = c_string(summary);
        // SAFETY: `summary` is a valid NUL-terminated C string living through the call.
        unsafe { (host.menu)(summary.as_ptr(), alert, paused) }
    }
    fn set_menu_labels(&self, labels: &MenuLabels) {
        if !self.primary {
            return;
        }
        let Some(host) = host_vtable() else { return };
        let (show, folder, pause, resume, refresh, updates, quit) = (
            c_string(&labels.show),
            c_string(&labels.folder),
            c_string(&labels.pause),
            c_string(&labels.resume),
            c_string(&labels.refresh),
            c_string(&labels.updates),
            c_string(&labels.quit),
        );
        // SAFETY: All seven label `CString`s are valid NUL-terminated C strings living through the call.
        unsafe {
            (host.menu_labels)(
                show.as_ptr(),
                folder.as_ptr(),
                pause.as_ptr(),
                resume.as_ptr(),
                refresh.as_ptr(),
                updates.as_ptr(),
                quit.as_ptr(),
            )
        }
    }
    fn ready(self: Arc<Self>) {
        if self.primary {
            if let Some(host) = host_vtable() {
                // SAFETY: `host.ready` takes no arguments and notifies the Swift host that UI is ready.
                unsafe { (host.ready)() }
            }
        }
    }
    fn quit_on_close(&self) -> bool {
        is_ui_child()
    }
    fn request_quit_all(&self) {
        if is_ui_child() {
            if let Some(host) = host_vtable() {
                // SAFETY: `host.request_quit_all` takes no arguments and signals the Swift host to exit.
                unsafe { (host.request_quit_all)() }
            }
        }
    }
}

/// Runs the app; returns only when it quits. Call from the main thread.
#[no_mangle]
pub extern "C" fn bd_app_main() {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        init_mac_logging("app_ui");
        crate::run(Arc::new(MacHost::primary()), false);
        bd_log::flush();
    })) {
        log_ffi_panic("bd_app_main", payload);
    }
}

/// Sends a menu bar or parent host command to the running GPUI window process.
#[no_mangle]
pub extern "C" fn bd_app_command(command: BdAppCommand) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| match command {
        BdAppCommand::ShowWindow => crate::send(crate::Command::ShowWindow),
        BdAppCommand::Refresh => crate::send(crate::Command::Refresh),
        BdAppCommand::OpenFolder => crate::send(crate::Command::OpenFolder),
        BdAppCommand::TogglePause => crate::send(crate::Command::TogglePause),
        BdAppCommand::CheckUpdates => crate::send(crate::Command::CheckUpdates),
        BdAppCommand::Quit => crate::send(crate::Command::Quit),
    })) {
        log_ffi_panic("bd_app_command", payload);
    }
}

// ---- Lightweight zero-GPUI background sync daemon (resident macOS menu-bar host) ----

struct DaemonState {
    ui_open: bool,
    force_refresh: bool,
    toggle_pause: bool,
    stop: bool,
}

struct DaemonHandle {
    control: Arc<(Mutex<DaemonState>, Condvar)>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

static DAEMON: OnceLock<DaemonHandle> = OnceLock::new();

fn push_daemon_menu_labels() {
    let Some(host) = host_vtable() else { return };
    let show = c_string(&t!("menu.show"));
    let folder = c_string(&t!("menu.folder"));
    let pause = c_string(&t!("menu.pause"));
    let resume = c_string(&t!("menu.resume"));
    let refresh = c_string(&t!("menu.refresh"));
    let updates = c_string(&t!("menu.updates"));
    let quit = c_string(&t!("menu.quit"));
    // SAFETY: All seven label `CString`s are valid NUL-terminated C strings living through the call.
    unsafe {
        (host.menu_labels)(
            show.as_ptr(),
            folder.as_ptr(),
            pause.as_ptr(),
            resume.as_ptr(),
            refresh.as_ptr(),
            updates.as_ptr(),
            quit.as_ptr(),
        );
    }
}

fn push_daemon_menu(summary: &str, alert: bool, paused: bool) {
    let Some(host) = host_vtable() else { return };
    let summary = c_string(summary);
    // SAFETY: `summary` is a valid NUL-terminated C string living through the call.
    unsafe { (host.menu)(summary.as_ptr(), alert, paused) };
}

struct DaemonAccount {
    dir: PathBuf,
    domain: String,
    bridge: bd_ffi::Bridge,
    known_refusals: usize,
    consecutive_errors: u32,
    next_retry_at: Option<std::time::Instant>,
    last_error: Option<String>,
}

const DAEMON_IDLE_POLL_SECS: u64 = 60;
const DAEMON_REFRESH_MIN_INTERVAL_SECS: u64 = 55;
const DAEMON_ERROR_BACKOFF_SECS: [u64; 4] = [30, 60, 120, 300];

fn daemon_error_backoff_duration(consecutive_errors: u32) -> Duration {
    let idx = (consecutive_errors.saturating_sub(1) as usize).min(DAEMON_ERROR_BACKOFF_SECS.len() - 1);
    Duration::from_secs(DAEMON_ERROR_BACKOFF_SECS[idx])
}

fn daemon_loop(control: Arc<(Mutex<DaemonState>, Condvar)>) {
    // SAFETY: `host.data_dir` takes no arguments and returns an owned C string freed by `take`.
    let Some(root) = host_vtable()
        .and_then(|host| take(unsafe { (host.data_dir)() }))
        .map(PathBuf::from)
    else {
        return;
    };
    init_mac_logging("app_daemon");
    bd_activity::open(&root);

    let mut accounts: Vec<DaemonAccount> = Vec::new();
    let mut last_sync: Option<String> = None;
    let mut idle_ticks: u32 = 0;

    let reload_locale_and_labels = |root: &Path| {
        let settings = crate::settings::Settings::load(root).with_overrides();
        rust_i18n::set_locale(settings.language.code());
        push_daemon_menu_labels();
        settings
    };

    let mut settings = reload_locale_and_labels(&root);

    loop {
        // Wait while the on-demand GPUI window process is active so only one process
        // holds SQLite bridges and runs periodic delta refreshes.
        let (mut force_refresh, toggle_pause) = {
            let (lock, cv) = &*control;
            let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
            if st.stop {
                break;
            }
            if st.ui_open {
                if !accounts.is_empty() {
                    accounts.clear();
                    crate::reclaim_os_memory();
                }
                while st.ui_open && !st.stop {
                    st = cv.wait(st).unwrap_or_else(|p| p.into_inner());
                }
                if st.stop {
                    break;
                }
                // UI child just exited: reload settings, language, labels, and accounts.
                settings = reload_locale_and_labels(&root);
            }
            let force = st.force_refresh;
            let toggle = st.toggle_pause;
            st.force_refresh = false;
            st.toggle_pause = false;
            (force, toggle)
        };

        // Reconcile signed-in account profiles with open bridges.
        let active_dirs: Vec<PathBuf> = bd_ffi::profiles::all(&root)
            .into_iter()
            .filter(|dir| bd_ffi::library::token_path(dir).exists())
            .collect();
        accounts.retain(|acct| active_dirs.contains(&acct.dir));
        for dir in &active_dirs {
            if !accounts.iter().any(|acct| &acct.dir == dir) {
                if let Ok(bridge) = bd_ffi::Bridge::open(dir) {
                    let domain = bd_ffi::profiles::domain_id(dir);
                    let known_refusals =
                        serde_json::from_str::<serde_json::Value>(&bridge.call(r#"{"op":"refusals"}"#))
                            .ok()
                            .and_then(|v| v["ok"].as_array().map(|a| a.len()))
                            .unwrap_or(0);
                    accounts.push(DaemonAccount {
                        dir: dir.clone(),
                        domain,
                        bridge,
                        known_refusals,
                        consecutive_errors: 0,
                        next_retry_at: None,
                        last_error: None,
                    });
                }
            }
        }

        if toggle_pause && !accounts.is_empty() {
            let currently_all_paused = accounts.iter().all(|acct| bd_ffi::prefs::Prefs::load(&acct.dir).paused);
            let next_paused = !currently_all_paused;
            for acct in &accounts {
                let mut prefs = bd_ffi::prefs::Prefs::load(&acct.dir);
                prefs.paused = next_paused;
                let req = serde_json::json!({ "op": "set_prefs", "prefs": prefs }).to_string();
                let _ = acct.bridge.call(&req);
                if let Some(host) = host_vtable() {
                    let dom_c = c_string(&acct.domain);
                    // SAFETY: `dom_c` is a valid NUL-terminated C string living through the call.
                    unsafe { (host.signal)(dom_c.as_ptr()) };
                }
            }
            if !next_paused {
                force_refresh = true;
            }
        }

        let mut any_paused = false;
        let mut all_paused = !accounts.is_empty();
        let mut any_alert = false;
        let mut any_error: Option<String> = None;
        let mut did_work = false;
        let now = std::time::Instant::now();

        if accounts.is_empty() {
            push_daemon_menu(&t!("menu.not_connected"), false, false);
        } else {
            for acct in &mut accounts {
                let prefs = bd_ffi::prefs::Prefs::load(&acct.dir);
                if prefs.paused {
                    any_paused = true;
                    if acct.known_refusals > 0 {
                        any_alert = true;
                    }
                    continue;
                }
                all_paused = false;
                let backing_off = !force_refresh && acct.next_retry_at.is_some_and(|until| now < until);
                if backing_off {
                    any_alert = true;
                    if any_error.is_none() {
                        any_error = acct.last_error.clone();
                    }
                } else {
                    let req = if force_refresh {
                        r#"{"op":"refresh","min_interval":0}"#.to_owned()
                    } else {
                        format!(r#"{{"op":"refresh","min_interval":{DAEMON_REFRESH_MIN_INTERVAL_SECS}}}"#)
                    };
                    if let Ok(reply) = serde_json::from_str::<serde_json::Value>(&acct.bridge.call(&req)) {
                        if let Some(ok) = reply.get("ok") {
                            acct.consecutive_errors = 0;
                            acct.next_retry_at = None;
                            acct.last_error = None;
                            let skipped = ok["skipped"].as_bool().unwrap_or(false);
                            if !skipped {
                                did_work = true;
                                let upserted = ok["upserted"].as_u64().unwrap_or(0);
                                let deleted = ok["deleted"].as_u64().unwrap_or(0);
                                if upserted > 0 || deleted > 0 {
                                    if let Some(host) = host_vtable() {
                                        let dom_c = c_string(&acct.domain);
                                        // SAFETY: `dom_c` is a valid NUL-terminated C string living through the call.
                                        unsafe { (host.signal)(dom_c.as_ptr()) };
                                    }
                                }
                                last_sync = Some(chrono::Local::now().format("%H:%M").to_string());
                            }
                        } else if let Some(err) = reply["error"].as_str() {
                            acct.consecutive_errors = acct.consecutive_errors.saturating_add(1);
                            let delay = daemon_error_backoff_duration(acct.consecutive_errors);
                            acct.next_retry_at = Some(now + delay);
                            any_alert = true;
                            let code = reply["code"].as_str().unwrap_or_default();
                            let msg = if code == "not_signed_in" {
                                t!("hero.session_expired").into_owned()
                            } else {
                                err.to_owned()
                            };
                            acct.last_error = Some(msg.clone());
                            if any_error.is_none() {
                                any_error = Some(msg);
                            }
                        }
                    }
                }
                if let Ok(reply) = serde_json::from_str::<serde_json::Value>(&acct.bridge.call(r#"{"op":"refusals"}"#))
                {
                    if let Some(list) = reply["ok"].as_array() {
                        let count = list.len();
                        if count > acct.known_refusals && settings.notify_refused {
                            if let Some(host) = host_vtable() {
                                let title = c_string(&t!("notify.refused_title"));
                                let body = c_string(&t!("refusals.title", count = count));
                                // SAFETY: `title` and `body` are valid NUL-terminated C strings living through the call.
                                unsafe { (host.notify)(title.as_ptr(), body.as_ptr()) };
                            }
                        }
                        acct.known_refusals = count;
                        if count > 0 {
                            any_alert = true;
                        }
                    }
                }
                acct.bridge.shrink_memory();
            }

            let live = bd_activity::live_snapshot();
            let summary = if let Some(task) = live.running.first() {
                if task.what.is_empty() {
                    t!("status.reading").into_owned()
                } else {
                    let name = task.what.rsplit('/').next().unwrap_or(&task.what);
                    t!("activity.summary", what = name).into_owned()
                }
            } else if let Some(err) = any_error {
                err
            } else if all_paused {
                t!("menu.paused").into_owned()
            } else if let Some(ref time) = last_sync {
                t!("menu.up_to_date", time = time).into_owned()
            } else if any_paused {
                t!("menu.paused").into_owned()
            } else {
                t!("menu.connected").into_owned()
            };
            push_daemon_menu(&summary, any_alert, all_paused);
        }

        idle_ticks = idle_ticks.wrapping_add(1);
        if did_work || idle_ticks.is_multiple_of(3) {
            crate::reclaim_os_memory();
        }

        // Sleep up to 60s (woken immediately by UI open/close, Refresh Now, Pause/Resume, or Quit).
        let (lock, cv) = &*control;
        let st = lock.lock().unwrap_or_else(|p| p.into_inner());
        if st.stop {
            break;
        }
        if !st.ui_open && !st.force_refresh && !st.toggle_pause {
            let _ = cv.wait_timeout(st, Duration::from_secs(DAEMON_IDLE_POLL_SECS));
        }
    }
}

/// Starts the lightweight zero-GPUI background sync daemon for the resident macOS host.
#[no_mangle]
pub extern "C" fn bd_app_daemon_start() {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        init_mac_logging("app_daemon");
        let handle = DAEMON.get_or_init(|| DaemonHandle {
            control: Arc::new((
                Mutex::new(DaemonState {
                    ui_open: false,
                    force_refresh: false,
                    toggle_pause: false,
                    stop: false,
                }),
                Condvar::new(),
            )),
            thread: Mutex::new(None),
        });
        let mut slot = handle.thread.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_some() {
            return;
        }
        let control = handle.control.clone();
        if let Ok(join) = std::thread::Builder::new()
            .name("bd-mac-daemon".into())
            .spawn(move || daemon_loop(control))
        {
            *slot = Some(join);
        }
    })) {
        log_ffi_panic("bd_app_daemon_start", payload);
    }
}

/// Pauses (when `open` is true) or resumes (when `open` is false) the background daemon
/// while the on-demand GPUI window process is running.
#[no_mangle]
pub extern "C" fn bd_app_daemon_set_ui_open(open: bool) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        let Some(handle) = DAEMON.get() else { return };
        let (lock, cv) = &*handle.control;
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        st.ui_open = open;
        cv.notify_all();
    })) {
        log_ffi_panic("bd_app_daemon_set_ui_open", payload);
    }
}

/// Triggers an immediate background refresh across all accounts from the menu bar.
#[no_mangle]
pub extern "C" fn bd_app_daemon_refresh() {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        let Some(handle) = DAEMON.get() else { return };
        let (lock, cv) = &*handle.control;
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        st.force_refresh = true;
        cv.notify_all();
    })) {
        log_ffi_panic("bd_app_daemon_refresh", payload);
    }
}

/// Toggles pause/resume across all configured accounts when the headless macOS daemon runs alone.
#[no_mangle]
pub extern "C" fn bd_app_daemon_toggle_pause() {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        let Some(handle) = DAEMON.get() else { return };
        let (lock, cv) = &*handle.control;
        let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
        st.toggle_pause = true;
        cv.notify_all();
    })) {
        log_ffi_panic("bd_app_daemon_toggle_pause", payload);
    }
}

/// Validates an incoming SharePoint "Sync" (`odopen://`) link, persists it for
/// `take_link`, and dispatches `Command::ShowWindow` so `Accounts::open_link` runs.
/// Returns `1` when the URL was a valid SharePoint sync link, `0` otherwise.
///
/// # Safety
/// `link` must be NULL or a valid NUL-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn bd_app_open_link(link: *const c_char) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if link.is_null() {
            return 0;
        }
        // SAFETY: Caller passes a valid null-terminated UTF-8 string from Swift.
        let Ok(raw) = unsafe { CStr::from_ptr(link) }.to_str() else {
            return 0;
        };
        if !bd_ffi::library::is_link(raw) || bd_ffi::library::parse(raw).is_none() {
            return 0;
        }
        // SAFETY: `host.data_dir` takes no arguments and returns an owned C string freed by `take`.
        let Some(root) = host_vtable()
            .and_then(|host| take(unsafe { (host.data_dir)() }))
            .map(PathBuf::from)
        else {
            return 0;
        };
        bd_ffi::library::leave(&root, raw);
        crate::send(crate::Command::ShowWindow);
        1
    }))
    .unwrap_or_else(|payload| {
        log_ffi_panic("bd_app_open_link", payload);
        0
    })
}

/// Saves a SharePoint "Sync" (`odopen://`) link for the UI process to open.
///
/// # Safety
/// `link` must be NULL or a valid NUL-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn bd_app_daemon_leave_link(link: *const c_char) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `link` is NULL or a valid NUL-terminated UTF-8 C string.
        let _ = unsafe { bd_app_open_link(link) };
    })) {
        log_ffi_panic("bd_app_daemon_leave_link", payload);
    }
}

/// Stops the background daemon thread cleanly before the macOS host exits.
#[no_mangle]
pub extern "C" fn bd_app_daemon_stop() {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        let Some(handle) = DAEMON.get() else { return };
        {
            let (lock, cv) = &*handle.control;
            let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
            st.stop = true;
            cv.notify_all();
        }
        if let Some(join) = handle.thread.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = join.join();
        }
        bd_log::flush();
    })) {
        log_ffi_panic("bd_app_daemon_stop", payload);
    }
}
