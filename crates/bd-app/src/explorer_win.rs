//! Windows: BetterDrive's cascading submenu in the Explorer context menu for
//! files and folders inside a BetterDrive folder.
//!
//! "Free up space" and "Always keep on this device" are Windows' own, shown
//! for every folder served through Cloud Files. BetterDrive groups its own
//! actions (Open with AutoSave, Share, Copy link, Manage access, View online,
//! Version history) into a single `BetterDrive ▸` submenu under HKCU (no
//! administrator rights) so the top-level Explorer menu stays clean. Windows 11
//! lists classic shell menus under "Show more options"; the first level of its
//! menu only takes packaged apps.

use std::path::Path;
use std::sync::Mutex;

use rust_i18n::t;
use serde_json::json;
use winreg::enums::{HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE};
use winreg::RegKey;

static REFRESH_LOCK: Mutex<()> = Mutex::new(());

/// Passed by our per-user Office double-click verb (`BetterDriveOpen`):
/// opens synced, unmodified BetterDrive Office files via `ms-word:` / `ms-excel:` /
/// `ms-powerpoint:` (AutoSave ON), and transparently delegates everything else
/// (files outside BetterDrive, 0-byte newly created files, unsynced local edits,
/// or offline PCs) to Windows' untouched `"open"` verb (`ShellExecuteW("open", path)`).
pub const OPEN_OFFICE_SMART_FLAG: &str = "--open-office-smart";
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
/// Passed to a detached helper copy of the app after launching an Office cloud URI:
/// waits briefly so Office loads first, then hydrates the local placeholder on disk.
pub const HYDRATE_FILE_FLAG: &str = "--hydrate-file";

/// Files, then folders.
const CLASSES: [&str; 2] = ["*", "Directory"];

struct Verb {
    key: &'static str,
    flag: &'static str,
    /// Negative Win32 resource ID embedded in the executable by `build.rs` (`-8` = cloud-only icon).
    icon_id: i32,
    /// Version history applies to files, not folders.
    files_only: bool,
}

/// Ordered alphabetically by registry subkey so Explorer renders them in the
/// exact OneDrive menu order.
const VERBS: [Verb; 5] = [
    Verb {
        key: "BetterDrive.1.Share",
        flag: SHARE_FLAG,
        icon_id: -3,
        files_only: false,
    },
    Verb {
        key: "BetterDrive.2.CopyLink",
        flag: COPY_LINK_FLAG,
        icon_id: -4,
        files_only: false,
    },
    Verb {
        key: "BetterDrive.3.ManageAccess",
        flag: MANAGE_ACCESS_FLAG,
        icon_id: -5,
        files_only: false,
    },
    Verb {
        key: "BetterDrive.4.ViewOnline",
        flag: VIEW_ONLINE_FLAG,
        icon_id: -6,
        files_only: false,
    },
    Verb {
        key: "BetterDrive.5.VersionHistory",
        flag: VERSION_HISTORY_FLAG,
        icon_id: -7,
        files_only: true,
    },
];

/// Top-level cascading submenu key under `HKCU\Software\Classes\<class>\shell\`.
const SUBMENU_KEY: &str = "BetterDrive";

/// Old verb names from earlier versions, retroactively cleaned up on refresh and uninstall.
const LEGACY_VERBS: [&str; 3] = [
    "BetterDrive.0.OpenOffice",
    "BetterDrive.CopyLink",
    "BetterDrive.ViewOnline",
];

const OFFICE_DOUBLE_CLICK_VERB: &str = "BetterDriveOpen";
const OWN_REG_KEY: &str = r"Software\BetterDrive";
const HOOKED_OFFICE_PROGIDS_VALUE: &str = "HookedOfficeProgIds";

/// Modern Microsoft Office OOXML ProgIds eligible for per-user AutoSave double-click.
/// Only registered when Microsoft Office is actually installed and owns the extension.
const OFFICE_PROGIDS: &[(&str, &str, &str, &str)] = &[
    (".docx", "Word.Document.12", "winword.exe", "ms-word"),
    (".docm", "Word.DocumentMacroEnabled.12", "winword.exe", "ms-word"),
    (".xlsx", "Excel.Sheet.12", "excel.exe", "ms-excel"),
    (".xlsm", "Excel.SheetMacroEnabled.12", "excel.exe", "ms-excel"),
    (".xlsb", "Excel.SheetBinaryMacroEnabled.12", "excel.exe", "ms-excel"),
    (".pptx", "PowerPoint.Show.12", "powerpnt.exe", "ms-powerpoint"),
    (
        ".pptm",
        "PowerPoint.ShowMacroEnabled.12",
        "powerpnt.exe",
        "ms-powerpoint",
    ),
];

