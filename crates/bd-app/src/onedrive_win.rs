//! Windows: finds the official OneDrive app, stops it and brings it back, and
//! can safely migrate Windows Known Folders (Desktop, Documents, Pictures, …)
//! from the old OneDrive folder into BetterDrive.
//!
//! OneDrive is never uninstalled and its folder is never deleted; everything
//! needed to undo stopping OneDrive or migrating profile folders is stored in
//! BetterDrive's data folder.

pub(crate) mod desktop;
pub(crate) mod profile;

use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::MetadataExt as _;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use windows_sys::Win32::UI::Shell::{
    FOLDERID_Desktop, FOLDERID_Documents, FOLDERID_Downloads, FOLDERID_Music, FOLDERID_Pictures, FOLDERID_Videos,
    SHChangeNotify, SHGetKnownFolderPath, SHSetKnownFolderPath, KF_FLAG_DONT_VERIFY, SHCNE_ASSOCCHANGED,
    SHCNE_UPDATEDIR, SHCNF_IDLIST, SHCNF_PATHW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
};
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WRITE};
use winreg::RegKey;

use crate::host::{
    path_components_lower, DetectedDrive, DetectedDriveKind, MigrationReport, OneDriveFound, ProfileFolder,
    SelectiveSyncExclusion,
};

/// Passed by the uninstaller: revert active takeovers, restore migrated Known
/// Folders, and restore OneDrive if BetterDrive stopped it.
pub const RESTORE_ON_UNINSTALL_FLAG: &str = "--restore-on-uninstall";

const ONEDRIVE_KEY: &str = r"Software\Microsoft\OneDrive";
const POLICY_KEY: &str = r"SOFTWARE\Policies\Microsoft\OneDrive";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_APPROVED_RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const DESKTOP_NAMESPACE_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace";
const SYNC_ENGINES_ONEDRIVE_KEY: &str = r"SOFTWARE\SyncEngines\Providers\OneDrive";
const RUN_NAME: &str = "OneDrive";
const SHELL_FOLDERS_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders";
/// What was removed when stopping OneDrive, kept to put it back.
const UNDO_FILE: &str = "onedrive-stopped.json";
/// Known Folders redirected into BetterDrive, kept to put them back.
const MIGRATED_FILE: &str = "migrated-folders.json";
/// Journaled state for an in-place OneDrive folder takeover (per account).
const TAKEOVER_FILE: &str = "takeover-state.json";

/// Desktop Office executables that commonly hold exclusive locks on OneDrive files.
const OFFICE_PROCS: &[&str] = &["WINWORD.EXE", "EXCEL.EXE", "POWERPNT.EXE", "OUTLOOK.EXE"];

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Dehydrated / cloud-only Windows file attributes (never read or copy these).
const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
const CLOUD_ONLY_ATTRS: u32 =
    FILE_ATTRIBUTE_OFFLINE | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;

/// Core OneDrive sync daemons (counted as "OneDrive is running").
const SYNC_PROCS: &[&str] = &["OneDrive.exe", "OneDrive.Sync.Service.exe"];
/// All OneDrive processes (including co-authoring and updater helpers) stopped by [`stop`].
const ALL_PROCS: &[&str] = &[
    "OneDrive.exe",
    "OneDrive.Sync.Service.exe",
    "FileCoAuth.exe",
    "OneDriveFileSyncHelper.exe",
    "OneDriveStandaloneUpdater.exe",
];

struct KnownFolderDef {
    id: &'static str,
    guid: GUID,
    shell_keys: &'static [&'static str],
}

const KNOWN_FOLDERS: &[KnownFolderDef] = &[
    KnownFolderDef {
        id: "Desktop",
        guid: FOLDERID_Desktop,
        shell_keys: &["Desktop", "{754AC886-DF64-4CBA-86B5-F7FBF4FBCEF5}"],
    },
    KnownFolderDef {
        id: "Documents",
        guid: FOLDERID_Documents,
        shell_keys: &["Personal", "{F42EE2D3-909F-4907-8871-4C22FC0BF756}"],
    },
    KnownFolderDef {
        id: "Pictures",
        guid: FOLDERID_Pictures,
        shell_keys: &["My Pictures", "{0DDD015D-B06C-45D5-8C4C-F59713854639}"],
    },
    KnownFolderDef {
        id: "Music",
        guid: FOLDERID_Music,
        shell_keys: &["My Music", "{A0C69A99-21C8-4671-8703-7934162FCF1D}"],
    },
    KnownFolderDef {
        id: "Videos",
        guid: FOLDERID_Videos,
        shell_keys: &["My Video", "{35286A68-3C57-41A1-BBB1-0EAE73D76C95}"],
    },
    KnownFolderDef {
        id: "Downloads",
        guid: FOLDERID_Downloads,
        shell_keys: &[
            "{374DE290-123F-4565-9164-39C4925E467B}",
            "{7D83EE9B-2244-4E70-B1F5-5393042AF1E4}",
        ],
    },
];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
enum SavedRegValue {
    Typed { name: String, vtype: u32, bytes: Vec<u8> },
    LegacyString(String, String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SavedRegSubkey {
    name: String,
    values: Vec<SavedRegValue>,
}

#[derive(Serialize, Deserialize)]
struct Undo {
    /// The command Windows ran at sign-in, if there was one.
    run: Option<String>,
    exe: PathBuf,
    /// User-level OneDrive scheduled tasks disabled by [`stop`].
    #[serde(default)]
    disabled_tasks: Vec<String>,
    /// Previous `Explorer\StartupApproved\Run\OneDrive` bytes before disabling.
    #[serde(default)]
    startup_approved_previous: Option<Vec<u8>>,
    /// Explorer Navigation Pane CLSIDs unpinned (`System.IsPinnedToNameSpaceTree = 0`).
    #[serde(default)]
    unpinned_nav_clsids: Vec<String>,
    /// `HKCU\SOFTWARE\SyncEngines\Providers\OneDrive\<subkey>` entries exported before removal.
    #[serde(default)]
    removed_sync_engine_keys: Vec<SavedRegSubkey>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TakeoverRecord {
    pub folder: PathBuf,
    pub phase: String,
    #[serde(default)]
    pub unregistered_sync_root_id: Option<String>,
    #[serde(default)]
    pub pinned_relative_paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct MigratedRecord {
    id: String,
    previous: PathBuf,
    current: PathBuf,
}

fn wide(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
}

fn wide_str(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Where OneDrive.exe is: installed per user or for the whole computer.
fn exe() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(ONEDRIVE_KEY, KEY_READ) {
        if let Ok(path) = key.get_value::<String, _>("OneDriveTrigger") {
            candidates.push(PathBuf::from(path));
        }
    }
    if let Some(local) = dirs::data_local_dir() {
        candidates.push(local.join(r"Microsoft\OneDrive\OneDrive.exe"));
    }
    for variable in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(root) = std::env::var_os(variable) {
            candidates.push(PathBuf::from(root).join(r"Microsoft OneDrive\OneDrive.exe"));
        }
    }
    candidates.into_iter().find(|path| path.is_file())
}

/// Processes in the current Windows session matching any name in `names`,
/// returning `(pid, exe_name)` pairs from a single `CreateToolhelp32Snapshot` scan.
fn session_processes(names: &[&str]) -> Vec<(u32, String)> {
    // SAFETY: the snapshot handle is checked and closed; the entry is sized as the API asks.
    unsafe {
        let mut my_session = 0u32;
        let filter_session = ProcessIdToSessionId(GetCurrentProcessId(), &mut my_session) != 0;
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Vec::new();
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut matched = Vec::new();
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if names.iter().any(|wanted| name.eq_ignore_ascii_case(wanted)) {
                let mut proc_session = 0u32;
                let same_session = !filter_session
                    || (ProcessIdToSessionId(entry.th32ProcessID, &mut proc_session) != 0
                        && proc_session == my_session);
                if same_session {
                    matched.push((entry.th32ProcessID, name));
                }
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        matched
    }
}

/// PIDs of processes in the current Windows session matching any name in `names`.
fn session_pids(names: &[&str]) -> Vec<u32> {
    session_processes(names).into_iter().map(|(pid, _)| pid).collect()
}

fn running() -> bool {
    !session_pids(SYNC_PROCS).is_empty()
}

/// Detects whether OneDrive sync processes are running and (when `include_office` is true)
/// which desktop Office apps are open, using a single `CreateToolhelp32Snapshot` scan.
fn detect_running_processes(include_office: bool) -> (bool, Vec<String>) {
    if !include_office {
        return (running(), Vec::new());
    }
    let mut wanted = Vec::with_capacity(SYNC_PROCS.len() + OFFICE_PROCS.len());
    wanted.extend_from_slice(SYNC_PROCS);
    wanted.extend_from_slice(OFFICE_PROCS);
    let matched = session_processes(&wanted);
    let is_running = matched
        .iter()
        .any(|(_, exe)| SYNC_PROCS.iter().any(|p| exe.eq_ignore_ascii_case(p)));
    let office_apps = OFFICE_PROCS
        .iter()
        .filter(|&&proc_name| matched.iter().any(|(_, exe)| exe.eq_ignore_ascii_case(proc_name)))
        .map(|name| match *name {
            "WINWORD.EXE" => "Microsoft Word".to_owned(),
            "EXCEL.EXE" => "Microsoft Excel".to_owned(),
            "POWERPNT.EXE" => "Microsoft PowerPoint".to_owned(),
            "OUTLOOK.EXE" => "Microsoft Outlook".to_owned(),
            other => other.to_owned(),
        })
        .collect();
    (is_running, office_apps)
}

fn terminate_pids(pids: &[u32]) {
    for &pid in pids {
        // SAFETY: standard Win32 process open, terminate, wait, and close.
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
            if handle.is_null() {
                continue;
            }
            let _ = TerminateProcess(handle, 0);
            let _ = WaitForSingleObject(handle, 3_000);
            CloseHandle(handle);
        }
    }
}

/// Returns `true` when Windows Task Manager's `StartupApproved\Run\OneDrive` entry
/// explicitly marks OneDrive disabled (first byte odd, e.g. `0x03`).
fn is_startup_approved_disabled() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(STARTUP_APPROVED_RUN_KEY, KEY_READ)
        .and_then(|key| key.get_raw_value(RUN_NAME))
        .ok()
        .and_then(|v| v.bytes.first().copied())
        .is_some_and(|first| first & 1 == 1)
}

fn run_command() -> Option<String> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_READ)
        .and_then(|key| key.get_value::<String, _>(RUN_NAME))
        .ok()
}

fn has_active_run_autostart() -> bool {
    run_command().is_some() && !is_startup_approved_disabled()
}

