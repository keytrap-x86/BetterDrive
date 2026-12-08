//! Windows: BetterDrive's entries in the menu Explorer shows for the files
//! and folders of the BetterDrive folder.
//!
//! "Free up space" and "Always keep on this device" are Windows' own, shown
//! for every folder served through Cloud Files. The five entries added here
//! (Share, Copy link, Manage access, View online, Version history) are
//! ordinary shell verbs kept under the person's registry key (no administrator
//! rights): each starts a short-lived copy of the app with a flag and the
//! item's path. Windows 11 lists such verbs under "Show more options"; the
//! first level of its menu only takes packaged apps.

use std::path::Path;
use std::sync::Mutex;

use rust_i18n::t;
use serde_json::json;
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

static REFRESH_LOCK: Mutex<()> = Mutex::new(());

/// Passed to a helper copy of the app with the path of an Office document:
/// open it directly in desktop Word/Excel/PowerPoint via the Office URI scheme
/// (`ms-word:` / `ms-excel:` / `ms-powerpoint:`) so native AutoSave & co-authoring turn on.
pub const OPEN_OFFICE_FLAG: &str = "--open-office";
/// Passed to a helper copy of the app with the path of an item: open the
/// OneDrive / SharePoint share dialog for that item.
pub const SHARE_FLAG: &str = "--share";
/// Passed to a helper copy of the app with the path of an item: put a
/// view-only sharing link in the clipboard.
pub const COPY_LINK_FLAG: &str = "--copy-link";
/// Passed to a helper copy of the app with the path of an item: open the
/// OneDrive / SharePoint manage-access dialog for that item.
pub const MANAGE_ACCESS_FLAG: &str = "--manage-access";
/// Passed to a helper copy of the app with the path of an item: open it on
/// the OneDrive website.
pub const VIEW_ONLINE_FLAG: &str = "--view-online";
/// Passed to a helper copy of the app with the path of an item: open its
/// version history on SharePoint / OneDrive.
pub const VERSION_HISTORY_FLAG: &str = "--version-history";

/// Files, then folders.
const CLASSES: [&str; 2] = ["*", "Directory"];

struct Verb {
    key: &'static str,
    flag: &'static str,
    /// Negative Win32 resource ID embedded in the executable by `build.rs` (`0` = app icon).
    icon_id: i32,
    /// Version history applies to files, not folders.
    files_only: bool,
    /// Restricts the verb to Microsoft Office document extensions.
    office_only: bool,
}

/// Ordered alphabetically by registry subkey so Explorer renders them in the
/// exact OneDrive menu order (with Open with AutoSave at the top for Office docs).
const VERBS: [Verb; 6] = [
    Verb {
        key: "BetterDrive.0.OpenOffice",
        flag: OPEN_OFFICE_FLAG,
        icon_id: 0,
        files_only: true,
        office_only: true,
    },
    Verb {
        key: "BetterDrive.1.Share",
        flag: SHARE_FLAG,
        icon_id: -3,
        files_only: false,
        office_only: false,
    },
    Verb {
        key: "BetterDrive.2.CopyLink",
        flag: COPY_LINK_FLAG,
        icon_id: -4,
        files_only: false,
        office_only: false,
    },
    Verb {
        key: "BetterDrive.3.ManageAccess",
        flag: MANAGE_ACCESS_FLAG,
        icon_id: -5,
        files_only: false,
        office_only: false,
    },
    Verb {
        key: "BetterDrive.4.ViewOnline",
        flag: VIEW_ONLINE_FLAG,
        icon_id: -6,
        files_only: false,
        office_only: false,
    },
    Verb {
        key: "BetterDrive.5.VersionHistory",
        flag: VERSION_HISTORY_FLAG,
        icon_id: -7,
        files_only: true,
        office_only: false,
    },
];

