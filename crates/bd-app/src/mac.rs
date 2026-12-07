//! macOS host: system services are written in Swift in the app
//! (mac/App/Host.swift) and called here through their C functions.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::Arc;

use rust_i18n::t;

use crate::host::{Host, MenuLabels, OneDriveFound};

extern "C" {
    fn bd_host_data_dir() -> *mut c_char;
    fn bd_host_info(key: *const c_char) -> *mut c_char;
    fn bd_host_folder_state() -> i32;
    fn bd_host_folder_path() -> *mut c_char;
    fn bd_host_set_folder(enabled: i32) -> *mut c_char;
    fn bd_host_signal();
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
    fn bd_host_open_folder();
    fn bd_host_open_item(rel_path: *const c_char) -> i32;
    fn bd_host_reveal_item(rel_path: *const c_char) -> i32;
    fn bd_host_disk_usage(files: *mut u64, bytes: *mut u64) -> i32;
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

/// Present while OneDrive is stopped at BetterDrive's request.
const STOPPED_FILE: &str = "onedrive-stopped";

struct MacHost;

impl Host for MacHost {
    fn data_dir(&self) -> Result<PathBuf, String> {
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
    fn folder_enabled(&self) -> Option<bool> {
        match unsafe { bd_host_folder_state() } {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
    fn set_folder(&self, enabled: bool) -> Result<(), String> {
        match take(unsafe { bd_host_set_folder(enabled as i32) }) {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
    fn signal(&self) {
        unsafe { bd_host_signal() }
    }
    fn folder_path(&self) -> Option<PathBuf> {
        take(unsafe { bd_host_folder_path() }).map(PathBuf::from)
    }
    fn open_folder(&self) -> bool {
        unsafe { bd_host_open_folder() };
        true
    }
    fn open_item(&self, what: &str) -> bool {
        let rel = c_string(what);
        unsafe { bd_host_open_item(rel.as_ptr()) != 0 }
    }
    fn reveal_item(&self, what: &str) -> bool {
        let rel = c_string(what);
        unsafe { bd_host_reveal_item(rel.as_ptr()) != 0 }
    }
    fn set_window_visible(&self, visible: bool) {
        unsafe { bd_host_window_visible(visible as i32) }
    }
    fn local_disk_usage(&self) -> Option<(u64, u64)> {
        let (mut files, mut bytes) = (0u64, 0u64);
        // SAFETY: both pointers are valid writable locals.
        let ok = unsafe { bd_host_disk_usage(&mut files, &mut bytes) };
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
        let summary = c_string(summary);
        unsafe { bd_host_menu(summary.as_ptr(), alert as i32) }
    }
    fn set_menu_labels(&self, labels: &MenuLabels) {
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
        unsafe { bd_host_ready() }
    }
}

/// Runs the app; returns only when it quits. Call from the main thread.
#[no_mangle]
pub extern "C" fn bd_app_main() {
    crate::run(Arc::new(MacHost), false);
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
