//! C ABI types shared between `crates/bd-app` (Rust) and `mac/App/Host.swift` (Swift).
//!
//! Compiled on all targets so ABI types are type-checked everywhere and exported
//! cleanly into `crates/bd-app/include/bd_app.h` by `cbindgen`.

use std::ffi::{c_char, c_void};

/// Command sent from the macOS menu bar or parent host to the GPUI window process.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BdAppCommand {
    ShowWindow = 0,
    Refresh = 1,
    OpenFolder = 2,
    Quit = 3,
    TogglePause = 4,
    CheckUpdates = 5,
}

/// Current Finder File Provider domain state reported by the macOS host.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BdFolderState {
    Unknown = -1,
    Disabled = 0,
    Enabled = 1,
}

/// Action requested for the macOS launch-at-login (`SMAppService.mainApp`) item.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BdLoginItemAction {
    Query = -1,
    Disable = 0,
    Enable = 1,
}

/// Result returned by the macOS launch-at-login callback.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BdLoginItemStatus {
    Refused = -2,
    Disabled = 0,
    Enabled = 1,
}

/// Action requested for the official Microsoft OneDrive app on macOS.
#[repr(i32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BdOneDriveAction {
    /// Returns a bitmask: bit 0 = installed, bit 1 = running.
    Status = 0,
    /// Asks OneDrive to quit; returns 1 when it is no longer running.
    Quit = 1,
    /// Launches OneDrive; returns 1 if found.
    Launch = 2,
    /// Opens macOS Login Items settings; returns 1.
    OpenLoginItems = 3,
}

/// Progress callback invoked by Swift during `free_space` and `download_all`.
pub type BdHostProgressCallback = unsafe extern "C" fn(
    ctx: *mut c_void,
    files: u64,
    bytes: u64,
    total_files: u64,
    total_bytes: u64,
    name: *const c_char,
);

/// Cancellation predicate invoked by Swift during `download_all` (non-zero = cancel).
pub type BdCancelCallback = unsafe extern "C" fn(ctx: *mut c_void) -> i32;

/// Security-scoped CloudStorage bookmark callback invoked by Swift during `audit_onedrive_unsynced`.
pub type BdBookmarkCallback = unsafe extern "C" fn(ctx: *mut c_void, root_path: *const c_char) -> i32;

/// Host service callback table registered once at startup via `bd_app_register_host`.
///
/// Memory ownership: any non-NULL `char *` returned by a callback must be allocated
/// with `malloc`/`strdup`; Rust takes ownership and releases it with `free`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct BdHostVTable {
    pub data_dir: unsafe extern "C" fn() -> *mut c_char,
    pub info: unsafe extern "C" fn(key: *const c_char) -> *mut c_char,
    pub folder_state: unsafe extern "C" fn(domain_id: *const c_char) -> BdFolderState,
    pub folder_path: unsafe extern "C" fn(domain_id: *const c_char) -> *mut c_char,
    pub set_folder:
        unsafe extern "C" fn(domain_id: *const c_char, display_name: *const c_char, enabled: bool) -> *mut c_char,
    pub signal: unsafe extern "C" fn(domain_id: *const c_char),
    pub check_updates: unsafe extern "C" fn(),
    pub login_item: unsafe extern "C" fn(action: BdLoginItemAction) -> BdLoginItemStatus,
    pub launched_at_login: unsafe extern "C" fn() -> bool,
    pub request_quit_all: unsafe extern "C" fn(),
    pub window_visible: unsafe extern "C" fn(visible: bool),
    pub menu: unsafe extern "C" fn(summary: *const c_char, alert: bool, paused: bool),
    pub menu_labels: unsafe extern "C" fn(
        show: *const c_char,
        folder: *const c_char,
        pause: *const c_char,
        resume: *const c_char,
        refresh: *const c_char,
        updates: *const c_char,
        quit: *const c_char,
    ),
    pub ready: unsafe extern "C" fn(),
    pub onedrive: unsafe extern "C" fn(action: BdOneDriveAction) -> i32,
    pub take_sync_links: unsafe extern "C" fn() -> bool,
    pub restore_sync_links: unsafe extern "C" fn() -> bool,
    pub request_cloud_storage_access: unsafe extern "C" fn(prompt: *const c_char, message: *const c_char) -> bool,
    pub onedrive_inventory: unsafe extern "C" fn() -> *mut c_char,
    pub with_cloud_storage_access: unsafe extern "C" fn(callback: BdBookmarkCallback, ctx: *mut c_void) -> i32,
    pub copy_unsynced_files: unsafe extern "C" fn(
        source_root: *const c_char,
        domain_id: *const c_char,
        rel_paths_json: *const c_char,
    ) -> *mut c_char,
    pub notify: unsafe extern "C" fn(title: *const c_char, body: *const c_char),
    pub open_folder: unsafe extern "C" fn(domain_id: *const c_char),
    pub open_item: unsafe extern "C" fn(domain_id: *const c_char, rel_path: *const c_char) -> bool,
    pub open_office_item: unsafe extern "C" fn(
        domain_id: *const c_char,
        rel_path: *const c_char,
        office_uri: *const c_char,
        web_url: *const c_char,
    ) -> bool,
    pub reveal_item: unsafe extern "C" fn(domain_id: *const c_char, rel_path: *const c_char) -> bool,
    pub disk_usage: unsafe extern "C" fn(domain_id: *const c_char, files: *mut u64, bytes: *mut u64) -> bool,
    pub available_disk_space: unsafe extern "C" fn() -> u64,
    pub free_space: unsafe extern "C" fn(
        domain_id: *const c_char,
        progress_fn: BdHostProgressCallback,
        progress_ctx: *mut c_void,
        bytes_out: *mut u64,
    ) -> *mut c_char,
    pub free_file:
        unsafe extern "C" fn(domain_id: *const c_char, rel_path: *const c_char, bytes_out: *mut u64) -> *mut c_char,
    pub download_all: unsafe extern "C" fn(
        domain_id: *const c_char,
        cancel_fn: BdCancelCallback,
        cancel_ctx: *mut c_void,
        progress_fn: BdHostProgressCallback,
        progress_ctx: *mut c_void,
        bytes_out: *mut u64,
    ) -> *mut c_char,
}
