//! Windows: finds the official OneDrive app, stops it and brings it back, and
//! can safely migrate Windows Known Folders (Desktop, Documents, Pictures, …)
//! from the old OneDrive folder into BetterDrive.
//!
//! OneDrive is never uninstalled and its folder is never deleted; everything
//! needed to undo stopping OneDrive or migrating profile folders is stored in
//! BetterDrive's data folder.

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
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE};
use winreg::RegKey;

use crate::host::{MigrationReport, OneDriveFound, ProfileFolder};

const ONEDRIVE_KEY: &str = r"Software\Microsoft\OneDrive";
const POLICY_KEY: &str = r"SOFTWARE\Policies\Microsoft\OneDrive";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "OneDrive";
const SHELL_FOLDERS_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders";
/// What was removed when stopping OneDrive, kept to put it back.
const UNDO_FILE: &str = "onedrive-stopped.json";
/// Known Folders redirected into BetterDrive, kept to put them back.
const MIGRATED_FILE: &str = "migrated-folders.json";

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

#[derive(Serialize, Deserialize)]
struct Undo {
    /// The command Windows ran at sign-in, if there was one.
    run: Option<String>,
    exe: PathBuf,
    /// User-level OneDrive scheduled tasks disabled by [`stop`].
    #[serde(default)]
    disabled_tasks: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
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

/// PIDs of processes in the current Windows session matching any name in `names`.
fn session_pids(names: &[&str]) -> Vec<u32> {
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
        let mut pids = Vec::new();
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
                    pids.push(entry.th32ProcessID);
                }
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        pids
    }
}

fn running() -> bool {
    !session_pids(SYNC_PROCS).is_empty()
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

fn run_command() -> Option<String> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_READ)
        .and_then(|key| key.get_value::<String, _>(RUN_NAME))
        .ok()
}

