//! Hôte macOS : les services du système sont écrits en Swift dans l'app
//! (mac/App/Host.swift) et appelés ici par leurs fonctions C.

use std::ffi::{c_char, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::Arc;

use crate::host::Host;

extern "C" {
    fn bd_host_data_dir() -> *mut c_char;
    fn bd_host_info(key: *const c_char) -> *mut c_char;
    fn bd_host_folder_state() -> i32;
    fn bd_host_set_folder(enabled: i32) -> *mut c_char;
    fn bd_host_signal();
    fn bd_host_check_updates();
    fn bd_host_login_item(action: i32) -> i32;
    fn bd_host_menu(summary: *const c_char, alert: i32);
    fn bd_host_ready();
    fn free(pointer: *mut c_void);
}

/// Reprend une chaîne allouée par Swift (`strdup`) et la libère.
fn take(raw: *mut c_char) -> Option<String> {
    if raw.is_null() {
        return None;
    }
    // SAFETY: Swift renvoie une chaîne C valide, allouée par malloc, qu'il nous cède.
    let text = unsafe { CStr::from_ptr(raw) }.to_string_lossy().into_owned();
    unsafe { free(raw.cast()) };
    Some(text)
}

fn info(key: &str) -> String {
    let key = CString::new(key).unwrap_or_default();
    take(unsafe { bd_host_info(key.as_ptr()) }).unwrap_or_default()
}

struct MacHost;

impl Host for MacHost {
    fn data_dir(&self) -> Result<PathBuf, String> {
        take(unsafe { bd_host_data_dir() }).map(PathBuf::from).ok_or_else(|| "groupe d'apps introuvable (clé BDAppGroup)".to_string())
    }
    fn client_id(&self) -> String {
        info("client_id")
    }
    fn version(&self) -> String {
        info("version")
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
            _ => Err("macOS a refusé le réglage d'ouverture de session".into()),
        }
    }
    fn set_menu(&self, summary: &str, alert: bool) {
        let summary = CString::new(summary).unwrap_or_default();
        unsafe { bd_host_menu(summary.as_ptr(), alert as i32) }
    }
    fn ready(&self) {
        unsafe { bd_host_ready() }
    }
}

/// Lance l'app : ne revient qu'à la fermeture. À appeler depuis le fil principal.
#[no_mangle]
pub extern "C" fn bd_app_main() {
    crate::run(Arc::new(MacHost), false);
}

/// Commande venue de la barre des menus : 0 = montrer la fenêtre, 1 = actualiser.
#[no_mangle]
pub extern "C" fn bd_app_command(command: i32) {
    match command {
        0 => crate::send(crate::Command::ShowWindow),
        1 => crate::send(crate::Command::Refresh),
        _ => {}
    }
}