/// Decodes `schtasks /XML` output which Windows often emits as UTF-16LE.
fn decode_xml(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) && bytes.len() >= 2 {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) && bytes.len() >= 2 {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_be_bytes(pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    // Heuristic for BOM-less UTF-16LE XML (`<?xml` -> `3c 00 3f 00 ...`).
    if bytes.len() >= 4 && bytes[0] != 0 && bytes[1] == 0 && bytes[3] == 0 {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Extracts the first CSV column (task name) from a `schtasks /Query /FO CSV /NH` line.
fn parse_csv_first_field(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('"') {
        return None;
    }
    let mut out = String::new();
    let mut chars = trimmed[1..].chars().peekable();
    while let Some(c) = chars.next() {
        if c == '"' {
            if chars.peek() == Some(&'"') {
                chars.next();
                out.push('"');
            } else {
                return Some(out);
            }
        } else {
            out.push(c);
        }
    }
    None
}

/// User-level OneDrive scheduled tasks (Startup, Standalone Update, Reporting).
fn onedrive_task_names() -> Vec<String> {
    let Ok(output) = std::process::Command::new("schtasks.exe")
        .args(["/Query", "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut names = Vec::new();
    for line in text.lines() {
        let Some(name) = parse_csv_first_field(line) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if (lower.starts_with(r"\onedrive ") || lower.starts_with("onedrive ")) && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// Locale-independent check via Task Scheduler XML: `<Enabled>false</Enabled>` means disabled.
fn task_enabled(name: &str) -> bool {
    let Ok(output) = std::process::Command::new("schtasks.exe")
        .args(["/Query", "/TN", name, "/XML"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let xml = decode_xml(&output.stdout).to_ascii_lowercase();
    !xml.contains("<enabled>false</enabled>")
}

fn enabled_startup_tasks() -> Vec<String> {
    onedrive_task_names()
        .into_iter()
        .filter(|name| name.to_ascii_lowercase().contains("startup") && task_enabled(name))
        .collect()
}

fn has_enabled_startup_task() -> bool {
    !enabled_startup_tasks().is_empty()
}

fn disable_onedrive_tasks() -> Vec<String> {
    let mut disabled = Vec::new();
    for name in onedrive_task_names() {
        if !task_enabled(&name) {
            continue;
        }
        let ok = std::process::Command::new("schtasks.exe")
            .args(["/Change", "/TN", &name, "/DISABLE"])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            disabled.push(name);
        }
    }
    disabled
}

/// Prompts Windows UAC (`runas`) to disable administrator-owned OneDrive scheduled tasks
/// (such as `\OneDrive Per-Machine Startup Task` or elevated-installer startup tasks)
/// that reject non-elevated `schtasks /Change /DISABLE`.
fn disable_tasks_elevated(tasks: &[String]) -> Vec<String> {
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let mut disabled = Vec::new();
    let verb = wide_str("runas");
    let file = wide_str("schtasks.exe");
    for name in tasks {
        // Guard against unexpected quotes or control chars in task names before building args.
        if name.is_empty() || name.contains('"') || name.chars().any(char::is_control) {
            continue;
        }
        let params = wide_str(&format!("/Change /TN \"{name}\" /DISABLE"));
        // SAFETY: `SHELLEXECUTEINFOW` is a plain C POD struct where all-zeros is a valid initial state.
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = SW_HIDE;
        // SAFETY: All pointers in `info` reference NUL-terminated UTF-16 buffers that outlive
        // the `ShellExecuteExW` call; returned `hProcess` is waited on and closed below.
        let launched = unsafe { ShellExecuteExW(&mut info) != 0 };
        if launched && !info.hProcess.is_null() {
            // SAFETY: Valid process handle returned by `ShellExecuteExW` with `SEE_MASK_NOCLOSEPROCESS`.
            unsafe {
                let _ = WaitForSingleObject(info.hProcess, 15_000);
                CloseHandle(info.hProcess);
            }
        }
        if !task_enabled(name) {
            disabled.push(name.clone());
        } else if !launched {
            // User cancelled UAC or elevation is unavailable — stop prompting for additional tasks.
            break;
        }
    }
    disabled
}

fn enable_tasks(tasks: &[String]) {
    for name in tasks {
        let _ = std::process::Command::new("schtasks.exe")
            .args(["/Change", "/TN", name, "/ENABLE"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
    }
}

/// `%USERPROFILE%\Desktop` as a real path.
fn expand(path: &str) -> PathBuf {
    let mut text = path.to_owned();
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let profile = profile.to_string_lossy();
        for form in ["%USERPROFILE%", "%userprofile%", "%UserProfile%"] {
            text = text.replace(form, &profile);
        }
    }
    PathBuf::from(text)
}

fn same_path(a: &Path, b: &Path) -> bool {
    path_components_lower(a) == path_components_lower(b)
}

/// If `path` is strictly inside `folder` (case-insensitive), returns its relative path
/// preserving the original casing of the trailing components.
fn relative_inside(path: &Path, folder: &Path) -> Option<PathBuf> {
    let p_lower = path_components_lower(path);
    let f_lower = path_components_lower(folder);
    if f_lower.is_empty() || p_lower.len() <= f_lower.len() || p_lower[..f_lower.len()] != f_lower[..] {
        return None;
    }
    let mut rel = PathBuf::new();
    for comp in path.components().skip(f_lower.len()) {
        rel.push(comp.as_os_str());
    }
    (!rel.as_os_str().is_empty()).then_some(rel)
}

/// RAII guard for a `PWSTR` buffer allocated by COM (`CoTaskMemAlloc`) and freed via `CoTaskMemFree`.
struct CoTaskMemGuard(*mut u16);

impl Drop for CoTaskMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: `self.0` is a non-null COM-allocated buffer owned exclusively by this guard.
            unsafe { CoTaskMemFree(self.0.cast()) };
        }
    }
}

fn known_folder_path_api(guid: &GUID) -> Option<PathBuf> {
    let _apartment = profile::Apartment::enter().ok()?;
    let mut raw: *mut u16 = std::ptr::null_mut();
    // SAFETY: `guid` is a valid reference and `raw` is a writable out-pointer; any non-null
    // buffer written by `SHGetKnownFolderPath` is immediately wrapped in `CoTaskMemGuard`.
    let hr = unsafe { SHGetKnownFolderPath(guid, KF_FLAG_DONT_VERIFY as u32, std::ptr::null_mut(), &mut raw) };
    let _guard = CoTaskMemGuard(raw);
    if hr < 0 || raw.is_null() {
        return None;
    }
    // SAFETY: `SHGetKnownFolderPath` succeeded and returned a valid NUL-terminated UTF-16
    // string that stays live until `_guard` drops at the end of this function.
    let path = unsafe {
        let mut len = 0usize;
        while *raw.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(raw, len);
        let os = OsString::from_wide(slice);
        PathBuf::from(os)
    };
    Some(path)
}

fn current_known_folder_path(kf: &KnownFolderDef, shell: Option<&RegKey>) -> Option<PathBuf> {
    if let Some(path) = known_folder_path_api(&kf.guid) {
        return Some(path);
    }
    let shell = shell?;
    for key in kf.shell_keys {
        if let Ok(raw) = shell.get_value::<String, _>(key) {
            if !raw.trim().is_empty() {
                return Some(expand(&raw));
            }
        }
    }
    None
}

fn set_known_folder_path(guid: &GUID, target: &Path) -> Result<(), String> {
    let target_w = wide(target);
    // SAFETY: valid GUID and NUL-terminated UTF-16 path live through the synchronous call.
    let hr = unsafe { SHSetKnownFolderPath(guid, 0, std::ptr::null_mut(), target_w.as_ptr()) };
    if hr < 0 {
        return Err(format!("SHSetKnownFolderPath failed (0x{:08X})", hr as u32));
    }
    Ok(())
}

fn notify_folder_changed(old_path: &Path, new_path: &Path) {
    let old_w = wide(old_path);
    let new_w = wide(new_path);
    // SAFETY: NUL-terminated UTF-16 buffers live across the synchronous `SHChangeNotify` calls.
    unsafe {
        SHChangeNotify(
            SHCNE_UPDATEDIR as i32,
            SHCNF_PATHW,
            old_w.as_ptr().cast(),
            std::ptr::null(),
        );
        SHChangeNotify(
            SHCNE_UPDATEDIR as i32,
            SHCNF_PATHW,
            new_w.as_ptr().cast(),
            std::ptr::null(),
        );
    }
}

fn notify_shell_refresh() {
    let param = wide_str("Shell");
    // SAFETY: standard broadcast notifications so Explorer refreshes Desktop and Known Folders.
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST,
            std::ptr::null(),
            std::ptr::null(),
        );
        let mut _result = 0usize;
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            param.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            1_000,
            &mut _result,
        );
    }
}

fn known_folder_by_id(id: &str) -> Option<&'static KnownFolderDef> {
    KNOWN_FOLDERS.iter().find(|kf| kf.id.eq_ignore_ascii_case(id))
}

struct RawOneDriveAccount {
    key_name: String,
    is_business: bool,
    email: Option<String>,
    cid: Option<String>,
    tenant_id: Option<String>,
    web_url: Option<String>,
    display_name: Option<String>,
    folder: PathBuf,
}

/// Reads configured OneDrive accounts with full metadata for matching and pre-flight audit.
fn onedrive_accounts_raw() -> Vec<RawOneDriveAccount> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(accounts) = hkcu.open_subkey_with_flags(format!(r"{ONEDRIVE_KEY}\Accounts"), KEY_READ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for name in accounts.enum_keys().flatten() {
        let Ok(account) = accounts.open_subkey_with_flags(&name, KEY_READ) else {
            continue;
        };
        let get_str = |field: &str| {
            account
                .get_value::<String, _>(field)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        let is_business = account.get_value::<u32, _>("Business").is_ok_and(|v| v != 0)
            || name.to_ascii_lowercase().starts_with("business");
        let email = get_str("UserEmail");
        let cid = get_str("Cid");
        let tenant_id = get_str("TenantId");
        let web_url = get_str("ServiceEndpointUri");
        let display_name = get_str("DisplayName");
        if let Some(folder_str) = get_str("UserFolder") {
            let folder = PathBuf::from(folder_str);
            if folder.is_dir()
                && !out
                    .iter()
                    .any(|existing: &RawOneDriveAccount| same_path(&existing.folder, &folder))
            {
                out.push(RawOneDriveAccount {
                    key_name: name,
                    is_business,
                    email,
                    cid,
                    tenant_id,
                    web_url,
                    display_name,
                    folder,
                });
            }
        }
    }
    out
}

struct SyncEngineMount {
    mount_point: PathBuf,
    url_namespace: Option<String>,
    library_type: Option<String>,
    site_id: Option<String>,
    web_id: Option<String>,
    list_id: Option<String>,
}

struct DiscoveredSharePointLib {
    folder: PathBuf,
    email: Option<String>,
    account_key_name: Option<String>,
    web_url: Option<String>,
    site_id: Option<String>,
    web_id: Option<String>,
    list_id: Option<String>,
    site_title: Option<String>,
    library_title: Option<String>,
}

/// Returns `%LOCALAPPDATA%\Microsoft\OneDrive\settings\<key_name>\SyncEngineDatabase.db`
/// when present on disk (opened strictly read-only during migration).
fn sync_engine_db_path(account_key_name: &str) -> Option<PathBuf> {
    let local_app_data = dirs::data_local_dir()?;
    let db = local_app_data
        .join("Microsoft")
        .join("OneDrive")
        .join("settings")
        .join(account_key_name)
        .join("SyncEngineDatabase.db");
    db.is_file().then_some(db)
}

/// Reads `HKCU\SOFTWARE\SyncEngines\Providers\OneDrive\*` to map mount paths to
/// `UrlNamespace`, `LibraryType`, and SharePoint GUIDs (`SiteId`, `WebId`, `ListId`).
fn sync_engine_mount_info() -> Vec<SyncEngineMount> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(od) = hkcu.open_subkey_with_flags(SYNC_ENGINES_ONEDRIVE_KEY, KEY_READ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for sub in od.enum_keys().flatten() {
        let Ok(k) = od.open_subkey_with_flags(&sub, KEY_READ) else {
            continue;
        };
        let Ok(mp) = k.get_value::<String, _>("MountPoint") else {
            continue;
        };
        let get_str = |field: &str| {
            k.get_value::<String, _>(field)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        let url_namespace = get_str("UrlNamespace").or_else(|| get_str("WebUrl"));
        let library_type = get_str("LibraryType");
        let site_id = get_str("SiteId").and_then(|s| crate::sharepoint_discovery::normalize_guid(&s));
        let web_id = get_str("WebId").and_then(|s| crate::sharepoint_discovery::normalize_guid(&s));
        let list_id = get_str("ListId").and_then(|s| crate::sharepoint_discovery::normalize_guid(&s));
        out.push(SyncEngineMount {
            mount_point: PathBuf::from(mp),
            url_namespace,
            library_type,
            site_id,
            web_id,
            list_id,
        });
    }
    out
}

/// Reads OneDrive `libraryScope` entries from `%LOCALAPPDATA%\Microsoft\OneDrive\settings\<key_name>\*.ini`.
fn read_business_library_scopes(account_key_name: &str) -> Vec<crate::sharepoint_discovery::LibraryScopeEntry> {
    let Some(local_app_data) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else {
        return Vec::new();
    };
    let settings_dir = local_app_data
        .join("Microsoft")
        .join("OneDrive")
        .join("settings")
        .join(account_key_name);
    let Ok(entries) = std::fs::read_dir(&settings_dir) else {
        return Vec::new();
    };
    let mut scopes = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("ini"))
        {
            if let Ok(bytes) = std::fs::read(&path) {
                let text = crate::sharepoint_discovery::decode_ini_bytes(&bytes);
                scopes.extend(crate::sharepoint_discovery::parse_library_scope_ini(&text));
            }
        }
    }
    scopes
}

/// Discovers synced SharePoint document libraries from `Accounts\Business*\ScopeIdToMountPointPathCache`,
/// `%LOCALAPPDATA%\Microsoft\OneDrive\settings\Business*\*.ini` (`libraryScope`), and
/// `SyncEngines\Providers\OneDrive\*` (`LibraryType == teamsite`).
fn discover_sharepoint_libraries(
    accounts: &[RawOneDriveAccount],
    sync_mounts: &[SyncEngineMount],
) -> Vec<DiscoveredSharePointLib> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut libs: Vec<DiscoveredSharePointLib> = Vec::new();
    let already_known = |p: &Path, libs: &[DiscoveredSharePointLib]| {
        accounts.iter().any(|a| same_path(&a.folder, p)) || libs.iter().any(|l| same_path(&l.folder, p))
    };

    for acc in accounts.iter().filter(|a| a.is_business) {
        let ini_scopes = read_business_library_scopes(&acc.key_name);
        let cache_path = format!(r"{ONEDRIVE_KEY}\Accounts\{}\ScopeIdToMountPointPathCache", acc.key_name);
        if let Ok(cache) = hkcu.open_subkey_with_flags(&cache_path, KEY_READ) {
            for (scope_key, val) in cache.enum_values().flatten() {
                let raw = val.to_string();
                let trimmed = raw.trim().trim_matches('"');
                if trimmed.is_empty() {
                    continue;
                }
                let p = PathBuf::from(trimmed);
                if p.is_dir() && !already_known(&p, &libs) {
                    let norm_scope = crate::sharepoint_discovery::normalize_guid(&scope_key);
                    let matched_ini = norm_scope.as_deref().and_then(|sid| {
                        ini_scopes
                            .iter()
                            .find(|e| !e.scope_id.is_empty() && e.scope_id.eq_ignore_ascii_case(sid))
                    });
                    libs.push(DiscoveredSharePointLib {
                        folder: p,
                        email: acc.email.clone(),
                        account_key_name: Some(acc.key_name.clone()),
                        web_url: matched_ini.and_then(|e| e.url_namespace.clone()),
                        site_id: matched_ini.and_then(|e| e.site_id.clone()),
                        web_id: matched_ini.and_then(|e| e.web_id.clone()),
                        list_id: matched_ini.and_then(|e| e.list_id.clone()),
                        site_title: matched_ini.and_then(|e| e.site_title.clone()),
                        library_title: matched_ini.and_then(|e| e.library_title.clone()),
                    });
                }
            }
        }
        // Fallback: `Accounts\Business*\Tenants\<TenantName>` lists synced SharePoint library
        // folders as value names even when `ScopeIdToMountPointPathCache` omits an entry.
        let tenants_path = format!(r"{ONEDRIVE_KEY}\Accounts\{}\Tenants", acc.key_name);
        if let Ok(tenants) = hkcu.open_subkey_with_flags(&tenants_path, KEY_READ) {
            for tenant_name in tenants.enum_keys().flatten() {
                let Ok(tenant_key) = tenants.open_subkey_with_flags(&tenant_name, KEY_READ) else {
                    continue;
                };
                for (val_name, _) in tenant_key.enum_values().flatten() {
                    let trimmed = val_name.trim().trim_matches('"');
                    if trimmed.is_empty() {
                        continue;
                    }
                    let p = PathBuf::from(trimmed);
                    if p.is_dir() && !already_known(&p, &libs) {
                        libs.push(DiscoveredSharePointLib {
                            folder: p,
                            email: acc.email.clone(),
                            account_key_name: Some(acc.key_name.clone()),
                            web_url: None,
                            site_id: None,
                            web_id: None,
                            list_id: None,
                            site_title: None,
                            library_title: None,
                        });
                    }
                }
            }
        }
    }

    for se in sync_mounts {
        if !se.mount_point.is_dir() {
            continue;
        }
        if let Some(existing) = libs.iter_mut().find(|l| same_path(&l.folder, &se.mount_point)) {
            if existing.web_url.is_none() {
                existing.web_url = se.url_namespace.clone();
            }
            if existing.site_id.is_none() {
                existing.site_id = se.site_id.clone();
            }
            if existing.web_id.is_none() {
                existing.web_id = se.web_id.clone();
            }
            if existing.list_id.is_none() {
                existing.list_id = se.list_id.clone();
            }
        } else if se
            .library_type
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("teamsite"))
            && !already_known(&se.mount_point, &libs)
        {
            let biz = accounts.iter().find(|a| a.is_business);
            let email = biz.and_then(|a| a.email.clone());
            let account_key_name = biz.map(|a| a.key_name.clone());
            libs.push(DiscoveredSharePointLib {
                folder: se.mount_point.clone(),
                email,
                account_key_name,
                web_url: se.url_namespace.clone(),
                site_id: se.site_id.clone(),
                web_id: se.web_id.clone(),
                list_id: se.list_id.clone(),
                site_title: None,
                library_title: None,
            });
        }
    }
    libs
}

fn detect_gpo_policies() -> Vec<String> {
    let mut policies = Vec::new();
    let Ok(policy) = RegKey::predef(HKEY_LOCAL_MACHINE).open_subkey_with_flags(POLICY_KEY, KEY_READ) else {
        return policies;
    };
    for (name, label) in [
        ("SilentAccountConfig", "SilentAccountConfig (auto sign-in)"),
        ("KFMSilentOptIn", "KFMSilentOptIn (forced Known Folder Move)"),
        ("DisablePersonalSync", "DisablePersonalSync"),
    ] {
        let enabled = policy.get_value::<u32, _>(name).is_ok_and(|v| v != 0)
            || policy.get_value::<String, _>(name).is_ok_and(|s| !s.trim().is_empty());
        if enabled {
            policies.push(label.to_owned());
        }
    }
    policies
}

