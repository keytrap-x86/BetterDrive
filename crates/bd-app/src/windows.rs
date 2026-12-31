//! Windows host: the folder in File Explorer (served by `bd-mount` inside the
//! app), the notification area icon, launch at sign-in, and a single running
//! copy of the app.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use rust_i18n::t;
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM};
use windows_sys::Win32::System::Threading::{
    AttachThreadInput, CreateEventW, CreateMutexW, GetCurrentThreadId, OpenProcess, SetEvent, WaitForSingleObject,
    INFINITE, PROCESS_SYNCHRONIZE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, EnumWindows, GetForegroundWindow, GetWindow, GetWindowThreadProcessId,
    IsIconic, IsWindowVisible, SetForegroundWindow, SetWindowPos, ShowWindow, ASFW_ANY, GW_OWNER, HWND_NOTOPMOST,
    HWND_TOPMOST, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_RESTORE, SW_SHOW,
};
use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE};
use winreg::RegKey;

use crate::host::{Host, MenuLabels, OneDriveFound};
use crate::mounted_host::MountedHost;
use crate::Command;

/// Programs Windows starts when the person signs in.
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "BetterDrive";
/// Passed by Windows at sign-in: start in the notification area, no window.
pub const BACKGROUND_FLAG: &str = "--background";
/// Passed to a helper copy of the app: read every file of the folder that
/// follows, which downloads them, then print the bytes read.
pub const DOWNLOAD_FLAG: &str = "--download-all";
pub const HYDRATE_PROFILE_FLAG: &str = "--hydrate-profile";
/// Passed to a helper copy of the app: wait for the parent PID to exit, then
/// launch the downloaded setup executable directly without any shell.
pub const APPLY_UPDATE_FLAG: &str = "--apply-update";
/// Identity of the app for Windows notifications; the installer gives the
/// same one to the Start menu shortcut.
const APP_USER_MODEL_ID: &str = "BetterDrive.App";
/// Signalled by a second copy of the app to bring the first one forward.
const SHOW_EVENT: &str = "Local\\BetterDrive.ShowWindow";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Returns `false` when BetterDrive already runs: that copy is asked to show
/// its window and this one must exit.
pub fn claim_single_instance() -> bool {
    let name = wide(SHOW_EVENT);
    // SAFETY: plain Win32 calls with a valid, NUL-terminated name.
    let event: HANDLE = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
    if event.is_null() {
        return true;
    }
    // SAFETY: `GetLastError` reads the calling thread's last Win32 error code and has no preconditions.
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        // SAFETY: `event` is a valid Win32 event handle returned by `CreateEventW` above and closed here.
        unsafe {
            // Grant foreground activation permission to the running instance before waking it.
            AllowSetForegroundWindow(ASFW_ANY);
            SetEvent(event);
            CloseHandle(event);
        }
        return false;
    }
    // Held until the app exits: the installer waits for it before replacing files.
    let mutex = wide("BetterDrive.Running");
    // SAFETY: `mutex` is a valid NUL-terminated UTF-16 string; the handle is intentionally kept until process exit.
    unsafe { CreateMutexW(std::ptr::null(), 0, mutex.as_ptr()) };
    // The handle is a plain number: carry it to the waiting thread as one.
    let event = event as usize;
    std::thread::spawn(move || loop {
        // SAFETY: the event lives as long as the process.
        if unsafe { WaitForSingleObject(event as HANDLE, INFINITE) } != 0 {
            break;
        }
        crate::send(Command::ShowWindow);
    });
    true
}

/// Brings this process's existing top-level window to the foreground directly via
/// Win32 APIs, bypassing GPUI's `activate_window()` (which injects synthetic
/// `VK_MENU` keystrokes and freezes the window in a modal system-menu loop).
pub(crate) fn focus_existing_window() -> bool {
    struct Search {
        pid: u32,
        found: HWND,
    }
    /// # Safety
    /// `lparam` must be a valid, aligned pointer to a live `Search` struct for the duration of `EnumWindows`.
    unsafe extern "system" fn check(hwnd: HWND, lparam: LPARAM) -> BOOL {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if lparam == 0 {
                return 0;
            }
            let search = &mut *(lparam as *mut Search);
            let mut window_pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut window_pid);
            if window_pid == search.pid
                && GetWindow(hwnd, GW_OWNER).is_null()
                && (IsWindowVisible(hwnd) != 0 || IsIconic(hwnd) != 0)
            {
                search.found = hwnd;
                return 0;
            }
            1
        }))
        .unwrap_or(0)
    }
    let mut search = Search {
        pid: std::process::id(),
        found: std::ptr::null_mut(),
    };
    // SAFETY: `search` lives for the entire synchronous `EnumWindows` call.
    unsafe {
        EnumWindows(Some(check), (&mut search as *mut Search) as LPARAM);
        if search.found.is_null() {
            return false;
        }
        let hwnd = search.found;
        let cmd = if IsIconic(hwnd) != 0 { SW_RESTORE } else { SW_SHOW };
        let fg = GetForegroundWindow();
        let fg_tid = if !fg.is_null() {
            GetWindowThreadProcessId(fg, std::ptr::null_mut())
        } else {
            0
        };
        let cur_tid = GetCurrentThreadId();
        let attached = fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, 1) != 0;

        ShowWindow(hwnd, cmd);
        BringWindowToTop(hwnd);
        let focused = SetForegroundWindow(hwnd) != 0;

        if attached {
            AttachThreadInput(cur_tid, fg_tid, 0);
        }
        if !focused {
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
            SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
            SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, flags);
            let _ = SetForegroundWindow(hwnd);
        }
    }
    true
}

