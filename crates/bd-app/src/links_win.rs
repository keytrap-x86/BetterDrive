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
            let backed_up = match hkcu.create_subkey(OWN_KEY) {
                Ok((own, _)) => match own.set_value(PREVIOUS_VALUE, &command) {
                    Ok(()) => true,
                    Err(err) => {
                        tracing::warn!(
                            path = OWN_KEY,
                            name = PREVIOUS_VALUE,
                            error = %err,
                            "failed to back up previous odopen command; skipping registration"
                        );
                        false
                    }
                },
                Err(err) => {
                    tracing::warn!(
                        path = OWN_KEY,
                        error = %err,
                        "failed to open BetterDrive registry key to back up odopen command; skipping registration"
                    );
                    false
                }
            };
            if !backed_up {
                return;
            }
        }
        _ => {}
    }
    match hkcu.create_subkey(SCHEME_KEY) {
        Ok((scheme, _)) => {
            if let Err(err) = scheme.set_value("", &"URL:OneDrive sync link") {
                tracing::warn!(
                    path = SCHEME_KEY,
                    name = "",
                    error = %err,
                    "failed to set odopen scheme description"
                );
            }
            if let Err(err) = scheme.set_value("URL Protocol", &"") {
                tracing::warn!(
                    path = SCHEME_KEY,
                    name = "URL Protocol",
                    error = %err,
                    "failed to set odopen URL Protocol"
                );
            }
        }
        Err(err) => {
            tracing::warn!(path = SCHEME_KEY, error = %err, "failed to create odopen scheme key");
        }
    }
    match hkcu.create_subkey(COMMAND_KEY) {
        Ok((command, _)) => {
            if let Err(err) = command.set_value("", &ours) {
                tracing::warn!(
                    path = COMMAND_KEY,
                    name = "",
                    error = %err,
                    "failed to set odopen command"
                );
            }
        }
        Err(err) => {
            tracing::warn!(path = COMMAND_KEY, error = %err, "failed to create odopen command key");
        }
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
    let restored = match previous {
        Some(command) => match hkcu.create_subkey(COMMAND_KEY) {
            Ok((key, _)) => match key.set_value("", &command) {
                Ok(()) => true,
                Err(err) => {
                    tracing::warn!(
                        path = COMMAND_KEY,
                        name = "",
                        error = %err,
                        "failed to restore previous odopen command"
                    );
                    false
                }
            },
            Err(err) => {
                tracing::warn!(
                    path = COMMAND_KEY,
                    error = %err,
                    "failed to open odopen command key for restore"
                );
                false
            }
        },
        None => match hkcu.delete_subkey_all(SCHEME_KEY) {
            Ok(()) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
            Err(err) => {
                tracing::warn!(
                    path = SCHEME_KEY,
                    error = %err,
                    "failed to delete odopen scheme key"
                );
                false
            }
        },
    };
    if restored {
        match hkcu.open_subkey_with_flags(OWN_KEY, winreg::enums::KEY_SET_VALUE) {
            Ok(own) => match own.delete_value(PREVIOUS_VALUE) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    tracing::warn!(
                        path = OWN_KEY,
                        name = PREVIOUS_VALUE,
                        error = %err,
                        "failed to delete saved odopen command"
                    );
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                tracing::warn!(
                    path = OWN_KEY,
                    error = %err,
                    "failed to open BetterDrive registry key to delete saved odopen command"
                );
            }
        }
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