#[allow(clippy::too_many_arguments)]
fn build_detected_drive(
    kind: DetectedDriveKind,
    label: String,
    email: Option<String>,
    tenant_id: Option<String>,
    cid: Option<String>,
    web_url: Option<String>,
    folder: PathBuf,
    open_office_apps: &[String],
    gpo_policies: &[String],
    sync_roots: &[bd_cloudfiles::takeover::SyncRootRecord],
    run_audit: bool,
) -> DetectedDrive {
    let audit = if run_audit {
        bd_cloudfiles::takeover::audit_folder_with_sync_roots(&folder, sync_roots)
    } else {
        bd_cloudfiles::takeover::FolderAudit {
            root: folder.clone(),
            sync_root: sync_roots
                .iter()
                .find(|r| bd_cloudfiles::takeover::same_path_ci(&r.path, &folder))
                .cloned(),
            ..bd_cloudfiles::takeover::FolderAudit::default()
        }
    };
    let mut warnings = Vec::new();
    if audit.personal_vault_present {
        warnings.push(rust_i18n::t!("wizard.warn_personal_vault").into_owned());
    }
    if !audit.office_lock_files.is_empty() {
        warnings.push(rust_i18n::t!("wizard.warn_office_locks", count = audit.office_lock_files.len()).into_owned());
    } else if !open_office_apps.is_empty() {
        warnings.push(rust_i18n::t!("wizard.warn_office_running", apps = open_office_apps.join(", ")).into_owned());
    }
    if !audit.partial_modified_files.is_empty() {
        warnings.push(
            rust_i18n::t!(
                "wizard.warn_partial_modified",
                count = audit.partial_modified_files.len()
            )
            .into_owned(),
        );
    }
    if !gpo_policies.is_empty() {
        warnings.push(rust_i18n::t!("wizard.warn_gpo", policies = gpo_policies.join(", ")).into_owned());
    }
    let sync_root_id = audit.sync_root.as_ref().map(|r| r.id.clone());
    let owned_by_onedrive = audit.sync_root.as_ref().is_some_and(|r| r.is_onedrive());
    let can_take_over_in_place = owned_by_onedrive && !audit.has_hard_blockers();
    DetectedDrive {
        kind: Some(kind),
        label,
        email,
        tenant_id,
        cid,
        drive_id: None,
        web_url,
        site_id: None,
        web_id: None,
        list_id: None,
        site_title: None,
        library_title: None,
        folder,
        sync_root_id,
        hydrated_files: audit.hydrated_files,
        hydrated_bytes: audit.hydrated_bytes,
        dehydrated_files: audit.dehydrated_files,
        pinned_count: audit.pinned_relative_paths.len(),
        modified_local_count: audit.modified_placeholders + audit.plain_local_files,
        personal_vault: audit.personal_vault_present,
        office_locks: audit.office_lock_files.len(),
        can_take_over_in_place,
        audit_pending: !run_audit,
        warnings,
        ..DetectedDrive::default()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WinDiscoveryScope {
    StatusOnly,
    QuickInventory,
    WithDriveAudit,
}

pub fn find() -> Option<OneDriveFound> {
    find_with_scope(WinDiscoveryScope::WithDriveAudit)
}

pub fn find_quick() -> Option<OneDriveFound> {
    find_with_scope(WinDiscoveryScope::QuickInventory)
}

pub fn find_status() -> Option<OneDriveFound> {
    find_with_scope(WinDiscoveryScope::StatusOnly)
}

fn pending_profile_folder(
    id: &str,
    current: PathBuf,
    roots: &[(Option<String>, PathBuf)],
    sync_roots: &[bd_cloudfiles::takeover::SyncRootRecord],
) -> Option<ProfileFolder> {
    let ((email, root), relative) = roots
        .iter()
        .filter_map(|entry| relative_inside(&current, &entry.1).map(|relative| (entry, relative)))
        .min_by_key(|(_, relative)| relative.components().count())?;
    // OneDrive retains UserFolder for rollback. The shell path itself stays unchanged
    // during takeover, so only a single exact BetterDrive registration settles ownership.
    let mut registrations = sync_roots.iter().filter(|r| same_path(&r.path, root));
    if registrations.next().is_some_and(|r| r.is_betterdrive()) && registrations.next().is_none() {
        return None;
    }
    Some(ProfileFolder {
        id: id.to_owned(),
        relative,
        current,
        account: email.clone(),
    })
}

fn find_with_scope(scope: WinDiscoveryScope) -> Option<OneDriveFound> {
    exe()?;
    let include_drives = matches!(
        scope,
        WinDiscoveryScope::QuickInventory | WinDiscoveryScope::WithDriveAudit
    );
    let with_audit = scope == WinDiscoveryScope::WithDriveAudit;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let accounts_raw = onedrive_accounts_raw();
    let sync_mounts = sync_engine_mount_info();
    let (is_running, open_office_apps) = detect_running_processes(include_drives);
    let gpo_policies = if include_drives {
        detect_gpo_policies()
    } else {
        Vec::new()
    };
    // Status also needs live ownership for Known Folders. Listing registrations
    // reads metadata only and never walks or hydrates the contents of a drive.
    let _apartment = profile::Apartment::enter().ok();
    let sync_roots = bd_cloudfiles::takeover::list_sync_roots().unwrap_or_else(|error| {
        tracing::warn!(target: "bd::migration", %error, "could not verify Known Folder sync providers");
        Vec::new()
    });
    let mut found = OneDriveFound {
        running: is_running,
        autostart: has_active_run_autostart() || has_enabled_startup_task(),
        open_office_apps: open_office_apps.clone(),
        gpo_policies: gpo_policies.clone(),
        ..OneDriveFound::default()
    };
    let mut roots: Vec<(Option<String>, PathBuf)> = Vec::new();
    for acc in &accounts_raw {
        if let Some(email) = &acc.email {
            if !found.accounts.iter().any(|e| e.eq_ignore_ascii_case(email)) {
                found.accounts.push(email.clone());
            }
        }
        if !found.folders.iter().any(|f| same_path(f, &acc.folder)) {
            found.folders.push(acc.folder.clone());
        }
        roots.push((acc.email.clone(), acc.folder.clone()));
        if include_drives {
            let se_url = sync_mounts
                .iter()
                .find(|se| same_path(&se.mount_point, &acc.folder))
                .and_then(|se| se.url_namespace.clone());
            let label = acc
                .folder
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .or_else(|| acc.display_name.clone())
                .unwrap_or_else(|| acc.key_name.clone());
            let mut drive = build_detected_drive(
                if acc.is_business {
                    DetectedDriveKind::Business
                } else {
                    DetectedDriveKind::Personal
                },
                label,
                acc.email.clone(),
                acc.tenant_id.clone(),
                acc.cid.clone(),
                se_url.or_else(|| acc.web_url.clone()),
                acc.folder.clone(),
                &open_office_apps,
                &gpo_policies,
                &sync_roots,
                with_audit,
            );
            drive.onedrive_db = sync_engine_db_path(&acc.key_name);
            found.drives.push(drive);
        }
    }
    for lib in discover_sharepoint_libraries(&accounts_raw, &sync_mounts) {
        if !found.folders.iter().any(|f| same_path(f, &lib.folder)) {
            found.folders.push(lib.folder.clone());
        }
        if include_drives {
            let label = lib
                .folder
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "SharePoint".to_owned());
            let (parsed_site, parsed_lib) = crate::sharepoint_discovery::parse_site_and_library_title(&label);
            let mut drive = build_detected_drive(
                DetectedDriveKind::SharePointLibrary,
                label,
                lib.email,
                None,
                None,
                lib.web_url,
                lib.folder,
                &open_office_apps,
                &gpo_policies,
                &sync_roots,
                with_audit,
            );
            drive.site_id = lib.site_id;
            drive.web_id = lib.web_id;
            drive.list_id = lib.list_id;
            drive.site_title = lib.site_title.or(Some(parsed_site));
            drive.library_title = lib.library_title.or(parsed_lib);
            drive.onedrive_db = lib.account_key_name.as_deref().and_then(sync_engine_db_path);
            found.drives.push(drive);
        }
    }
    let shell = hkcu.open_subkey_with_flags(SHELL_FOLDERS_KEY, KEY_READ).ok();
    for kf in KNOWN_FOLDERS {
        let Some(current) = current_known_folder_path(kf, shell.as_ref()) else {
            continue;
        };
        if let Some(folder) = pending_profile_folder(kf.id, current, &roots, &sync_roots) {
            found.redirected.push(folder.id.clone());
            found.redirected_folders.push(folder);
        }
    }
    // 1. Read user-level OneDrive `.ini` settings (strictly read-only) for bandwidth
    //    preferences and per-account selective sync folder exclusions.
    let (ini_limits, selective_sync_exclusions) = dirs::data_local_dir()
        .map(|d| d.join(r"Microsoft\OneDrive\settings"))
        .map(|settings_dir| scan_onedrive_settings_dir(&settings_dir, &accounts_raw))
        .unwrap_or_default();
    found.selective_sync_exclusions = selective_sync_exclusions;

    // 2. Read user bandwidth limits from HKCU\Software\Microsoft\OneDrive before Group Policy.
    let hkcu_user = hkcu
        .open_subkey_with_flags(ONEDRIVE_KEY, KEY_READ)
        .map(|key| read_bandwidth_limits_from_key(&key))
        .unwrap_or_default();

    // 3. Read Group Policy settings (HKCU then HKLM so HKLM overrides HKCU, and both
    //    override HKCU user settings when present and nonzero).
    let mut policy_limits = [BandwidthLimits::default(); 2];
    for (idx, root) in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE].into_iter().enumerate() {
        let Ok(policy) = RegKey::predef(root).open_subkey_with_flags(POLICY_KEY, KEY_READ) else {
            continue;
        };
        policy_limits[idx] = read_bandwidth_limits_from_key(&policy);
        if let Ok(list) = policy.open_subkey_with_flags("EnableODIgnoreListFromGPO", KEY_READ) {
            for (_, value) in list.enum_values().flatten() {
                let pattern = value.to_string().trim_matches('"').to_owned();
                if !pattern.is_empty() && !found.exclude.contains(&pattern) {
                    found.exclude.push(pattern);
                }
            }
        }
    }

    let limits = merge_bandwidth_limits(ini_limits, hkcu_user, policy_limits[0], policy_limits[1]);
    found.download_limit_kbps = limits.download_kbps;
    found.upload_limit_kbps = limits.upload_kbps;
    Some(found)
}

const MAX_INI_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct BandwidthLimits {
    download_kbps: u64,
    upload_kbps: u64,
}

fn read_bandwidth_limits_from_key(key: &RegKey) -> BandwidthLimits {
    let download_kbps = key
        .get_value::<u32, _>("DownloadBandwidthLimit")
        .ok()
        .filter(|&v| v > 0)
        .map(u64::from)
        .unwrap_or(0);
    let upload_kbps = key
        .get_value::<u32, _>("UploadBandwidthLimit")
        .ok()
        .filter(|&v| v > 0)
        .map(u64::from)
        .unwrap_or(0);
    BandwidthLimits {
        download_kbps,
        upload_kbps,
    }
}

/// Combines bandwidth limits in ascending precedence order:
/// `.ini` user < `HKCU` user registry < `HKCU` Group Policy < `HKLM` Group Policy.
/// Zero values mean unset/unlimited and do not override a nonzero lower-precedence value.
fn merge_bandwidth_limits(
    ini_user: BandwidthLimits,
    hkcu_user: BandwidthLimits,
    hkcu_policy: BandwidthLimits,
    hklm_policy: BandwidthLimits,
) -> BandwidthLimits {
    let mut out = BandwidthLimits::default();
    for layer in [ini_user, hkcu_user, hkcu_policy, hklm_policy] {
        if layer.download_kbps > 0 {
            out.download_kbps = layer.download_kbps;
        }
        if layer.upload_kbps > 0 {
            out.upload_kbps = layer.upload_kbps;
        }
    }
    out
}

/// Decodes OneDrive `.ini` bytes which may be UTF-16LE (with or without BOM),
/// UTF-16BE (with BOM), or UTF-8 (with or without BOM). Never fails.
fn decode_ini_bytes(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_be_bytes(pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    // Heuristic for BOM-less UTF-16LE ASCII/Latin text: most pairs in the prefix
    // have a nonzero low byte and a zero high byte.
    let sample_pairs = bytes.as_chunks::<2>().0.iter().take(32);
    let mut total = 0usize;
    let mut utf16le_like = 0usize;
    for &pair in sample_pairs {
        total += 1;
        if pair[0] != 0 && pair[1] == 0 {
            utf16le_like += 1;
        }
    }
    if total >= 2 && utf16le_like * 2 >= total {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct ParsedOneDriveIni {
    limits: BandwidthLimits,
    email: Option<String>,
    /// `(item_id, relative_path)` pairs for unselected (selective-sync excluded) folders.
    exclusions: Vec<(Option<String>, Option<String>)>,
}

fn normalize_relative_folder(raw: &str) -> Option<String> {
    let cleaned = raw
        .trim()
        .trim_matches('"')
        .replace('\\', "/")
        .trim_matches('/')
        .trim()
        .to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn looks_like_onedrive_item_id(token: &str) -> bool {
    let t = token.trim();
    if t.is_empty() || t.contains(['/', '\\', ' ', '\t', '"']) {
        return false;
    }
    // Personal OneDrive IDs have `<cid>!<num>` or `!<num>` format.
    if let Some((_, suffix)) = t.split_once('!') {
        return !suffix.is_empty()
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '!' | '-' | '_'));
    }
    // Business / Graph item IDs are long opaque ASCII alphanumeric strings (typically >= 20 chars).
    t.len() >= 20
        && t.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        && t.chars().any(|c| c.is_ascii_digit())
}

fn parse_selective_sync_entry(raw: &str) -> Option<(Option<String>, Option<String>)> {
    let entry = raw.trim();
    if entry.is_empty() {
        return None;
    }
    if let (Some(first), Some(last)) = (entry.find('"'), entry.rfind('"')) {
        if first < last {
            let path = normalize_relative_folder(&entry[first + 1..last]);
            let prefix = entry[..first].trim();
            let item_id = prefix
                .split_whitespace()
                .rev()
                .find(|tok| looks_like_onedrive_item_id(tok))
                .map(str::to_owned);
            return (item_id.is_some() || path.is_some()).then_some((item_id, path));
        }
        // Unclosed quote: recover as path if non-empty.
        let path = normalize_relative_folder(entry);
        return path.map(|p| (None, Some(p)));
    }
    if entry.contains(['/', '\\']) {
        let path = normalize_relative_folder(entry);
        return path.map(|p| (None, Some(p)));
    }
    let tokens: Vec<&str> = entry.split_whitespace().collect();
    match tokens.as_slice() {
        [] => None,
        [single] => {
            if looks_like_onedrive_item_id(single) {
                Some((Some((*single).to_owned()), None))
            } else {
                normalize_relative_folder(single).map(|p| (None, Some(p)))
            }
        }
        _ => {
            // Structured unquoted form like `<index> <item_id>` vs plain folder name with spaces.
            if let Some(id) = tokens.iter().rev().find(|tok| looks_like_onedrive_item_id(tok)) {
                Some((Some((*id).to_owned()), None))
            } else {
                normalize_relative_folder(entry).map(|p| (None, Some(p)))
            }
        }
    }
}

fn parse_onedrive_ini(text: &str) -> ParsedOneDriveIni {
    let mut parsed = ParsedOneDriveIni::default();
    for line in text.lines() {
        let trimmed = line.trim().trim_start_matches('\u{FEFF}');
        if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('#') || trimmed.starts_with('[') {
            continue;
        }
        let Some((raw_key, raw_val)) = trimmed.split_once('=') else {
            continue;
        };
        let key = raw_key.trim().to_ascii_lowercase();
        let val = raw_val.trim();
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "downloadbandwidthlimit" | "bandwidthlimitdownload" | "downloadratelimit" => {
                if let Ok(limit) = val.trim_matches('"').trim().parse::<u64>() {
                    if limit > 0 {
                        parsed.limits.download_kbps = limit;
                    }
                }
            }
            "uploadbandwidthlimit" | "bandwidthlimitupload" | "uploadratelimit" => {
                if let Ok(limit) = val.trim_matches('"').trim().parse::<u64>() {
                    if limit > 0 {
                        parsed.limits.upload_kbps = limit;
                    }
                }
            }
            "useremail" | "email" => {
                let email = val.trim_matches('"').trim();
                if !email.is_empty() && email.contains('@') && parsed.email.is_none() {
                    parsed.email = Some(email.to_owned());
                }
            }
            "unselectedfolder" | "excludedfolder" => {
                if let Some(item) = parse_selective_sync_entry(val) {
                    parsed.exclusions.push(item);
                }
            }
            "unselectedfolders" | "excludedfolders" | "selectivesyncexclude" => {
                for part in val.split([';', ',']) {
                    if let Some(item) = parse_selective_sync_entry(part) {
                        parsed.exclusions.push(item);
                    }
                }
            }
            _ => {}
        }
    }
    parsed
}

fn read_ini_file_readonly(path: &Path) -> Option<ParsedOneDriveIni> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_INI_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    Some(parse_onedrive_ini(&decode_ini_bytes(&bytes)))
}

fn same_exclusion(a: &SelectiveSyncExclusion, b: &SelectiveSyncExclusion) -> bool {
    let opt_eq_ci = |x: Option<&str>, y: Option<&str>| match (x, y) {
        (Some(l), Some(r)) => l.eq_ignore_ascii_case(r),
        (None, None) => true,
        _ => false,
    };
    a.account_kind == b.account_kind
        && opt_eq_ci(a.account_email.as_deref(), b.account_email.as_deref())
        && a.item_id == b.item_id
        && opt_eq_ci(a.relative_path.as_deref(), b.relative_path.as_deref())
}

/// Strictly read-only scan of `%LOCALAPPDATA%\Microsoft\OneDrive\settings\` for
/// `Personal` and `Business*` `.ini` files. Missing or malformed files are skipped.
fn scan_onedrive_settings_dir(
    settings_dir: &Path,
    accounts: &[RawOneDriveAccount],
) -> (BandwidthLimits, Vec<SelectiveSyncExclusion>) {
    let mut limits = BandwidthLimits::default();
    let mut exclusions: Vec<SelectiveSyncExclusion> = Vec::new();
    if !settings_dir.is_dir() {
        return (limits, exclusions);
    }

    // Optional top-level global.ini for user bandwidth limits.
    if let Some(global) = read_ini_file_readonly(&settings_dir.join("global.ini")) {
        if global.limits.download_kbps > 0 {
            limits.download_kbps = global.limits.download_kbps;
        }
        if global.limits.upload_kbps > 0 {
            limits.upload_kbps = global.limits.upload_kbps;
        }
    }

    let Ok(entries) = std::fs::read_dir(settings_dir) else {
        return (limits, exclusions);
    };
    let mut account_dirs: Vec<(String, PathBuf, DetectedDriveKind)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let lower = name.to_ascii_lowercase();
        let kind = if lower == "personal" {
            DetectedDriveKind::Personal
        } else if lower.starts_with("business") {
            DetectedDriveKind::Business
        } else {
            continue;
        };
        account_dirs.push((name, path, kind));
    }
    account_dirs.sort_by_key(|a| a.0.to_ascii_lowercase());

    for (dir_name, dir_path, kind) in account_dirs {
        let reg_email = accounts
            .iter()
            .find(|a| a.key_name.eq_ignore_ascii_case(&dir_name))
            .and_then(|a| a.email.clone());

        let Ok(files) = std::fs::read_dir(&dir_path) else {
            continue;
        };
        let mut ini_paths: Vec<PathBuf> = files
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("ini"))
            })
            .collect();
        ini_paths.sort();

        let mut dir_parsed = Vec::new();
        let mut ini_email: Option<String> = None;
        for ini_path in ini_paths {
            let Some(parsed) = read_ini_file_readonly(&ini_path) else {
                continue;
            };
            if parsed.limits.download_kbps > 0 {
                limits.download_kbps = parsed.limits.download_kbps;
            }
            if parsed.limits.upload_kbps > 0 {
                limits.upload_kbps = parsed.limits.upload_kbps;
            }
            if ini_email.is_none() {
                ini_email = parsed.email.clone();
            }
            dir_parsed.push(parsed);
        }

        let account_email = reg_email.or(ini_email);
        for parsed in dir_parsed {
            for (item_id, relative_path) in parsed.exclusions {
                let candidate = SelectiveSyncExclusion {
                    account_email: account_email.clone(),
                    account_kind: Some(kind),
                    item_id,
                    relative_path,
                };
                if !exclusions.iter().any(|existing| same_exclusion(existing, &candidate)) {
                    exclusions.push(candidate);
                }
            }
        }
    }

    (limits, exclusions)
}

pub fn stopped(data_dir: &Path) -> bool {
    bd_ffi::profiles::shared_dir(data_dir).join(UNDO_FILE).is_file()
}

