//! Windows: the "Sync" button of a SharePoint library opens an `odopen:`
//! link. Windows starts the program registered for that kind of link under
//! the person's registry key; OneDrive puts itself there. BetterDrive takes
//! the place once it is set up, and remembers what was there to give it back.

use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

/// Passed by the uninstaller: give the links back to what had them before.
pub const RELEASE_FLAG: &str = "--release-links";

const SCHEME_KEY: &str = r"Software\Classes\odopen";
const COMMAND_KEY: &str = r"Software\Classes\odopen\shell\open\command";
const OWN_KEY: &str = r"Software\BetterDrive";
const PREVIOUS_VALUE: &str = "SyncLinkCommand";

fn current(hkcu: &RegKey) -> Option<String> {
    hkcu.open_subkey(COMMAND_KEY)
        .ok()?
        .get_value::<String, _>("")
        .ok()
        .filter(|command| !command.is_empty())
}

fn is_ours(command: &str) -> bool {
    let lower = command.to_lowercase();
    lower.contains(r"\betterdrive.exe") || lower.contains(r"\betterdrive-app.exe")
}

/// Makes this copy of the app the one "Sync" links open.
pub fn take() {
    let Ok(exe) = std::env::current_exe() else { return };
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let ours = format!(r#""{}" "%1""#, exe.display());
    match current(&hkcu) {
        Some(command) if command == ours => return,
        Some(command) if !is_ours(&command) => {
            if let Ok((own, _)) = hkcu.create_subkey(OWN_KEY) {
                let _ = own.set_value(PREVIOUS_VALUE, &command);
            }
        }
        _ => {}
    }
    if let Ok((scheme, _)) = hkcu.create_subkey(SCHEME_KEY) {
        let _ = scheme.set_value("", &"URL:OneDrive sync link");
        let _ = scheme.set_value("URL Protocol", &"");
    }
    if let Ok((command, _)) = hkcu.create_subkey(COMMAND_KEY) {
        let _ = command.set_value("", &ours);
    }
}

/// Gives only the `odopen:` SharePoint "Sync" link registration back to OneDrive
/// (leaving BetterDrive's Explorer context menu and Office double-click hooks intact
/// while other BetterDrive folders remain mounted).
pub fn release_odopen_only() {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if !current(&hkcu).is_some_and(|command| is_ours(&command)) {
        return;
    }
    let previous = hkcu
        .open_subkey(OWN_KEY)
        .ok()
        .and_then(|own| own.get_value::<String, _>(PREVIOUS_VALUE).ok())
        .filter(|command| !command.is_empty());
    match previous {
        Some(command) => {
            if let Ok((key, _)) = hkcu.create_subkey(COMMAND_KEY) {
                let _ = key.set_value("", &command);
            }
        }
        None => {
            let _ = hkcu.delete_subkey_all(SCHEME_KEY);
        }
    }
    if let Ok(own) = hkcu.open_subkey_with_flags(OWN_KEY, winreg::enums::KEY_SET_VALUE) {
        let _ = own.delete_value(PREVIOUS_VALUE);
    }
}

/// Gives the links back: to the program that had them, or to whatever the
/// computer registers for everyone. Also removes BetterDrive's per-user
/// Office double-click hooks and any legacy COM registry entries.
pub fn release() {
    crate::explorer_win::release_context_menu();
    crate::explorer_win::release_office_double_click();
    release_odopen_only();
}