fn verb_key(class: &str, verb: &str) -> String {
    format!(r"Software\Classes\{class}\shell\{verb}")
}

fn submenu_verb_key(class: &str, verb: &str) -> String {
    format!(r"Software\Classes\{class}\shell\{SUBMENU_KEY}\shell\{verb}")
}

fn warn_reg_set(res: std::io::Result<()>, path: &str, name: &str) -> bool {
    match res {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(path, name, error = %err, "registry set_value failed");
            false
        }
    }
}

fn warn_reg_delete(res: std::io::Result<()>, op: &str, path: &str) -> bool {
    match res {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => {
            tracing::warn!(op, path, error = %err, "registry delete failed");
            false
        }
    }
}

fn delete_context_menu_keys(hkcu: &RegKey) -> bool {
    let mut removed = false;
    // Sweep `*`, `Directory`, and `AllFilesystemObjects` retroactively so any
    // top-level `BetterDrive.*` verbs left behind by older versions are always removed.
    for class in ["*", "Directory", "AllFilesystemObjects"] {
        let shell_path = format!(r"Software\Classes\{class}\shell");
        if let Ok(shell_key) = hkcu.open_subkey_with_flags(&shell_path, KEY_READ | KEY_WRITE) {
            let stale: Vec<String> = shell_key
                .enum_keys()
                .flatten()
                .filter(|name| {
                    name.eq_ignore_ascii_case(SUBMENU_KEY)
                        || name
                            .get(..SUBMENU_KEY.len() + 1)
                            .is_some_and(|p| p.eq_ignore_ascii_case("BetterDrive."))
                })
                .collect();
            for sub in stale {
                let full_path = format!(r"{shell_path}\{sub}");
                if warn_reg_delete(shell_key.delete_subkey_all(&sub), "delete_subkey_all", &full_path) {
                    removed = true;
                }
            }
        }
        // Fallback explicit cleanup in case enumeration lacked permissions or subkey casing varied.
        let submenu_path = verb_key(class, SUBMENU_KEY);
        if warn_reg_delete(
            hkcu.delete_subkey_all(&submenu_path),
            "delete_subkey_all",
            &submenu_path,
        ) {
            removed = true;
        }
        for verb in &VERBS {
            let path = verb_key(class, verb.key);
            if warn_reg_delete(hkcu.delete_subkey_all(&path), "delete_subkey_all", &path) {
                removed = true;
            }
        }
        for legacy in LEGACY_VERBS {
            let path = verb_key(class, legacy);
            if warn_reg_delete(hkcu.delete_subkey_all(&path), "delete_subkey_all", &path) {
                removed = true;
            }
        }
    }
    removed
}