/// Marks OneDrive disabled in Task Manager's `StartupApproved\Run` key so
/// Windows updates are less likely to silently revive it. Returns previous raw bytes if any.
fn disable_startup_approved() -> Option<Vec<u8>> {
    use std::borrow::Cow;
    use winreg::enums::RegType;
    use winreg::RegValue;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let (key, _) = hkcu.create_subkey(STARTUP_APPROVED_RUN_KEY).ok()?;
    let prev = key.get_raw_value(RUN_NAME).ok().map(|v| v.bytes.into_owned());
    let disabled = RegValue {
        vtype: RegType::REG_BINARY,
        bytes: Cow::Borrowed(&[0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
    };
    let _ = key.set_raw_value(RUN_NAME, &disabled);
    prev
}

fn restore_startup_approved(previous: Option<&[u8]>) {
    use std::borrow::Cow;
    use winreg::enums::RegType;
    use winreg::RegValue;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(key) = hkcu.open_subkey_with_flags(STARTUP_APPROVED_RUN_KEY, KEY_SET_VALUE) else {
        return;
    };
    match previous {
        Some(bytes) if !bytes.is_empty() => {
            let val = RegValue {
                vtype: RegType::REG_BINARY,
                bytes: Cow::Borrowed(bytes),
            };
            let _ = key.set_raw_value(RUN_NAME, &val);
        }
        _ => {
            let enabled = RegValue {
                vtype: RegType::REG_BINARY,
                bytes: Cow::Borrowed(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]),
            };
            let _ = key.set_raw_value(RUN_NAME, &enabled);
        }
    }
}

/// Unpins OneDrive's and SharePoint's Explorer Navigation Pane CLSIDs
/// (`System.IsPinnedToNameSpaceTree = 0`) so Explorer stops showing dead duplicate
/// sidebar icons that COM-relaunch `OneDrive.exe`.
///
/// Caller notifies the shell AFTER OneDrive has exited so Explorer does not
/// immediately re-activate OneDrive's shell extension mid-shutdown.
fn unpin_onedrive_nav_clsids() -> Vec<String> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(ns) = hkcu.open_subkey_with_flags(DESKTOP_NAMESPACE_KEY, KEY_READ) else {
        return Vec::new();
    };
    let bd_roots: Vec<PathBuf> = bd_cloudfiles::takeover::list_sync_roots()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.is_betterdrive())
        .map(|r| r.path)
        .collect();
    // Collect OneDrive/SharePoint mountpoints & their tenant parent dirs (e.g. `C:\Users\Me\ACME`
    // for `C:\Users\Me\ACME\Site - Documents`) so organization SharePoint CLSIDs are also caught.
    let od_mount_paths: Vec<PathBuf> = sync_engine_mount_info()
        .into_iter()
        .flat_map(|m| {
            let parent = m.mount_point.parent().map(Path::to_path_buf);
            std::iter::once(m.mount_point).chain(parent)
        })
        .collect();
    let mut unpinned = Vec::new();
    for guid in ns.enum_keys().flatten() {
        let clsid_path = format!(r"Software\Classes\CLSID\{guid}");
        let Ok(clsid) = hkcu.open_subkey_with_flags(&clsid_path, KEY_READ | KEY_SET_VALUE) else {
            continue;
        };
        let default_name: String = clsid.get_value("").unwrap_or_default();
        let bag_path = clsid
            .open_subkey_with_flags(r"Instance\InitPropertyBag", KEY_READ)
            .and_then(|bag| bag.get_value::<String, _>("TargetFolderPath"))
            .unwrap_or_default();
        if default_name.to_ascii_lowercase().contains("betterdrive")
            || (!bag_path.is_empty() && bd_roots.iter().any(|r| same_path(r, Path::new(&bag_path))))
        {
            continue;
        }
        let icon_path = clsid
            .open_subkey_with_flags("DefaultIcon", KEY_READ)
            .and_then(|k| k.get_value::<String, _>(""))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let inproc_path = clsid
            .open_subkey_with_flags("InProcServer32", KEY_READ)
            .and_then(|k| k.get_value::<String, _>(""))
            .unwrap_or_default()
            .to_ascii_lowercase();
        let bag_matches_od = !bag_path.is_empty() && od_mount_paths.iter().any(|p| same_path(p, Path::new(&bag_path)));
        let is_onedrive_clsid = guid.eq_ignore_ascii_case("{018D5C66-4533-4307-9B53-224DE2ED1FE6}")
            || default_name.to_ascii_lowercase().contains("onedrive")
            || bag_path.to_ascii_lowercase().contains("onedrive")
            || icon_path.contains("onedrive")
            || inproc_path.contains("onedrive")
            || inproc_path.contains("filesyncshell")
            || bag_matches_od;
        if !is_onedrive_clsid {
            continue;
        }
        let pinned = clsid.get_value::<u32, _>("System.IsPinnedToNameSpaceTree").unwrap_or(1);
        if pinned != 0 && clsid.set_value("System.IsPinnedToNameSpaceTree", &0u32).is_ok() {
            unpinned.push(guid);
        }
    }
    unpinned
}

fn restore_nav_clsids(clsids: &[String]) {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut changed = false;
    for guid in clsids {
        let clsid_path = format!(r"Software\Classes\CLSID\{guid}");
        if let Ok(clsid) = hkcu.open_subkey_with_flags(&clsid_path, KEY_SET_VALUE) {
            if clsid.set_value("System.IsPinnedToNameSpaceTree", &1u32).is_ok() {
                changed = true;
            }
        }
    }
    if changed {
        notify_shell_refresh();
    }
}

/// Exports and removes `HKCU\SOFTWARE\SyncEngines\Providers\OneDrive\<subkey>` entries
/// pointing to `folder` so desktop Office does not COM-activate `FileCoAuth.exe` / `OneDrive.exe`.
pub fn detach_sync_engine_for_root(data_dir: &Path, folder: &Path) {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(od) = hkcu.open_subkey_with_flags(SYNC_ENGINES_ONEDRIVE_KEY, KEY_READ | KEY_WRITE) else {
        return;
    };
    let mut removed = Vec::new();
    for sub_name in od.enum_keys().flatten().collect::<Vec<_>>() {
        let Ok(sub) = od.open_subkey_with_flags(&sub_name, KEY_READ) else {
            continue;
        };
        let Ok(mp) = sub.get_value::<String, _>("MountPoint") else {
            continue;
        };
        if !same_path(Path::new(&mp), folder) {
            continue;
        }
        let values: Vec<SavedRegValue> = sub
            .enum_values()
            .flatten()
            .map(|(k, v)| SavedRegValue::Typed {
                name: k,
                vtype: v.vtype as u32,
                bytes: v.bytes.to_vec(),
            })
            .collect();
        drop(sub);
        if od.delete_subkey_all(&sub_name).is_ok() {
            removed.push(SavedRegSubkey { name: sub_name, values });
        }
    }
    if removed.is_empty() {
        return;
    }
    let undo_path = bd_ffi::profiles::shared_dir(data_dir).join(UNDO_FILE);
    if let Ok(bytes) = std::fs::read(&undo_path) {
        if let Ok(mut undo) = serde_json::from_slice::<Undo>(&bytes) {
            for entry in removed {
                if !undo.removed_sync_engine_keys.iter().any(|e| e.name == entry.name) {
                    undo.removed_sync_engine_keys.push(entry);
                }
            }
            if let Ok(text) = serde_json::to_vec_pretty(&undo) {
                let _ = std::fs::write(&undo_path, text);
            }
        }
    }
}

fn reg_type_from_u32(vtype: u32) -> winreg::enums::RegType {
    use winreg::enums::RegType;
    match vtype {
        0 => RegType::REG_NONE,
        1 => RegType::REG_SZ,
        2 => RegType::REG_EXPAND_SZ,
        3 => RegType::REG_BINARY,
        4 => RegType::REG_DWORD,
        5 => RegType::REG_DWORD_BIG_ENDIAN,
        6 => RegType::REG_LINK,
        7 => RegType::REG_MULTI_SZ,
        11 => RegType::REG_QWORD,
        _ => RegType::REG_BINARY,
    }
}

fn restore_sync_engine_keys(entries: &[SavedRegSubkey]) {
    if entries.is_empty() {
        return;
    }
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok((od, _)) = hkcu.create_subkey(SYNC_ENGINES_ONEDRIVE_KEY) else {
        return;
    };
    for entry in entries {
        if let Ok((sub, _)) = od.create_subkey(&entry.name) {
            for val in &entry.values {
                match val {
                    SavedRegValue::Typed { name, vtype, bytes } => {
                        let raw = winreg::RegValue {
                            vtype: reg_type_from_u32(*vtype),
                            bytes: std::borrow::Cow::Borrowed(bytes),
                        };
                        let _ = sub.set_raw_value(name, &raw);
                    }
                    SavedRegValue::LegacyString(k, v) => {
                        let _ = sub.set_value(k, v);
                    }
                }
            }
        }
    }
}

pub fn load_takeover_record(account_data_dir: &Path) -> Option<TakeoverRecord> {
    let bytes = std::fs::read(takeover_record_path(account_data_dir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn takeover_record_path(account_data_dir: &Path) -> PathBuf {
    account_data_dir.join(TAKEOVER_FILE)
}

pub fn takeover_active(account_data_dir: &Path) -> bool {
    takeover_record_path(account_data_dir).is_file()
}

pub fn save_takeover_record(account_data_dir: &Path, rec: &TakeoverRecord) -> Result<(), String> {
    let text = serde_json::to_vec_pretty(rec).map_err(|e| e.to_string())?;
    std::fs::write(takeover_record_path(account_data_dir), text).map_err(|e| e.to_string())
}

pub fn clear_takeover_record(account_data_dir: &Path) {
    let _ = std::fs::remove_file(takeover_record_path(account_data_dir));
}

/// Shared per-account takeover cleanup used by both the in-app "Revert to OneDrive"
/// action and the headless Windows uninstaller.
///
/// Records the reset requirement, removes OneDrive's folder identity sentinel
/// (`.849C9593-D756-4E56-8D6E-42412F2A707B`), scrubs any surviving BetterDrive
/// placeholders on `taken_folder`, clears queued post-takeover pins, resets the
/// account's folder location back to BetterDrive's default, and removes
/// `takeover-state.json`. Returns the reset default folder path when the user's
/// home directory is available.
pub fn cleanup_takeover_account(account_data_dir: &Path, taken_folder: &Path) -> Option<PathBuf> {
    let existing_sync_root_id = load_takeover_record(account_data_dir).and_then(|r| r.unregistered_sync_root_id);
    #[cfg(test)]
    neutralize_after_takeover_in(account_data_dir, taken_folder, existing_sync_root_id.as_deref(), None);
    #[cfg(not(test))]
    neutralize_after_takeover(account_data_dir, taken_folder, existing_sync_root_id.as_deref());

    let report = bd_cloudfiles::takeover::scrub_remaining_placeholders(taken_folder);
    if !report.locked_foreign_placeholders.is_empty() {
        eprintln!(
            "BetterDrive: {} placeholder(s) under {} were locked during rollback",
            report.locked_foreign_placeholders.len(),
            taken_folder.display()
        );
    }
    bd_mount::save_pending_pins(account_data_dir, &[]);
    let default_folder = dirs::home_dir().map(|home| bd_mount::reset_folder_location(account_data_dir, &home));
    clear_takeover_record(account_data_dir);
    default_folder
}

/// Headless Windows uninstall rollback (`BetterDrive.exe --restore-on-uninstall`).
///
/// Reverts any active in-place OneDrive takeovers across all accounts, restores
/// migrated Known Folders, restores OneDrive services if BetterDrive previously
/// stopped OneDrive, and refreshes Explorer if anything was restored.
///
/// Every phase is best-effort and logs errors without aborting so silent uninstalls
/// (`/VERYSILENT`) never hang or skip later rollback phases. When no takeover,
/// migration, or stopped-OneDrive JSON state files exist, this is a safe no-op.
pub fn restore_on_uninstall(shared_root: &Path) {
    if !matches!(bd_ffi::known_folders::Journal::open(shared_root), Ok(j) if j.records().is_empty()) {
        tracing::warn!("uninstall rollback blocked by outstanding Windows folder imports");
        return;
    }
    restore_on_uninstall_with(
        shared_root,
        bd_mount::unregister,
        |account_dir, taken_folder| {
            let _ = cleanup_takeover_account(account_dir, taken_folder);
        },
        restore_profile_folders,
        restore,
        crate::explorer_win::refresh,
    );
}

fn restore_on_uninstall_with(
    shared_root: &Path,
    mut unregister: impl FnMut(&Path) -> Result<(), String>,
    mut cleanup_takeover: impl FnMut(&Path, &Path),
    mut restore_folders: impl FnMut(&Path) -> Result<Vec<String>, String>,
    mut restore_onedrive: impl FnMut(&Path) -> Result<(), String>,
    mut refresh_explorer: impl FnMut(),
) -> bool {
    let mut restored_anything = false;

    for account_dir in bd_ffi::profiles::all(shared_root) {
        let Some(record) = load_takeover_record(&account_dir) else {
            continue;
        };
        if let Err(e) = unregister(&account_dir) {
            eprintln!(
                "BetterDrive: uninstall unregister failed for {}: {e}",
                account_dir.display()
            );
        }
        cleanup_takeover(&account_dir, &record.folder);
        restored_anything = true;
    }

    if crate::takeover_journal::has_active_takeover(shared_root) {
        restored_anything = true;
    }
    crate::takeover_journal::clear_journal(shared_root);

    if migrated_path(shared_root).is_file() {
        match restore_folders(shared_root) {
            Ok(restored) => {
                if !restored.is_empty() {
                    restored_anything = true;
                }
            }
            Err(e) => {
                eprintln!("BetterDrive: uninstall restore_profile_folders failed: {e}");
            }
        }
    }

    if stopped(shared_root) || crate::onedrive_reset::is_required(shared_root) {
        match restore_onedrive(shared_root) {
            Ok(()) => {
                restored_anything = true;
            }
            Err(e) => {
                eprintln!("BetterDrive: uninstall restore OneDrive failed: {e}");
            }
        }
    }

    if restored_anything {
        refresh_explorer();
    }

    restored_anything
}

fn onedrive_settings_root() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("Microsoft").join("OneDrive").join("settings"))
}

/// Resolves the OneDrive account key(s) (`Business1`, `Personal`, …) associated
/// with `folder` from its Windows Cloud Files `SyncRootId` and `HKCU\Software\Microsoft\OneDrive\Accounts`.
pub fn resolve_account_keys_for_folder(folder: &Path, sync_root_id: Option<&str>) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    let mut push_key = |candidate: String| {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && !keys.iter().any(|k| k.eq_ignore_ascii_case(trimmed)) {
            keys.push(trimmed.to_owned());
        }
    };
    if let Some(id) = sync_root_id {
        if let Some(parsed) = crate::onedrive_reset::parse_account_key_from_sync_root_id(id) {
            push_key(parsed);
        }
    }
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok(accounts) = hkcu.open_subkey_with_flags(format!(r"{ONEDRIVE_KEY}\Accounts"), KEY_READ) {
        for name in accounts.enum_keys().flatten() {
            let Ok(account) = accounts.open_subkey_with_flags(&name, KEY_READ) else {
                continue;
            };
            let matches_user_folder = account
                .get_value::<String, _>("UserFolder")
                .ok()
                .is_some_and(|uf| same_path(Path::new(uf.trim().trim_matches('"')), folder));
            let matches_scope_cache = account
                .open_subkey_with_flags("ScopeIdToMountPointPathCache", KEY_READ)
                .ok()
                .is_some_and(|cache| {
                    cache.enum_values().flatten().any(|(_, val)| {
                        let raw = val.to_string();
                        let trimmed = raw.trim().trim_matches('"');
                        !trimmed.is_empty() && same_path(Path::new(trimmed), folder)
                    })
                });
            let matches_tenants = account
                .open_subkey_with_flags("Tenants", KEY_READ)
                .ok()
                .is_some_and(|tenants| {
                    tenants.enum_keys().flatten().any(|tenant_name| {
                        tenants
                            .open_subkey_with_flags(&tenant_name, KEY_READ)
                            .ok()
                            .is_some_and(|tk| {
                                tk.enum_values().flatten().any(|(val_name, _)| {
                                    let trimmed = val_name.trim().trim_matches('"');
                                    !trimmed.is_empty() && same_path(Path::new(trimmed), folder)
                                })
                            })
                    })
                });
            if matches_user_folder || matches_scope_cache || matches_tenants {
                push_key(name);
            }
        }
    }
    keys
}