/// What sits in the notification area. Lives on the main thread only.
struct Tray {
    icon: TrayIcon,
    summary: MenuItem,
    show: MenuItem,
    folder: MenuItem,
    pause: MenuItem,
    refresh: MenuItem,
    updates: MenuItem,
    quit: MenuItem,
    alert: bool,
}

thread_local! {
    static TRAY: std::cell::RefCell<Option<Tray>> = const { std::cell::RefCell::new(None) };
}

fn tray_icon_image(alert: bool) -> Option<Icon> {
    // Cloud-only transparent icon (resource ID 8 normal, 10 alert) optimized for Windows
    // notification area; falls back to embedded 32x32 RGBA when built without Win32 resources.
    if alert {
        Icon::from_resource(10, Some((32, 32)))
            .or_else(|_| Icon::from_rgba(include_bytes!("../windows/tray-alert-32.rgba").to_vec(), 32, 32))
            .ok()
    } else {
        Icon::from_resource(8, Some((32, 32)))
            .or_else(|_| Icon::from_rgba(include_bytes!("../windows/tray-32.rgba").to_vec(), 32, 32))
            .ok()
    }
}

fn pause_label(labels: Option<&MenuLabels>, paused: bool) -> String {
    match (labels, paused) {
        (Some(l), true) => l.resume.clone(),
        (Some(l), false) => l.pause.clone(),
        (None, true) => "Resume syncing".to_owned(),
        (None, false) => "Pause syncing".to_owned(),
    }
}

/// Formats the tray tooltip within Win32 `NOTIFYICONDATAW.szTip`'s 127 UTF-16 code unit limit.
fn format_tooltip(summary: &str) -> String {
    let mut tooltip = format!("BetterDrive\n{summary}");
    if tooltip.encode_utf16().count() > 127 {
        let mut truncated = String::new();
        let mut units = 0usize;
        for ch in tooltip.chars() {
            let len = ch.len_utf16();
            if units + len > 126 {
                break;
            }
            truncated.push(ch);
            units += len;
        }
        truncated.push('…');
        tooltip = truncated;
    }
    tooltip
}

/// Helper entrypoint: waits for `parent_pid` to exit (releasing the single-instance
/// mutex), then launches the verified installer directly without `cmd.exe`.
pub fn apply_update(parent_pid: u32, installer: &std::path::Path) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let Some(updates_dir) = dirs::data_local_dir().map(|d| d.join("BetterDrive").join("updates")) else {
        return;
    };
    let Ok(canonical_dir) = std::fs::canonicalize(&updates_dir) else {
        return;
    };
    let Ok(canonical_file) = std::fs::canonicalize(installer) else {
        return;
    };
    if canonical_file.parent() != Some(canonical_dir.as_path()) || !canonical_file.is_file() {
        return;
    }
    if parent_pid != 0 {
        // SAFETY: standard Win32 wait on parent process handle, closed right after.
        let exited = unsafe {
            let proc = OpenProcess(PROCESS_SYNCHRONIZE, 0, parent_pid);
            if proc.is_null() {
                true
            } else {
                let wait = WaitForSingleObject(proc, 180_000);
                CloseHandle(proc);
                wait == 0
            }
        };
        if !exited {
            return;
        }
    }
    // The helper can also be started directly. Authenticate the staged file
    // after waiting and hold its read-only sharing lock through CreateProcess.
    let Ok(_installer_guard) = bd_ffi::verify_staged_update(&canonical_file) else {
        return;
    };
    let keep_autostart = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_READ)
        .and_then(|key| key.get_value::<String, _>(RUN_NAME))
        .is_ok();
    let mut cmd = std::process::Command::new(&canonical_file);
    cmd.args([
        "/VERYSILENT",
        "/SUPPRESSMSGBOXES",
        "/NORESTART",
        "/relaunch=--background",
    ]);
    if !keep_autostart {
        cmd.arg("/MERGETASKS=!autostart");
    }
    let _ = cmd.creation_flags(CREATE_NO_WINDOW).spawn();
}

/// Shows a Windows notification in the app's name.
pub fn toast(title: &str, body: &str) {
    let _ = notify_rust::Notification::new()
        .app_id(APP_USER_MODEL_ID)
        .summary(title)
        .body(body)
        .show();
}

pub struct WindowsHost {
    mounted: MountedHost,
}

impl WindowsHost {
    fn serving(data_dir: PathBuf, primary: bool) -> Result<Self, String> {
        Ok(Self {
            mounted: MountedHost::new(data_dir, primary)?,
        })
    }

    pub fn new() -> Result<Arc<Self>, String> {
        let host = Arc::new(Self {
            mounted: MountedHost::primary_default()?,
        });
        crate::status_ui_win::register();
        crate::status_ui_win::start_in_process_server();
        Ok(host)
    }

    fn folder(&self) -> PathBuf {
        self.mounted.folder()
    }

    fn icon_resource() -> String {
        std::env::current_exe()
            .map(|exe| format!("{},-8", exe.display()))
            .unwrap_or_else(|_| r"%SystemRoot%\system32\imageres.dll,-1043".into())
    }

    /// Starts serving the folder. Waits for Windows: not for the main thread.
    fn start_engine(&self) -> Result<(), String> {
        self.mounted.start_engine(Self::icon_resource())?;
        crate::explorer_win::refresh();
        Ok(())
    }