/// Removes BetterDrive's Explorer context submenu (and any legacy top-level verbs).
/// Called during uninstall (`--release-links`).
pub fn release_context_menu() {
    crate::status_ui_win::unregister();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if delete_context_menu_keys(&hkcu) {
        tracing::info!(target: "bd::explorer_win", "removed Explorer context menu entries");
        notify_shell_assoc_changed();
    }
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
    bd_ffi::office_integration::windows::cleanup_legacy_office_registries();
    crate::status_ui_win::register();
    let folders: Vec<_> = accounts()
        .into_iter()
        .filter(|(data_dir, _)| bd_mount::is_registered(data_dir))
        .map(|(_, folder)| folder)
        .collect();
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let removed_old = delete_context_menu_keys(&hkcu);
    let Ok(exe) = std::env::current_exe() else {
        if removed_old {
            notify_shell_assoc_changed();
        }
        return;
    };
    if folders.is_empty() {
        release_office_double_click();
        if removed_old {
            tracing::debug!(target: "bd::explorer_win", "cleared Explorer context menu (no mounted folders)");
            notify_shell_assoc_changed();
        }
        return;
    }
    tracing::debug!(target: "bd::explorer_win", folders = folders.len(), "refreshing Explorer context menu");
    let exe = exe.display().to_string();
    // Only inside the BetterDrive folders: "path starts with".
    let inside = folders
        .iter()
        .map(|folder| {
            let trimmed = folder.to_string_lossy();
            let trimmed = trimmed.trim_end_matches(['\\', '/']);
            format!(r#"System.ItemPathDisplay:~<"{trimmed}\""#)
        })
        .collect::<Vec<_>>()
        .join(" OR ");
    let labels = [
        t!("item.share"),
        t!("item.copy_link"),
        t!("item.manage_access"),
        t!("item.view_online"),
        t!("item.version_history"),
    ];
    for class in CLASSES {
        let is_dir = class == "Directory";
        let parent_path = verb_key(class, SUBMENU_KEY);
        let parent = match hkcu.create_subkey(&parent_path) {
            Ok((key, _)) => key,
            Err(err) => {
                tracing::warn!(path = %parent_path, error = %err, "failed to create Explorer submenu registry key");
                continue;
            }
        };
        warn_reg_set(parent.set_value("MUIVerb", &"BetterDrive"), &parent_path, "MUIVerb");
        warn_reg_set(parent.set_value("Icon", &format!("{exe},-8")), &parent_path, "Icon");
        // Empty `SubCommands` tells Explorer to populate this cascading submenu from `.\shell\*`.
        warn_reg_set(parent.set_value("SubCommands", &""), &parent_path, "SubCommands");
        warn_reg_set(parent.set_value("AppliesTo", &inside), &parent_path, "AppliesTo");
        for (verb, label) in VERBS.iter().zip(&labels) {
            if is_dir && verb.files_only {
                continue;
            }
            let item_path = submenu_verb_key(class, verb.key);
            let key = match hkcu.create_subkey(&item_path) {
                Ok((key, _)) => key,
                Err(err) => {
                    tracing::warn!(path = %item_path, error = %err, "failed to create Explorer verb registry key");
                    continue;
                }
            };
            warn_reg_set(key.set_value("MUIVerb", &label.to_string()), &item_path, "MUIVerb");
            warn_reg_set(
                key.set_value("Icon", &format!("{exe},{}", verb.icon_id)),
                &item_path,
                "Icon",
            );
            let cmd_path = format!(r"{item_path}\command");
            match key.create_subkey("command") {
                Ok((command, _)) => {
                    warn_reg_set(
                        command.set_value("", &format!(r#""{exe}" {} "%1""#, verb.flag)),
                        &cmd_path,
                        "",
                    );
                }
                Err(err) => {
                    tracing::warn!(path = %cmd_path, error = %err, "failed to create Explorer verb command key");
                }
            }
        }
    }
    let open_label = t!("item.open");
    register_office_double_click(&exe, &inside, &open_label);
    notify_shell_assoc_changed();
}

fn progid_is_ms_office(hkcr: &RegKey, hklm: &RegKey, progid: &str, exe_hint: &str) -> bool {
    for (root, path) in [
        (hkcr, format!(r"{progid}\shell\Open\command")),
        (hkcr, format!(r"{progid}\shell\open\command")),
        (hklm, format!(r"Software\Classes\{progid}\shell\Open\command")),
        (hklm, format!(r"Software\Classes\{progid}\shell\open\command")),
    ] {
        if let Ok(k) = root.open_subkey_with_flags(&path, KEY_READ) {
            if let Ok(cmd) = k.get_value::<String, _>("") {
                if cmd.to_ascii_lowercase().contains(exe_hint) {
                    return true;
                }
            }
        }
    }
    false
}

fn format_progid_applies_to(inside_applies_to: &str, exts: &[&str]) -> String {
    if exts.is_empty() {
        return inside_applies_to.to_owned();
    }
    let ext_clause = exts
        .iter()
        .map(|ext| format!(r#"System.FileExtension:="{ext}""#))
        .collect::<Vec<_>>()
        .join(" OR ");
    format!("({inside_applies_to}) AND ({ext_clause})")
}

fn load_hooked_progids(hkcu: &RegKey) -> Vec<String> {
    hkcu.open_subkey_with_flags(OWN_REG_KEY, KEY_READ)
        .ok()
        .and_then(|own| own.get_value::<String, _>(HOOKED_OFFICE_PROGIDS_VALUE).ok())
        .map(|raw| {
            raw.lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn save_hooked_progids(hkcu: &RegKey, progids: &[String]) {
    if progids.is_empty() {
        match hkcu.open_subkey_with_flags(OWN_REG_KEY, KEY_WRITE) {
            Ok(own) => {
                let value_path = format!(r"{OWN_REG_KEY}\{HOOKED_OFFICE_PROGIDS_VALUE}");
                warn_reg_delete(
                    own.delete_value(HOOKED_OFFICE_PROGIDS_VALUE),
                    "delete_value",
                    &value_path,
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(path = OWN_REG_KEY, error = %err, "failed to open BetterDrive registry key to clear hooked ProgIds");
            }
        }
        return;
    }
    match hkcu.create_subkey(OWN_REG_KEY) {
        Ok((own, _)) => {
            let joined = progids.join("\n");
            warn_reg_set(
                own.set_value(HOOKED_OFFICE_PROGIDS_VALUE, &joined),
                OWN_REG_KEY,
                HOOKED_OFFICE_PROGIDS_VALUE,
            );
        }
        Err(err) => {
            tracing::warn!(path = OWN_REG_KEY, error = %err, "failed to create BetterDrive registry key for hooked ProgIds");
        }
    }
}

/// Registers our per-user `BetterDriveOpen` default verb on the active Microsoft Office
/// OOXML ProgIds (including custom `UserChoiceLatest` / `UserChoice` mappings such as
/// `Applications\POWERPNT.EXE`, `Applications\WINWORD.EXE`, `Applications\EXCEL.EXE`, or
/// Store/MSIX Office ProgIds when they invoke Microsoft Office) so double-clicking synced
/// Office files inside BetterDrive opens them directly with AutoSave ON, while files outside
/// BetterDrive (or non-OOXML / 0-byte / unsynced / offline files) delegate transparently to `"open"`.
fn register_office_double_click(exe: &str, inside_applies_to: &str, label: &str) {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let hkcr = RegKey::predef(HKEY_CLASSES_ROOT);

    // Group active Office ProgIds -> list of modern OOXML extensions they handle,
    // preserving discovery order (case-insensitive deduplication).
    let mut active: Vec<(String, Vec<&'static str>)> = Vec::new();
    for &(ext, default_progid, exe_hint, scheme) in OFFICE_PROGIDS {
        // Require the Office URI scheme (`ms-word:` / `ms-excel:` / `ms-powerpoint:`) to exist.
        if hkcr.open_subkey_with_flags(scheme, KEY_READ).is_err() {
            continue;
        }
        // Respect the user's explicit default app if they chose LibreOffice / WPS / etc.,
        // while honoring custom Microsoft Office ProgIds like `Applications\POWERPNT.EXE`.
        // Check both Windows 11 24H2 `UserChoiceLatest\ProgId` and classic `UserChoice`.
        let chosen = [
            format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\{ext}\UserChoiceLatest\ProgId"),
            format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\{ext}\UserChoice"),
        ]
        .into_iter()
        .find_map(|p| {
            hkcu.open_subkey_with_flags(&p, KEY_READ)
                .ok()
                .and_then(|k| k.get_value::<String, _>("ProgId").ok())
                .filter(|s| !s.is_empty())
        });
        let target_progid = match chosen {
            Some(ref c) if progid_is_ms_office(&hkcr, &hklm, c, exe_hint) => c.clone(),
            Some(_) => continue,
            None => {
                let hkcr_default = hkcr
                    .open_subkey_with_flags(ext, KEY_READ)
                    .ok()
                    .and_then(|k| k.get_value::<String, _>("").ok())
                    .filter(|s| !s.is_empty());
                match hkcr_default {
                    Some(ref c) if progid_is_ms_office(&hkcr, &hklm, c, exe_hint) => c.clone(),
                    Some(_) => continue,
                    None if progid_is_ms_office(&hkcr, &hklm, default_progid, exe_hint) => default_progid.to_owned(),
                    None => continue,
                }
            }
        };
        if let Some((_, exts)) = active.iter_mut().find(|(p, _)| p.eq_ignore_ascii_case(&target_progid)) {
            if !exts.contains(&ext) {
                exts.push(ext);
            }
        } else {
            active.push((target_progid, vec![ext]));
        }
    }

    // Clean up any previously hooked or default ProgId that is no longer active.
    let mut stale_candidates = load_hooked_progids(&hkcu);
    for &(_, default_progid, _, _) in OFFICE_PROGIDS {
        if !stale_candidates.iter().any(|p| p.eq_ignore_ascii_case(default_progid)) {
            stale_candidates.push(default_progid.to_owned());
        }
    }
    for old_progid in &stale_candidates {
        if !active.iter().any(|(p, _)| p.eq_ignore_ascii_case(old_progid)) {
            cleanup_progid_hook(&hkcu, old_progid);
        }
    }

    let mut hooked = Vec::new();
    for (progid, exts) in &active {
        let shell_path = format!(r"Software\Classes\{progid}\shell");
        let shell_key = match hkcu.create_subkey(&shell_path) {
            Ok((key, _)) => key,
            Err(err) => {
                tracing::warn!(path = %shell_path, error = %err, "failed to create Office ProgId shell key");
                continue;
            }
        };
        // Save any pre-existing non-BetterDrive default verb so uninstall/disable restores it.
        if let Ok(existing) = shell_key.get_value::<String, _>("") {
            if !existing.is_empty() && !existing.eq_ignore_ascii_case(OFFICE_DOUBLE_CLICK_VERB) {
                let backup_name = format!("PrevVerb_{progid}");
                let backed_up = match hkcu.create_subkey(OWN_REG_KEY) {
                    Ok((own, _)) => warn_reg_set(own.set_value(&backup_name, &existing), OWN_REG_KEY, &backup_name),
                    Err(err) => {
                        tracing::warn!(
                            path = OWN_REG_KEY,
                            name = %backup_name,
                            error = %err,
                            "failed to open BetterDrive registry key to back up previous Office verb"
                        );
                        false
                    }
                };
                if !backed_up {
                    tracing::warn!(
                        progid = %progid,
                        "skipping Office double-click hook because backing up previous default verb failed"
                    );
                    continue;
                }
            }
        }
        let verb_path = format!(r"{shell_path}\{OFFICE_DOUBLE_CLICK_VERB}");
        let verb_key = match shell_key.create_subkey(OFFICE_DOUBLE_CLICK_VERB) {
            Ok((key, _)) => key,
            Err(err) => {
                tracing::warn!(path = %verb_path, error = %err, "failed to create Office double-click verb key");
                continue;
            }
        };
        let applies_to = format_progid_applies_to(inside_applies_to, exts);
        warn_reg_set(verb_key.set_value("MUIVerb", &label), &verb_path, "MUIVerb");
        let icon_path = format!(r"{verb_path}\Icon");
        warn_reg_delete(verb_key.delete_value("Icon"), "delete_value", &icon_path);
        warn_reg_set(verb_key.set_value("AppliesTo", &applies_to), &verb_path, "AppliesTo");
        warn_reg_set(
            verb_key.set_value("DefaultAppliesTo", &applies_to),
            &verb_path,
            "DefaultAppliesTo",
        );
        let cmd_path = format!(r"{verb_path}\command");
        match verb_key.create_subkey("command") {
            Ok((cmd_key, _)) => {
                warn_reg_set(
                    cmd_key.set_value("", &format!(r#""{exe}" {OPEN_OFFICE_SMART_FLAG} "%1""#)),
                    &cmd_path,
                    "",
                );
            }
            Err(err) => {
                tracing::warn!(path = %cmd_path, error = %err, "failed to create Office double-click command key");
            }
        }
        warn_reg_set(shell_key.set_value("", &OFFICE_DOUBLE_CLICK_VERB), &shell_path, "");
        hooked.push(progid.clone());
    }
    save_hooked_progids(&hkcu, &hooked);
    if !hooked.is_empty() {
        bd_activity::log_info(
            "office",
            "AutoSave",
            format!("Registered Office AutoSave hook for: {}", hooked.join(", ")),
        );
    }
}

/// Removes all `BetterDriveOpen` Office ProgId hooks and restores any previous default verbs.
/// Called on uninstall (`--release-links`) and whenever no BetterDrive folders remain.
pub fn release_office_double_click() {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let mut changed = false;
    let mut targets = load_hooked_progids(&hkcu);
    for &(_, progid, _, _) in OFFICE_PROGIDS {
        if !targets.iter().any(|p| p.eq_ignore_ascii_case(progid)) {
            targets.push(progid.to_owned());
        }
    }
    for progid in &targets {
        if cleanup_progid_hook(&hkcu, progid) {
            changed = true;
        }
    }
    save_hooked_progids(&hkcu, &[]);
    bd_ffi::office_integration::windows::cleanup_legacy_office_registries();
    if changed {
        notify_shell_assoc_changed();
    }
}

fn cleanup_progid_hook(hkcu: &RegKey, progid: &str) -> bool {
    let shell_path = format!(r"Software\Classes\{progid}\shell");
    let Ok(shell_key) = hkcu.open_subkey_with_flags(&shell_path, KEY_READ | KEY_WRITE) else {
        return false;
    };
    let mut changed = false;
    let verb_path = format!(r"{shell_path}\{OFFICE_DOUBLE_CLICK_VERB}");
    if warn_reg_delete(
        shell_key.delete_subkey_all(OFFICE_DOUBLE_CLICK_VERB),
        "delete_subkey_all",
        &verb_path,
    ) {
        changed = true;
    }
    let prev_name = format!("PrevVerb_{progid}");
    let mut remove_backup = true;
    if shell_key
        .get_value::<String, _>("")
        .is_ok_and(|v| v.eq_ignore_ascii_case(OFFICE_DOUBLE_CLICK_VERB))
    {
        let prev = hkcu
            .open_subkey_with_flags(OWN_REG_KEY, KEY_READ)
            .ok()
            .and_then(|own| own.get_value::<String, _>(&prev_name).ok())
            .filter(|s| !s.is_empty());
        match prev {
            Some(v) => {
                if warn_reg_set(shell_key.set_value("", &v), &shell_path, "") {
                    changed = true;
                } else {
                    remove_backup = false;
                }
            }
            None => {
                if warn_reg_delete(shell_key.delete_value(""), "delete_value", &shell_path) {
                    changed = true;
                }
            }
        }
    }
    if remove_backup {
        match hkcu.open_subkey_with_flags(OWN_REG_KEY, KEY_WRITE) {
            Ok(own) => {
                let backup_path = format!(r"{OWN_REG_KEY}\{prev_name}");
                warn_reg_delete(own.delete_value(&prev_name), "delete_value", &backup_path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(
                    path = OWN_REG_KEY,
                    name = %prev_name,
                    error = %err,
                    "failed to open BetterDrive registry key to delete saved Office verb"
                );
            }
        }
    }
    // Remove empty `shell` / `<ProgId>` HKCU subkeys so nothing is left behind.
    let shell_empty = shell_key.enum_keys().next().is_none() && shell_key.enum_values().next().is_none();
    drop(shell_key);
    if shell_empty {
        warn_reg_delete(hkcu.delete_subkey(&shell_path), "delete_subkey", &shell_path);
        let progid_path = format!(r"Software\Classes\{progid}");
        if let Ok(pk) = hkcu.open_subkey_with_flags(&progid_path, KEY_READ) {
            if pk.enum_keys().next().is_none() && pk.enum_values().next().is_none() {
                drop(pk);
                warn_reg_delete(hkcu.delete_subkey(&progid_path), "delete_subkey", &progid_path);
            }
        }
    }
    changed
}

fn notify_shell_assoc_changed() {
    use windows_sys::Win32::UI::Shell::{SHChangeNotify, SHCNE_ASSOCCHANGED, SHCNF_IDLIST};
    // SAFETY: Standard Win32 notification with null item pointers for `SHCNE_ASSOCCHANGED`.
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST,
            std::ptr::null(),
            std::ptr::null(),
        );
    }
}

fn log_office_open(msg: &str) {
    use std::io::Write as _;
    if !std::env::var_os("BD_OFFICE_OPEN_LOG").is_some_and(|v| v == "1") {
        return;
    }
    let Some((root, _)) = places() else { return };
    let path = root.join("office-open.log");
    let truncate = std::fs::metadata(&path).is_ok_and(|m| m.len() > 32 * 1024);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    if let Ok(mut f) = opts.open(&path) {
        let _ = writeln!(f, "{msg}");
    }
}

/// Seeds a brand-new 0-byte `.docx`/`.xlsx`/`.pptx` file (created via Explorer
/// "Right-click → New") with a minimal valid blank OOXML archive and uploads it
/// synchronously so desktop Office opens it with AutoSave & co-authoring ON on
/// the very first double-click instead of waiting for a manual save/close cycle.
fn seed_and_upload_new_office_file(data_dir: &Path, rel: &Path, item: &Path) -> bool {
    let Some(name) = item.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Ok(meta) = std::fs::symlink_metadata(item) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    if meta.len() == 0 {
        let Some(blank) = bd_model::ooxml::blank_ooxml_for_name(name) else {
            return false;
        };
        if std::fs::write(item, &blank).is_err() {
            return false;
        }
    }
    let Ok(bridge) = bd_ffi::Bridge::open(data_dir) else {
        return false;
    };
    let root_reply: serde_json::Value = match serde_json::from_str(&bridge.call(r#"{"op":"root"}"#)) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let Some(mut parent_id) = root_reply["ok"]["id"].as_str().map(str::to_owned) else {
        return false;
    };
    if let Some(parent_rel) = rel.parent() {
        for comp in parent_rel.components() {
            let seg = comp.as_os_str().to_string_lossy();
            if seg.is_empty() {
                continue;
            }
            let child_req = json!({ "op": "child", "parent": parent_id, "name": seg }).to_string();
            let child_reply: serde_json::Value = match serde_json::from_str(&bridge.call(&child_req)) {
                Ok(v) => v,
                Err(_) => return false,
            };
            let Some(next_id) = child_reply["ok"]["id"].as_str() else {
                return false;
            };
            parent_id = next_id.to_owned();
        }
    }
    let create_req = json!({
        "op": "create_file",
        "parent": parent_id,
        "name": name,
        "src": item.to_string_lossy(),
    })
    .to_string();
    let create_reply: serde_json::Value = match serde_json::from_str(&bridge.call(&create_req)) {
        Ok(v) => v,
        Err(_) => return false,
    };
    create_reply.get("ok").is_some() || create_reply["code"].as_str() == Some("name_taken")
}

fn hydrate_after_office_open(item: &Path) {
    use std::os::windows::fs::MetadataExt as _;
    use std::os::windows::process::CommandExt as _;
    use std::process::{Command, Stdio};

    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;

    let Ok(meta) = std::fs::symlink_metadata(item) else {
        return;
    };
    if !meta.is_file() || meta.file_attributes() & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS == 0 {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let _ = Command::new(exe)
        .args([HYDRATE_FILE_FLAG])
        .arg(item)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
}

/// Deferred hydration entry point (`--hydrate-file <path>`): waits briefly so desktop
/// Office opens from SharePoint at full speed before downloading the local copy.
pub fn hydrate_file_deferred(item: &Path) {
    std::thread::sleep(std::time::Duration::from_secs(2));
    match bd_mount::hydrate_placeholder(item) {
        Ok(true) => {
            tracing::info!(
                target: "bd::office",
                path = %item.display(),
                "hydrated Office placeholder after cloud open"
            );
            log_office_open(&format!("HYDRATED \"{}\"", item.display()));
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(
                target: "bd::office",
                path = %item.display(),
                err = %err,
                "failed to hydrate Office placeholder after cloud open"
            );
            log_office_open(&format!("HYDRATE_ERR \"{}\" ({err})", item.display()));
        }
    }
}

/// Smart double-click handler (`--open-office-smart <path>`):
/// - For synced, unmodified (or cloud-only) Office files inside a registered BetterDrive folder:
///   opens directly in desktop Word/Excel/PowerPoint via `ms-word:`/`ms-excel:`/`ms-powerpoint:`
///   so native AutoSave & co-authoring turn on immediately.
/// - For brand-new 0-byte (or freshly created, not-yet-uploaded) `.docx`/`.xlsx`/`.pptx` files:
///   seeds a minimal valid blank OOXML archive if 0 bytes, uploads it immediately, and opens
///   the cloud URI so AutoSave & co-authoring work on the very first open.
/// - For everything else (files outside BetterDrive, unsynced local edits, or offline PCs):
///   transparently invokes Windows' untouched `"open"` verb so the file opens locally
///   with zero risk of losing unsynced edits or breaking non-BetterDrive files.
pub fn open_office_smart(item: &Path) {
    if let Some((data_dir, folder, rel)) = accounts().into_iter().find_map(|(data_dir, folder)| {
        if !bd_mount::is_registered(&data_dir) {
            return None;
        }
        let rel = strip_prefix_ci(item, &folder)?;
        Some((data_dir, folder, rel))
    }) {
        let cloud_in_sync = bd_mount::is_placeholder_in_sync(item);
        let mut decision = bd_ffi::office_integration::windows::resolve_office_open_uri_with_sync_state(
            &data_dir,
            &folder,
            item,
            cloud_in_sync,
        );
        if matches!(
            decision,
            bd_ffi::office_integration::windows::OfficeOpenDecision::OpenLocal("zero_bytes_local" | "not_in_db")
        ) && seed_and_upload_new_office_file(&data_dir, &rel, item)
        {
            decision = bd_ffi::office_integration::windows::resolve_office_open_uri_with_sync_state(
                &data_dir, &folder, item, true,
            );
        }
        match decision {
            bd_ffi::office_integration::windows::OfficeOpenDecision::OpenCloudUri(uri) => match open_url_shell(&uri) {
                Ok(()) => {
                    tracing::info!(
                        target: "bd::office",
                        mode = "cloud",
                        path = %item.display(),
                        "opened Office document via SharePoint URI"
                    );
                    log_office_open(&format!("CLOUD \"{}\" => \"{uri}\"", item.display()));
                    hydrate_after_office_open(item);
                    return;
                }
                Err(e) => {
                    log_office_open(&format!("CLOUD_ERR \"{}\" ({e}) => fallback local", item.display()));
                }
            },
            bd_ffi::office_integration::windows::OfficeOpenDecision::OpenLocal(reason) => {
                tracing::info!(
                    target: "bd::office",
                    mode = "local",
                    reason,
                    path = %item.display(),
                    "falling back to local Office open"
                );
                log_office_open(&format!("LOCAL({reason}) \"{}\"", item.display()));
            }
        }
    }
    // Always fall back to the untouched `"open"` verb on the local file path (never recurses
    // into `BetterDriveOpen`, and preserves native Office flags/DDE).
    let _ = open_url_shell(&item.to_string_lossy());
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
    let matches = item_comps.iter().zip(&folder_comps).all(|(a, b)| {
        a.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
    });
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
    let (data_dir, folder, inside) = accounts()
        .into_iter()
        .find_map(|(data_dir, folder)| {
            let rel = strip_prefix_ci(item, &folder)?;
            Some((data_dir, folder, rel))
        })
        .ok_or_else(|| t!("error.folder_unavailable").into_owned())?;
    if flag == OPEN_OFFICE_FLAG {
        // Fast offline path via `state.db` + `UrlNamespace` (protecting 0-byte / unsynced files),
        // falling back to Graph `web_url` ONLY when offline resolution lacks cached metadata.
        let cloud_in_sync = bd_mount::is_placeholder_in_sync(item);
        match bd_ffi::office_integration::windows::resolve_office_open_uri_with_sync_state(
            &data_dir,
            &folder,
            item,
            cloud_in_sync,
        ) {
            bd_ffi::office_integration::windows::OfficeOpenDecision::OpenCloudUri(office_uri) => {
                open_url_shell(&office_uri)?;
                hydrate_after_office_open(item);
                return Ok(None);
            }
            bd_ffi::office_integration::windows::OfficeOpenDecision::OpenLocal(
                "unsynced_local_edits" | "zero_bytes_local" | "zero_bytes_remote" | "not_office_ext",
            ) => {
                // Never bypass unsynced local edits or brand-new 0-byte files by opening a stale cloud copy.
                open_url_shell(&item.to_string_lossy())?;
                return Ok(None);
            }
            bd_ffi::office_integration::windows::OfficeOpenDecision::OpenLocal(_) => {}
        }
    }
    let path = inside.to_string_lossy().replace('\\', "/");
    let bridge = bd_ffi::Bridge::open(&data_dir).map_err(|e| e.to_string())?;
    if flag == OPEN_OFFICE_FLAG {
        let reply: serde_json::Value =
            serde_json::from_str(&bridge.call(&json!({ "op": "web_url", "path": path }).to_string()))
                .map_err(|e| e.to_string())?;
        let url = reply["ok"]["url"]
            .as_str()
            .filter(|u| u.starts_with("https://"))
            .ok_or_else(|| reply["error"].as_str().unwrap_or("no answer from OneDrive").to_owned())?;
        let name = item.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        let target =
            bd_ffi::office_integration::core::build_office_open_uri(url, name).unwrap_or_else(|| url.to_owned());
        open_url_shell(&target)?;
        hydrate_after_office_open(item);
        return Ok(None);
    }
    if flag == COPY_LINK_FLAG {
        let reply: serde_json::Value =
            serde_json::from_str(&bridge.call(&json!({ "op": "share_link", "path": path }).to_string()))
                .map_err(|e| e.to_string())?;
        let url = match reply["ok"]["url"].as_str() {
            Some(url) if url.starts_with("https://") => url.to_owned(),
            _ => return Err(reply["error"].as_str().unwrap_or("no answer from OneDrive").to_owned()),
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
        _ => return Err(reply["error"].as_str().unwrap_or("no answer from OneDrive").to_owned()),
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