fn neutralize_after_takeover_in(
    data_dir: &Path,
    folder: &Path,
    sync_root_id: Option<&str>,
    settings_root: Option<&Path>,
) {
    let account_keys = resolve_account_keys_for_folder(folder, sync_root_id);
    if let Err(err) = crate::onedrive_reset::record_scrubbed_root(data_dir, folder, &account_keys) {
        tracing::warn!(
            target: "bd::onedrive_win",
            folder = %folder.display(),
            error = %err,
            "failed to record OneDrive reset requirement"
        );
    }
    match crate::onedrive_reset::remove_folder_sentinel(folder) {
        Ok(true) => tracing::info!(
            target: "bd::onedrive_win",
            folder = %folder.display(),
            "removed OneDrive folder sentinel after takeover"
        ),
        Ok(false) => {}
        Err(err) => tracing::warn!(
            target: "bd::onedrive_win",
            folder = %folder.display(),
            error = %err,
            "failed to remove OneDrive folder sentinel"
        ),
    }
    if let Some(settings_root) = settings_root {
        if !running() {
            match crate::onedrive_reset::neutralize_onedrive_settings_dir(settings_root, &account_keys) {
                Ok(report) => tracing::info!(
                    target: "bd::onedrive_win",
                    accounts = ?report.target_accounts,
                    removed_files = report.removed_files,
                    "neutralized stale OneDrive sync databases after takeover"
                ),
                Err(err) => tracing::warn!(
                    target: "bd::onedrive_win",
                    error = %err,
                    "deferred OneDrive sync-database neutralization until restore"
                ),
            }
        }
    }
}

/// Records the reset requirement for `folder`, removes its `.849C9593-...`
/// folder identity sentinel, and deletes OneDrive's stale sync-state databases
/// immediately if OneDrive is stopped (defense against out-of-band OneDrive starts).
pub fn neutralize_after_takeover(data_dir: &Path, folder: &Path, sync_root_id: Option<&str>) {
    neutralize_after_takeover_in(data_dir, folder, sync_root_id, onedrive_settings_root().as_deref());
}