/// Old verb names from earlier versions, cleaned up on refresh.
const LEGACY_VERBS: [&str; 2] = ["BetterDrive.CopyLink", "BetterDrive.ViewOnline"];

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
        for verb in &VERBS {
            let _ = hkcu.delete_subkey_all(verb_key(class, verb.key));
        }
        for legacy in LEGACY_VERBS {
            let _ = hkcu.delete_subkey_all(verb_key(class, legacy));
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
    let inside_office = format!(
        r#"({inside}) AND (System.FileExtension:=".docx" OR System.FileExtension:=".docm" OR System.FileExtension:=".xlsx" OR System.FileExtension:=".xlsm" OR System.FileExtension:=".xlsb" OR System.FileExtension:=".pptx" OR System.FileExtension:=".pptm")"#
    );
    let labels = [
        t!("item.open_office"),
        t!("item.share"),
        t!("item.copy_link"),
        t!("item.manage_access"),
        t!("item.view_online"),
        t!("item.version_history"),
    ];
    for class in CLASSES {
        let is_dir = class == "Directory";
        for (verb, label) in VERBS.iter().zip(&labels) {
            if is_dir && verb.files_only {
                continue;
            }
            let Ok((key, _)) = hkcu.create_subkey(verb_key(class, verb.key)) else {
                continue;
            };
            let _ = key.set_value("MUIVerb", &label.to_string());
            let _ = key.set_value("Icon", &format!("{exe},{}", verb.icon_id));
            let applies = if verb.office_only { &inside_office } else { &inside };
            let _ = key.set_value("AppliesTo", applies);
            if let Ok((command, _)) = key.create_subkey("command") {
                let _ = command.set_value("", &format!(r#""{exe}" {} "%1""#, verb.flag));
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
    if flag == OPEN_OFFICE_FLAG {
        // Fast offline path via `state.db` + `UrlNamespace`, falling back to Graph `web_url`.
        if let Some(office_uri) = bd_ffi::office_integration::windows::office_open_uri_for_path(item) {
            open_url_shell(&office_uri)?;
            return Ok(None);
        }
    }
    // The account whose folder holds the item (case-insensitive on Windows).
    let (data_dir, inside) = accounts()
        .into_iter()
        .find_map(|(data_dir, folder)| Some((data_dir, strip_prefix_ci(item, &folder)?)))
        .ok_or_else(|| t!("error.folder_unavailable").into_owned())?;
    let path = inside.to_string_lossy().replace('\\', "/");
    let bridge = bd_ffi::Bridge::open(&data_dir).map_err(|e| e.to_string())?;
    if flag == OPEN_OFFICE_FLAG {
        let reply: serde_json::Value =
            serde_json::from_str(&bridge.call(&json!({ "op": "web_url", "path": path }).to_string()))
                .map_err(|e| e.to_string())?;
        let url = reply["ok"]["url"]
            .as_str()
            .filter(|u| u.starts_with("https://"))
            .ok_or_else(|| {
                reply["error"]
                    .as_str()
                    .unwrap_or("no answer from OneDrive")
                    .to_owned()
            })?;
        let name = item.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let target = bd_ffi::office_integration::core::build_office_open_uri(url, name)
            .unwrap_or_else(|| url.to_owned());
        open_url_shell(&target)?;
        return Ok(None);
    }
    if flag == COPY_LINK_FLAG {
        let reply: serde_json::Value =
            serde_json::from_str(&bridge.call(&json!({ "op": "share_link", "path": path }).to_string()))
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
        copy_text(&url)?;
        let msg = if reply["ok"]["scope"].as_str() == Some("organization") {
            t!("item.link_copied_org")
        } else {
            t!("item.link_copied")
        };
        return Ok(Some(msg.into_owned()));
    }
    let field = match flag {
        SHARE_FLAG => "share",
        MANAGE_ACCESS_FLAG => "manageAccess",
        VERSION_HISTORY_FLAG => "versionHistory",
        _ => "viewOnline",
    };
    let reply: serde_json::Value =
        serde_json::from_str(&bridge.call(&json!({ "op": "item_actions", "path": path }).to_string()))
            .map_err(|e| e.to_string())?;
    let url = match reply["ok"][field].as_str() {
        Some(url) if url.starts_with("https://") => url.to_owned(),
        _ => {
            return Err(reply["error"]
                .as_str()
                .unwrap_or("no answer from OneDrive")
                .to_owned())
        }
    };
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
