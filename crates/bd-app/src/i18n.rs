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
        let language = locale
            .split(['-', '_'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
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
}