    fn run_command() -> Option<String> {
        let exe = std::env::current_exe().ok()?;
        Some(format!("\"{}\" {BACKGROUND_FLAG}", exe.display()))
    }
}

fn download_folder(
    folder: &std::path::Path,
    flag: &str,
    cancel: &AtomicBool,
    progress: &crate::host::TaskProgress,
) -> Result<u64, String> {
    use std::io::{BufRead as _, BufReader};
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    // Windows does not call the app for its own reads: a helper process reads the files.
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut child = std::process::Command::new(exe)
        .arg(flag)
        .arg(folder)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| e.to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| t!("error.engine_unavailable").into_owned())?;
    std::thread::scope(|scope| {
        // Drain stdout concurrently even during cancellation, without storing
        // an unbounded queue of progress messages for a large folder.
        let reader = scope.spawn(move || {
            let mut final_bytes = None;
            for line in BufReader::new(stdout).lines() {
                let line = line.map_err(|e| e.to_string())?;
                if let Some(rest) = line.strip_prefix("P\t") {
                    let mut parts = rest.splitn(3, '\t');
                    let files = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    let bytes = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                    progress.update(files, bytes, parts.next().unwrap_or(""));
                } else if let Some(error) = line.strip_prefix("E\t") {
                    return Err(error.to_owned());
                } else if let Ok(bytes) = line.strip_prefix("D\t").unwrap_or(&line).trim().parse::<u64>() {
                    final_bytes = Some(bytes);
                }
            }
            final_bytes.ok_or_else(|| t!("error.engine_unavailable").into_owned())
        });
        loop {
            let status = child.try_wait();
            if cancel.load(Ordering::Relaxed) || status.is_err() {
                if let Err(error) = child.kill() {
                    tracing::debug!(%error, "download helper already stopped");
                }
                child.wait().map_err(|e| e.to_string())?;
                return status.map(|_| 0).map_err(|e| e.to_string());
            }
            if let Ok(Some(status)) = status {
                if !status.success() {
                    return Err(t!("error.engine_unavailable").into_owned());
                }
                return reader.join().map_err(|_| t!("error.engine_unavailable").into_owned())?;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    })
}

impl crate::profile_import::System for WindowsHost {
    fn capture_desktop(&self, source: &std::path::Path) -> Option<crate::desktop_icons::Layout> {
        crate::onedrive_win::desktop::capture(source)
    }

    fn restore_desktop(&self, target: &std::path::Path, layout: crate::desktop_icons::Layout) {
        crate::onedrive_win::desktop::restore(target, layout);
    }

    fn publish_online(
        &self,
        parent: &std::path::Path,
        item: bd_ffi::known_folders::online::ProviderItem,
    ) -> Result<(), String> {
        bd_mount::publish_profile_placeholder(parent, item)
    }

    fn still_redirected(&self, folder: bd_ffi::known_folders::Folder, target: &std::path::Path) -> bool {
        self.mounted.is_engine_running() && crate::onedrive_win::profile::still_redirected(folder, target)
    }

    fn synced_identity(&self, path: &std::path::Path) -> Option<(String, String)> {
        bd_cloudfiles::synced_identity(path)
    }

    fn inspect(&self) -> Result<crate::profile_import::Environment, String> {
        use crate::onedrive_win::profile::{inspect, Purpose};
        inspect(&self.mounted, Purpose::Import)
    }

    fn inspect_for_space(&self) -> Result<crate::profile_import::Environment, String> {
        use crate::onedrive_win::profile::{inspect, Purpose};
        inspect(&self.mounted, Purpose::Measure)
    }

    fn redirect(
        &self,
        folder: bd_ffi::known_folders::Folder,
        from: &std::path::Path,
        to: &std::path::Path,
    ) -> Result<(), String> {
        crate::onedrive_win::profile::redirect(folder, from, to)
    }

    fn hydrate(
        &self,
        path: &std::path::Path,
        cancel: &AtomicBool,
        progress: &crate::host::TaskProgress,
    ) -> Result<(), String> {
        download_folder(path, HYDRATE_PROFILE_FLAG, cancel, progress)
            .map(|_| ())
            .map_err(|error| {
                let hint = t!("profile.online_only", path = path.display().to_string());
                format!("{hint} · {error}")
            })
    }
}

impl Host for WindowsHost {
    fn profile_import(&self) -> Option<&dyn crate::profile_import::System> {
        Some(self)
    }

    fn supports_multiple_accounts(&self) -> bool {
        true
    }
    fn for_account(&self, data_dir: &std::path::Path) -> Option<Arc<dyn Host>> {
        let host = Self::serving(data_dir.to_owned(), false).ok()?;
        Some(Arc::new(host))
    }
    fn is_primary(&self) -> bool {
        self.mounted.is_primary()
    }
    fn data_dir(&self) -> Result<PathBuf, String> {
        Ok(self.mounted.data_dir().to_path_buf())
    }
    fn client_id(&self) -> String {
        self.policy().client_id
    }
    fn policy(&self) -> bd_auth::policy::EnterprisePolicy {
        let os = bd_auth::policy::load_windows_policy();
        let env = bd_auth::policy::load_env_policy();
        bd_auth::policy::resolve_from_layers(os, env, crate::CLIENT_ID).unwrap_or_else(|e| {
            eprintln!("BetterDrive: invalid enterprise policy: {e}");
            bd_auth::policy::EnterprisePolicy::default()
        })
    }
    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_owned()
    }
    fn file_manager(&self) -> &'static str {
        // Said after "in": "dans l'Explorateur".
        if rust_i18n::locale().starts_with("fr") {
            "l’Explorateur"
        } else {
            "File Explorer"
        }
    }

    fn folder_enabled(&self) -> Option<bool> {
        Some(self.mounted.folder_enabled())
    }
    fn ensure_can_disconnect(&self) -> Result<(), String> {
        crate::profile_import::disconnect_guard(self.mounted.data_dir()).map(drop)
    }
    fn set_folder(&self, enabled: bool) -> Result<(), String> {
        if !enabled {
            self.ensure_can_disconnect()?;
            crate::status_ui_win::detach_for_folder(&self.folder());
        }
        self.mounted.set_folder(enabled, Self::icon_resource())?;
        if !enabled {
            let _ = crate::status_ui_win::cleanup_orphaned_sync_roots();
        }
        crate::explorer_win::refresh();
        Ok(())
    }
    fn signal(&self) {
        self.mounted.signal();
    }
    fn folder_name(&self) -> Option<String> {
        Some(self.mounted.folder_name())
    }
    fn set_folder_name(&self, name: &str) -> Result<(), String> {
        let _guard = crate::profile_import::disconnect_guard(self.mounted.data_dir())?;
        self.mounted.set_folder_name(name)
    }
    fn set_folder_place(&self, place: &std::path::Path) -> Result<(), String> {
        let _guard = crate::profile_import::disconnect_guard(self.mounted.data_dir())?;
        self.mounted.set_folder_place(place)
    }
    fn folder_path(&self) -> Option<PathBuf> {
        Some(self.mounted.folder_path())
    }
    fn open_item(&self, what: &str) -> bool {
        let Some(path) = bd_model::names::safe_join(&self.folder(), what) else {
            return false;
        };
        // Delegate to `explorer.exe` (an external PID) so Windows Cloud Files populates
        // unpopulated ancestor folders and hydrates cloud-only files cleanly on demand.
        std::process::Command::new("explorer.exe").arg(&path).spawn().is_ok()
    }
    fn reveal_item(&self, what: &str) -> bool {
        use std::os::windows::process::CommandExt as _;
        let folder = self.folder();
        let Some(path) = bd_model::names::safe_join(&folder, what) else {
            return false;
        };
        if path == folder {
            return std::process::Command::new("explorer.exe").arg(&path).spawn().is_ok();
        }
        // `explorer.exe` expects `/select,"<path>"` without quoting `/select,`, and running
        // externally avoids GPUI's uninitialized-COM `SHOpenFolderAndSelectItems` failure
        // while allowing Cloud Files to populate unpopulated ancestor folders on demand.
        let clean = path.display().to_string().replace('"', "");
        std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{clean}\""))
            .spawn()
            .is_ok()
    }
    fn take_trouble(&self) -> Option<String> {
        self.mounted.take_trouble()
    }

    fn on_demand_actions(&self) -> bool {
        true
    }
    fn free_space(&self, progress: &crate::host::TaskProgress) -> Result<u64, String> {
        Ok(bd_mount::free_space_with_progress(&self.folder(), |files, bytes| {
            progress.update(files, bytes, "");
        })
        .1)
    }
    fn frees_files(&self) -> bool {
        true
    }
    fn free_file(&self, path: &std::path::Path) -> Result<u64, String> {
        Ok(bd_mount::free_space(path).1)
    }
    fn download_all(&self, cancel: &AtomicBool, progress: &crate::host::TaskProgress) -> Result<u64, String> {
        download_folder(&self.folder(), DOWNLOAD_FLAG, cancel, progress)
    }
    fn local_disk_usage(&self) -> Option<(u64, u64)> {
        let folder = self.folder();
        folder.is_dir().then(|| bd_mount::disk_usage(&folder))
    }

    fn find_onedrive(&self) -> Option<OneDriveFound> {
        crate::onedrive_win::find()
    }
    fn find_onedrive_quick(&self) -> Option<OneDriveFound> {
        crate::onedrive_win::find_quick()
    }
    fn find_onedrive_status(&self) -> Option<OneDriveFound> {
        crate::onedrive_win::find_status()
    }
    fn take_sync_links(&self) {
        crate::links_win::take();
    }
    fn stop_onedrive(&self) -> Result<(), String> {
        crate::onedrive_win::stop(self.mounted.data_dir())
    }
    fn stop_onedrive_interactive(&self) -> Result<(), String> {
        crate::onedrive_win::stop_interactive(self.mounted.data_dir())
    }
    fn restore_onedrive(&self) -> Result<(), String> {
        // OneDrive is back: its "Sync" links are its own again, while keeping BetterDrive's
        // Explorer submenu & Office hooks intact for any still-mounted BetterDrive folders.
        crate::links_win::release_odopen_only();
        crate::onedrive_win::restore(self.mounted.data_dir())?;
        crate::explorer_win::refresh();
        Ok(())
    }
    fn onedrive_stopped(&self) -> bool {
        crate::onedrive_win::stopped(self.mounted.data_dir())
    }
    fn supports_profile_migration(&self) -> bool {
        true
    }
    fn migrated_folders(&self) -> Vec<String> {
        crate::onedrive_win::migrated_folders(self.mounted.data_dir())
    }
    fn migrate_profile_folders(
        &self,
        account_data_dir: &std::path::Path,
        target_folder: &std::path::Path,
        account_email: Option<&str>,
    ) -> Result<crate::host::MigrationReport, String> {
        crate::onedrive_win::migrate_profile_folders(
            self.mounted.data_dir(),
            account_data_dir,
            target_folder,
            account_email,
        )
    }
    fn restore_profile_folders(&self) -> Result<Vec<String>, String> {
        crate::onedrive_win::restore_profile_folders(self.mounted.data_dir())
    }
    fn supports_in_place_takeover(&self) -> bool {
        true
    }
    fn takeover_active(&self) -> bool {
        let data_dir = self.mounted.data_dir();
        crate::onedrive_win::takeover_active(data_dir)
            || (self.mounted.is_primary() && crate::takeover_journal::has_active_takeover(data_dir))
    }
    fn take_over_onedrive_folder(
        &self,
        onedrive_folder: &std::path::Path,
        account_data_dir: &std::path::Path,
    ) -> Result<crate::host::TakeoverSummary, String> {
        let data_dir = self.mounted.data_dir();
        self.ensure_can_disconnect()?;
        crate::onedrive_win::stop(data_dir)?;
        let summary = match self.take_over_onedrive_folder_without_stopping(onedrive_folder, account_data_dir) {
            Ok(summary) => summary,
            Err(err) => {
                // Only relaunch OneDrive when no other BetterDrive root remains mounted at an
                // original OneDrive path and this root did not leave a post-unregister record.
                if !crate::takeover_journal::has_active_takeover(data_dir)
                    && !crate::onedrive_win::takeover_active(data_dir)
                {
                    if let Err(restore_err) = crate::onedrive_win::restore(data_dir) {
                        crate::explorer_win::refresh();
                        return Err(format!("{err} (failed to restore OneDrive: {restore_err})"));
                    }
                    crate::explorer_win::refresh();
                }
                return Err(err);
            }
        };
        if self.mounted.is_primary() {
            crate::links_win::take();
        }
        Ok(summary)
    }
    fn take_over_onedrive_folder_without_stopping(
        &self,
        onedrive_folder: &std::path::Path,
        account_data_dir: &std::path::Path,
    ) -> Result<crate::host::TakeoverSummary, String> {
        self.take_over_onedrive_folder_with_progress(onedrive_folder, account_data_dir, &|_| {})
    }
    fn take_over_onedrive_folder_with_progress(
        &self,
        onedrive_folder: &std::path::Path,
        _account_data_dir: &std::path::Path,
        on_progress: &(dyn Fn(crate::host::TakeoverStageProgress) + Sync),
    ) -> Result<crate::host::TakeoverSummary, String> {
        let data_dir = self.mounted.data_dir();
        let journal = crate::profile_import::disconnect_guard(data_dir)?;
        // Snapshot previous folder config so any failure restores everything cleanly.
        let folder_snapshot = crate::host::FolderConfigSnapshot::capture(data_dir, self.folder());

        // 1. Stop BetterDrive's own engine on this account and unregister any prior
        //    BetterDrive sync root at a different path before adopting the new root.
        self.mounted.stop_engine();
        if bd_mount::is_registered(data_dir) {
            bd_mount::unregister_with_journal(data_dir, &journal)?;
        }
        self.mounted.set_enabled(false);

        // 2. Detach OneDrive's SyncEngines entry for this root so Office does not
        //    COM-revive FileCoAuth.exe / OneDrive.exe (OneDrive itself was already stopped in Phase 3).
        crate::onedrive_win::detach_sync_engine_for_root(data_dir, onedrive_folder);

        // Track whether OneDrive's Cloud Files sync root was registered before takeover begins.
        // Once `SyncRootId::unregister()` succeeds, Windows deletes OneDrive's dehydrated cloud
        // stubs on disk; automatically relaunching OneDrive afterwards against a stale
        // SyncEngineDatabase.db would make OneDrive treat those missing stubs as mass deletions!
        let existing_sync_root = bd_cloudfiles::takeover::sync_root_at(onedrive_folder);
        let had_foreign_sync_root = existing_sync_root.as_ref().is_some_and(|r| r.is_onedrive());
        let existing_sync_root_id = existing_sync_root.as_ref().map(|r| r.id.clone());
        let od_account_keys =
            crate::onedrive_win::resolve_account_keys_for_folder(onedrive_folder, existing_sync_root_id.as_deref());
        // Persist reset requirement BEFORE unregistering OneDrive's sync root so even a crash
        // or failed rollback can never relaunch OneDrive without clearing its stale cache.
        let _ = crate::onedrive_reset::record_scrubbed_root(data_dir, onedrive_folder, &od_account_keys);

        // Per-root rollback helper invoked if any subsequent step fails. Intentionally does NOT
        // call `onedrive_win::restore(data_dir)` so a failure on root N never relaunches
        // OneDrive.exe while earlier roots stay mounted — cross-root rollback and OneDrive
        // restoration are coordinated centrally by the caller.
        // Furthermore, if `unregister()` already removed OneDrive's dehydrated stubs, keep the
        // takeover record, reset marker, and journal entry on disk and neutralize stale OneDrive DBs.
        let rollback = |err: String| -> String {
            self.mounted.stop_engine();
            if bd_mount::is_registered(data_dir) {
                let _ = bd_mount::unregister_with_journal(data_dir, &journal);
            }
            self.mounted.set_enabled(false);
            bd_mount::save_pending_pins(data_dir, &[]);
            folder_snapshot.restore(data_dir, self.mounted.folder_lock());

            let foreign_already_unregistered = had_foreign_sync_root
                && !bd_cloudfiles::takeover::sync_root_at(onedrive_folder).is_some_and(|r| r.is_onedrive());
            let out = if foreign_already_unregistered {
                crate::onedrive_win::neutralize_after_takeover(
                    data_dir,
                    onedrive_folder,
                    existing_sync_root_id.as_deref(),
                );
                // Keep OneDrive stopped and keep `takeover-state.json` + journal entry on disk so
                // retrying migration resumes safely (`allow_unregistered: true`) without OneDrive
                // ever prompting to delete removed dehydrated stubs from the cloud.
                format!(
                    "{err} (OneDrive was kept stopped to protect your cloud files — retry migration to complete switching to BetterDrive)"
                )
            } else {
                if had_foreign_sync_root {
                    let _ = crate::onedrive_reset::unrecord_scrubbed_root(data_dir, onedrive_folder, &od_account_keys);
                }
                crate::onedrive_win::clear_takeover_record(data_dir);
                let _ = crate::takeover_journal::remove_root(data_dir, data_dir);
                err
            };
            crate::explorer_win::refresh();
            out
        };

        // 3. Persist initial takeover journal (per-account + shared multi-root journal) BEFORE
        //    unregistering OneDrive's sync root so a crash or locked-file failure still exposes
        //    "Revert to OneDrive" in Settings.
        let mut record = crate::onedrive_win::TakeoverRecord {
            folder: onedrive_folder.to_path_buf(),
            phase: "preparing".into(),
            unregistered_sync_root_id: None,
            pinned_relative_paths: Vec::new(),
        };
        if let Err(e) = crate::onedrive_win::save_takeover_record(data_dir, &record) {
            return Err(rollback(e));
        }
        let kind_label = if bd_ffi::library::load(data_dir).is_some() {
            Some("sharepoint".to_owned())
        } else {
            None
        };
        let _ = crate::takeover_journal::upsert_root(
            data_dir,
            crate::takeover_journal::TakenOverRoot {
                account_data_dir: data_dir.to_path_buf(),
                folder: onedrive_folder.to_path_buf(),
                backup: None,
                kind: kind_label.clone(),
                phase: "preparing".into(),
            },
        );

        // 4. Unregister OneDrive's Cloud Files sync root and scrub any leftover foreign
        //    placeholders (hydrated -> normal NTFS via CfRevertPlaceholder, dehydrated stubs -> removed).
        // The Desktop path stays put but Explorer temporarily loses its cloud-only icons.
        let desktop = crate::onedrive_win::desktop::capture_in(onedrive_folder);
        let opts = bd_cloudfiles::takeover::TakeoverOptions {
            allow_unregistered: true,
            ignore_locked: false,
        };
        let report = match bd_cloudfiles::takeover::prepare_in_place_takeover_with_progress(
            onedrive_folder,
            "OneDrive",
            &opts,
            |p| {
                let mapped = match p {
                    bd_cloudfiles::takeover::TakeoverProgress::Scanning { scanned } => {
                        crate::host::TakeoverStageProgress::Scanning { scanned }
                    }
                    bd_cloudfiles::takeover::TakeoverProgress::Preflight => {
                        crate::host::TakeoverStageProgress::Preflight
                    }
                    bd_cloudfiles::takeover::TakeoverProgress::Unregistering => {
                        crate::host::TakeoverStageProgress::Unregistering
                    }
                    bd_cloudfiles::takeover::TakeoverProgress::Scrubbing { done, total } => {
                        crate::host::TakeoverStageProgress::Scrubbing { done, total }
                    }
                };
                on_progress(mapped);
            },
        ) {
            Ok(report) => report,
            Err(e) => return Err(rollback(e.to_string())),
        };

        record.phase = "adopted".into();
        record.unregistered_sync_root_id = report.unregistered_sync_root_id.clone();
        record.pinned_relative_paths = report.pre_audit.pinned_relative_paths.clone();
        crate::onedrive_win::neutralize_after_takeover(
            data_dir,
            onedrive_folder,
            report
                .unregistered_sync_root_id
                .as_deref()
                .or(existing_sync_root_id.as_deref()),
        );
        if let Err(e) = crate::onedrive_win::save_takeover_record(data_dir, &record) {
            return Err(rollback(e));
        }
        let _ = crate::takeover_journal::upsert_root(
            data_dir,
            crate::takeover_journal::TakenOverRoot {
                account_data_dir: data_dir.to_path_buf(),
                folder: onedrive_folder.to_path_buf(),
                backup: None,
                kind: kind_label.clone(),
                phase: "adopted".into(),
            },
        );

        // 5. Point this BetterDrive account at the exact original OneDrive folder path and
        //    queue the pinned paths so `bd-mount`'s engine restores `PinState::Pinned`
        //    immediately after initial `reconcile()` creates the BetterDrive placeholders.
        let home = match dirs::home_dir() {
            Some(home) => home,
            None => return Err(rollback(t!("error.no_data_dir").into_owned())),
        };
        let adopted = match bd_mount::adopt_existing_folder(data_dir, &home, onedrive_folder) {
            Ok(adopted) => adopted,
            Err(e) => {
                let msg = match e {
                    bd_mount::NameError::Invalid => t!("error.folder_place_invalid").into_owned(),
                    bd_mount::NameError::Taken => t!("error.folder_name_taken").into_owned(),
                };
                return Err(rollback(msg));
            }
        };
        self.mounted.set_folder_cached(adopted.clone());
        bd_mount::save_pending_pins(data_dir, &record.pinned_relative_paths);

        // 6. Register & mount BetterDrive at that exact path; `reconcile()` adopts every
        //    matching directory and hash-verified hydrated file with zero re-download.
        on_progress(crate::host::TakeoverStageProgress::Mounting);
        if let Err(e) = self.start_engine() {
            return Err(rollback(e));
        }
        if let Some((path, layout)) = desktop {
            crate::onedrive_win::desktop::restore(&path, layout);
        }
        let pins_queued = record.pinned_relative_paths.len();
        record.phase = "mounted".into();
        let _ = crate::onedrive_win::save_takeover_record(data_dir, &record);
        let _ = crate::takeover_journal::upsert_root(
            data_dir,
            crate::takeover_journal::TakenOverRoot {
                account_data_dir: data_dir.to_path_buf(),
                folder: adopted.clone(),
                backup: None,
                kind: kind_label,
                phase: "mounted".into(),
            },
        );

        Ok(crate::host::TakeoverSummary {
            folder: adopted,
            hydrated_kept_files: report.pre_audit.hydrated_files,
            hydrated_kept_bytes: report.pre_audit.hydrated_bytes,
            pins_queued,
            stubs_replaced: report.removed_dehydrated_stubs,
            unsynced_copied: 0,
        })
    }
    fn revert_takeover_root_only(&self) -> Result<(), String> {
        let started = std::time::Instant::now();
        let data_dir = self.mounted.data_dir();
        let taken_folder = crate::onedrive_win::load_takeover_record(data_dir)
            .map(|r| r.folder)
            .unwrap_or_else(|| self.folder());
        // 1. Stop BetterDrive and unregister its Cloud Files sync root so hydrated files
        //    revert cleanly to plain NTFS files and BetterDrive stubs disappear.
        if let Err(err) = self.set_folder(false) {
            tracing::warn!(target: "bd::windows", err = %err, "revert_takeover_root_only set_folder(false) failed");
            return Err(err);
        }
        // Scrub any surviving BetterDrive placeholders, clear pins, reset folder location,
        // and remove takeover-state.json via the shared rollback cleanup helper.
        if let Some(default_folder) = crate::onedrive_win::cleanup_takeover_account(data_dir, &taken_folder) {
            self.mounted.set_folder_cached(default_folder);
        }
        crate::onedrive_win::clear_takeover_record(data_dir);
        let _ = crate::takeover_journal::remove_root(data_dir, data_dir);
        tracing::info!(
            target: "bd::windows",
            duration_ms = started.elapsed().as_millis() as u64,
            "reverted Windows takeover root"
        );
        Ok(())
    }
    fn revert_onedrive_takeover(&self) -> Result<(), String> {
        let started = std::time::Instant::now();
        self.revert_takeover_root_only()?;
        let data_dir = self.mounted.data_dir();
        // 2. Restore OneDrive's Sync links, NavPane CLSIDs, Providers\OneDrive, Run, tasks & launch it
        //    (running a fail-closed cache reset when OneDrive stubs were scrubbed).
        crate::links_win::release_odopen_only();
        if crate::onedrive_win::stopped(data_dir) || crate::onedrive_reset::is_required(data_dir) {
            crate::onedrive_win::restore(data_dir)?;
        }
        crate::explorer_win::refresh();
        tracing::info!(
            target: "bd::windows",
            duration_ms = started.elapsed().as_millis() as u64,
            "reverted OneDrive takeover and restored OneDrive"
        );
        Ok(())
    }

    fn notify(&self, title: &str, body: &str) {
        toast(title, body);
    }

    fn updates_available(&self) -> bool {
        false
    }
    fn manual_updates(&self) -> bool {
        true
    }
    fn check_updates(&self) {}
    fn update_file(&self) -> Option<&'static str> {
        Some(if cfg!(target_arch = "aarch64") {
            "-windows-arm64-setup.exe"
        } else {
            "-windows-x64-setup.exe"
        })
    }
    fn install_update(&self, file: &std::path::Path) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED: u32 = 0x0000_0200; // CREATE_NEW_PROCESS_GROUP

        // Report a changed or untrusted installer before the parent quits.
        let _installer_guard = bd_ffi::verify_staged_update(file)?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        std::process::Command::new(exe)
            .arg(APPLY_UPDATE_FLAG)
            .arg(std::process::id().to_string())
            .arg(file)
            .creation_flags(CREATE_NO_WINDOW | DETACHED)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    fn launch_at_login(&self) -> bool {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_READ)
            .and_then(|key| key.get_value::<String, _>(RUN_NAME))
            .is_ok()
    }
    fn set_launch_at_login(&self, wanted: bool) -> Result<bool, String> {
        let key = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
            .map_err(|e| e.to_string())?;
        if wanted {
            let command = Self::run_command().ok_or_else(|| t!("error.login_item").into_owned())?;
            key.set_value(RUN_NAME, &command).map_err(|e| e.to_string())?;
        } else if self.launch_at_login() {
            key.delete_value(RUN_NAME).map_err(|e| e.to_string())?;
        }
        Ok(self.launch_at_login())
    }

    fn set_menu(&self, summary: &str, alert: bool, paused: bool) {
        if !self.mounted.is_primary() {
            return;
        }
        crate::status_ui_win::update_live_state(summary, alert, paused);
        if !self.mounted.update_menu_if_changed(summary, alert, paused) {
            return;
        }
        let labels = self.mounted.snapshot_labels();
        let pause_text = pause_label(labels.as_ref(), paused);
        let tooltip = format_tooltip(summary);
        TRAY.with_borrow_mut(|tray| {
            if let Some(tray) = tray {
                tray.summary.set_text(summary);
                tray.pause.set_text(&pause_text);
                let _ = tray.icon.set_tooltip(Some(tooltip));
                if tray.alert != alert {
                    tray.alert = alert;
                    if let Some(image) = tray_icon_image(alert) {
                        let _ = tray.icon.set_icon(Some(image));
                    }
                }
            }
        });
    }
    fn set_menu_labels(&self, labels: &MenuLabels) {
        if !self.mounted.is_primary() {
            return;
        }
        self.mounted.set_labels(labels.clone());
        let paused = self.mounted.snapshot_menu().paused;
        let pause_text = pause_label(Some(labels), paused);
        TRAY.with_borrow(|tray| {
            if let Some(tray) = tray {
                tray.show.set_text(&labels.show);
                tray.folder.set_text(&labels.folder);
                tray.pause.set_text(&pause_text);
                tray.refresh.set_text(&labels.refresh);
                tray.updates.set_text(&labels.updates);
                tray.quit.set_text(&labels.quit);
            }
        });
    }
    fn on_language_changed(&self) {
        if self.mounted.is_primary() {
            crate::explorer_win::refresh();
        }
    }
    fn stop(&self) {
        self.mounted.stop_engine();
        if self.mounted.is_primary() {
            crate::status_ui_win::shutdown_in_process_server();
            TRAY.set(None);
        }
    }

    fn ready(self: Arc<Self>) {
        // The folder enabled earlier is served again, off the main thread.
        if self.mounted.folder_enabled() {
            let host = self.clone();
            std::thread::spawn(move || {
                if let Err(e) = host.start_engine() {
                    host.mounted.set_enabled(false);
                    host.mounted.record_trouble(e);
                    crate::explorer_win::refresh();
                }
            });
        } else if self.mounted.is_primary() {
            // Retroactively clean/migrate legacy Explorer context menu keys on upgrade.
            std::thread::spawn(crate::explorer_win::refresh);
        }

        if !self.mounted.is_primary() {
            return;
        }
        let labels = self.mounted.snapshot_labels();
        let label = |pick: fn(&MenuLabels) -> &String, fallback: &str| {
            labels.as_ref().map_or_else(|| fallback.to_owned(), |l| pick(l).clone())
        };
        let initial = self.mounted.snapshot_menu();
        let updates_enabled = self.updates_available() || self.manual_updates();
        let summary = MenuItem::new(&initial.summary, false, None);
        let show = MenuItem::new(label(|l| &l.show, "Open BetterDrive"), true, None);
        let folder = MenuItem::new(label(|l| &l.folder, "Open folder"), true, None);
        let pause = MenuItem::new(pause_label(labels.as_ref(), initial.paused), true, None);
        let refresh = MenuItem::new(label(|l| &l.refresh, "Refresh now"), true, None);
        let updates = MenuItem::new(label(|l| &l.updates, "Check for updates…"), updates_enabled, None);
        let quit = MenuItem::new(label(|l| &l.quit, "Quit BetterDrive"), true, None);
        let menu = Menu::new();
        let _ = menu.append_items(&[
            &summary,
            &PredefinedMenuItem::separator(),
            &show,
            &folder,
            &pause,
            &refresh,
            &updates,
            &PredefinedMenuItem::separator(),
            &quit,
        ]);
        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip(format_tooltip(&initial.summary));
        if let Some(image) = tray_icon_image(initial.alert) {
            builder = builder.with_icon(image);
        }
        let Ok(icon) = builder.build() else {
            return;
        };

        let (show_id, folder_id, pause_id, refresh_id, updates_id, quit_id) = (
            show.id().clone(),
            folder.id().clone(),
            pause.id().clone(),
            refresh.id().clone(),
            updates.id().clone(),
            quit.id().clone(),
        );
        std::thread::spawn(move || {
            while let Ok(event) = MenuEvent::receiver().recv() {
                if event.id == show_id {
                    crate::send(Command::ShowWindow);
                } else if event.id == folder_id {
                    crate::send(Command::OpenFolder);
                } else if event.id == pause_id {
                    crate::send(Command::TogglePause);
                } else if event.id == refresh_id {
                    crate::send(Command::Refresh);
                } else if event.id == updates_id {
                    crate::send(Command::CheckUpdates);
                } else if event.id == quit_id {
                    crate::send(Command::Quit);
                }
            }
        });
        std::thread::spawn(|| {
            while let Ok(event) = TrayIconEvent::receiver().recv() {
                let opens = matches!(
                    event,
                    TrayIconEvent::DoubleClick {
                        button: MouseButton::Left,
                        ..
                    } | TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: tray_icon::MouseButtonState::Up,
                        ..
                    }
                );
                if opens {
                    crate::send(Command::ShowWindow);
                }
            }
        });
        TRAY.set(Some(Tray {
            icon,
            summary,
            show,
            folder,
            pause,
            refresh,
            updates,
            quit,
            alert: initial.alert,
        }));
    }
}
