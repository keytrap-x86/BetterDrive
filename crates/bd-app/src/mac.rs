//! macOS host: system services are written in Swift in the app
//! (mac/App/Host.swift) and called here through their C functions.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use rust_i18n::t;

use crate::host::{Host, MenuLabels, OneDriveFound, TaskProgress};

type ProgressCallback = unsafe extern "C" fn(
    ctx: *mut c_void,
    files: u64,
    bytes: u64,
    total_files: u64,
    total_bytes: u64,
    name: *const c_char,
);
type CancelCallback = unsafe extern "C" fn(ctx: *mut c_void) -> i32;
type BookmarkCallback = unsafe extern "C" fn(ctx: *mut c_void, root_path: *const c_char) -> i32;

extern "C" {
    fn bd_host_data_dir() -> *mut c_char;
    fn bd_host_info(key: *const c_char) -> *mut c_char;
    fn bd_host_folder_state(domain_id: *const c_char) -> i32;
    fn bd_host_folder_path(domain_id: *const c_char) -> *mut c_char;
    fn bd_host_set_folder(domain_id: *const c_char, display_name: *const c_char, enabled: i32) -> *mut c_char;
    fn bd_host_signal(domain_id: *const c_char);
    fn bd_host_check_updates();
    fn bd_host_login_item(action: i32) -> i32;
    fn bd_host_launched_at_login() -> i32;
    fn bd_host_request_quit_all();
    fn bd_host_window_visible(visible: i32);
    fn bd_host_menu(summary: *const c_char, alert: i32);
    fn bd_host_menu_labels(
        show: *const c_char,
        folder: *const c_char,
        refresh: *const c_char,
        updates: *const c_char,
        quit: *const c_char,
    );
    fn bd_host_ready();
    fn bd_host_onedrive(action: i32) -> i32;
    fn bd_host_take_sync_links() -> i32;
    fn bd_host_restore_sync_links() -> i32;
    fn bd_host_request_cloud_storage_access(prompt: *const c_char, message: *const c_char) -> i32;
    fn bd_host_onedrive_inventory() -> *mut c_char;
    fn bd_host_with_cloud_storage_access(callback: BookmarkCallback, ctx: *mut c_void) -> i32;
    fn bd_host_copy_unsynced_files(
        source_root: *const c_char,
        domain_id: *const c_char,
        rel_paths_json: *const c_char,
    ) -> i64;
    fn bd_host_notify(title: *const c_char, body: *const c_char);
    fn bd_host_open_folder(domain_id: *const c_char);
    fn bd_host_open_item(domain_id: *const c_char, rel_path: *const c_char) -> i32;
    fn bd_host_open_office_item(
        domain_id: *const c_char,
        rel_path: *const c_char,
        office_uri: *const c_char,
        web_url: *const c_char,
    ) -> i32;
    fn bd_host_reveal_item(domain_id: *const c_char, rel_path: *const c_char) -> i32;
    fn bd_host_disk_usage(domain_id: *const c_char, files: *mut u64, bytes: *mut u64) -> i32;
    fn bd_host_available_disk_space() -> u64;
    fn bd_host_free_space(
        domain_id: *const c_char,
        progress_fn: ProgressCallback,
        progress_ctx: *mut c_void,
        bytes_out: *mut u64,
    ) -> *mut c_char;
    fn bd_host_free_file(domain_id: *const c_char, rel_path: *const c_char, bytes_out: *mut u64) -> *mut c_char;
    fn bd_host_download_all(
        domain_id: *const c_char,
        cancel_fn: CancelCallback,
        cancel_ctx: *mut c_void,
        progress_fn: ProgressCallback,
        progress_ctx: *mut c_void,
        bytes_out: *mut u64,
    ) -> *mut c_char;
    fn free(pointer: *mut c_void);
}

pub(crate) fn launched_at_login() -> bool {
    // SAFETY: `bd_host_launched_at_login` is a stateless C host query with no pointer arguments.
    unsafe { bd_host_launched_at_login() != 0 }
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
    unsafe { free(raw.cast()) };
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
    let key = c_string(key);
    // SAFETY: `key` is a valid NUL-terminated C string; the returned pointer is freed by `take`.
    let raw = unsafe { bd_host_info(key.as_ptr()) };
    take(raw).unwrap_or_default()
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
}