fn stop_processes_best_effort(exe: Option<&Path>) {
    // 0. Terminate updater/helper processes BEFORE `/shutdown` so OneDriveStandaloneUpdater
    //    cannot respawn OneDrive.exe while we shut it down cleanly.
    let pre_helpers = session_pids(&["OneDriveStandaloneUpdater.exe", "OneDriveFileSyncHelper.exe"]);
    if !pre_helpers.is_empty() {
        terminate_pids(&pre_helpers);
    }

    // 1. Ask OneDrive.exe to shut down cleanly first.
    if let Some(exe) = exe {
        if !session_pids(&["OneDrive.exe"]).is_empty() {
            let _ = std::process::Command::new(exe)
                .arg("/shutdown")
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            for _ in 0..24 {
                if session_pids(&["OneDrive.exe"]).is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }

    // 2. Stop any lingering OneDrive sync/helper processes in this user session.
    let leftover = session_pids(ALL_PROCS);
    if !leftover.is_empty() {
        terminate_pids(&leftover);
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn stop_running_onedrive_processes(exe: Option<&Path>) -> Result<(), String> {
    if !session_pids(ALL_PROCS).is_empty() {
        stop_processes_best_effort(exe);
    }
    if running() {
        return Err(rust_i18n::t!("error.onedrive_running").into_owned());
    }
    Ok(())
}

/// Runs `OneDrive.exe /reset` and waits briefly for it to complete or relaunch.
/// Returns `Ok(true)` if `OneDrive.exe` is already running again after `/reset`.
fn run_onedrive_reset(exe: &Path) -> Result<bool, String> {
    let started = std::time::Instant::now();
    let mut child = std::process::Command::new(exe)
        .arg("/reset")
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("spawning OneDrive.exe /reset: {e}"))?;

    let mut exited_code = None;
    for _ in 0..60 {
        match child.try_wait() {
            Ok(Some(status)) => {
                exited_code = status.code();
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(250)),
            Err(e) => {
                tracing::warn!(target: "bd::onedrive_win", error = %e, "failed waiting on OneDrive.exe /reset");
                break;
            }
        }
    }

    let mut is_running = running();
    if !is_running {
        for _ in 0..12 {
            std::thread::sleep(Duration::from_millis(250));
            if running() {
                is_running = true;
                break;
            }
        }
    }

    tracing::info!(
        target: "bd::onedrive_win",
        duration_ms = started.elapsed().as_millis() as u64,
        exit_code = ?exited_code,
        running_after_reset = is_running,
        "executed OneDrive.exe /reset"
    );
    Ok(is_running)
}

/// Quits OneDrive (including its sync/co-authoring helpers), removes its Run
/// autostart entry, disables `StartupApproved\Run`, unpins duplicate Explorer
/// Navigation Pane entries, and disables user-level OneDrive scheduled tasks.
pub fn stop(data_dir: &Path) -> Result<(), String> {
    stop_inner(data_dir, false)
}

/// Like [`stop`], additionally requesting Windows UAC elevation if an administrator-owned
/// OneDrive startup scheduled task remains enabled after the non-elevated attempt.
pub fn stop_interactive(data_dir: &Path) -> Result<(), String> {
    stop_inner(data_dir, true)
}

fn stop_inner(data_dir: &Path, allow_uac_for_tasks: bool) -> Result<(), String> {
    let started = std::time::Instant::now();
    tracing::info!(target: "bd::onedrive_win", allow_uac_for_tasks, "stopping Windows OneDrive");
    let exe = exe().ok_or_else(|| rust_i18n::t!("error.not_on_this_system").into_owned())?;
    let previous_run = run_command();

    // Disable autostart and user scheduled tasks FIRST so Windows doesn't
    // immediately respawn OneDrive while we shut it down.
    let newly_disabled_tasks = disable_onedrive_tasks();
    let startup_approved_prev = disable_startup_approved();
    if previous_run.is_some() {
        let _ = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
            .and_then(|key| key.delete_value(RUN_NAME));
    }
    let od_mounts: Vec<PathBuf> = sync_engine_mount_info().into_iter().map(|m| m.mount_point).collect();
    if !od_mounts.is_empty() {
        let refs: Vec<&Path> = od_mounts.iter().map(PathBuf::as_path).collect();
        bd_cloudfiles::takeover::redirect_explorer_away_from_paths(&refs);
    }
    let unpinned_nav = unpin_onedrive_nav_clsids();

    // Persist the undo snapshot IMMEDIATELY after mutating autostart/tasks/NavPane so
    // even if OneDrive refuses to terminate below, the user's original state is never lost.
    let undo_path = bd_ffi::profiles::shared_dir(data_dir).join(UNDO_FILE);
    let mut undo = std::fs::read(&undo_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Undo>(&bytes).ok())
        .unwrap_or(Undo {
            run: previous_run.clone(),
            exe: exe.clone(),
            disabled_tasks: Vec::new(),
            startup_approved_previous: startup_approved_prev.clone(),
            unpinned_nav_clsids: Vec::new(),
            removed_sync_engine_keys: Vec::new(),
        });
    if undo.run.is_none() && previous_run.is_some() {
        undo.run = previous_run;
    }
    if undo.startup_approved_previous.is_none() && startup_approved_prev.is_some() {
        undo.startup_approved_previous = startup_approved_prev;
    }
    for task in newly_disabled_tasks {
        if !undo.disabled_tasks.contains(&task) {
            undo.disabled_tasks.push(task);
        }
    }
    for clsid in unpinned_nav {
        if !undo.unpinned_nav_clsids.contains(&clsid) {
            undo.unpinned_nav_clsids.push(clsid);
        }
    }
    let text = serde_json::to_vec_pretty(&undo).map_err(|e| e.to_string())?;
    std::fs::write(&undo_path, text).map_err(|e| e.to_string())?;

    // Stop any running OneDrive & updater processes via shared helper.
    stop_processes_best_effort(Some(&exe));

    // 3. Re-clear `Run\OneDrive`, `StartupApproved\Run`, and scheduled tasks AFTER exit
    //    in case OneDrive.exe re-created its autostart entries while processing `/shutdown`.
    let _ = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
        .and_then(|key| key.delete_value(RUN_NAME));
    let _ = disable_startup_approved();
    let mut post_disabled = disable_onedrive_tasks();
    if allow_uac_for_tasks {
        let remaining_startup = enabled_startup_tasks();
        if !remaining_startup.is_empty() {
            post_disabled.extend(disable_tasks_elevated(&remaining_startup));
        }
    }
    if !post_disabled.is_empty() {
        let mut changed = false;
        for task in post_disabled {
            if !undo.disabled_tasks.contains(&task) {
                undo.disabled_tasks.push(task);
                changed = true;
            }
        }
        if changed {
            if let Ok(text) = serde_json::to_vec_pretty(&undo) {
                let _ = std::fs::write(&undo_path, text);
            }
        }
    }
    if !undo.unpinned_nav_clsids.is_empty() {
        notify_shell_refresh();
    }

    if running() {
        tracing::warn!(
            target: "bd::onedrive_win",
            duration_ms = started.elapsed().as_millis() as u64,
            "OneDrive still running after stop attempt"
        );
        return Err(rust_i18n::t!("error.onedrive_running").into_owned());
    }
    if allow_uac_for_tasks && has_enabled_startup_task() {
        tracing::warn!(
            target: "bd::onedrive_win",
            duration_ms = started.elapsed().as_millis() as u64,
            "admin-owned OneDrive startup task still enabled"
        );
        return Err(rust_i18n::t!("error.onedrive_task_admin").into_owned());
    }
    tracing::info!(
        target: "bd::onedrive_win",
        disabled_tasks = undo.disabled_tasks.len(),
        unpinned_nav_clsids = undo.unpinned_nav_clsids.len(),
        duration_ms = started.elapsed().as_millis() as u64,
        "stopped Windows OneDrive"
    );
    Ok(())
}

/// Puts back what [`stop`] removed and starts OneDrive again.
///
/// When any OneDrive folder was previously scrubbed during an in-place takeover
/// (`onedrive-reset-required.json`), this fails closed unless OneDrive is stopped,
/// its folder sentinel and stale local sync databases (`SyncEngineDatabase.db`,
/// `SafeDelete.db`, `OCSI.db`, `UXDatabase.db`) are verified removed, and
/// `OneDrive.exe /reset` runs before relaunching OneDrive.
pub fn restore(data_dir: &Path) -> Result<(), String> {
    let started = std::time::Instant::now();
    let undo_path = bd_ffi::profiles::shared_dir(data_dir).join(UNDO_FILE);
    let reset_state = crate::onedrive_reset::load(data_dir);
    let needs_reset = crate::onedrive_reset::is_required(data_dir) || reset_state.is_active();
    let undo: Option<Undo> = match std::fs::read(&undo_path) {
        Ok(bytes) => Some(serde_json::from_slice(&bytes).map_err(|e| e.to_string())?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && needs_reset => None,
        Err(e) => return Err(e.to_string()),
    };
    let od_exe = undo
        .as_ref()
        .and_then(|u| u.exe.is_file().then(|| u.exe.clone()))
        .or_else(exe);

    if needs_reset {
        let fail_reset = |detail: String| rust_i18n::t!("error.onedrive_reset_failed", detail = detail).into_owned();

        // 1. Ensure OneDrive and its updaters are completely stopped before touching DBs.
        stop_running_onedrive_processes(od_exe.as_deref()).map_err(&fail_reset)?;

        // 2. Remove the hidden folder identity sentinel from every scrubbed folder.
        for folder in &reset_state.scrubbed_folders {
            crate::onedrive_reset::remove_folder_sentinel(folder).map_err(&fail_reset)?;
        }

        // 3. Delete and verify removal of stale sync-state SQLite databases.
        let reset_report = match onedrive_settings_root() {
            Some(ref settings_root) => {
                crate::onedrive_reset::neutralize_onedrive_settings_dir(settings_root, &reset_state.account_keys)
                    .map_err(&fail_reset)?
            }
            None => crate::onedrive_reset::NeutralizeReport::default(),
        };

        // 4. Restore registry/autostart/NavPane/SyncEngines/tasks only after DB neutralization passed.
        if let Some(ref u) = undo {
            if let Some(command) = &u.run {
                RegKey::predef(HKEY_CURRENT_USER)
                    .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
                    .and_then(|key| key.set_value(RUN_NAME, command))
                    .map_err(|e| e.to_string())?;
            }
            restore_startup_approved(u.startup_approved_previous.as_deref());
            restore_nav_clsids(&u.unpinned_nav_clsids);
            restore_sync_engine_keys(&u.removed_sync_engine_keys);
            enable_tasks(&u.disabled_tasks);
        }

        // 5. Run official `OneDrive.exe /reset`, then ensure OneDrive is running again.
        let mut launched = false;
        if let Some(ref exe_path) = od_exe {
            let already_running = run_onedrive_reset(exe_path).map_err(&fail_reset)?;
            if already_running {
                launched = true;
            } else {
                std::process::Command::new(exe_path)
                    .arg("/background")
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn()
                    .map_err(|e| e.to_string())?;
                launched = true;
            }
        }

        // 6. Clear reset & undo markers now that OneDrive's cache reset succeeded.
        crate::onedrive_reset::clear(data_dir)?;
        match std::fs::remove_file(&undo_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }

        tracing::info!(
            target: "bd::onedrive_win",
            safe_reset = true,
            removed_db_files = reset_report.removed_files,
            target_accounts = ?reset_report.target_accounts,
            launched,
            restored_tasks = undo.as_ref().map_or(0, |u| u.disabled_tasks.len()),
            restored_nav_clsids = undo.as_ref().map_or(0, |u| u.unpinned_nav_clsids.len()),
            restored_sync_keys = undo.as_ref().map_or(0, |u| u.removed_sync_engine_keys.len()),
            duration_ms = started.elapsed().as_millis() as u64,
            "restored Windows OneDrive with safe sync-cache reset"
        );
        return Ok(());
    }

    let undo = undo.expect("undo required when no cache reset is pending");
    if let Some(command) = &undo.run {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
            .and_then(|key| key.set_value(RUN_NAME, command))
            .map_err(|e| e.to_string())?;
    }
    restore_startup_approved(undo.startup_approved_previous.as_deref());
    restore_nav_clsids(&undo.unpinned_nav_clsids);
    restore_sync_engine_keys(&undo.removed_sync_engine_keys);
    enable_tasks(&undo.disabled_tasks);
    let mut launched = false;
    if let Some(exe) = od_exe {
        if !running() {
            std::process::Command::new(exe)
                .arg("/background")
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|e| e.to_string())?;
            launched = true;
        }
    }
    let res = std::fs::remove_file(&undo_path).map_err(|e| e.to_string());
    tracing::info!(
        target: "bd::onedrive_win",
        safe_reset = false,
        launched,
        restored_tasks = undo.disabled_tasks.len(),
        restored_nav_clsids = undo.unpinned_nav_clsids.len(),
        restored_sync_keys = undo.removed_sync_engine_keys.len(),
        duration_ms = started.elapsed().as_millis() as u64,
        "restored Windows OneDrive"
    );
    res
}

// ---- Windows Known Folder migration -----------------------------------------

fn migrated_path(data_dir: &Path) -> PathBuf {
    bd_ffi::profiles::shared_dir(data_dir).join(MIGRATED_FILE)
}

fn load_migrated(data_dir: &Path) -> Vec<MigratedRecord> {
    read_migrated(data_dir).unwrap_or_default()
}

fn read_migrated(data_dir: &Path) -> Result<Vec<MigratedRecord>, String> {
    match std::fs::read(migrated_path(data_dir)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

fn save_migrated(data_dir: &Path, records: &[MigratedRecord]) -> Result<(), String> {
    let path = migrated_path(data_dir);
    if records.is_empty() {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => return Ok(()),
        }
    }
    let text = serde_json::to_vec_pretty(records).map_err(|e| e.to_string())?;
    bd_model::private_fs::write_private_atomic_synced(&path, &text).map_err(|e| e.to_string())
}

/// Returns the stable IDs of Known Folders currently migrated into BetterDrive
/// (verified against Windows' live Known Folder paths).
pub fn migrated_folders(data_dir: &Path) -> Vec<String> {
    let records = load_migrated(data_dir);
    if records.is_empty() {
        return Vec::new();
    }
    let shell = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(SHELL_FOLDERS_KEY, KEY_READ)
        .ok();
    records
        .into_iter()
        .filter(|rec| {
            known_folder_by_id(&rec.id)
                .and_then(|kf| current_known_folder_path(kf, shell.as_ref()))
                .is_some_and(|live| same_path(&live, &rec.current))
        })
        .map(|rec| rec.id)
        .collect()
}

/// Chooses which redirected profile folders belong to `account_email`.
/// Prefers exact email matches; if no exact match exists (e.g. UPN vs mail alias)
/// and only one OneDrive account owns redirected folders, selects them.
fn select_folders_to_migrate<'a>(
    found: &'a OneDriveFound,
    target_root: &Path,
    account_email: Option<&str>,
) -> Result<Vec<&'a ProfileFolder>, String> {
    let redirected = &found.redirected_folders;
    // A click can race a completed takeover. No shell change or undo record is needed.
    if redirected.is_empty() {
        return Ok(Vec::new());
    }
    if found.blocks_profile_target(target_root) {
        return Err(rust_i18n::t!("error.folder_place_invalid").into_owned());
    }
    if let Some(email) = account_email.filter(|e| !e.trim().is_empty()) {
        let exact: Vec<_> = redirected
            .iter()
            .filter(|pf| {
                pf.account
                    .as_deref()
                    .is_some_and(|owner| owner.eq_ignore_ascii_case(email))
            })
            .collect();
        if !exact.is_empty() {
            return Ok(exact);
        }
    }
    // Fall back when all redirected folders come from a single OneDrive account.
    let mut owners: Vec<&str> = redirected.iter().filter_map(|pf| pf.account.as_deref()).collect();
    owners.sort_by_key(|o| o.to_ascii_lowercase());
    owners.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    Ok(if owners.len() <= 1 {
        redirected.iter().collect()
    } else {
        Vec::new()
    })
}

fn is_ignored_local_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "desktop.ini"
        || lower == "thumbs.db"
        || lower == ".ds_store"
        || lower.starts_with("~$")
        || lower.ends_with(".tmp")
}

struct RemoteItem {
    id: String,
    is_folder: bool,
    size: u64,
    content_version: Option<String>,
    modified: Option<std::time::SystemTime>,
}

fn bridge_root_id(bridge: &bd_ffi::Bridge) -> Option<String> {
    let reply: serde_json::Value = serde_json::from_str(&bridge.call(r#"{"op":"root"}"#)).ok()?;
    reply.get("ok")?.get("id")?.as_str().map(str::to_owned)
}

fn bridge_child(bridge: &bd_ffi::Bridge, parent: &str, name: &str) -> Option<RemoteItem> {
    let req = serde_json::json!({ "op": "child", "parent": parent, "name": name }).to_string();
    let reply: serde_json::Value = serde_json::from_str(&bridge.call(&req)).ok()?;
    let item = reply.get("ok")?;
    if item.is_null() {
        return None;
    }
    let id = item.get("id")?.as_str()?.to_owned();
    let is_folder = item.get("folder").and_then(serde_json::Value::as_bool).unwrap_or(false);
    let size = item.get("size").and_then(serde_json::Value::as_u64).unwrap_or(0);
    let content_version = item
        .get("contentVersion")
        .or_else(|| item.get("version"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let modified = item
        .get("modified")
        .and_then(serde_json::Value::as_str)
        .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        .and_then(|dt| {
            let secs = u64::try_from(dt.timestamp()).ok()?;
            Some(std::time::UNIX_EPOCH + Duration::from_secs(secs))
        });
    Some(RemoteItem {
        id,
        is_folder,
        size,
        content_version,
        modified,
    })
}

fn bridge_resolve_folder(bridge: &bd_ffi::Bridge, root_id: &str, relative: &Path) -> Option<String> {
    let mut cur = root_id.to_owned();
    for comp in relative.components() {
        let name = comp.as_os_str().to_string_lossy();
        let child = bridge_child(bridge, &cur, &name)?;
        if !child.is_folder {
            return None;
        }
        cur = child.id;
    }
    Some(cur)
}

/// Copies any local-only (hydrated, non-cloud-only) files from `src_dir` that
/// are absent from OneDrive's database (or locally modified).
///
/// Returns `(copied_count, failed_files)` where each failed entry records the
/// affected path and error message.
///
/// Checks `state.db` directly via `bridge` instead of reading `dst_dir` from
/// inside the Cloud Files provider process (Windows suppresses `fetch_placeholders`
/// callbacks for the provider process itself, which would make unlisted cloud
/// folders appear empty). Never reads dehydrated OneDrive placeholders and never
/// deletes anything from `src_dir`.
fn copy_unsynced_files(
    src_dir: &Path,
    dst_dir: &Path,
    bridge: Option<&bd_ffi::Bridge>,
    remote_dir_id: Option<&str>,
    depth: usize,
) -> (u64, Vec<(PathBuf, String)>) {
    copy_unsynced_files_with(
        src_dir,
        dst_dir,
        bridge.is_some(),
        remote_dir_id,
        depth,
        &|pid, name| bridge.and_then(|b| bridge_child(b, pid, name)),
    )
}

fn copy_unsynced_files_with<F>(
    src_dir: &Path,
    dst_dir: &Path,
    has_bridge: bool,
    remote_dir_id: Option<&str>,
    depth: usize,
    lookup_child: &F,
) -> (u64, Vec<(PathBuf, String)>)
where
    F: Fn(&str, &str) -> Option<RemoteItem>,
{
    if depth > 64 {
        return (0, Vec::new());
    }
    // Never enter an unlisted cloud-only directory (no local-only files can exist inside).
    if std::fs::symlink_metadata(src_dir).is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0) {
        return (0, Vec::new());
    }
    let entries = match std::fs::read_dir(src_dir) {
        Ok(entries) => entries,
        Err(e) => {
            let msg = format!("read_dir failed: {e}");
            eprintln!(
                "BetterDrive migration: failed to read directory {}: {e}",
                src_dir.display()
            );
            return (0, vec![(src_dir.to_path_buf(), msg)]);
        }
    };
    let mut copied = 0u64;
    let mut failed = Vec::new();
    for entry_res in entries {
        let entry = match entry_res {
            Ok(entry) => entry,
            Err(e) => {
                let msg = format!("read_dir entry failed: {e}");
                eprintln!(
                    "BetterDrive migration: failed to read directory entry in {}: {e}",
                    src_dir.display()
                );
                failed.push((src_dir.to_path_buf(), msg));
                continue;
            }
        };
        let src_path = entry.path();
        let ft = match entry.file_type() {
            Ok(ft) => ft,
            Err(e) => {
                let msg = format!("file_type failed: {e}");
                eprintln!(
                    "BetterDrive migration: failed to read file type {}: {e}",
                    src_path.display()
                );
                failed.push((src_path, msg));
                continue;
            }
        };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if is_ignored_local_name(&name_str) {
            continue;
        }
        let dst_path = dst_dir.join(&name);
        let src_meta = match std::fs::symlink_metadata(&src_path) {
            Ok(meta) => meta,
            Err(e) => {
                let msg = format!("metadata failed: {e}");
                eprintln!("BetterDrive migration: failed to stat {}: {e}", src_path.display());
                failed.push((src_path, msg));
                continue;
            }
        };
        let attrs = src_meta.file_attributes();
        if ft.is_dir() {
            if attrs & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0 || bd_cloudfiles::takeover::is_dir_unpopulated_path(&src_path)
            {
                continue;
            }
            let child_remote_id = remote_dir_id
                .filter(|_| has_bridge)
                .and_then(|pid| lookup_child(pid, &name_str))
                .filter(|item| item.is_folder)
                .map(|item| item.id);
            let (sub_copied, sub_failed) = copy_unsynced_files_with(
                &src_path,
                &dst_path,
                has_bridge,
                child_remote_id.as_deref(),
                depth + 1,
                lookup_child,
            );
            copied += sub_copied;
            failed.extend(sub_failed);
            continue;
        }
        if !ft.is_file()
            || attrs & CLOUD_ONLY_ATTRS != 0
            || !bd_cloudfiles::takeover::is_fully_hydrated_on_disk(&src_path)
        {
            continue;
        }
        let remote_file = remote_dir_id
            .filter(|_| has_bridge)
            .and_then(|pid| lookup_child(pid, &name_str))
            .filter(|item| !item.is_folder);
        let should_copy = if let Some(remote) = remote_file {
            // Prefer exact QuickXorHash comparison against state.db (catches same-size
            // local edits cleanly without timestamp false positives).
            if let Some(expected_hash) = remote.content_version.as_deref() {
                if src_meta.len() != remote.size {
                    true
                } else {
                    match bd_hash::hash_file(&src_path) {
                        Ok(actual) => actual != expected_hash,
                        Err(e) => {
                            let msg = format!("hash failed: {e}");
                            eprintln!("BetterDrive migration: failed to hash {}: {e}", src_path.display());
                            failed.push((src_path, msg));
                            continue;
                        }
                    }
                }
            } else {
                // Fallback when remote item has no hash: copy if newer or size differs.
                let newer = src_meta
                    .modified()
                    .ok()
                    .zip(remote.modified)
                    .is_some_and(|(s, r)| s > r + Duration::from_secs(5));
                newer || src_meta.len() != remote.size
            }
        } else if has_bridge {
            // Truly absent from OneDrive's tree: copy unless already present locally.
            std::fs::symlink_metadata(&dst_path).is_err()
        } else {
            match std::fs::symlink_metadata(&dst_path) {
                Err(_) => true,
                Ok(dst_meta) => {
                    if !dst_meta.is_file() || src_meta.len() != dst_meta.len() {
                        true
                    } else {
                        let newer = src_meta
                            .modified()
                            .ok()
                            .zip(dst_meta.modified().ok())
                            .is_some_and(|(s, d)| s > d + Duration::from_secs(5));
                        if !newer {
                            false
                        } else {
                            // Never read or hash dehydrated placeholders on dst_path.
                            let dst_attrs = dst_meta.file_attributes();
                            let dst_hydrated = dst_attrs & CLOUD_ONLY_ATTRS == 0
                                && bd_cloudfiles::takeover::is_fully_hydrated_on_disk(&dst_path);
                            if dst_hydrated {
                                let src_hash = match bd_hash::hash_file(&src_path) {
                                    Ok(hash) => hash,
                                    Err(e) => {
                                        let msg = format!("hash failed: {e}");
                                        eprintln!("BetterDrive migration: failed to hash {}: {e}", src_path.display());
                                        failed.push((src_path, msg));
                                        continue;
                                    }
                                };
                                let dst_hash = match bd_hash::hash_file(&dst_path) {
                                    Ok(hash) => hash,
                                    Err(e) => {
                                        let msg = format!("hash failed: {e}");
                                        eprintln!("BetterDrive migration: failed to hash {}: {e}", dst_path.display());
                                        failed.push((dst_path, msg));
                                        continue;
                                    }
                                };
                                src_hash != dst_hash
                            } else {
                                true
                            }
                        }
                    }
                }
            }
        };
        if !should_copy {
            continue;
        }
        if let Some(parent) = dst_path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                let msg = format!("create_dir_all failed: {e}");
                eprintln!(
                    "BetterDrive migration: failed to create directory {}: {e}",
                    parent.display()
                );
                failed.push((src_path, msg));
                continue;
            }
        }
        match std::fs::copy(&src_path, &dst_path) {
            Ok(_) => copied += 1,
            Err(e) => {
                let msg = format!("copy failed: {e}");
                eprintln!(
                    "BetterDrive migration: failed to copy {} -> {}: {e}",
                    src_path.display(),
                    dst_path.display()
                );
                failed.push((src_path, msg));
            }
        }
    }
    (copied, failed)
}

/// Redirects a single Known Folder and persists the updated undo records.
/// If persisting fails, reverts the Known Folder path and restores `records`
/// so no un-revertable migration is left behind.
fn apply_and_persist_migration(
    records: &mut Vec<MigratedRecord>,
    pf: &ProfileFolder,
    destination: &Path,
    mut set_path: impl FnMut(&Path) -> Result<(), String>,
    mut persist: impl FnMut(&[MigratedRecord]) -> Result<(), String>,
) -> Result<(), String> {
    set_path(destination)?;

    let previous_records = records.clone();
    // Record undo entry (preserve original `previous` if re-migrated).
    if let Some(existing) = records.iter_mut().find(|r| r.id.eq_ignore_ascii_case(&pf.id)) {
        existing.current = destination.to_path_buf();
    } else {
        records.push(MigratedRecord {
            id: pf.id.clone(),
            previous: pf.current.clone(),
            current: destination.to_path_buf(),
        });
    }
    if let Err(err) = persist(records) {
        tracing::warn!(
            folder = %pf.id,
            from = %pf.current.display(),
            to = %destination.display(),
            error = %err,
            "failed to persist migrated Known Folder record; reverting folder path"
        );
        if let Err(revert_err) = set_path(&pf.current) {
            tracing::error!(
                folder = %pf.id,
                from = %pf.current.display(),
                to = %destination.display(),
                save_error = %err,
                revert_error = %revert_err,
                "failed to revert Known Folder path after persistence error"
            );
        }
        *records = previous_records;
        return Err(err);
    }
    Ok(())
}

/// Redirects Windows profile folders currently inside OneDrive into `target_root`
/// (a mounted BetterDrive folder). Non-destructive and reversible via [`restore_profile_folders`].
pub fn migrate_profile_folders(
    data_dir: &Path,
    account_data_dir: &Path,
    target_root: &Path,
    account_email: Option<&str>,
) -> Result<MigrationReport, String> {
    if !target_root.is_dir() {
        return Err(rust_i18n::t!("error.folder_unavailable").into_owned());
    }
    let Some(found) = find_status() else {
        return Ok(MigrationReport::default());
    };
    let selected = select_folders_to_migrate(&found, target_root, account_email)?;
    if selected.is_empty() {
        return Ok(MigrationReport::default());
    }

    let bridge = bd_ffi::Bridge::open(account_data_dir).ok();
    let root_id = bridge.as_ref().and_then(bridge_root_id);

    let local = bd_ffi::known_folders::Journal::open(data_dir).map_err(crate::profile_import::journal_error)?;
    let mut records = read_migrated(data_dir)?;
    let mut report = MigrationReport::default();
    let mut desktop = None;

    for pf in selected {
        if local.records().iter().any(|r| r.folder.id() == pf.id) {
            report
                .skipped
                .push((pf.id.clone(), rust_i18n::t!("profile.disconnect").into_owned()));
            continue;
        }
        let Some(kf) = known_folder_by_id(&pf.id) else {
            continue;
        };
        let destination = target_root.join(&pf.relative);
        if same_path(&pf.current, &destination) {
            continue;
        }
        if !destination.exists() {
            if let Err(e) = std::fs::create_dir_all(&destination) {
                report.skipped.push((pf.id.clone(), e.to_string()));
                continue;
            }
        }
        // Preserve any local-only unsynced files from the old OneDrive folder before switching,
        // checking against OneDrive's SQLite tree so already-synced files are skipped cleanly.
        let remote_dir_id = bridge
            .as_ref()
            .zip(root_id.as_deref())
            .and_then(|(b, root)| bridge_resolve_folder(b, root, &pf.relative));
        let (copied, failed) =
            copy_unsynced_files(&pf.current, &destination, bridge.as_ref(), remote_dir_id.as_deref(), 0);
        report.copied_files += copied;
        if !failed.is_empty() {
            let count = failed.len();
            eprintln!(
                "BetterDrive migration: skipping Known Folder redirection for {} because {} file(s) failed to copy",
                pf.id, count
            );
            report.failed_files.extend(failed);
            let reason = if count == 1 {
                rust_i18n::t!("error.migration_copy_failed_one").into_owned()
            } else {
                rust_i18n::t!("error.migration_copy_failed_many", count = count).into_owned()
            };
            report.skipped.push((pf.id.clone(), reason));
            continue;
        }

        if pf.id == "Desktop" {
            desktop = desktop::capture(&pf.current).map(|layout| (destination.clone(), layout));
        }
        if let Err(e) = apply_and_persist_migration(
            &mut records,
            pf,
            &destination,
            |path| set_known_folder_path(&kf.guid, path),
            |recs| save_migrated(data_dir, recs),
        ) {
            report.skipped.push((pf.id.clone(), e));
            continue;
        }
        notify_folder_changed(&pf.current, &destination);
        report.migrated.push(pf.id.clone());
    }

    if !report.migrated.is_empty() {
        notify_shell_refresh();
    }
    if let Some((target, layout)) = desktop {
        desktop::restore(&target, layout);
    }
    Ok(report)
}

/// Restores Windows profile folders previously migrated by [`migrate_profile_folders`]
/// back to their recorded previous paths.
pub fn restore_profile_folders(data_dir: &Path) -> Result<Vec<String>, String> {
    let local = bd_ffi::known_folders::Journal::open(data_dir).map_err(crate::profile_import::journal_error)?;
    let mut desktop = None;
    for rec in read_migrated(data_dir)? {
        if local.records().iter().any(|r| r.folder.id() == rec.id) {
            return Err(rust_i18n::t!("profile.disconnect").into_owned());
        }
        if let Some(def) = known_folder_by_id(&rec.id) {
            if !known_folder_path_api(&def.guid)
                .is_some_and(|p| same_path(&p, &rec.current) || same_path(&p, &rec.previous))
            {
                return Err(rust_i18n::t!("profile.changed").into_owned());
            }
            if rec.id == "Desktop" {
                desktop = desktop::capture(&rec.current).map(|layout| (rec.previous, layout));
            }
        }
    }
    let result = restore_profile_folders_with(
        data_dir,
        |src, dst| copy_unsynced_files(src, dst, None, None, 0),
        set_known_folder_path,
        notify_folder_changed,
        notify_shell_refresh,
    );
    if let Some((target, layout)) = desktop {
        desktop::restore(&target, layout);
    }
    result
}

fn restore_profile_folders_with(
    data_dir: &Path,
    mut copy_unsynced: impl FnMut(&Path, &Path) -> (u64, Vec<(PathBuf, String)>),
    mut set_path: impl FnMut(&GUID, &Path) -> Result<(), String>,
    mut notify_changed: impl FnMut(&Path, &Path),
    mut notify_refresh: impl FnMut(),
) -> Result<Vec<String>, String> {
    let records = read_migrated(data_dir)?;
    if records.is_empty() {
        return Ok(Vec::new());
    }
    let mut restored = Vec::new();
    let mut remaining = Vec::new();
    let mut last_err: Option<String> = None;

    for rec in records {
        let Some(kf) = known_folder_by_id(&rec.id) else {
            continue;
        };
        if !rec.previous.is_dir() {
            if let Err(e) = std::fs::create_dir_all(&rec.previous) {
                last_err = Some(e.to_string());
                remaining.push(rec);
                continue;
            }
        }
        if rec.current.is_dir() && !same_path(&rec.current, &rec.previous) {
            let (_copied, failed) = copy_unsynced(&rec.current, &rec.previous);
            if !failed.is_empty() {
                let count = failed.len();
                eprintln!(
                    "BetterDrive restore: skipping Known Folder restoration for {} because {} file(s) failed to copy",
                    rec.id, count
                );
                let reason = if count == 1 {
                    rust_i18n::t!("error.migration_copy_failed_one").into_owned()
                } else {
                    rust_i18n::t!("error.migration_copy_failed_many", count = count).into_owned()
                };
                last_err = Some(reason);
                remaining.push(rec);
                continue;
            }
        }
        match set_path(&kf.guid, &rec.previous) {
            Ok(()) => {
                notify_changed(&rec.current, &rec.previous);
                restored.push(rec.id);
            }
            Err(e) => {
                last_err = Some(e);
                remaining.push(rec);
            }
        }
    }

    save_migrated(data_dir, &remaining)?;
    if !restored.is_empty() {
        notify_refresh();
    }
    if restored.is_empty() {
        if let Some(err) = last_err {
            return Err(err);
        }
    }
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_utf16le_and_utf8_task_xml() {
        let xml = "<?xml version=\"1.0\"?><Task><Settings><Enabled>false</Enabled></Settings></Task>";
        assert!(decode_xml(xml.as_bytes()).contains("<Enabled>false</Enabled>"));

        let mut utf16 = vec![0xFFu8, 0xFE];
        for unit in xml.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert!(decode_xml(&utf16).contains("<Enabled>false</Enabled>"));
        // Without BOM as well:
        assert!(decode_xml(&utf16[2..]).contains("<Enabled>false</Enabled>"));
    }

    #[test]
    fn parses_schtasks_csv_task_name() {
        assert_eq!(
            parse_csv_first_field(r#""\OneDrive Startup Task-S-1-5-21-123","N/A","Prêt""#).as_deref(),
            Some(r"\OneDrive Startup Task-S-1-5-21-123")
        );
        assert_eq!(parse_csv_first_field("invalid"), None);
    }

    #[test]
    fn relative_inside_is_case_insensitive_and_strict() {
        let root = Path::new(r"C:\Users\eball\OneDrive - Acme");
        let desktop = Path::new(r"c:\users\eball\onedrive - acme\Bureau");
        assert_eq!(relative_inside(desktop, root), Some(PathBuf::from("Bureau")));
        assert_eq!(relative_inside(root, root), None);
    }

    #[test]
    fn adopted_desktop_needs_no_redirect_but_other_accounts_still_do() {
        let personal = PathBuf::from(r"C:\Users\alice\OneDrive");
        let work = PathBuf::from(r"C:\Users\alice\OneDrive - Acme");
        let roots = vec![
            (Some("alice@example.org".into()), personal.clone()),
            (Some("alice@acme.com".into()), work.clone()),
        ];
        let registered = [bd_cloudfiles::takeover::SyncRootRecord {
            provider: "BetterDrive".into(),
            path: PathBuf::from(r"c:\users\alice\ONEDRIVE"),
            ..Default::default()
        }];
        assert!(pending_profile_folder("Desktop", personal.join("Bureau"), &roots, &registered).is_none());
        let mut found = OneDriveFound {
            folders: vec![personal.clone(), work.clone()],
            ..Default::default()
        };
        assert!(select_folders_to_migrate(&found, &personal, None).unwrap().is_empty());

        let docs = pending_profile_folder("Documents", work.join("Documents"), &roots, &registered).unwrap();
        assert_eq!(docs.account.as_deref(), Some("alice@acme.com"));
        found.redirected_folders.push(docs);
        assert!(select_folders_to_migrate(&found, &personal, None).is_err());
        assert!(select_folders_to_migrate(&found, &work.join("Nested"), None).is_err());
        let separate = Path::new(r"C:\Users\alice\BetterDrive");
        assert_eq!(select_folders_to_migrate(&found, separate, None).unwrap().len(), 1);
    }

    #[test]
    fn only_a_unique_betterdrive_registration_at_the_account_root_counts() {
        let root = PathBuf::from(r"C:\Users\alice\OneDrive");
        let roots = [(None, root.clone())];
        let registered = |provider: &str, path: &Path| bd_cloudfiles::takeover::SyncRootRecord {
            provider: provider.into(),
            path: path.to_owned(),
            ..Default::default()
        };
        for registrations in [
            vec![],
            vec![registered("OneDrive", &root)],
            vec![registered("BetterDrive", &root.join("Bureau"))],
            vec![registered("BetterDrive", &root), registered("OneDrive", &root)],
            vec![registered("BetterDrive", &root), registered("BetterDrive", &root)],
        ] {
            let desktop = pending_profile_folder("Desktop", root.join("Bureau"), &roots, &registrations).unwrap();
            assert_eq!(desktop.relative, Path::new("Bureau"));
        }
    }

    #[test]
    fn selects_matching_or_sole_owner_folders() {
        let folders = vec![
            ProfileFolder {
                id: "Desktop".into(),
                relative: PathBuf::from("Bureau"),
                current: PathBuf::from(r"C:\Users\eball\OneDrive - Acme\Bureau"),
                account: Some("eball@acme.com".into()),
            },
            ProfileFolder {
                id: "Documents".into(),
                relative: PathBuf::from("Documents"),
                current: PathBuf::from(r"C:\Users\eball\OneDrive - Acme\Documents"),
                account: Some("eball@acme.com".into()),
            },
        ];
        let found = OneDriveFound {
            redirected_folders: folders,
            ..Default::default()
        };
        let target = Path::new(r"C:\Users\eball\BetterDrive");
        // Exact match and alias mismatch with a single owner both succeed.
        for email in ["EBALL@acme.com", "eric.ball@acme.com"] {
            assert_eq!(select_folders_to_migrate(&found, target, Some(email)).unwrap().len(), 2);
        }
    }

    #[test]
    fn co_task_mem_guard_handles_null_normal_exit_and_panic_unwind() {
        use windows_sys::Win32::System::Com::CoTaskMemAlloc;

        // Null pointer is a safe no-op on drop.
        {
            let _null_guard = CoTaskMemGuard(std::ptr::null_mut());
        }

        // Normal exit frees a non-null COM allocation.
        {
            // SAFETY: Allocating 32 bytes via `CoTaskMemAlloc` for `CoTaskMemGuard` to own and free.
            let ptr = unsafe { CoTaskMemAlloc(32) }.cast::<u16>();
            assert!(!ptr.is_null());
            let _guard = CoTaskMemGuard(ptr);
        }

        // Panic unwind still runs `Drop` and frees the COM allocation.
        let res = std::panic::catch_unwind(|| {
            // SAFETY: Allocating 32 bytes via `CoTaskMemAlloc` for `CoTaskMemGuard` to own and free on unwind.
            let ptr = unsafe { CoTaskMemAlloc(32) }.cast::<u16>();
            assert!(!ptr.is_null());
            let _guard = CoTaskMemGuard(ptr);
            panic!("simulated panic while holding COM memory");
        });
        assert!(res.is_err());
    }

    fn unique_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bd-migration-test-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn copy_unsynced_files_records_hash_error() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let root = unique_temp_dir("hash-err");
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        let src_file = src.join("locked.txt");
        std::fs::write(&src_file, b"hello").unwrap();

        // Hold an exclusive lock so bd_hash::hash_file fails with a sharing violation.
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&src_file)
            .unwrap();

        let (copied, failed) = copy_unsynced_files_with(&src, &dst, true, Some("root"), 0, &|_, name| {
            (name == "locked.txt").then(|| RemoteItem {
                id: "item-1".into(),
                is_folder: false,
                size: 5,
                content_version: Some("different-hash".into()),
                modified: None,
            })
        });

        assert_eq!(copied, 0);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0, src_file);
        assert!(!dst.join("locked.txt").exists());
        drop(_lock);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_unsynced_files_records_copy_and_read_dir_failures() {
        let root = unique_temp_dir("copy-err");
        let missing_src = root.join("does-not-exist");
        let dst = root.join("dst");

        let (copied_missing, failed_missing) =
            copy_unsynced_files_with(&missing_src, &dst, false, None, 0, &|_, _| None);
        assert_eq!(copied_missing, 0);
        assert_eq!(failed_missing.len(), 1);
        assert_eq!(failed_missing[0].0, missing_src);

        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let src_file = src.join("blocked.txt");
        std::fs::write(&src_file, b"local data").unwrap();
        // Create a directory at dst_path so std::fs::copy fails.
        std::fs::create_dir_all(dst.join("blocked.txt")).unwrap();

        let (copied, failed) = copy_unsynced_files_with(&src, &dst, false, None, 0, &|_, _| None);
        assert_eq!(copied, 0);
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0, src_file);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_unsynced_files_detects_same_size_newer_edit_without_content_version() {
        let root = unique_temp_dir("no-content-version");
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::create_dir_all(&src).unwrap();

        let src_file = src.join("note.txt");
        std::fs::write(&src_file, b"abcd").unwrap();
        let remote_mtime = std::time::SystemTime::now() - Duration::from_secs(120);

        let (copied, failed) = copy_unsynced_files_with(&src, &dst, true, Some("root"), 0, &|_, name| {
            (name == "note.txt").then(|| RemoteItem {
                id: "item-1".into(),
                is_folder: false,
                size: 4,
                content_version: None,
                modified: Some(remote_mtime),
            })
        });

        assert_eq!(copied, 1);
        assert!(failed.is_empty());
        assert_eq!(std::fs::read(dst.join("note.txt")).unwrap(), b"abcd");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn copy_unsynced_files_detects_same_size_newer_edit_without_bridge() {
        let root = unique_temp_dir("no-bridge");
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();

        let old_time = std::time::SystemTime::now() - Duration::from_secs(120);
        let new_time = std::time::SystemTime::now();

        // Same size, newer, different content -> should copy.
        let edited_src = src.join("edited.txt");
        let edited_dst = dst.join("edited.txt");
        std::fs::write(&edited_src, b"new!").unwrap();
        std::fs::write(&edited_dst, b"old!").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&edited_dst)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&edited_src)
            .unwrap()
            .set_modified(new_time)
            .unwrap();

        // Same size, newer, identical content -> hash matches, should NOT copy.
        let same_src = src.join("same.txt");
        let same_dst = dst.join("same.txt");
        std::fs::write(&same_src, b"same").unwrap();
        std::fs::write(&same_dst, b"same").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&same_dst)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        std::fs::File::options()
            .write(true)
            .open(&same_src)
            .unwrap()
            .set_modified(new_time)
            .unwrap();

        let (copied, failed) = copy_unsynced_files_with(&src, &dst, false, None, 0, &|_, _| None);

        assert_eq!(copied, 1);
        assert!(failed.is_empty());
        assert_eq!(std::fs::read(&edited_dst).unwrap(), b"new!");
        assert_eq!(std::fs::read(&same_dst).unwrap(), b"same");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_migrated_failure_reverts_known_folder_and_restores_records() {
        let pf = ProfileFolder {
            id: "Desktop".into(),
            relative: PathBuf::from("Desktop"),
            current: PathBuf::from(r"C:\Users\alice\OneDrive\Desktop"),
            account: Some("alice@acme.com".into()),
        };
        let destination = PathBuf::from(r"C:\Users\alice\BetterDrive\Desktop");
        let existing_doc = MigratedRecord {
            id: "Documents".into(),
            previous: PathBuf::from(r"C:\Users\alice\OneDrive\Documents"),
            current: PathBuf::from(r"C:\Users\alice\BetterDrive\Documents"),
        };
        let mut records = vec![existing_doc.clone()];
        let mut set_calls = Vec::new();

        let err = apply_and_persist_migration(
            &mut records,
            &pf,
            &destination,
            |path| {
                set_calls.push(path.to_path_buf());
                Ok(())
            },
            |_| Err("disk full".into()),
        )
        .unwrap_err();

        assert_eq!(err, "disk full");
        assert_eq!(set_calls, vec![destination.clone(), pf.current.clone()]);
        assert_eq!(records, vec![existing_doc]);
    }

    #[test]
    fn save_migrated_failure_on_remigration_restores_previous_record_and_handles_revert_error() {
        let pf = ProfileFolder {
            id: "Desktop".into(),
            relative: PathBuf::from("Desktop"),
            current: PathBuf::from(r"C:\Users\alice\OneDrive\Desktop"),
            account: None,
        };
        let original = MigratedRecord {
            id: "Desktop".into(),
            previous: PathBuf::from(r"C:\Users\alice\Desktop"),
            current: PathBuf::from(r"C:\Users\alice\OneDrive\Desktop"),
        };
        let destination = PathBuf::from(r"C:\Users\alice\BetterDrive\Desktop");
        let mut records = vec![original.clone()];
        let mut set_calls = Vec::new();

        let err = apply_and_persist_migration(
            &mut records,
            &pf,
            &destination,
            |path| {
                set_calls.push(path.to_path_buf());
                if path == pf.current {
                    Err("access denied on revert".into())
                } else {
                    Ok(())
                }
            },
            |_| Err("permission denied".into()),
        )
        .unwrap_err();

        assert_eq!(err, "permission denied");
        assert_eq!(set_calls, vec![destination, pf.current]);
        assert_eq!(records, vec![original]);
    }

    #[test]
    fn real_save_migrated_failure_triggers_rollback() {
        let data_dir = std::env::temp_dir().join(format!("bd-app-migrated-rollback-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&data_dir);
        let blocking_dir = migrated_path(&data_dir);
        std::fs::create_dir_all(&blocking_dir).unwrap();

        let pf = ProfileFolder {
            id: "Pictures".into(),
            relative: PathBuf::from("Pictures"),
            current: PathBuf::from(r"C:\Users\alice\OneDrive\Pictures"),
            account: None,
        };
        let destination = PathBuf::from(r"C:\Users\alice\BetterDrive\Pictures");
        let mut records = Vec::new();
        let mut set_calls = Vec::new();

        let res = apply_and_persist_migration(
            &mut records,
            &pf,
            &destination,
            |path| {
                set_calls.push(path.to_path_buf());
                Ok(())
            },
            |recs| save_migrated(&data_dir, recs),
        );

        assert!(res.is_err());
        assert_eq!(set_calls, vec![destination, pf.current]);
        assert!(records.is_empty());

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(label: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("bd-onedrive-win-{label}-{}-{id}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp test dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn restore_on_uninstall_is_noop_without_state_files() {
        let root = TestDir::new("noop");
        let mut unregistered = Vec::new();
        let mut cleaned = Vec::new();
        let mut restored_folders = false;
        let mut restored_onedrive = false;
        let mut refreshed = false;

        let changed = restore_on_uninstall_with(
            root.path(),
            |dir| {
                unregistered.push(dir.to_path_buf());
                Ok(())
            },
            |dir, folder| cleaned.push((dir.to_path_buf(), folder.to_path_buf())),
            |_| {
                restored_folders = true;
                Ok(Vec::new())
            },
            |_| {
                restored_onedrive = true;
                Ok(())
            },
            || refreshed = true,
        );

        assert!(!changed);
        assert!(unregistered.is_empty());
        assert!(cleaned.is_empty());
        assert!(!restored_folders);
        assert!(!restored_onedrive);
        assert!(!refreshed);
    }

    #[test]
    fn restore_on_uninstall_cleans_up_multi_account_takeovers() {
        let root = TestDir::new("multi-takeover");
        let second = bd_ffi::profiles::add(root.path()).expect("add second account");
        let third = bd_ffi::profiles::add(root.path()).expect("add third account");

        let folder1 = root.path().join("od-primary");
        let folder2 = root.path().join("od-second");
        std::fs::create_dir_all(&folder1).unwrap();
        std::fs::create_dir_all(&folder2).unwrap();

        save_takeover_record(
            root.path(),
            &TakeoverRecord {
                folder: folder1.clone(),
                phase: "mounted".into(),
                unregistered_sync_root_id: None,
                pinned_relative_paths: vec![PathBuf::from("a.txt")],
            },
        )
        .unwrap();
        bd_mount::save_pending_pins(root.path(), &[PathBuf::from("a.txt")]);

        // Account 2 has an active takeover; account 3 does not.
        save_takeover_record(
            &second,
            &TakeoverRecord {
                folder: folder2.clone(),
                phase: "mounted".into(),
                unregistered_sync_root_id: None,
                pinned_relative_paths: vec![PathBuf::from("b.txt")],
            },
        )
        .unwrap();
        bd_mount::save_pending_pins(&second, &[PathBuf::from("b.txt")]);

        let mut unregistered = Vec::new();
        let mut restored_onedrive = false;
        let mut refreshed = false;

        let changed = restore_on_uninstall_with(
            root.path(),
            |dir| {
                unregistered.push(dir.to_path_buf());
                Ok(())
            },
            |dir, folder| {
                let _ = cleanup_takeover_account(dir, folder);
            },
            |_| Ok(Vec::new()),
            |_| {
                restored_onedrive = true;
                Ok(())
            },
            || refreshed = true,
        );

        assert!(changed);
        assert_eq!(unregistered, vec![root.path().to_path_buf(), second.clone()]);
        assert!(!takeover_active(root.path()));
        assert!(!takeover_active(&second));
        assert!(!takeover_active(&third));
        assert!(!root.path().join("pending-pins.json").exists());
        assert!(!second.join("pending-pins.json").exists());
        assert!(
            crate::onedrive_reset::is_required(root.path()),
            "cleanup must record OneDrive reset requirement"
        );
        assert!(
            restored_onedrive,
            "OneDrive must be safely reset after reverting active takeovers even without undo state"
        );
        assert!(refreshed);
    }

    #[test]
    fn restore_on_uninstall_continues_best_effort_on_errors() {
        let root = TestDir::new("best-effort");
        let second = bd_ffi::profiles::add(root.path()).expect("add second account");
        let folder1 = root.path().join("od-1");
        let folder2 = root.path().join("od-2");
        std::fs::create_dir_all(&folder1).unwrap();
        std::fs::create_dir_all(&folder2).unwrap();

        save_takeover_record(
            root.path(),
            &TakeoverRecord {
                folder: folder1.clone(),
                phase: "mounted".into(),
                unregistered_sync_root_id: None,
                pinned_relative_paths: Vec::new(),
            },
        )
        .unwrap();
        save_takeover_record(
            &second,
            &TakeoverRecord {
                folder: folder2.clone(),
                phase: "mounted".into(),
                unregistered_sync_root_id: None,
                pinned_relative_paths: Vec::new(),
            },
        )
        .unwrap();
        std::fs::write(migrated_path(root.path()), b"[]").unwrap();
        std::fs::write(root.path().join(UNDO_FILE), b"{}").unwrap();

        let events = std::cell::RefCell::new(Vec::new());
        let changed = restore_on_uninstall_with(
            root.path(),
            |dir| {
                events
                    .borrow_mut()
                    .push(format!("unregister:{}", bd_ffi::profiles::number(dir)));
                Err("already unregistered".into())
            },
            |dir, _| {
                events
                    .borrow_mut()
                    .push(format!("cleanup:{}", bd_ffi::profiles::number(dir)));
                clear_takeover_record(dir);
            },
            |_| {
                events.borrow_mut().push("restore_folders".into());
                Err("known folder locked".into())
            },
            |_| {
                events.borrow_mut().push("restore_onedrive".into());
                Err("OneDrive.exe missing".into())
            },
            || events.borrow_mut().push("refresh_explorer".into()),
        );

        assert!(changed);
        assert_eq!(
            events.into_inner(),
            vec![
                "unregister:1",
                "cleanup:1",
                "unregister:2",
                "cleanup:2",
                "restore_folders",
                "restore_onedrive",
                "refresh_explorer",
            ]
        );
        assert!(!takeover_active(root.path()));
        assert!(!takeover_active(&second));
    }

    #[test]
    fn decodes_utf16le_bom_bomless_and_utf8_ini() {
        let text = "DownloadBandwidthLimit = 512\r\nunselectedFolder = 1234567890ABCDEF!104 \"Archive\"\r\n";

        // UTF-8 plain and with BOM
        assert_eq!(decode_ini_bytes(text.as_bytes()), text);
        let mut utf8_bom = vec![0xEF, 0xBB, 0xBF];
        utf8_bom.extend_from_slice(text.as_bytes());
        assert_eq!(decode_ini_bytes(&utf8_bom), text);

        // UTF-16LE with BOM and without BOM
        let mut utf16le = vec![0xFF, 0xFE];
        for unit in text.encode_utf16() {
            utf16le.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_ini_bytes(&utf16le), text);
        assert_eq!(decode_ini_bytes(&utf16le[2..]), text);

        // Truncated odd byte never panics
        let mut truncated = utf16le.clone();
        truncated.push(0xAA);
        assert!(decode_ini_bytes(&truncated).contains("DownloadBandwidthLimit = 512"));
    }

    #[test]
    fn parses_utf16le_and_utf8_onedrive_ini_limits_and_unselected_folders() {
        let utf8_ini = r#"
; comment line
[General]
DownloadBandwidthLimit = 750
UploadBandwidthLimit = 300
unselectedFolder = 1234567890ABCDEF!104 "Archive"
unselectedFolder = 0 1234567890ABCDEF!205 "Documents\Old Projects"
unselectedFolder = "Videos/Raw"
unselectedFolder = 1234567890ABCDEF!309
unselectedFolders = Temp; Music/Lossless
malformed line without equals
unselectedFolder =
"#;
        let parsed_utf8 = parse_onedrive_ini(&decode_ini_bytes(utf8_ini.as_bytes()));
        assert_eq!(parsed_utf8.limits.download_kbps, 750);
        assert_eq!(parsed_utf8.limits.upload_kbps, 300);
        assert_eq!(
            parsed_utf8.exclusions,
            vec![
                (Some("1234567890ABCDEF!104".into()), Some("Archive".into())),
                (
                    Some("1234567890ABCDEF!205".into()),
                    Some("Documents/Old Projects".into()),
                ),
                (None, Some("Videos/Raw".into())),
                (Some("1234567890ABCDEF!309".into()), None),
                (None, Some("Temp".into())),
                (None, Some("Music/Lossless".into())),
            ]
        );

        let mut utf16le = vec![0xFFu8, 0xFE];
        for unit in utf8_ini.encode_utf16() {
            utf16le.extend_from_slice(&unit.to_le_bytes());
        }
        let parsed_utf16 = parse_onedrive_ini(&decode_ini_bytes(&utf16le));
        assert_eq!(parsed_utf16, parsed_utf8);
    }

    #[test]
    fn bandwidth_precedence_hklm_over_hkcu_policy_over_hkcu_user_over_ini() {
        let ini = BandwidthLimits {
            download_kbps: 100,
            upload_kbps: 50,
        };
        let hkcu_user = BandwidthLimits {
            download_kbps: 200,
            upload_kbps: 0, // unset: keeps ini upload limit
        };
        let hkcu_policy = BandwidthLimits {
            download_kbps: 0, // unset: keeps hkcu_user download limit
            upload_kbps: 300,
        };
        let hklm_policy = BandwidthLimits {
            download_kbps: 500,
            upload_kbps: 0, // unset: keeps hkcu_policy upload limit
        };

        // Only user settings (no policy)
        assert_eq!(
            merge_bandwidth_limits(ini, hkcu_user, BandwidthLimits::default(), BandwidthLimits::default()),
            BandwidthLimits {
                download_kbps: 200,
                upload_kbps: 50,
            }
        );

        // HKCU policy overrides HKCU user and .ini
        assert_eq!(
            merge_bandwidth_limits(ini, hkcu_user, hkcu_policy, BandwidthLimits::default()),
            BandwidthLimits {
                download_kbps: 200,
                upload_kbps: 300,
            }
        );

        // HKLM policy overrides HKCU policy and user settings
        assert_eq!(
            merge_bandwidth_limits(ini, hkcu_user, hkcu_policy, hklm_policy),
            BandwidthLimits {
                download_kbps: 500,
                upload_kbps: 300,
            }
        );
    }

    #[test]
    fn scans_personal_and_business_settings_dirs_and_skips_malformed_files() {
        let dir = tempfile::tempdir().unwrap();
        let personal_dir = dir.path().join("Personal");
        let business_dir = dir.path().join("Business1");
        std::fs::create_dir_all(&personal_dir).unwrap();
        std::fs::create_dir_all(&business_dir).unwrap();

        // Personal: UTF-16LE .ini with bandwidth limits and unselected folder
        let personal_ini = "DownloadBandwidthLimit = 400\r\nunselectedFolder = CID123!10 \"Photos\"\r\n";
        let mut utf16 = vec![0xFFu8, 0xFE];
        for u in personal_ini.encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        std::fs::write(personal_dir.join("123456.ini"), utf16).unwrap();

        // Business1: UTF-8 .ini + malformed binary .ini (must not fail)
        let business_ini = "UploadBandwidthLimit = 150\nunselectedFolder = \"Confidential/2025\"\n";
        std::fs::write(business_dir.join("tenant.ini"), business_ini).unwrap();
        std::fs::write(business_dir.join("corrupt.ini"), [0x00, 0xFF, 0xFE, 0x01, 0x02]).unwrap();

        let accounts = vec![
            RawOneDriveAccount {
                key_name: "Personal".into(),
                is_business: false,
                email: Some("alice@outlook.com".into()),
                cid: None,
                tenant_id: None,
                web_url: None,
                display_name: None,
                folder: PathBuf::from(r"C:\Users\alice\OneDrive"),
            },
            RawOneDriveAccount {
                key_name: "Business1".into(),
                is_business: true,
                email: Some("alice@acme.com".into()),
                cid: None,
                tenant_id: None,
                web_url: None,
                display_name: None,
                folder: PathBuf::from(r"C:\Users\alice\OneDrive - Acme"),
            },
        ];

        let (limits, exclusions) = scan_onedrive_settings_dir(dir.path(), &accounts);
        assert_eq!(limits.download_kbps, 400);
        assert_eq!(limits.upload_kbps, 150);
        assert_eq!(exclusions.len(), 2);
        assert!(exclusions.iter().any(|e| {
            e.account_email.as_deref() == Some("alice@outlook.com")
                && e.account_kind == Some(DetectedDriveKind::Personal)
                && e.item_id.as_deref() == Some("CID123!10")
                && e.relative_path.as_deref() == Some("Photos")
        }));
        assert!(exclusions.iter().any(|e| {
            e.account_email.as_deref() == Some("alice@acme.com")
                && e.account_kind == Some(DetectedDriveKind::Business)
                && e.item_id.is_none()
                && e.relative_path.as_deref() == Some("Confidential/2025")
        }));

        // Missing settings directory returns empty defaults cleanly.
        let (empty_limits, empty_exclusions) =
            scan_onedrive_settings_dir(&dir.path().join("does-not-exist"), &accounts);
        assert_eq!(empty_limits, BandwidthLimits::default());
        assert!(empty_exclusions.is_empty());
    }

    #[test]
    fn restore_profile_folders_copies_unsynced_files_and_handles_missing_current() {
        let root = TestDir::new("restore-copy-preserve");
        let prev_docs = root.path().join("prev-docs");
        let cur_docs = root.path().join("cur-docs");
        let prev_desk = root.path().join("prev-desk");
        let missing_cur_desk = root.path().join("missing-cur-desk");
        std::fs::create_dir_all(&prev_docs).unwrap();
        std::fs::create_dir_all(&cur_docs).unwrap();

        // A local-only file created while redirected to BetterDrive.
        std::fs::write(cur_docs.join("draft.txt"), b"important local edit").unwrap();

        save_migrated(
            root.path(),
            &[
                MigratedRecord {
                    id: "Documents".into(),
                    previous: prev_docs.clone(),
                    current: cur_docs.clone(),
                },
                MigratedRecord {
                    id: "Desktop".into(),
                    previous: prev_desk.clone(),
                    current: missing_cur_desk.clone(),
                },
            ],
        )
        .unwrap();

        let mut redirected = Vec::new();
        let mut refreshed = false;
        let restored = restore_profile_folders_with(
            root.path(),
            |src, dst| copy_unsynced_files(src, dst, None, None, 0),
            |_guid, path| {
                redirected.push(path.to_path_buf());
                Ok(())
            },
            |_, _| {},
            || refreshed = true,
        )
        .unwrap();

        assert_eq!(restored, vec!["Documents", "Desktop"]);
        assert_eq!(redirected, vec![prev_docs.clone(), prev_desk.clone()]);
        assert!(refreshed);
        assert_eq!(
            std::fs::read(prev_docs.join("draft.txt")).unwrap(),
            b"important local edit"
        );
        assert!(prev_desk.is_dir());
        assert!(load_migrated(root.path()).is_empty());
    }

    #[test]
    fn restore_profile_folders_defers_redirection_when_copy_fails() {
        let root = TestDir::new("restore-copy-fail");
        let prev_docs = root.path().join("prev-docs");
        let cur_docs = root.path().join("cur-docs");
        std::fs::create_dir_all(&prev_docs).unwrap();
        std::fs::create_dir_all(&cur_docs).unwrap();

        let rec = MigratedRecord {
            id: "Documents".into(),
            previous: prev_docs.clone(),
            current: cur_docs.clone(),
        };
        save_migrated(root.path(), std::slice::from_ref(&rec)).unwrap();

        let mut set_called = false;
        let mut refreshed = false;
        let err = restore_profile_folders_with(
            root.path(),
            |_, _| (0, vec![(cur_docs.join("locked.docx"), "sharing violation".into())]),
            |_, _| {
                set_called = true;
                Ok(())
            },
            |_, _| {},
            || refreshed = true,
        )
        .unwrap_err();

        assert!(!err.is_empty());
        assert!(!set_called, "must not redirect Known Folder when copy fails");
        assert!(!refreshed);
        assert_eq!(load_migrated(root.path()), vec![rec]);
    }

    #[test]
    fn restore_on_uninstall_clears_takeover_journal_even_without_account_records() {
        let root = TestDir::new("uninstall-journal-only");
        crate::takeover_journal::upsert_root(
            root.path(),
            crate::takeover_journal::TakenOverRoot {
                account_data_dir: root.path().to_path_buf(),
                folder: root.path().join("OneDrive"),
                backup: None,
                kind: Some("personal".into()),
                phase: "mounted".into(),
            },
        )
        .unwrap();
        assert!(crate::takeover_journal::has_active_takeover(root.path()));

        let mut refreshed = false;
        let changed = restore_on_uninstall_with(
            root.path(),
            |_| Ok(()),
            |_, _| {},
            |_| Ok(Vec::new()),
            |_| Ok(()),
            || refreshed = true,
        );

        assert!(changed);
        assert!(refreshed);
        assert!(!crate::takeover_journal::has_active_takeover(root.path()));
        assert!(!crate::takeover_journal::journal_path(root.path()).exists());
    }

    #[test]
    fn cleanup_takeover_account_records_reset_state_and_removes_sentinel() {
        let root = TestDir::new("cleanup-reset-sentinel");
        let taken = root.path().join("OneDrive - Acme");
        std::fs::create_dir_all(&taken).unwrap();
        let sentinel = taken.join(crate::onedrive_reset::ONEDRIVE_FOLDER_SENTINEL);
        std::fs::write(&sentinel, b"sentinel").unwrap();
        let mut perms = std::fs::metadata(&sentinel).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&sentinel, perms).unwrap();

        save_takeover_record(
            root.path(),
            &TakeoverRecord {
                folder: taken.clone(),
                phase: "mounted".into(),
                unregistered_sync_root_id: Some("OneDrive!S-1-5-21-1!Business1|abc".into()),
                pinned_relative_paths: Vec::new(),
            },
        )
        .unwrap();

        let _ = cleanup_takeover_account(root.path(), &taken);

        assert!(!sentinel.exists(), "folder sentinel must be removed on cleanup");
        assert!(crate::onedrive_reset::is_required(root.path()));
        let reset_state = crate::onedrive_reset::load(root.path());
        assert_eq!(reset_state.scrubbed_folders, vec![taken]);
        assert_eq!(reset_state.account_keys, vec!["Business1"]);
        assert!(!takeover_active(root.path()));
    }

    #[test]
    fn restore_on_uninstall_triggers_restore_when_reset_required_without_undo_file() {
        let root = TestDir::new("uninstall-reset-only");
        crate::onedrive_reset::record_scrubbed_root(root.path(), &root.path().join("OneDrive"), &["Business1".into()])
            .unwrap();
        assert!(!stopped(root.path()));

        let mut restored_onedrive = false;
        let mut refreshed = false;
        let changed = restore_on_uninstall_with(
            root.path(),
            |_| Ok(()),
            |_, _| {},
            |_| Ok(Vec::new()),
            |_| {
                restored_onedrive = true;
                Ok(())
            },
            || refreshed = true,
        );

        assert!(changed);
        assert!(restored_onedrive);
        assert!(refreshed);
    }

    #[test]
    fn neutralize_fails_closed_on_windows_exclusive_file_lock() {
        use std::os::windows::fs::OpenOptionsExt as _;

        let root = TestDir::new("win-locked-db");
        let business1 = root.path().join("Business1");
        std::fs::create_dir_all(&business1).unwrap();
        let db = business1.join("SyncEngineDatabase.db");
        std::fs::write(&db, b"sqlite").unwrap();

        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&db)
            .unwrap();

        let err =
            crate::onedrive_reset::neutralize_onedrive_settings_dir(root.path(), &["Business1".into()]).unwrap_err();
        assert!(
            err.contains("SyncEngineDatabase.db"),
            "locked DB must fail closed naming SyncEngineDatabase.db: {err}"
        );
    }
}
