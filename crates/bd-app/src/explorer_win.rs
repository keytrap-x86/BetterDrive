//! Windows: BetterDrive's entries in the menu Explorer shows for the files
//! and folders of the BetterDrive folder.
//!
//! "Free up space" and "Always keep on this device" are Windows' own, shown
//! for every folder served through Cloud Files. The two entries added here
//! are ordinary shell verbs kept under the person's registry key (no
//! administrator rights): each starts a short-lived copy of the app with a
//! flag and the item's path. Windows 11 lists such verbs under "Show more
//! options"; the first level of its menu only takes packaged apps.

use std::path::Path;
use std::sync::Mutex;

use rust_i18n::t;
use serde_json::json;
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

static REFRESH_LOCK: Mutex<()> = Mutex::new(());

/// Passed to a helper copy of the app with the path of an item: put a
/// view-only sharing link in the clipboard.
pub const COPY_LINK_FLAG: &str = "--copy-link";
/// Passed to a helper copy of the app with the path of an item: open it on
/// the OneDrive website.
pub const VIEW_ONLINE_FLAG: &str = "--view-online";

/// Files, then folders.
const CLASSES: [&str; 2] = ["*", "Directory"];
const VERBS: [(&str, &str); 2] = [
    ("BetterDrive.CopyLink", COPY_LINK_FLAG),
    ("BetterDrive.ViewOnline", VIEW_ONLINE_FLAG),
];

fn verb_key(class: &str, verb: &str) -> String {
    format!(r"Software\Classes\{class}\shell\{verb}")
}

/// The app's data folder and the person's folder.
fn places() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    Some((dirs::data_local_dir()?.join("BetterDrive"), dirs::home_dir()?))
}

/// Data folder and BetterDrive folder of every account.
fn accounts() -> Vec<(std::path::PathBuf, std::path::PathBuf)> {
    let Some((root, home)) = places() else {
        return Vec::new();
    };
    bd_ffi::profiles::all(&root)
        .into_iter()
        .map(|data_dir| {
            let folder = bd_mount::folder_path(&data_dir, &home);
            (data_dir, folder)
        })
        .collect()
}

