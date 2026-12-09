//! Windows host: the folder in File Explorer (served by `bd-mount` inside the
//! app), the notification area icon, launch at sign-in, and a single running
//! copy of the app.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bd_mount::{Config, Engine, Event, WriteFolder};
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
use crate::Command;

/// Programs Windows starts when the person signs in.
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "BetterDrive";
/// Passed by Windows at sign-in: start in the notification area, no window.
pub const BACKGROUND_FLAG: &str = "--background";
/// Passed to a helper copy of the app: read every file of the folder that
/// follows, which downloads them, then print the bytes read.
pub const DOWNLOAD_FLAG: &str = "--download-all";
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
        let cmd = if IsIconic(hwnd) != 0 {
            SW_RESTORE
        } else {
            SW_SHOW
        };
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
    refresh: MenuItem,
    quit: MenuItem,
}

thread_local! {
    static TRAY: std::cell::RefCell<Option<Tray>> = const { std::cell::RefCell::new(None) };
}

fn tray_icon_image() -> Option<Icon> {
    // Cloud-only transparent icon (resource ID 8) optimized for Windows notification area;
    // falls back to embedded 32x32 RGBA when built without Win32 resources.
    Icon::from_resource(8, Some((32, 32)))
        .or_else(|_| Icon::from_rgba(include_bytes!("../windows/tray-32.rgba").to_vec(), 32, 32))
        .ok()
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
    if !canonical_file.starts_with(&canonical_dir) || !canonical_file.is_file() {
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
    // Re-verify the Authenticode signature and publisher Subject DN right before
    // spawning to prevent time-of-check to time-of-use replacement while the
    // parent process was exiting.
    if crate::update_verify::verify_windows_installer(&canonical_file).is_err() {
        return;
    }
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
    data_dir: PathBuf,
    /// Where the folder is: the person's folder, then the name they chose.
    folder: Mutex<PathBuf>,
    engine: Mutex<Option<Engine>>,
    enabled: AtomicBool,
    labels: Mutex<Option<MenuLabels>>,
    summary: Mutex<Option<String>>,
    /// The engine reports from its own thread; the app shows it later.
    trouble: Arc<Mutex<Option<String>>>,
    /// False for a further account: the notification area icon, the launch
    /// at sign-in and the single instance belong to the first host.
    primary: bool,
}

impl WindowsHost {
    fn serving(data_dir: PathBuf, primary: bool) -> Result<Self, String> {
        let home = dirs::home_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        let folder = bd_mount::folder_path(&data_dir, &home);
        Ok(Self {
            enabled: AtomicBool::new(bd_mount::is_registered(&data_dir)),
            data_dir,
            folder: Mutex::new(folder),
            engine: Mutex::new(None),
            labels: Mutex::new(None),
            summary: Mutex::new(None),
            trouble: Arc::new(Mutex::new(None)),
            primary,
        })
    }

    pub fn new() -> Result<Arc<Self>, String> {
        let data_dir = dirs::data_local_dir()
            .ok_or_else(|| t!("error.no_data_dir").into_owned())?
            .join("BetterDrive");
        std::fs::create_dir_all(&data_dir).map_err(|e| e.to_string())?;
        Self::serving(data_dir, true).map(Arc::new)
    }

    fn folder(&self) -> PathBuf {
        self.folder.lock().map(|folder| folder.clone()).unwrap_or_default()
    }

    /// Starts serving the folder. Waits for Windows: not for the main thread.
    fn start_engine(&self) -> Result<(), String> {
        let mut engine = self
            .engine
            .lock()
            .map_err(|_| t!("error.engine_unavailable").into_owned())?;
        if engine.is_some() {
            return Ok(());
        }
        let trouble = self.trouble.clone();
        let icon = std::env::current_exe()
            .map(|exe| format!("{},-8", exe.display()))
            .unwrap_or_else(|_| r"%SystemRoot%\system32\imageres.dll,-1043".into());
        let started = Engine::start(Config {
            data_dir: self.data_dir.clone(),
            folder: self.folder(),
            write_folder: WriteFolder::All,
            // The app reads OneDrive itself and signals after each read.
            poll: false,
            icon,
            on_event: Arc::new(move |event| {
                if let Event::Trouble(text) = event {
                    if let Ok(mut slot) = trouble.lock() {
                        *slot = Some(text);
                    }
                }
            }),
        })?;
        *engine = Some(started);
        self.enabled.store(true, Ordering::Relaxed);
        crate::explorer_win::refresh();
        Ok(())
    }

    fn run_command() -> Option<String> {
        let exe = std::env::current_exe().ok()?;
        Some(format!("\"{}\" {BACKGROUND_FLAG}", exe.display()))
    }
}

impl Host for WindowsHost {
    fn supports_multiple_accounts(&self) -> bool {
        true
    }
    fn for_account(&self, data_dir: &std::path::Path) -> Option<Arc<dyn Host>> {
        let host = Self::serving(data_dir.to_owned(), false).ok()?;
        Some(Arc::new(host))
    }
    fn is_primary(&self) -> bool {
        self.primary
    }
    fn data_dir(&self) -> Result<PathBuf, String> {
        Ok(self.data_dir.clone())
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
        Some(self.enabled.load(Ordering::Relaxed))
    }
    fn set_folder(&self, enabled: bool) -> Result<(), String> {
        if enabled {
            return self.start_engine();
        }
        let running = self
            .engine
            .lock()
            .map_err(|_| t!("error.engine_unavailable").into_owned())?
            .take();
        if let Some(engine) = running {
            engine.stop();
        }
        if bd_mount::is_registered(&self.data_dir) {
            bd_mount::unregister(&self.data_dir)?;
        }
        self.enabled.store(false, Ordering::Relaxed);
        crate::explorer_win::refresh();
        Ok(())
    }
    fn signal(&self) {
        if let Ok(engine) = self.engine.lock() {
            if let Some(engine) = engine.as_ref() {
                engine.signal();
            }
        }
    }
    fn folder_name(&self) -> Option<String> {
        Some(bd_mount::folder_name(&self.data_dir))
    }
    fn set_folder_name(&self, name: &str) -> Result<(), String> {
        if self.enabled.load(Ordering::Relaxed) {
            return Err(t!("error.folder_name_in_use").into_owned());
        }
        let home = dirs::home_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        let folder = bd_mount::rename_folder(&self.data_dir, &home, name).map_err(|e| match e {
            bd_mount::NameError::Invalid => t!("error.folder_name_invalid").into_owned(),
            bd_mount::NameError::Taken => t!("error.folder_name_taken").into_owned(),
        })?;
        if let Ok(mut current) = self.folder.lock() {
            *current = folder;
        }
        Ok(())
    }
    fn set_folder_place(&self, place: &std::path::Path) -> Result<(), String> {
        if self.enabled.load(Ordering::Relaxed) {
            return Err(t!("error.folder_name_in_use").into_owned());
        }
        let home = dirs::home_dir().ok_or_else(|| t!("error.no_data_dir").into_owned())?;
        let folder = bd_mount::set_folder_place(&self.data_dir, &home, place)
            .map_err(|_| t!("error.folder_place_invalid").into_owned())?;
        if let Ok(mut current) = self.folder.lock() {
            *current = folder;
        }
        Ok(())
    }
    fn folder_path(&self) -> Option<PathBuf> {
        Some(self.folder())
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
        self.trouble.lock().ok()?.take()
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
        use std::io::{BufRead as _, BufReader};
        use std::os::windows::process::CommandExt;
        use std::process::Stdio;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // Windows does not call the app for its own reads: a helper process reads the files.
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut child = std::process::Command::new(exe)
            .arg(DOWNLOAD_FLAG)
            .arg(self.folder())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(|e| e.to_string())?;
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        let reader_handle = child.stdout.take().map(|stdout| {
            std::thread::spawn(move || {
                let reader = BufReader::new(stdout);
                for line in reader.lines().map_while(Result::ok) {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
            })
        });
        let mut final_bytes: Option<u64> = None;
        let apply_line = |line: &str, final_bytes: &mut Option<u64>| {
            if let Some(rest) = line.strip_prefix("P\t") {
                let mut parts = rest.splitn(3, '\t');
                let files = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let bytes = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                let name = parts.next().unwrap_or("");
                progress.update(files, bytes, name);
            } else if let Some(rest) = line.strip_prefix("D\t") {
                if let Ok(bytes) = rest.trim().parse::<u64>() {
                    *final_bytes = Some(bytes);
                }
            } else if let Ok(bytes) = line.trim().parse::<u64>() {
                *final_bytes = Some(bytes);
            }
        };
        loop {
            while let Ok(line) = rx.try_recv() {
                apply_line(&line, &mut final_bytes);
            }
            if cancel.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = reader_handle {
                    let _ = h.join();
                }
                return Ok(0);
            }
            match child.try_wait().map_err(|e| e.to_string())? {
                Some(status) => {
                    if let Some(h) = reader_handle {
                        let _ = h.join();
                    }
                    while let Ok(line) = rx.try_recv() {
                        apply_line(&line, &mut final_bytes);
                    }
                    if !status.success() {
                        return Err(t!("error.engine_unavailable").into_owned());
                    }
                    return final_bytes.ok_or_else(|| t!("error.engine_unavailable").into_owned());
                }
                None => std::thread::sleep(std::time::Duration::from_millis(100)),
            }
        }
    }
    fn local_disk_usage(&self) -> Option<(u64, u64)> {
        let folder = self.folder();
        folder.is_dir().then(|| bd_mount::disk_usage(&folder))
    }

    fn find_onedrive(&self) -> Option<OneDriveFound> {
        crate::onedrive_win::find()
    }
    fn find_onedrive_status(&self) -> Option<OneDriveFound> {
        crate::onedrive_win::find_status()
    }
    fn take_sync_links(&self) {
        crate::links_win::take();
    }
    fn stop_onedrive(&self) -> Result<(), String> {
        crate::onedrive_win::stop(&self.data_dir)
    }
    fn restore_onedrive(&self) -> Result<(), String> {
        // OneDrive is back: its "Sync" links are its own again, while keeping BetterDrive's
        // Explorer submenu & Office hooks intact for any still-mounted BetterDrive folders.
        crate::links_win::release_odopen_only();
        crate::onedrive_win::restore(&self.data_dir)?;
        crate::explorer_win::refresh();
        Ok(())
    }
    fn onedrive_stopped(&self) -> bool {
        crate::onedrive_win::stopped(&self.data_dir)
    }
    fn supports_profile_migration(&self) -> bool {
        true
    }
    fn migrated_folders(&self) -> Vec<String> {
        crate::onedrive_win::migrated_folders(&self.data_dir)
    }
    fn migrate_profile_folders(
        &self,
        account_data_dir: &std::path::Path,
        target_folder: &std::path::Path,
        account_email: Option<&str>,
    ) -> Result<crate::host::MigrationReport, String> {
        crate::onedrive_win::migrate_profile_folders(&self.data_dir, account_data_dir, target_folder, account_email)
    }
    fn restore_profile_folders(&self) -> Result<Vec<String>, String> {
        crate::onedrive_win::restore_profile_folders(&self.data_dir)
    }
    fn supports_in_place_takeover(&self) -> bool {
        true
    }
    fn takeover_active(&self) -> bool {
        crate::onedrive_win::takeover_active(&self.data_dir)
            || (self.primary && crate::takeover_journal::has_active_takeover(&self.data_dir))
    }
    fn take_over_onedrive_folder(
        &self,
        onedrive_folder: &std::path::Path,
        account_data_dir: &std::path::Path,
    ) -> Result<crate::host::TakeoverSummary, String> {
        crate::onedrive_win::stop(&self.data_dir)?;
        let summary = self.take_over_onedrive_folder_without_stopping(onedrive_folder, account_data_dir)?;
        if self.primary {
            crate::links_win::take();
        }
        Ok(summary)
    }
    fn take_over_onedrive_folder_without_stopping(
        &self,
        onedrive_folder: &std::path::Path,
        _account_data_dir: &std::path::Path,
    ) -> Result<crate::host::TakeoverSummary, String> {
        // Snapshot previous folder config so any failure restores everything cleanly.
        let folder_snapshot = crate::host::FolderConfigSnapshot::capture(&self.data_dir, self.folder());

        // 1. Stop BetterDrive's own engine on this account and unregister any prior
        //    BetterDrive sync root at a different path before adopting the new root.
        if let Ok(mut guard) = self.engine.lock() {
            if let Some(engine) = guard.take() {
                engine.stop();
            }
        }
        if bd_mount::is_registered(&self.data_dir) {
            let _ = bd_mount::unregister(&self.data_dir);
        }
        self.enabled.store(false, Ordering::Relaxed);

        // 2. Detach OneDrive's SyncEngines entry for this root so Office does not
        //    COM-revive FileCoAuth.exe / OneDrive.exe (OneDrive itself was already stopped in Phase 3).
        crate::onedrive_win::detach_sync_engine_for_root(&self.data_dir, onedrive_folder);

        // Rollback helper invoked if any subsequent step fails so OneDrive is not left
        // stopped/detached while BetterDrive remains unmounted.
        let rollback = |err: String| -> String {
            if let Ok(mut guard) = self.engine.lock() {
                if let Some(engine) = guard.take() {
                    engine.stop();
                }
            }
            if bd_mount::is_registered(&self.data_dir) {
                let _ = bd_mount::unregister(&self.data_dir);
            }
            self.enabled.store(false, Ordering::Relaxed);
            bd_mount::save_pending_pins(&self.data_dir, &[]);
            folder_snapshot.restore(&self.data_dir, &self.folder);

            let out = match crate::onedrive_win::restore(&self.data_dir) {
                Ok(()) => {
                    crate::onedrive_win::clear_takeover_record(&self.data_dir);
                    let _ = crate::takeover_journal::remove_root(&self.data_dir, &self.data_dir);
                    err
                }
                Err(restore_err) => {
                    // Keep `takeover-state.json` on disk so Settings still exposes manual
                    // recovery controls when OneDrive could not be restored automatically.
                    format!("{err} (failed to restore OneDrive: {restore_err})")
                }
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
        if let Err(e) = crate::onedrive_win::save_takeover_record(&self.data_dir, &record) {
            return Err(rollback(e));
        }
        let kind_label = if bd_ffi::library::load(&self.data_dir).is_some() {
            Some("sharepoint".to_owned())
        } else {
            None
        };
        let _ = crate::takeover_journal::upsert_root(
            &self.data_dir,
            crate::takeover_journal::TakenOverRoot {
                account_data_dir: self.data_dir.clone(),
                folder: onedrive_folder.to_path_buf(),
                backup: None,
                kind: kind_label.clone(),
                phase: "preparing".into(),
            },
        );

        // 4. Unregister OneDrive's Cloud Files sync root and scrub any leftover foreign
        //    placeholders (hydrated -> normal NTFS via CfRevertPlaceholder, dehydrated stubs -> removed).
        let opts = bd_cloudfiles::takeover::TakeoverOptions {
            allow_unregistered: true,
            ignore_locked: false,
        };
        let report = match bd_cloudfiles::takeover::prepare_in_place_takeover(onedrive_folder, "OneDrive", &opts) {
            Ok(report) => report,
            Err(e) => return Err(rollback(e.to_string())),
        };

        record.phase = "adopted".into();
        record.unregistered_sync_root_id = report.unregistered_sync_root_id.clone();
        record.pinned_relative_paths = report.pre_audit.pinned_relative_paths.clone();
        if let Err(e) = crate::onedrive_win::save_takeover_record(&self.data_dir, &record) {
            return Err(rollback(e));
        }
        let _ = crate::takeover_journal::upsert_root(
            &self.data_dir,
            crate::takeover_journal::TakenOverRoot {
                account_data_dir: self.data_dir.clone(),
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
        let adopted = match bd_mount::adopt_existing_folder(&self.data_dir, &home, onedrive_folder) {
            Ok(adopted) => adopted,
            Err(e) => {
                let msg = match e {
                    bd_mount::NameError::Invalid => t!("error.folder_place_invalid").into_owned(),
                    bd_mount::NameError::Taken => t!("error.folder_name_taken").into_owned(),
                };
                return Err(rollback(msg));
            }
        };
        if let Ok(mut current) = self.folder.lock() {
            *current = adopted.clone();
        }
        bd_mount::save_pending_pins(&self.data_dir, &record.pinned_relative_paths);

        // 6. Register & mount BetterDrive at that exact path; `reconcile()` adopts every
        //    matching directory and hash-verified hydrated file with zero re-download.
        if let Err(e) = self.start_engine() {
            return Err(rollback(e));
        }
        let pins_queued = record.pinned_relative_paths.len();
        record.phase = "mounted".into();
        let _ = crate::onedrive_win::save_takeover_record(&self.data_dir, &record);
        let _ = crate::takeover_journal::upsert_root(
            &self.data_dir,
            crate::takeover_journal::TakenOverRoot {
                account_data_dir: self.data_dir.clone(),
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
            pins_restored: pins_queued,
            stubs_replaced: report.removed_dehydrated_stubs,
            unsynced_copied: 0,
        })
    }
    fn revert_takeover_root_only(&self) -> Result<(), String> {
        let taken_folder = crate::onedrive_win::load_takeover_record(&self.data_dir)
            .map(|r| r.folder)
            .unwrap_or_else(|| self.folder());
        // 1. Stop BetterDrive and unregister its Cloud Files sync root so hydrated files
        //    revert cleanly to plain NTFS files and BetterDrive stubs disappear.
        self.set_folder(false)?;
        // Scrub any surviving BetterDrive placeholders, clear pins, reset folder location,
        // and remove takeover-state.json via the shared rollback cleanup helper.
        if let Some(default_folder) =
            crate::onedrive_win::cleanup_takeover_account(&self.data_dir, &taken_folder)
        {
            if let Ok(mut current) = self.folder.lock() {
                *current = default_folder;
            }
        }
        crate::onedrive_win::clear_takeover_record(&self.data_dir);
        let _ = crate::takeover_journal::remove_root(&self.data_dir, &self.data_dir);
        Ok(())
    }
    fn revert_onedrive_takeover(&self) -> Result<(), String> {
        self.revert_takeover_root_only()?;
        // 2. Restore OneDrive's Sync links, NavPane CLSIDs, Providers\OneDrive, Run, tasks & launch it.
        crate::links_win::release_odopen_only();
        if crate::onedrive_win::stopped(&self.data_dir) {
            crate::onedrive_win::restore(&self.data_dir)?;
        }
        crate::explorer_win::refresh();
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
    fn verify_update(&self, file: &std::path::Path) -> Result<(), String> {
        crate::update_verify::verify_windows_installer(file)
    }
    fn install_update(&self, file: &std::path::Path) -> Result<(), String> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED: u32 = 0x0000_0200; // CREATE_NEW_PROCESS_GROUP
        // Verify Authenticode signature and publisher Subject DN before spawning
        // the helper or quitting so untrusted updates are deleted and surfaced in UI.
        self.verify_update(file)?;
        // Spawn a helper instance of ourselves to wait on our PID and invoke the
        // installer directly — no `cmd.exe` shell and no arbitrary sleep race.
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

    fn set_menu(&self, summary: &str, _alert: bool) {
        if !self.primary {
            return;
        }
        if let Ok(mut slot) = self.summary.lock() {
            if slot.as_deref() == Some(summary) {
                return;
            }
            *slot = Some(summary.to_owned());
        }
        // Win32 NOTIFYICONDATAW.szTip holds at most 127 UTF-16 code units.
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
        TRAY.with_borrow(|tray| {
            if let Some(tray) = tray {
                tray.summary.set_text(summary);
                let _ = tray.icon.set_tooltip(Some(tooltip));
            }
        });
    }
    fn set_menu_labels(&self, labels: &MenuLabels) {
        if !self.primary {
            return;
        }
        TRAY.with_borrow(|tray| {
            if let Some(tray) = tray {
                tray.show.set_text(&labels.show);
                tray.folder.set_text(&labels.folder);
                tray.refresh.set_text(&labels.refresh);
                tray.quit.set_text(&labels.quit);
            }
        });
        if let Ok(mut slot) = self.labels.lock() {
            *slot = Some(labels.clone());
        }
    }
    fn on_language_changed(&self) {
        if self.primary {
            crate::explorer_win::refresh();
        }
    }
    fn stop(&self) {
        let running = self.engine.lock().ok().and_then(|mut engine| engine.take());
        if let Some(engine) = running {
            engine.stop();
        }
        if self.primary {
            TRAY.set(None);
        }
    }

    fn ready(self: Arc<Self>) {
        // The folder enabled earlier is served again, off the main thread.
        if self.enabled.load(Ordering::Relaxed) {
            let host = self.clone();
            std::thread::spawn(move || {
                if let Err(e) = host.start_engine() {
                    host.enabled.store(false, Ordering::Relaxed);
                    if let Ok(mut slot) = host.trouble.lock() {
                        *slot = Some(e);
                    }
                    crate::explorer_win::refresh();
                }
            });
        } else if self.primary {
            // Retroactively clean/migrate legacy Explorer context menu keys on upgrade.
            std::thread::spawn(crate::explorer_win::refresh);
        }

        if !self.primary {
            return;
        }
        let labels = self.labels.lock().ok().and_then(|slot| slot.clone());
        let label = |pick: fn(&MenuLabels) -> &String, fallback: &str| {
            labels.as_ref().map_or_else(|| fallback.to_owned(), |l| pick(l).clone())
        };
        let initial_summary = self
            .summary
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_else(|| "BetterDrive".to_owned());
        let summary = MenuItem::new(&initial_summary, false, None);
        let show = MenuItem::new(label(|l| &l.show, "Open BetterDrive"), true, None);
        let folder = MenuItem::new(label(|l| &l.folder, "Open folder"), true, None);
        let refresh = MenuItem::new(label(|l| &l.refresh, "Refresh now"), true, None);
        let quit = MenuItem::new(label(|l| &l.quit, "Quit BetterDrive"), true, None);
        let menu = Menu::new();
        let _ = menu.append_items(&[
            &summary,
            &PredefinedMenuItem::separator(),
            &show,
            &folder,
            &refresh,
            &PredefinedMenuItem::separator(),
            &quit,
        ]);
        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("BetterDrive");
        if let Some(image) = tray_icon_image() {
            builder = builder.with_icon(image);
        }
        let Ok(icon) = builder.build() else {
            return;
        };

        let (show_id, folder_id, refresh_id, quit_id) = (
            show.id().clone(),
            folder.id().clone(),
            refresh.id().clone(),
            quit.id().clone(),
        );
        std::thread::spawn(move || {
            while let Ok(event) = MenuEvent::receiver().recv() {
                if event.id == show_id {
                    crate::send(Command::ShowWindow);
                } else if event.id == folder_id {
                    crate::send(Command::OpenFolder);
                } else if event.id == refresh_id {
                    crate::send(Command::Refresh);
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
            refresh,
            quit,
        }));
    }
}