/// # Safety
/// `ctx`, if non-null, must be a valid, aligned pointer to a live `AtomicBool` that outlives this callback.
unsafe extern "C" fn is_cancelled(ctx: *mut c_void) -> i32 {
    if ctx.is_null() {
        return 0;
    }
    let cancel = &*(ctx as *const AtomicBool);
    i32::from(cancel.load(Ordering::Relaxed))
}

/// Present while OneDrive is stopped at BetterDrive's request.
const STOPPED_FILE: &str = "onedrive-stopped";

const PRIMARY_DOMAIN_ID: &str = "onedrive";

fn domain_id_for(data_dir: &Path) -> String {
    let num = bd_ffi::profiles::number(data_dir);
    if num <= 1 {
        PRIMARY_DOMAIN_ID.to_owned()
    } else {
        format!("{PRIMARY_DOMAIN_ID}-{num}")
    }
}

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
        // SAFETY: `bd_host_data_dir` takes no arguments and returns an owned C string freed by `take`.
        let raw = unsafe { bd_host_data_dir() };
        Self {
            data_dir: take(raw).map(PathBuf::from),
            domain_id: PRIMARY_DOMAIN_ID.to_owned(),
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
            let num = bd_ffi::profiles::number(dir);
            if num > 1 {
                return format!("OneDrive {num}");
            }
        }
        "OneDrive".to_owned()
    }
}

