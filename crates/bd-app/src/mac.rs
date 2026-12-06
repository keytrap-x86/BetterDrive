//! macOS host: system services are written in Swift in the app
//! (mac/App/Host.swift) and called here through their C functions.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::Arc;

use rust_i18n::t;

use crate::host::{Host, MenuLabels};

extern "C" {
    fn bd_host_data_dir() -> *mut c_char;
    fn bd_host_info(key: *const c_char) -> *mut c_char;
    fn bd_host_folder_state() -> i32;
    fn bd_host_set_folder(enabled: i32) -> *mut c_char;
    fn bd_host_signal();
    fn bd_host_check_updates();
    fn bd_host_login_item(action: i32) -> i32;
    fn bd_host_menu(summary: *const c_char, alert: i32);
    fn bd_host_menu_labels(
        show: *const c_char,
        refresh: *const c_char,
        updates: *const c_char,
        quit: *const c_char,
    );
    fn bd_host_ready();
    fn free(pointer: *mut c_void);
}

/// Takes ownership of a string Swift allocated with `strdup`, and frees it.
fn take(raw: *mut c_char) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: Swift returns a valid C string allocated by malloc and hands it over.
    let text = unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned();
    unsafe { free(raw.cast()) };
    Some(text)
}

fn c_string(text: &str) -> CString {
    CString::new(text).unwrap_or_default()
}

fn info(key: &str) -> String {
    let key = c_string(key);
    take(unsafe { bd_host_info(key.as_ptr()) }).unwrap_or_default()
}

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
        let (show, refresh, updates, quit) = (
            c_string(&labels.show),
            c_string(&labels.refresh),
            c_string(&labels.updates),
            c_string(&labels.quit),
        );
        unsafe {
            bd_host_menu_labels(
                show.as_ptr(),
                refresh.as_ptr(),
                updates.as_ptr(),
                quit.as_ptr(),
            )
        }
    }
    fn ready(&self) {
        unsafe { bd_host_ready() }
    }
}

/// Runs the app; returns only when it quits. Call from the main thread.
#[no_mangle]
pub extern "C" fn bd_app_main() {
    crate::run(Arc::new(MacHost), false);
}

/// Command from the menu bar: 0 = show the window, 1 = refresh.
#[no_mangle]
pub extern "C" fn bd_app_command(command: i32) {
    match command {
        0 => crate::send(crate::Command::ShowWindow),
        1 => crate::send(crate::Command::Refresh),
        _ => {}
    }
}
