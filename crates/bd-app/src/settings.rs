//! Choices the person makes about the app itself. Stored as `settings.json`
//! in the data folder.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::i18n::Language;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    /// Follow the system's light or dark appearance.
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: Appearance,
    pub language: Language,
    /// The first-run setup was completed on this computer.
    pub onboarded: bool,
    /// Notify when changes could not be sent to OneDrive.
    pub notify_refused: bool,
    /// Notify when the sign-in has expired.
    pub notify_sign_in: bool,
    /// Notify once a day while syncing is paused.
    pub notify_paused: bool,
    /// Where the settings are saved. `None`: not saved (demo).
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: Appearance::default(),
            language: Language::default(),
            onboarded: false,
            notify_refused: true,
            notify_sign_in: true,
            notify_paused: true,
            path: None,
        }
    }
}

impl Settings {
    /// Reads the settings of a data folder. Missing or unreadable file: defaults.
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join("settings.json");
        let mut settings: Settings = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        settings.path = Some(path);
        settings
    }

    /// The settings as a further account sees them: the app's own choices
    /// (language, appearance, notifications) come from the shared folder, and
    /// only "was this account set up" is the account's.
    pub fn load_for_account(data_dir: &Path) -> Self {
        let own = Self::load(data_dir);
        let mut settings = Self::load(&bd_ffi::profiles::shared_dir(data_dir));
        settings.onboarded = own.onboarded;
        settings.path = own.path;
        settings
    }

    /// Development overrides: `BD_LANG` (en, fr) and `BD_THEME` (light, dark).
    pub fn with_overrides(mut self) -> Self {
        let parse = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|v| format!("\"{}\"", v.to_ascii_lowercase()))
        };
        if let Some(language) = parse("BD_LANG").and_then(|v| serde_json::from_str(&v).ok()) {
            self.language = language;
        }
        if let Some(appearance) = parse("BD_THEME").and_then(|v| serde_json::from_str(&v).ok()) {
            self.appearance = appearance;
        }
        self
    }

    /// Saving is best effort, written atomically via a temporary file.
    pub fn save(&self) {
        static SERIAL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let Some(path) = &self.path else { return };
        let Ok(text) = serde_json::to_vec_pretty(self) else {
            return;
        };
        let serial = SERIAL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = path.with_extension(format!("json.tmp-{}-{serial}", std::process::id()));
        if std::fs::write(&tmp, text).is_ok() {
            if std::fs::rename(&tmp, path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_tolerates_unknown_content() {
        let dir = std::env::temp_dir().join(format!("bd-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = Settings::load(&dir);
        assert_eq!(settings.appearance, Appearance::System);
        settings.appearance = Appearance::Dark;
        settings.language = Language::Fr;
        settings.save();
        let again = Settings::load(&dir);
        assert_eq!((again.appearance, again.language), (Appearance::Dark, Language::Fr));
        std::fs::write(dir.join("settings.json"), b"not json").unwrap();
        assert_eq!(Settings::load(&dir).language, Language::Auto);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