impl Host for MacHost {
    fn data_dir(&self) -> Result<PathBuf, String> {
        if let Some(dir) = &self.data_dir {
            return Ok(dir.clone());
        }
        // SAFETY: `bd_host_data_dir` takes no arguments and returns an owned C string freed by `take`.
        let raw = unsafe { bd_host_data_dir() };
        take(raw)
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
            domain_id: domain_id_for(data_dir),
            primary: false,
        }))
    }
    fn is_primary(&self) -> bool {
        self.primary
    }
    fn folder_enabled(&self) -> Option<bool> {
        let domain = self.domain_c();
        // SAFETY: `domain` is a valid NUL-terminated C string living through the call.
        match unsafe { bd_host_folder_state(domain.as_ptr()) } {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
    fn set_folder(&self, enabled: bool) -> Result<(), String> {
        let domain = self.domain_c();
        let display = c_string(&self.domain_display_name());
        // SAFETY: `domain` and `display` are valid NUL-terminated C strings; any returned error string is freed by `take`.
        let err = unsafe { bd_host_set_folder(domain.as_ptr(), display.as_ptr(), enabled as i32) };
        match take(err) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    fn signal(&self) {
        let domain = self.domain_c();
        // SAFETY: `domain` is a valid NUL-terminated C string living through the call.
        unsafe { bd_host_signal(domain.as_ptr()) }
    }
    fn folder_path(&self) -> Option<PathBuf> {
        let domain = self.domain_c();
        // SAFETY: `domain` is a valid NUL-terminated C string; the returned pointer is freed by `take`.
        let raw = unsafe { bd_host_folder_path(domain.as_ptr()) };
        take(raw).map(PathBuf::from)
    }
    fn open_folder(&self) -> bool {
        let domain = self.domain_c();
        // SAFETY: `domain` is a valid NUL-terminated C string living through the call.
        unsafe { bd_host_open_folder(domain.as_ptr()) };
        true
    }
    fn open_item(&self, what: &str) -> bool {
        if !bd_model::names::is_safe_relative_path(what) {
            return false;
        }
        let domain = self.domain_c();
        let rel = c_string(what);
        // SAFETY: `domain` and `rel` are valid NUL-terminated C strings living through the call.
        unsafe { bd_host_open_item(domain.as_ptr(), rel.as_ptr()) != 0 }
    }
    fn open_office_item(&self, what: &str, office_uri: &str, web_url: &str) -> bool {
        if !bd_model::names::is_safe_relative_path(what) {
            return false;
        }
        let domain = self.domain_c();
        let rel = c_string(what);
        let uri = c_string(office_uri);
        let web = c_string(web_url);
        // SAFETY: `domain`, `rel`, `uri`, and `web` are valid NUL-terminated C strings living through the call.
        unsafe { bd_host_open_office_item(domain.as_ptr(), rel.as_ptr(), uri.as_ptr(), web.as_ptr()) != 0 }
    }
    fn reveal_item(&self, what: &str) -> bool {
        if !bd_model::names::is_safe_relative_path(what) {
            return false;
        }
        let domain = self.domain_c();
        let rel = c_string(what);
        // SAFETY: `domain` and `rel` are valid NUL-terminated C strings living through the call.
        unsafe { bd_host_reveal_item(domain.as_ptr(), rel.as_ptr()) != 0 }
    }
    fn set_window_visible(&self, visible: bool) {
        // SAFETY: `bd_host_window_visible` takes a plain integer flag with no pointer arguments.
        unsafe { bd_host_window_visible(visible as i32) }
    }
    fn on_demand_actions(&self) -> bool {
        true
    }
    fn free_space(&self, progress: &TaskProgress) -> Result<u64, String> {
        let domain = self.domain_c();
        let mut bytes = 0u64;
        // SAFETY: `progress` lives for the entire synchronous FFI call; `bytes` is a valid out-pointer.
        let err = take(unsafe {
            bd_host_free_space(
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
        let err = take(unsafe { bd_host_free_file(domain.as_ptr(), rel_c.as_ptr(), &mut bytes) });
        match err {
            Some(msg) => Err(msg),
            None => Ok(bytes),
        }
    }
    fn download_all(&self, cancel: &AtomicBool, progress: &TaskProgress) -> Result<u64, String> {
        let domain = self.domain_c();
        let mut bytes = 0u64;
        // SAFETY: `cancel` and `progress` live for the entire synchronous FFI call.
        let err = take(unsafe {
            bd_host_download_all(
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
        // SAFETY: `bd_host_available_disk_space` is a host query with no pointer arguments.
        let bytes = unsafe { bd_host_available_disk_space() };
        if bytes > 0 {
            Some(bytes)
        } else {
            self.data_dir()
                .ok()
                .and_then(|p| crate::host::available_disk_space_at(&p))
        }
    }
    fn local_disk_usage(&self) -> Option<(u64, u64)> {
        let domain = self.domain_c();
        let (mut files, mut bytes) = (0u64, 0u64);
        // SAFETY: both pointers are valid writable locals.
        let ok = unsafe { bd_host_disk_usage(domain.as_ptr(), &mut files, &mut bytes) };
        (ok != 0).then_some((files, bytes))
    }

    // macOS keeps OneDrive's private settings out of reach under App Sandbox;
    // CloudStorage folders are discovered through a user-consented read-only
    // security-scoped bookmark and audited metadata-only (zero hydration).
    fn find_onedrive(&self) -> Option<OneDriveFound> {
        // SAFETY: `bd_host_onedrive` takes an action code integer with no pointer arguments.
        let state = unsafe { bd_host_onedrive(0) };
        if state & 1 == 0 {
            return None;
        }
        // SAFETY: `bd_host_onedrive_inventory` returns an owned C string freed by `take`.
        let raw_inv = take(unsafe { bd_host_onedrive_inventory() }).unwrap_or_default();
        let inventory = crate::onedrive_mac::parse_inventory_json(&raw_inv);
        let (drives, folders) = crate::onedrive_mac::build_detected_drives(&inventory);
        Some(OneDriveFound {
            running: state & 2 != 0,
            folders,
            drives,
            needs_folder_access: !inventory.granted,
            settings_import_unavailable: true,
            ..OneDriveFound::default()
        })
    }
    fn request_onedrive_folder_access(&self) -> Result<Option<OneDriveFound>, String> {
        let prompt = c_string(&t!("wizard.macos_grant_prompt"));
        let message = c_string(&t!("wizard.macos_grant_message"));
        // SAFETY: Both pointers come from valid `CString` instances alive across the call.
        let granted = unsafe { bd_host_request_cloud_storage_access(prompt.as_ptr(), message.as_ptr()) };
        if granted == 0 {
            return Ok(self.find_onedrive());
        }
        Ok(self.find_onedrive())
    }
    fn audit_onedrive_unsynced(&self, account_data_dir: &Path) -> Result<Vec<(PathBuf, Vec<String>)>, String> {
        // SAFETY: `bd_host_onedrive_inventory` returns an owned C string freed by `take`.
        let raw_inv = take(unsafe { bd_host_onedrive_inventory() }).unwrap_or_default();
        let inventory = crate::onedrive_mac::parse_inventory_json(&raw_inv);
        if !inventory.granted || inventory.drives.is_empty() {
            return Ok(Vec::new());
        }

        struct AuditCtx<'a> {
            inventory: &'a crate::onedrive_mac::CloudStorageInventory,
            data_dir: &'a Path,
            result: Result<Vec<(PathBuf, Vec<String>)>, String>,
        }

        unsafe extern "C" fn run_audit(ctx: *mut c_void, _root_path: *const c_char) -> i32 {
            if ctx.is_null() {
                return -1;
            }
            // SAFETY: `ctx` is a valid, exclusively borrowed `&mut AuditCtx` passed from `audit_onedrive_unsynced`.
            let audit = unsafe { &mut *(ctx as *mut AuditCtx<'_>) };
            let mut out = Vec::new();
            for scanned in &audit.inventory.drives {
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
        }

        let mut ctx = AuditCtx {
            inventory: &inventory,
            data_dir: account_data_dir,
            result: Ok(Vec::new()),
        };
        // SAFETY: `ctx` lives on this stack frame for the duration of the synchronous callback invocation.
        let status = unsafe { bd_host_with_cloud_storage_access(run_audit, (&mut ctx as *mut AuditCtx<'_>).cast()) };
        if status < 0 && ctx.result.is_ok() {
            return Err("CloudStorage security-scoped access unavailable".to_owned());
        }
        ctx.result
    }
    fn copy_onedrive_unsynced(&self, source_root: &Path, rel_paths: &[String]) -> Result<u64, String> {
        if rel_paths.is_empty() {
            return Ok(0);
        }
        let src = c_string(&source_root.to_string_lossy());
        let domain = self.domain_c();
        let json = serde_json::to_string(rel_paths).map_err(|e| e.to_string())?;
        let json_c = c_string(&json);
        // SAFETY: All three pointers reference live null-terminated `CString` buffers.
        let copied = unsafe { bd_host_copy_unsynced_files(src.as_ptr(), domain.as_ptr(), json_c.as_ptr()) };
        if copied < 0 {
            Err(t!("error.folder_unavailable").into_owned())
        } else {
            Ok(copied as u64)
        }
    }
    fn take_sync_links(&self) {
        if self.primary {
            // SAFETY: `bd_host_take_sync_links` takes no arguments and claims the `odopen` URL scheme.
            let _ = unsafe { bd_host_take_sync_links() };
        }
    }
    fn stop_onedrive(&self) -> Result<(), String> {
        let marker = self.data_dir()?.join(STOPPED_FILE);
        // SAFETY: `bd_host_onedrive` takes an action code integer with no pointer arguments.
        if unsafe { bd_host_onedrive(1) } != 1 {
            return Err(t!("error.onedrive_running").into_owned());
        }
        std::fs::write(&marker, b"").map_err(|e| e.to_string())?;
        Ok(())
    }
    fn open_login_items(&self) -> bool {
        // SAFETY: `bd_host_onedrive` takes an action code integer with no pointer arguments.
        unsafe { bd_host_onedrive(3) == 1 }
    }
    fn restore_onedrive(&self) -> Result<(), String> {
        let marker = self.data_dir()?.join(STOPPED_FILE);
        // SAFETY: `bd_host_restore_sync_links` takes no pointer arguments.
        let _ = unsafe { bd_host_restore_sync_links() };
        // SAFETY: `bd_host_onedrive` takes an action code integer with no pointer arguments.
        let launched = unsafe { bd_host_onedrive(2) } == 1;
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
        // SAFETY: `bd_host_onedrive` takes an action code integer with no pointer arguments.
        if unsafe { bd_host_onedrive(0) } & 2 != 0 {
            let _ = std::fs::remove_file(&marker);
            return false;
        }
        true
    }

    fn notify(&self, title: &str, body: &str) {
        let (title, body) = (c_string(title), c_string(body));
        // SAFETY: `title` and `body` are valid NUL-terminated C strings living through the call.
        unsafe { bd_host_notify(title.as_ptr(), body.as_ptr()) }
    }

    fn updates_available(&self) -> bool {
        info("updates") == "1"
    }
    fn check_updates(&self) {
        // SAFETY: `bd_host_check_updates` takes no arguments and delegates to the Swift host.
        unsafe { bd_host_check_updates() }
    }
    fn launch_at_login(&self) -> bool {
        // SAFETY: `bd_host_login_item` takes an integer action code with no pointer arguments.
        unsafe { bd_host_login_item(-1) == 1 }
    }
    fn set_launch_at_login(&self, wanted: bool) -> Result<bool, String> {
        // SAFETY: `bd_host_login_item` takes an integer action code with no pointer arguments.
        match unsafe { bd_host_login_item(wanted as i32) } {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(t!("error.login_item").into_owned()),
        }
    }
    fn set_menu(&self, summary: &str, alert: bool) {
        if !self.primary {
            return;
        }
        let summary = c_string(summary);
        // SAFETY: `summary` is a valid NUL-terminated C string living through the call.
        unsafe { bd_host_menu(summary.as_ptr(), alert as i32) }
    }
    fn set_menu_labels(&self, labels: &MenuLabels) {
        if !self.primary {
            return;
        }
        let (show, folder, refresh, updates, quit) = (
            c_string(&labels.show),
            c_string(&labels.folder),
            c_string(&labels.refresh),
            c_string(&labels.updates),
            c_string(&labels.quit),
        );
        // SAFETY: All five label `CString`s are valid NUL-terminated C strings living through the call.
        unsafe {
            bd_host_menu_labels(
                show.as_ptr(),
                folder.as_ptr(),
                refresh.as_ptr(),
                updates.as_ptr(),
                quit.as_ptr(),
            )
        }
    }
    fn ready(self: Arc<Self>) {
        if self.primary {
            // SAFETY: `bd_host_ready` takes no arguments and notifies the Swift host that UI is ready.
            unsafe { bd_host_ready() }
        }
    }
    fn quit_on_close(&self) -> bool {
        is_ui_child()
    }
    fn request_quit_all(&self) {
        if is_ui_child() {
            // SAFETY: `bd_host_request_quit_all` takes no arguments and signals the Swift host to exit.
            unsafe { bd_host_request_quit_all() }
        }
    }
}

/// Runs the app; returns only when it quits. Call from the main thread.
#[no_mangle]
pub extern "C" fn bd_app_main() {
    crate::run(Arc::new(MacHost::primary()), false);
}

/// Command from the menu bar: 0 = show the window, 1 = refresh, 2 = open folder, 3 = quit.
#[no_mangle]
pub extern "C" fn bd_app_command(command: i32) {
    match command {
        0 => crate::send(crate::Command::ShowWindow),
        1 => crate::send(crate::Command::Refresh),
        2 => crate::send(crate::Command::OpenFolder),
        3 => crate::send(crate::Command::Quit),
        _ => {}
    }
}

// ---- Lightweight zero-GPUI background sync daemon (resident macOS menu-bar host) ----

struct DaemonState {
    ui_open: bool,
    force_refresh: bool,
    stop: bool,
}

struct DaemonHandle {
    control: Arc<(Mutex<DaemonState>, Condvar)>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

static DAEMON: OnceLock<DaemonHandle> = OnceLock::new();

fn push_daemon_menu_labels() {
    let show = c_string(&t!("menu.show"));
    let folder = c_string(&t!("menu.folder"));
    let refresh = c_string(&t!("menu.refresh"));
    let updates = c_string(&t!("menu.updates"));
    let quit = c_string(&t!("menu.quit"));
    // SAFETY: All five label `CString`s are valid NUL-terminated C strings living through the call.
    unsafe {
        bd_host_menu_labels(
            show.as_ptr(),
            folder.as_ptr(),
            refresh.as_ptr(),
            updates.as_ptr(),
            quit.as_ptr(),
        );
    }
}

fn push_daemon_menu(summary: &str, alert: bool) {
    let summary = c_string(summary);
    // SAFETY: `summary` is a valid NUL-terminated C string living through the call.
    unsafe { bd_host_menu(summary.as_ptr(), alert as i32) };
}

fn daemon_loop(control: Arc<(Mutex<DaemonState>, Condvar)>) {
    // SAFETY: `bd_host_data_dir` takes no arguments and returns an owned C string freed by `take`.
    let raw_root = unsafe { bd_host_data_dir() };
    let Some(root) = take(raw_root).map(PathBuf::from) else {
        return;
    };
    bd_activity::open(&root);

    let mut bridges: Vec<(PathBuf, String, bd_ffi::Bridge, usize)> = Vec::new();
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
        let force_refresh = {
            let (lock, cv) = &*control;
            let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
            if st.stop {
                break;
            }
            if st.ui_open {
                if !bridges.is_empty() {
                    bridges.clear();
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
            st.force_refresh = false;
            force
        };

        // Reconcile signed-in account profiles with open bridges.
        let active_dirs: Vec<PathBuf> = bd_ffi::profiles::all(&root)
            .into_iter()
            .filter(|dir| bd_ffi::library::token_path(dir).exists())
            .collect();
        bridges.retain(|(dir, _, _, _)| active_dirs.contains(dir));
        for dir in &active_dirs {
            if !bridges.iter().any(|(d, _, _, _)| d == dir) {
                if let Ok(bridge) = bd_ffi::Bridge::open(dir) {
                    let domain = domain_id_for(dir);
                    let refusal_count = serde_json::from_str::<serde_json::Value>(&bridge.call(r#"{"op":"refusals"}"#))
                        .ok()
                        .and_then(|v| v["ok"].as_array().map(|a| a.len()))
                        .unwrap_or(0);
                    bridges.push((dir.clone(), domain, bridge, refusal_count));
                }
            }
        }

        let mut any_paused = false;
        let mut all_paused = !bridges.is_empty();
        let mut any_alert = false;
        let mut any_error: Option<String> = None;
        let mut did_work = false;

        if bridges.is_empty() {
            push_daemon_menu(&t!("menu.not_connected"), false);
        } else {
            for (dir, domain, bridge, known_refusals) in &mut bridges {
                let prefs = bd_ffi::prefs::Prefs::load(dir);
                if prefs.paused {
                    any_paused = true;
                    continue;
                }
                all_paused = false;
                let req = if force_refresh {
                    r#"{"op":"refresh","min_interval":0}"#
                } else {
                    r#"{"op":"refresh","min_interval":8}"#
                };
                if let Ok(reply) = serde_json::from_str::<serde_json::Value>(&bridge.call(req)) {
                    if let Some(ok) = reply.get("ok") {
                        let skipped = ok["skipped"].as_bool().unwrap_or(false);
                        if !skipped {
                            did_work = true;
                            let upserted = ok["upserted"].as_u64().unwrap_or(0);
                            let deleted = ok["deleted"].as_u64().unwrap_or(0);
                            if upserted > 0 || deleted > 0 {
                                let dom_c = c_string(domain);
                                // SAFETY: `dom_c` is a valid NUL-terminated C string living through the call.
                                unsafe { bd_host_signal(dom_c.as_ptr()) };
                            }
                            last_sync = Some(chrono::Local::now().format("%H:%M").to_string());
                        }
                    } else if let Some(err) = reply["error"].as_str() {
                        any_alert = true;
                        let code = reply["code"].as_str().unwrap_or_default();
                        if code == "not_signed_in" {
                            any_error = Some(t!("hero.session_expired").into_owned());
                        } else if any_error.is_none() {
                            any_error = Some(err.to_owned());
                        }
                    }
                }
                if let Ok(reply) = serde_json::from_str::<serde_json::Value>(&bridge.call(r#"{"op":"refusals"}"#)) {
                    if let Some(list) = reply["ok"].as_array() {
                        let count = list.len();
                        if count > *known_refusals && settings.notify_refused {
                            let title = c_string(&t!("notify.refused_title"));
                            let body = c_string(&t!("refusals.title", count = count));
                            // SAFETY: `title` and `body` are valid NUL-terminated C strings living through the call.
                            unsafe { bd_host_notify(title.as_ptr(), body.as_ptr()) };
                        }
                        *known_refusals = count;
                        if count > 0 {
                            any_alert = true;
                        }
                    }
                }
                bridge.shrink_memory();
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
            push_daemon_menu(&summary, any_alert);
        }

        idle_ticks = idle_ticks.wrapping_add(1);
        if did_work || idle_ticks.is_multiple_of(6) {
            crate::reclaim_os_memory();
        }

        // Sleep up to 10s (woken immediately by UI open/close, Refresh Now, or Quit).
        let (lock, cv) = &*control;
        let st = lock.lock().unwrap_or_else(|p| p.into_inner());
        if st.stop {
            break;
        }
        if !st.ui_open && !st.force_refresh {
            let _ = cv.wait_timeout(st, Duration::from_secs(10));
        }
    }
}

/// Starts the lightweight zero-GPUI background sync daemon for the resident macOS host.
#[no_mangle]
pub extern "C" fn bd_app_daemon_start() {
    let handle = DAEMON.get_or_init(|| DaemonHandle {
        control: Arc::new((
            Mutex::new(DaemonState {
                ui_open: false,
                force_refresh: false,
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
}

/// Pauses (when `open != 0`) or resumes (when `open == 0`) the background daemon
/// while the on-demand GPUI window process is running.
#[no_mangle]
pub extern "C" fn bd_app_daemon_set_ui_open(open: i32) {
    let Some(handle) = DAEMON.get() else { return };
    let (lock, cv) = &*handle.control;
    let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
    st.ui_open = open != 0;
    cv.notify_all();
}

/// Triggers an immediate background refresh across all accounts from the menu bar.
#[no_mangle]
pub extern "C" fn bd_app_daemon_refresh() {
    let Some(handle) = DAEMON.get() else { return };
    let (lock, cv) = &*handle.control;
    let mut st = lock.lock().unwrap_or_else(|p| p.into_inner());
    st.force_refresh = true;
    cv.notify_all();
}

/// Validates an incoming SharePoint "Sync" (`odopen://`) link, persists it for
/// `take_link`, and dispatches `Command::ShowWindow` so `Accounts::open_link` runs.
/// Returns `1` when the URL was a valid SharePoint sync link, `0` otherwise.
///
/// # Safety
/// - `link` must be either null or a valid null-terminated C string pointer.
#[no_mangle]
pub unsafe extern "C" fn bd_app_open_link(link: *const c_char) -> i32 {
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
    // SAFETY: `bd_host_data_dir` takes no arguments and returns an owned C string freed by `take`.
    let Some(root) = take(unsafe { bd_host_data_dir() }).map(PathBuf::from) else {
        return 0;
    };
    bd_ffi::library::leave(&root, raw);
    crate::send(crate::Command::ShowWindow);
    1
}

/// Saves a SharePoint "Sync" (`odopen://`) link for the UI process to open.
///
/// # Safety
/// - `link` must be either null or a valid null-terminated C string pointer.
#[no_mangle]
pub unsafe extern "C" fn bd_app_daemon_leave_link(link: *const c_char) {
    // SAFETY: Caller upholds the same pointer validity contract as `bd_app_open_link`.
    let _ = unsafe { bd_app_open_link(link) };
}

/// Stops the background daemon thread cleanly before the macOS host exits.
#[no_mangle]
pub extern "C" fn bd_app_daemon_stop() {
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
}