/// Decodes `schtasks /XML` output which Windows often emits as UTF-16LE.
fn decode_xml(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) && bytes.len() >= 2 {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) && bytes.len() >= 2 {
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    // Heuristic for BOM-less UTF-16LE XML (`<?xml` -> `3c 00 3f 00 ...`).
    if bytes.len() >= 4 && bytes[0] != 0 && bytes[1] == 0 && bytes[3] == 0 {
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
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

fn has_enabled_startup_task() -> bool {
    onedrive_task_names()
        .into_iter()
        .filter(|name| name.to_ascii_lowercase().contains("startup"))
        .any(|name| task_enabled(&name))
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

fn path_components_lower(path: &Path) -> Vec<String> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect()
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

fn known_folder_path_api(guid: &GUID) -> Option<PathBuf> {
    let mut raw: *mut u16 = std::ptr::null_mut();
    // SAFETY: `raw` is allocated by Shell on success and freed via `CoTaskMemFree`.
    let hr = unsafe { SHGetKnownFolderPath(guid, KF_FLAG_DONT_VERIFY as u32, std::ptr::null_mut(), &mut raw) };
    if hr < 0 || raw.is_null() {
        return None;
    }
    let path = unsafe {
        let mut len = 0usize;
        while *raw.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(raw, len);
        let os = OsString::from_wide(slice);
        CoTaskMemFree(raw.cast());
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

/// Reads configured OneDrive accounts: `(email, folder)`.
fn onedrive_roots() -> Vec<(Option<String>, PathBuf)> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let Ok(accounts) = hkcu.open_subkey_with_flags(format!(r"{ONEDRIVE_KEY}\Accounts"), KEY_READ) else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for name in accounts.enum_keys().flatten() {
        let Ok(account) = accounts.open_subkey_with_flags(&name, KEY_READ) else {
            continue;
        };
        let email = account
            .get_value::<String, _>("UserEmail")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if let Ok(folder) = account.get_value::<String, _>("UserFolder") {
            let folder = PathBuf::from(folder);
            if folder.is_dir()
                && !roots
                    .iter()
                    .any(|(_, f): &(Option<String>, PathBuf)| same_path(f, &folder))
            {
                roots.push((email, folder));
            }
        }
    }
    roots
}

pub fn find() -> Option<OneDriveFound> {
    exe()?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let roots = onedrive_roots();
    let mut found = OneDriveFound {
        running: running(),
        autostart: run_command().is_some() || has_enabled_startup_task(),
        ..OneDriveFound::default()
    };
    for (email, folder) in &roots {
        if let Some(email) = email {
            if !found.accounts.iter().any(|e| e.eq_ignore_ascii_case(email)) {
                found.accounts.push(email.clone());
            }
        }
        if !found.folders.iter().any(|f| same_path(f, folder)) {
            found.folders.push(folder.clone());
        }
    }
    let shell = hkcu.open_subkey_with_flags(SHELL_FOLDERS_KEY, KEY_READ).ok();
    for kf in KNOWN_FOLDERS {
        let Some(current) = current_known_folder_path(kf, shell.as_ref()) else {
            continue;
        };
        for (email, root) in &roots {
            if let Some(relative) = relative_inside(&current, root) {
                if !found.redirected.iter().any(|existing| existing == kf.id) {
                    found.redirected.push(kf.id.to_owned());
                }
                found.redirected_folders.push(ProfileFolder {
                    id: kf.id.to_owned(),
                    relative,
                    current,
                    account: email.clone(),
                });
                break;
            }
        }
    }
    // Settings set by policy: evaluate HKCU first so machine policy (HKLM) takes precedence.
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let Ok(policy) = RegKey::predef(root).open_subkey_with_flags(POLICY_KEY, KEY_READ) else {
            continue;
        };
        if let Ok(limit) = policy.get_value::<u32, _>("DownloadBandwidthLimit") {
            if limit > 0 {
                found.download_limit_kbps = u64::from(limit);
            }
        }
        if let Ok(limit) = policy.get_value::<u32, _>("UploadBandwidthLimit") {
            if limit > 0 {
                found.upload_limit_kbps = u64::from(limit);
            }
        }
        if let Ok(list) = policy.open_subkey_with_flags("EnableODIgnoreListFromGPO", KEY_READ) {
            for (_, value) in list.enum_values().flatten() {
                let pattern = value.to_string().trim_matches('"').to_owned();
                if !pattern.is_empty() && !found.exclude.contains(&pattern) {
                    found.exclude.push(pattern);
                }
            }
        }
    }
    Some(found)
}

pub fn stopped(data_dir: &Path) -> bool {
    bd_ffi::profiles::shared_dir(data_dir).join(UNDO_FILE).is_file()
}

/// Quits OneDrive (including its sync/co-authoring helpers), removes its Run
/// autostart entry, and disables user-level OneDrive scheduled tasks.
pub fn stop(data_dir: &Path) -> Result<(), String> {
    let exe = exe().ok_or_else(|| rust_i18n::t!("error.not_on_this_system").into_owned())?;
    let previous_run = run_command();

    // Disable autostart and user scheduled tasks FIRST so Windows doesn't
    // immediately respawn OneDrive while we shut it down.
    let newly_disabled_tasks = disable_onedrive_tasks();
    if previous_run.is_some() {
        let _ = RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
            .and_then(|key| key.delete_value(RUN_NAME));
    }

    // 1. Ask OneDrive.exe to shut down cleanly first.
    if !session_pids(&["OneDrive.exe"]).is_empty() {
        let _ = std::process::Command::new(&exe)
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

    // 2. Stop any lingering OneDrive sync/helper processes in this user session.
    let leftover = session_pids(ALL_PROCS);
    if !leftover.is_empty() {
        terminate_pids(&leftover);
        std::thread::sleep(Duration::from_millis(250));
    }

    if running() {
        return Err(rust_i18n::t!("error.onedrive_running").into_owned());
    }

    // Merge into existing undo file so a second stop preserves the original Run command
    // while remembering any newly disabled tasks.
    let undo_path = bd_ffi::profiles::shared_dir(data_dir).join(UNDO_FILE);
    let mut undo = std::fs::read(&undo_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Undo>(&bytes).ok())
        .unwrap_or(Undo {
            run: previous_run.clone(),
            exe,
            disabled_tasks: Vec::new(),
        });
    if undo.run.is_none() && previous_run.is_some() {
        undo.run = previous_run;
    }
    for task in newly_disabled_tasks {
        if !undo.disabled_tasks.contains(&task) {
            undo.disabled_tasks.push(task);
        }
    }
    let text = serde_json::to_vec_pretty(&undo).map_err(|e| e.to_string())?;
    std::fs::write(&undo_path, text).map_err(|e| e.to_string())?;
    Ok(())
}

/// Puts back what [`stop`] removed and starts OneDrive again.
pub fn restore(data_dir: &Path) -> Result<(), String> {
    let undo_path = bd_ffi::profiles::shared_dir(data_dir).join(UNDO_FILE);
    let undo: Undo = std::fs::read(&undo_path)
        .map_err(|e| e.to_string())
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()))?;
    if let Some(command) = &undo.run {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
            .and_then(|key| key.set_value(RUN_NAME, command))
            .map_err(|e| e.to_string())?;
    }
    enable_tasks(&undo.disabled_tasks);
    let exe = if undo.exe.is_file() { Some(undo.exe) } else { exe() };
    if let Some(exe) = exe {
        if !running() {
            std::process::Command::new(exe)
                .arg("/background")
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .map_err(|e| e.to_string())?;
        }
    }
    std::fs::remove_file(&undo_path).map_err(|e| e.to_string())
}

// ---- Windows Known Folder migration -----------------------------------------

fn migrated_path(data_dir: &Path) -> PathBuf {
    bd_ffi::profiles::shared_dir(data_dir).join(MIGRATED_FILE)
}

fn load_migrated(data_dir: &Path) -> Vec<MigratedRecord> {
    std::fs::read(migrated_path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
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
    std::fs::write(path, text).map_err(|e| e.to_string())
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
    redirected: &'a [ProfileFolder],
    account_email: Option<&str>,
) -> Vec<&'a ProfileFolder> {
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
            return exact;
        }
    }
    // Fall back when all redirected folders come from a single OneDrive account.
    let mut owners: Vec<&str> = redirected.iter().filter_map(|pf| pf.account.as_deref()).collect();
    owners.sort_by_key(|o| o.to_ascii_lowercase());
    owners.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    if owners.len() <= 1 {
        redirected.iter().collect()
    } else {
        Vec::new()
    }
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
/// are absent from OneDrive's database (or strictly newer with a different size).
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
) -> u64 {
    if depth > 64 {
        return 0;
    }
    // Never enter an unlisted cloud-only directory (no local-only files can exist inside).
    if std::fs::symlink_metadata(src_dir).is_ok_and(|m| m.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0) {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(src_dir) else {
        return 0;
    };
    let mut copied = 0u64;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if is_ignored_local_name(&name_str) {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst_dir.join(&name);
        let Ok(src_meta) = std::fs::symlink_metadata(&src_path) else {
            continue;
        };
        let attrs = src_meta.file_attributes();
        if ft.is_dir() {
            if attrs & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0 {
                continue;
            }
            let child_remote_id = bridge
                .zip(remote_dir_id)
                .and_then(|(b, pid)| bridge_child(b, pid, &name_str))
                .filter(|item| item.is_folder)
                .map(|item| item.id);
            copied += copy_unsynced_files(&src_path, &dst_path, bridge, child_remote_id.as_deref(), depth + 1);
            continue;
        }
        if !ft.is_file() || attrs & CLOUD_ONLY_ATTRS != 0 {
            continue;
        }
        let remote_file = bridge
            .zip(remote_dir_id)
            .and_then(|(b, pid)| bridge_child(b, pid, &name_str))
            .filter(|item| !item.is_folder);
        let should_copy = if let Some(remote) = remote_file {
            // Already exists on OneDrive: only copy if size differs AND local file is
            // strictly newer by > 5 s (catches edits saved after OneDrive stopped).
            let newer = src_meta
                .modified()
                .ok()
                .zip(remote.modified)
                .is_some_and(|(s, r)| s > r + Duration::from_secs(5));
            newer && src_meta.len() != remote.size
        } else if bridge.is_some() {
            // Truly absent from OneDrive's tree: copy unless already present locally.
            std::fs::symlink_metadata(&dst_path).is_err()
        } else {
            match std::fs::symlink_metadata(&dst_path) {
                Err(_) => true,
                Ok(dst_meta) => {
                    let newer = src_meta
                        .modified()
                        .ok()
                        .zip(dst_meta.modified().ok())
                        .is_some_and(|(s, d)| s > d + Duration::from_secs(5));
                    newer && src_meta.len() != dst_meta.len()
                }
            }
        };
        if !should_copy {
            continue;
        }
        if let Some(parent) = dst_path.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                continue;
            }
        }
        if std::fs::copy(&src_path, &dst_path).is_ok() {
            copied += 1;
        }
    }
    copied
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
    let Some(found) = find() else {
        return Ok(MigrationReport::default());
    };
    // Sanity guard: never migrate into an existing OneDrive folder.
    if found
        .folders
        .iter()
        .any(|od| same_path(target_root, od) || relative_inside(target_root, od).is_some())
    {
        return Err(rust_i18n::t!("error.folder_place_invalid").into_owned());
    }

    let selected = select_folders_to_migrate(&found.redirected_folders, account_email);
    if selected.is_empty() {
        return Ok(MigrationReport::default());
    }

    let bridge = bd_ffi::Bridge::open(account_data_dir).ok();
    let root_id = bridge.as_ref().and_then(bridge_root_id);

    let mut records = load_migrated(data_dir);
    let mut report = MigrationReport::default();

    for pf in selected {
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
        report.copied_files += copy_unsynced_files(
            &pf.current,
            &destination,
            bridge.as_ref(),
            remote_dir_id.as_deref(),
            0,
        );

        if let Err(e) = set_known_folder_path(&kf.guid, &destination) {
            report.skipped.push((pf.id.clone(), e));
            continue;
        }

        // Record undo entry (preserve original `previous` if re-migrated).
        if let Some(existing) = records.iter_mut().find(|r| r.id.eq_ignore_ascii_case(&pf.id)) {
            existing.current = destination.clone();
        } else {
            records.push(MigratedRecord {
                id: pf.id.clone(),
                previous: pf.current.clone(),
                current: destination.clone(),
            });
        }
        let _ = save_migrated(data_dir, &records);
        notify_folder_changed(&pf.current, &destination);
        report.migrated.push(pf.id.clone());
    }

    if !report.migrated.is_empty() {
        notify_shell_refresh();
    }
    Ok(report)
}

/// Restores Windows profile folders previously migrated by [`migrate_profile_folders`]
/// back to their recorded previous paths.
pub fn restore_profile_folders(data_dir: &Path) -> Result<Vec<String>, String> {
    let records = load_migrated(data_dir);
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
        match set_known_folder_path(&kf.guid, &rec.previous) {
            Ok(()) => {
                notify_folder_changed(&rec.current, &rec.previous);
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
        notify_shell_refresh();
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
        // Exact match:
        assert_eq!(select_folders_to_migrate(&folders, Some("EBALL@acme.com")).len(), 2);
        // Alias mismatch with single owner still succeeds:
        assert_eq!(select_folders_to_migrate(&folders, Some("eric.ball@acme.com")).len(), 2);
    }
}
