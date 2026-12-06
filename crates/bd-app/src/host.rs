//! What the window asks of the system. Each platform provides its own; the
//! window itself knows neither Finder nor Explorer.

use std::path::PathBuf;

/// Titles of the menu bar (tray) menu, already translated.
#[derive(Clone)]
pub struct MenuLabels {
    pub show: String,
    pub folder: String,
    pub refresh: String,
    pub updates: String,
    pub quit: String,
}

pub trait Host: Send + Sync + 'static {
    /// Data folder, shared with the file manager extension.
    fn data_dir(&self) -> Result<PathBuf, String>;
    /// Application ID at Microsoft (public).
    fn client_id(&self) -> String;
    fn version(&self) -> String;
    /// Name of the system's file manager, as shown to the person.
    fn file_manager(&self) -> &'static str;

    /// Is the BetterDrive folder present in the file manager? `None`: unknown.
    fn folder_enabled(&self) -> Option<bool>;
    /// Adds or removes the folder. May wait: never call from the main thread.
    fn set_folder(&self, enabled: bool) -> Result<(), String>;
    /// Tells the file manager that something changed.
    fn signal(&self);
    /// Where the folder is on disk, when the host knows it.
    fn folder_path(&self) -> Option<PathBuf> {
        None
    }
    /// A problem met while serving the folder, reported once.
    fn take_trouble(&self) -> Option<String> {
        None
    }

    fn updates_available(&self) -> bool;
    fn check_updates(&self);

    fn launch_at_login(&self) -> bool;
    /// Returns the state actually in force after the request.
    fn set_launch_at_login(&self, wanted: bool) -> Result<bool, String>;

    /// Updates the menu bar icon: summary line, and alert state when writes were refused.
    fn set_menu(&self, summary: &str, alert: bool);
    /// Sets the titles of the menu bar menu (at launch and when the language changes).
    fn set_menu_labels(&self, _labels: &MenuLabels) {}
    /// The app has launched: the system can install its menu bar icon.
    fn ready(self: std::sync::Arc<Self>) {}
    /// Quit when the window closes? Not where the app lives in the menu bar.
    fn quit_on_close(&self) -> bool {
        false
    }
}

/// Host with no system behind it: runs the window alone, for development.
pub struct StubHost {
    pub data_dir: PathBuf,
}

impl Host for StubHost {
    fn data_dir(&self) -> Result<PathBuf, String> {
        std::fs::create_dir_all(&self.data_dir).map_err(|e| e.to_string())?;
        Ok(self.data_dir.clone())
    }
    fn client_id(&self) -> String {
        std::env::var("BD_CLIENT_ID").unwrap_or_default()
    }
    fn version(&self) -> String {
        format!("{} (dev)", env!("CARGO_PKG_VERSION"))
    }
    fn file_manager(&self) -> &'static str {
        if cfg!(target_os = "windows") {
            "Explorer"
        } else if cfg!(target_os = "macos") {
            "Finder"
        } else {
            "Files"
        }
    }
    fn folder_enabled(&self) -> Option<bool> {
        None
    }
    fn set_folder(&self, _: bool) -> Result<(), String> {
        Err(rust_i18n::t!("error.folder_unavailable").into_owned())
    }
    fn signal(&self) {}
    fn updates_available(&self) -> bool {
        false
    }
    fn check_updates(&self) {}
    fn launch_at_login(&self) -> bool {
        false
    }
    fn set_launch_at_login(&self, _: bool) -> Result<bool, String> {
        Err(rust_i18n::t!("error.login_item").into_owned())
    }
    fn set_menu(&self, _: &str, _: bool) {}
    fn quit_on_close(&self) -> bool {
        true
    }
}
