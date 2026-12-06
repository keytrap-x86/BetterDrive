//! Windows: finds the official OneDrive app, stops it and brings it back.
//! OneDrive is never uninstalled and its folder is never touched; what is
//! needed to undo the stop is kept in the data folder.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::GetCurrentProcessId;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE};
use winreg::RegKey;

use crate::host::OneDriveFound;

const ONEDRIVE_KEY: &str = r"Software\Microsoft\OneDrive";
const POLICY_KEY: &str = r"SOFTWARE\Policies\Microsoft\OneDrive";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_NAME: &str = "OneDrive";
const SHELL_FOLDERS_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders";
/// What was removed, kept to put it back.
const UNDO_FILE: &str = "onedrive-stopped.json";

#[derive(Serialize, Deserialize)]
struct Undo {
    /// The command Windows ran at sign-in, if there was one.
    run: Option<String>,
    exe: PathBuf,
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

fn running() -> bool {
    // SAFETY: the snapshot handle is checked and closed; the entry is sized as the API asks.
    unsafe {
        let mut my_session = 0u32;
        let filter_session = ProcessIdToSessionId(GetCurrentProcessId(), &mut my_session) != 0;
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut found = false;
        let mut more = Process32FirstW(snapshot, &mut entry) != 0;
        while more {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            if String::from_utf16_lossy(&entry.szExeFile[..len]).eq_ignore_ascii_case("OneDrive.exe") {
                let mut proc_session = 0u32;
                let same_session = !filter_session
                    || (ProcessIdToSessionId(entry.th32ProcessID, &mut proc_session) != 0
                        && proc_session == my_session);
                if same_session {
                    found = true;
                    break;
                }
            }
            more = Process32NextW(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
        found
    }
}

fn run_command() -> Option<String> {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey_with_flags(RUN_KEY, KEY_READ)
        .and_then(|key| key.get_value::<String, _>(RUN_NAME))
        .ok()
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

/// Is `path` the folder itself or somewhere inside it? Case is ignored on Windows.
fn is_inside(path: &Path, folder: &Path) -> bool {
    let lower = |p: &Path| {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect::<Vec<_>>()
    };
    let (path, folder) = (lower(path), lower(folder));
    !folder.is_empty() && path.len() >= folder.len() && path[..folder.len()] == folder[..]
}

pub fn find() -> Option<OneDriveFound> {
    exe()?;
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut found = OneDriveFound {
        running: running(),
        autostart: run_command().is_some(),
        ..OneDriveFound::default()
    };
    if let Ok(accounts) = hkcu.open_subkey_with_flags(format!(r"{ONEDRIVE_KEY}\Accounts"), KEY_READ) {
        for name in accounts.enum_keys().flatten() {
            let Ok(account) = accounts.open_subkey_with_flags(&name, KEY_READ) else {
                continue;
            };
            if let Ok(email) = account.get_value::<String, _>("UserEmail") {
                if !email.is_empty() && !found.accounts.contains(&email) {
                    found.accounts.push(email);
                }
            }
            if let Ok(folder) = account.get_value::<String, _>("UserFolder") {
                let folder = PathBuf::from(folder);
                if folder.is_dir() && !found.folders.contains(&folder) {
                    found.folders.push(folder);
                }
            }
        }
    }
    if let Ok(shell) = hkcu.open_subkey_with_flags(SHELL_FOLDERS_KEY, KEY_READ) {
        // Check both legacy names and modern Known Folder GUIDs written by OneDrive KFM.
        for (value, name) in [
            ("Desktop", "Desktop"),
            ("{754AC886-DF64-4CBA-86B5-F7FBF4FBCEF5}", "Desktop"),
            ("Personal", "Documents"),
            ("{F42EE2D3-909F-4907-8871-4C22FC0BF756}", "Documents"),
            ("My Pictures", "Pictures"),
            ("{0DDD015D-B06C-45D5-8C4C-F59713854639}", "Pictures"),
            ("{374DE290-123F-4565-9164-39C4925E467B}", "Downloads"),
        ] {
            let Ok(path) = shell.get_value::<String, _>(value) else {
                continue;
            };
            let path = expand(&path);
            if found.folders.iter().any(|folder| is_inside(&path, folder))
                && !found.redirected.iter().any(|existing| existing == name)
            {
                found.redirected.push(name.to_owned());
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
    data_dir.join(UNDO_FILE).is_file()
}

/// Quits OneDrive and removes its start at sign-in.
pub fn stop(data_dir: &Path) -> Result<(), String> {
    let exe = exe().ok_or_else(|| rust_i18n::t!("error.not_on_this_system").into_owned())?;
    let previous_run = run_command();
    if running() {
        let _ = std::process::Command::new(&exe).arg("/shutdown").status();
        for _ in 0..40 {
            if !running() {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
    }
    if running() {
        return Err(rust_i18n::t!("error.onedrive_running").into_owned());
    }
    let undo_path = data_dir.join(UNDO_FILE);
    // Keep the first record: a second stop must not forget how it started.
    if !undo_path.is_file() {
        let undo = Undo {
            run: previous_run.clone(),
            exe,
        };
        let text = serde_json::to_vec_pretty(&undo).map_err(|e| e.to_string())?;
        std::fs::write(&undo_path, text).map_err(|e| e.to_string())?;
    }
    if previous_run.is_some() {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
            .and_then(|key| key.delete_value(RUN_NAME))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Puts back what [`stop`] removed and starts OneDrive again.
pub fn restore(data_dir: &Path) -> Result<(), String> {
    let undo_path = data_dir.join(UNDO_FILE);
    let undo: Undo = std::fs::read(&undo_path)
        .map_err(|e| e.to_string())
        .and_then(|bytes| serde_json::from_slice(&bytes).map_err(|e| e.to_string()))?;
    if let Some(command) = &undo.run {
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey_with_flags(RUN_KEY, KEY_SET_VALUE)
            .and_then(|key| key.set_value(RUN_NAME, command))
            .map_err(|e| e.to_string())?;
    }
    let exe = if undo.exe.is_file() { Some(undo.exe) } else { exe() };
    if let Some(exe) = exe {
        if !running() {
            std::process::Command::new(exe)
                .arg("/background")
                .spawn()
                .map_err(|e| e.to_string())?;
        }
    }
    std::fs::remove_file(&undo_path).map_err(|e| e.to_string())
}
