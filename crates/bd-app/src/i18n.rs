//! Interface language: English and French, chosen from the system unless the
//! person picks one. Source strings live in `locales/`.

use serde::{Deserialize, Serialize};

/// Languages the interface is translated into. The first one is the fallback.
pub const SUPPORTED: [&str; 2] = ["en", "fr"];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    /// Follow the system's preferred languages.
    #[default]
    Auto,
    En,
    Fr,
}

impl Language {
    pub fn code(self) -> &'static str {
        match self {
            Language::Auto => detect(sys_locale::get_locales()),
            Language::En => "en",
            Language::Fr => "fr",
        }
    }
}

/// First supported language among the system's preferred ones ("fr-FR" matches "fr").
fn detect(preferred: impl IntoIterator<Item = String>) -> &'static str {
    for locale in preferred {
        let language = locale.split(['-', '_']).next().unwrap_or_default().to_ascii_lowercase();
        if let Some(found) = SUPPORTED.iter().find(|code| **code == language) {
            return found;
        }
    }
    SUPPORTED[0]
}

/// Switches every translated string, including GPUI Kit's own.
pub fn apply(language: Language) {
    let code = language.code();
    rust_i18n::set_locale(code);
    gpui_kit::component::set_locale(code);
}

#[cfg(test)]
mod tests {
    use super::detect;

    fn locales(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn picks_the_first_supported_language() {
        assert_eq!(detect(locales(&["fr-FR", "en-US"])), "fr");
        assert_eq!(detect(locales(&["de-DE", "fr_CA"])), "fr");
        assert_eq!(detect(locales(&["en-GB"])), "en");
    }

    #[test]
    fn falls_back_to_english() {
        assert_eq!(detect(locales(&["ja-JP"])), "en");
        assert_eq!(detect(locales(&[])), "en");
    }

    /// Collects flat `group.key` names from our 2-level YAML locale files.
    fn locale_keys(src: &str) -> std::collections::BTreeSet<String> {
        let mut keys = std::collections::BTreeSet::new();
        let mut group = String::new();
        for line in src.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("_version:") {
                continue;
            }
            if !line.starts_with(' ') && !line.starts_with('\t') {
                if let Some(name) = trimmed.strip_suffix(':') {
                    group = name.to_owned();
                }
            } else if let Some((k, _)) = trimmed.split_once(':') {
                keys.insert(format!("{group}.{}", k.trim()));
            }
        }
        keys
    }

    #[test]
    fn english_and_french_locales_have_identical_keys() {
        let en = locale_keys(include_str!("../locales/en.yml"));
        let fr = locale_keys(include_str!("../locales/fr.yml"));
        let missing_in_fr: Vec<_> = en.difference(&fr).collect();
        let missing_in_en: Vec<_> = fr.difference(&en).collect();
        assert!(missing_in_fr.is_empty(), "keys missing in fr.yml: {missing_in_fr:?}");
        assert!(missing_in_en.is_empty(), "keys missing in en.yml: {missing_in_en:?}");
        assert!(!en.is_empty());
    }

    #[test]
    fn setup_onedrive_copy_points_to_settings_instead_of_about() {
        let en = include_str!("../locales/en.yml");
        let fr = include_str!("../locales/fr.yml");
        for key in ["onedrive_detail:", "onedrive_detail_macos:"] {
            let en_line = en
                .lines()
                .find(|l| l.trim_start().starts_with(key))
                .expect("missing en setup key");
            assert!(
                en_line.contains("Settings") && !en_line.contains("About"),
                "en.yml {key} should reference Settings, not About: {en_line}"
            );
            let fr_line = fr
                .lines()
                .find(|l| l.trim_start().starts_with(key))
                .expect("missing fr setup key");
            assert!(
                fr_line.contains("Réglages") && !fr_line.contains("À propos"),
                "fr.yml {key} should reference Réglages, not À propos: {fr_line}"
            );
        }
    }
}
