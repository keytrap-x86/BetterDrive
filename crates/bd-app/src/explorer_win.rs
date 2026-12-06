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

use rust_i18n::t;
use serde_json::json;
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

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

/// Adds the entries for the items inside `folder`, in the app's language.
pub fn register(folder: &Path) {
    let Ok(exe) = std::env::current_exe() else { return };
    let exe = exe.display().to_string();
    // Only inside the BetterDrive folder: "path starts with".
    let inside = format!(r#"System.ItemPathDisplay:~<"{}\""#, folder.display());
    let labels = [t!("item.copy_link"), t!("item.view_online")];
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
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

/// Takes the entries away.
pub fn unregister() {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    for class in CLASSES {
        for (verb, _) in VERBS {
            let _ = hkcu.delete_subkey_all(verb_key(class, verb));
        }
    }
}

/// What a helper copy of the app does for one entry. The outcome is told
/// by a notification: there is no window.
pub fn run(flag: &str, item: &Path) {
    let Some(data_dir) = dirs::data_local_dir().map(|dir| dir.join("BetterDrive")) else {
        return;
    };
    crate::i18n::apply(crate::settings::Settings::load(&data_dir).language);
    let name = item
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let told = match act(flag, item, &data_dir) {
        Ok(Some(text)) => text,
        Ok(None) => return,
        Err(e) => t!("error.prefix", message = e).into_owned(),
    };
    crate::windows::toast(&name, &told);
}

fn act(flag: &str, item: &Path, data_dir: &Path) -> Result<Option<String>, String> {
    let folder = dirs::home_dir()
        .ok_or_else(|| t!("error.no_data_dir").into_owned())?
        .join(bd_mount::folder_name(data_dir));
    let inside = item
        .strip_prefix(&folder)
        .map_err(|_| t!("error.folder_unavailable").into_owned())?;
    let path = inside.to_string_lossy().replace('\\', "/");
    let bridge = bd_ffi::Bridge::open(data_dir).map_err(|e| e.to_string())?;
    let op = if flag == COPY_LINK_FLAG {
        "share_link"
    } else {
        "web_url"
    };
    let reply: serde_json::Value = serde_json::from_str(&bridge.call(&json!({ "op": op, "path": path }).to_string()))
        .map_err(|e| e.to_string())?;
    let url = match reply["ok"]["url"].as_str() {
        Some(url) if !url.is_empty() => url.to_owned(),
        _ => {
            return Err(reply["message"]
                .as_str()
                .unwrap_or("no answer from OneDrive")
                .to_owned())
        }
    };
    if flag == COPY_LINK_FLAG {
        copy_text(&url)?;
        return Ok(Some(t!("item.link_copied").into_owned()));
    }
    // The default browser. Not `cmd /c start`: a link holds `&`.
    std::process::Command::new("rundll32")
        .args(["url.dll,FileProtocolHandler", &url])
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(None)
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
