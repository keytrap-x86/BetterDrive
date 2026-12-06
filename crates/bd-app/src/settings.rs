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

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: Appearance,
    pub language: Language,
    /// Where the settings are saved. `None`: not saved (demo).
    #[serde(skip)]
    path: Option<PathBuf>,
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

    /// Saving is best effort: a failure only means the choice is asked again.
    pub fn save(&self) {
        let Some(path) = &self.path else { return };
        if let Ok(text) = serde_json::to_vec_pretty(self) {
            let _ = std::fs::write(path, text);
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
        assert_eq!(
            (again.appearance, again.language),
            (Appearance::Dark, Language::Fr)
        );
        std::fs::write(dir.join("settings.json"), b"not json").unwrap();
        assert_eq!(Settings::load(&dir).language, Language::Auto);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