/// Brings the entries in line with the folders shown now: present for the
/// items inside them, in the app's language; gone when no folder is shown.
pub fn refresh() {
    let _guard = REFRESH_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let folders: Vec<_> = accounts()
        .into_iter()
        .filter(|(data_dir, _)| bd_mount::is_registered(data_dir))
        .map(|(_, folder)| folder)
        .collect();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    for class in CLASSES {
        for (verb, _) in VERBS {
            let _ = hkcu.delete_subkey_all(verb_key(class, verb));
        }
    }
    let Ok(exe) = std::env::current_exe() else { return };
    if folders.is_empty() {
        return;
    }
    let exe = exe.display().to_string();
    // Only inside the BetterDrive folders: "path starts with".
    let inside = folders
        .iter()
        .map(|folder| format!(r#"System.ItemPathDisplay:~<"{}\""#, folder.display()))
        .collect::<Vec<_>>()
        .join(" OR ");
    let labels = [t!("item.copy_link"), t!("item.view_online")];
    for class in CLASSES {
        for ((verb, flag), label) in VERBS.iter().zip(&labels) {
            let Ok((key, _)) = hkcu.create_subkey(verb_key(class, verb)) else {
                continue;
            };
            let _ = key.set_value("MUIVerb", &label.to_string());
            let _ = key.set_value("Icon", &format!("{exe},0"));
            let _ = key.set_value("AppliesTo", &inside);
            if let Ok((command, _)) = key.create_subkey("command") {
                let _ = command.set_value("", &format!(r#""{exe}" {flag} "%1""#));
            }
        }
    }
}

/// What a helper copy of the app does for one entry. The outcome is told
/// by a notification: there is no window.
pub fn run(flag: &str, item: &Path) {
    let Some((root, _)) = places() else { return };
    crate::i18n::apply(crate::settings::Settings::load(&root).language);
    let name = item
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let told = match act(flag, item) {
        Ok(Some(text)) => text,
        Ok(None) => return,
        Err(e) => t!("error.prefix", message = e).into_owned(),
    };
    crate::windows::toast(&name, &told);
}

fn strip_prefix_ci(item: &Path, folder: &Path) -> Option<std::path::PathBuf> {
    let item_comps: Vec<_> = item.components().collect();
    let folder_comps: Vec<_> = folder.components().collect();
    if folder_comps.is_empty() || item_comps.len() < folder_comps.len() {
        return None;
    }
    let matches = item_comps
        .iter()
        .zip(&folder_comps)
        .all(|(a, b)| a.as_os_str().to_string_lossy().eq_ignore_ascii_case(&b.as_os_str().to_string_lossy()));
    if !matches {
        return None;
    }
    let mut rel = std::path::PathBuf::new();
    for comp in &item_comps[folder_comps.len()..] {
        rel.push(comp.as_os_str());
    }
    Some(rel)
}

fn act(flag: &str, item: &Path) -> Result<Option<String>, String> {
    // The account whose folder holds the item (case-insensitive on Windows).
    let (data_dir, inside) = accounts()
        .into_iter()
        .find_map(|(data_dir, folder)| Some((data_dir, strip_prefix_ci(item, &folder)?)))
        .ok_or_else(|| t!("error.folder_unavailable").into_owned())?;
    let path = inside.to_string_lossy().replace('\\', "/");
    let bridge = bd_ffi::Bridge::open(&data_dir).map_err(|e| e.to_string())?;
    let op = if flag == COPY_LINK_FLAG {
        "share_link"
    } else {
        "web_url"
    };
    let reply: serde_json::Value = serde_json::from_str(&bridge.call(&json!({ "op": op, "path": path }).to_string()))
        .map_err(|e| e.to_string())?;
    let url = match reply["ok"]["url"].as_str() {
        Some(url) if url.starts_with("https://") => url.to_owned(),
        _ => {
            return Err(reply["error"]
                .as_str()
                .unwrap_or("no answer from OneDrive")
                .to_owned())
        }
    };
    if flag == COPY_LINK_FLAG {
        copy_text(&url)?;
        let msg = if reply["ok"]["scope"].as_str() == Some("organization") {
            t!("item.link_copied_org")
        } else {
            t!("item.link_copied")
        };
        return Ok(Some(msg.into_owned()));
    }
    open_url_shell(&url)?;
    Ok(None)
}

fn open_url_shell(url: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let target: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated UTF-16 strings live across the synchronous `ShellExecuteW` call.
    let res = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if (res as isize) <= 32 {
        return Err("could not open browser".into());
    }
    Ok(())
}

/// Puts text in the clipboard.
fn copy_text(text: &str) -> Result<(), String> {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
    use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let failed = || "the clipboard is not available".to_string();
    // SAFETY: the block is allocated for exactly `wide`, filled while locked,
    // and given to the clipboard, which owns it from then on; it is freed
    // here only when the clipboard did not take it.
    unsafe {
        // Another program may hold the clipboard for a moment.
        let mut opened = false;
        for _ in 0..10 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        if !opened {
            return Err(failed());
        }
        let block = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2);
        if block.is_null() {
            CloseClipboard();
            return Err(failed());
        }
        let target = GlobalLock(block) as *mut u16;
        if target.is_null() {
            GlobalFree(block);
            CloseClipboard();
            return Err(failed());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), target, wide.len());
        GlobalUnlock(block);
        EmptyClipboard();
        let taken = !SetClipboardData(CF_UNICODETEXT, block as _).is_null();
        if !taken {
            GlobalFree(block);
        }
        CloseClipboard();
        if taken {
            Ok(())
        } else {
            Err(failed())
        }
    }
}
