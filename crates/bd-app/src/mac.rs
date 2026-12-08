//! macOS host: system services are written in Swift in the app
//! (mac/App/Host.swift) and called here through their C functions.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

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
    fn bd_host_notify(title: *const c_char, body: *const c_char);
    fn bd_host_open_folder(domain_id: *const c_char);
    fn bd_host_open_item(domain_id: *const c_char, rel_path: *const c_char) -> i32;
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
    unsafe { bd_host_launched_at_login() != 0 }
}

/// Takes ownership of a string Swift allocated with `strdup`, and frees it.
fn take(raw: *mut c_char) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: Swift returns a valid C string allocated by malloc and hands it over.
    let text = unsafe { CStr::from_ptr(raw) }.to_string_lossy().into_owned();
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
    take(unsafe { bd_host_info(key.as_ptr()) }).unwrap_or_default()
}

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
        Self {
            data_dir: take(unsafe { bd_host_data_dir() }).map(PathBuf::from),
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
        take(unsafe { bd_host_data_dir() })
            .map(PathBuf::from)
            .ok_or_else(|| t!("error.no_data_dir").into_owned())
    }
    fn client_id(&self) -> String {
        info("client_id")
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
        match unsafe { bd_host_folder_state(domain.as_ptr()) } {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
    fn set_folder(&self, enabled: bool) -> Result<(), String> {
        let domain = self.domain_c();
        let display = c_string(&self.domain_display_name());
        match take(unsafe { bd_host_set_folder(domain.as_ptr(), display.as_ptr(), enabled as i32) }) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    fn signal(&self) {
        let domain = self.domain_c();
        unsafe { bd_host_signal(domain.as_ptr()) }
    }
    fn folder_path(&self) -> Option<PathBuf> {
        let domain = self.domain_c();
        take(unsafe { bd_host_folder_path(domain.as_ptr()) }).map(PathBuf::from)
    }
    fn open_folder(&self) -> bool {
        let domain = self.domain_c();
        unsafe { bd_host_open_folder(domain.as_ptr()) };
        true
    }
    fn open_item(&self, what: &str) -> bool {
        let domain = self.domain_c();
        let rel = c_string(what);
        unsafe { bd_host_open_item(domain.as_ptr(), rel.as_ptr()) != 0 }
    }
    fn reveal_item(&self, what: &str) -> bool {
        let domain = self.domain_c();
        let rel = c_string(what);
        unsafe { bd_host_reveal_item(domain.as_ptr(), rel.as_ptr()) != 0 }
    }
    fn set_window_visible(&self, visible: bool) {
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

    // macOS keeps OneDrive's settings out of reach of other apps: only its
    // presence is known, and only quitting it is possible.
    fn find_onedrive(&self) -> Option<OneDriveFound> {
        let state = unsafe { bd_host_onedrive(0) };
        (state & 1 != 0).then(|| OneDriveFound {
            running: state & 2 != 0,
            ..OneDriveFound::default()
        })
    }
    fn stop_onedrive(&self) -> Result<(), String> {
        let marker = self.data_dir()?.join(STOPPED_FILE);
        if unsafe { bd_host_onedrive(1) } != 1 {
            return Err(t!("error.onedrive_running").into_owned());
        }
        std::fs::write(&marker, b"").map_err(|e| e.to_string())?;
        Ok(())
    }
    fn open_login_items(&self) -> bool {
        unsafe { bd_host_onedrive(3) == 1 }
    }
    fn restore_onedrive(&self) -> Result<(), String> {
        let marker = self.data_dir()?.join(STOPPED_FILE);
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
        if unsafe { bd_host_onedrive(0) } & 2 != 0 {
            let _ = std::fs::remove_file(&marker);
            return false;
        }
        true
    }

    fn notify(&self, title: &str, body: &str) {
        let (title, body) = (c_string(title), c_string(body));
        unsafe { bd_host_notify(title.as_ptr(), body.as_ptr()) }
    }

    fn updates_available(&self) -> bool {
        info("updates") == "1"
    }
    fn check_updates(&self) {
        unsafe { bd_host_check_updates() }
    }
    fn launch_at_login(&self) -> bool {
        unsafe { bd_host_login_item(-1) == 1 }
    }
    fn set_launch_at_login(&self, wanted: bool) -> Result<bool, String> {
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
            unsafe { bd_host_ready() }
        }
    }
}

/// Runs the app; returns only when it quits. Call from the main thread.
#[no_mangle]
pub extern "C" fn bd_app_main() {
    crate::run(Arc::new(MacHost::primary()), false);
}

/// Command from the menu bar: 0 = show the window, 1 = refresh, 2 = open folder.
#[no_mangle]
pub extern "C" fn bd_app_command(command: i32) {
    match command {
        0 => crate::send(crate::Command::ShowWindow),
        1 => crate::send(crate::Command::Refresh),
        2 => crate::send(crate::Command::OpenFolder),
        _ => {}
    }
}
