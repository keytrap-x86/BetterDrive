//! Choices the person makes about the app itself. Stored as `settings.json`
//! in the data folder.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::i18n::Language;
use crate::scale::{clamp_scale, clamp_zoom_percent, ZOOM_STEPS};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    /// Follow the system's light or dark appearance.
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    #[default]
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    pub const fn filter_spec(self) -> &'static str {
        match self {
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedWindowBounds {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    #[serde(default)]
    pub maximized: bool,
}

impl SavedWindowBounds {
    pub fn is_valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }
}

/// User-selected interface text scale: either follow the OS text scale or pin
/// an explicit zoom percentage in `85..=200`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UiZoom {
    /// Follow the operating system's text scaling preference.
    #[default]
    System,
    /// Explicit zoom percentage (clamped to `85..=200`).
    Percent(u16),
}

impl UiZoom {
    /// Creates an explicit zoom setting clamped to `85..=200`.
    pub const fn percent(percent: u16) -> Self {
        Self::Percent(clamp_zoom_percent(percent))
    }

    pub const fn is_system(self) -> bool {
        matches!(self, Self::System)
    }

    /// Resolves this choice against the OS `system_scale` into a clamped scale factor (`0.85..=2.0`).
    pub fn resolve(self, system_scale: f32) -> f32 {
        match self {
            Self::System => clamp_scale(system_scale),
            Self::Percent(pct) => clamp_scale(f32::from(clamp_zoom_percent(pct)) / 100.0),
        }
    }

    /// Returns the effective zoom percentage rounded to the nearest whole percent.
    pub fn effective_percent(self, system_scale: f32) -> u16 {
        clamp_zoom_percent((self.resolve(system_scale) * 100.0).round() as u16)
    }

    /// Steps up to the next discrete zoom level in [`ZOOM_STEPS`].
    pub fn step_up(self, system_scale: f32) -> Self {
        let current = self.effective_percent(system_scale);
        let next = ZOOM_STEPS
            .iter()
            .copied()
            .find(|&step| step > current)
            .unwrap_or(*ZOOM_STEPS.last().unwrap_or(&200));
        Self::percent(next)
    }

    /// Steps down to the previous discrete zoom level in [`ZOOM_STEPS`].
    pub fn step_down(self, system_scale: f32) -> Self {
        let current = self.effective_percent(system_scale);
        let prev = ZOOM_STEPS
            .iter()
            .rev()
            .copied()
            .find(|&step| step < current)
            .unwrap_or(*ZOOM_STEPS.first().unwrap_or(&85));
        Self::percent(prev)
    }

    /// Parses a string such as `"system"`, `"125"`, or `"125%"`.
    pub fn parse_str(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("system") {
            return Some(Self::System);
        }
        let digits = trimmed.strip_suffix('%').unwrap_or(trimmed).trim();
        let pct = digits.parse::<u16>().ok()?;
        Some(Self::percent(pct))
    }
}

impl Serialize for UiZoom {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            Self::System => serializer.serialize_str("system"),
            Self::Percent(pct) => serializer.serialize_u16(clamp_zoom_percent(pct)),
        }
    }
}

impl<'de> Deserialize<'de> for UiZoom {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let parsed = match value {
            serde_json::Value::String(s) => Self::parse_str(&s),
            serde_json::Value::Number(n) => n
                .as_u64()
                .and_then(|v| u16::try_from(v.min(u64::from(u16::MAX))).ok())
                .map(Self::percent),
            _ => None,
        };
        Ok(parsed.unwrap_or(Self::System))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: Appearance,
    pub language: Language,
    pub ui_zoom: UiZoom,
    /// The first-run setup was completed on this computer.
    pub onboarded: bool,
    /// Notify when changes could not be sent to OneDrive.
    pub notify_refused: bool,
    /// Notify when the sign-in has expired.
    pub notify_sign_in: bool,
    /// Notify once a day while syncing is paused.
    pub notify_paused: bool,
    /// Last saved main window geometry (position, size, maximized state).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bounds: Option<SavedWindowBounds>,
    /// Diagnostic file logging detail level (`info` | `debug` | `trace`).
    #[serde(default)]
    pub log_level: LogLevel,
    /// Unix epoch seconds after which `trace` automatically reverts to `info`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_expires_at: Option<i64>,
    /// Filename of the newest crash report that was already acknowledged by the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_crash: Option<String>,
    /// Whether Debug Bundle export defaults to redacting user names, emails, and home paths.
    #[serde(default)]
    pub diagnostics_redact: bool,
    /// Where the settings are saved. `None`: not saved (demo).
    #[serde(skip)]
    path: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: Appearance::default(),
            language: Language::default(),
            ui_zoom: UiZoom::default(),
            onboarded: false,
            notify_refused: true,
            notify_sign_in: true,
            notify_paused: true,
            window_bounds: None,
            log_level: LogLevel::default(),
            trace_expires_at: None,
            last_seen_crash: None,
            diagnostics_redact: false,
            path: None,
        }
    }
}

impl Settings {
    /// Returns the effective log level at `now_unix`, automatically reverting expired `Trace` back to `Info`.
    pub fn effective_log_level(&self, now_unix: i64) -> LogLevel {
        if self.log_level == LogLevel::Trace && self.trace_expires_at.is_some_and(|exp| now_unix >= exp) {
            LogLevel::Info
        } else {
            self.log_level
        }
    }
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

    /// Development overrides: `BD_LANG` (en, fr), `BD_THEME` (light, dark), and `BD_ZOOM` (system, 85..200).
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
        if let Some(zoom) = std::env::var("BD_ZOOM").ok().and_then(|v| UiZoom::parse_str(&v)) {
            self.ui_zoom = zoom;
        }
        self
    }

    /// Saving is best effort, written atomically via a temporary file.
    pub fn save(&self) {
        let Some(path) = &self.path else { return };
        let Ok(text) = serde_json::to_vec_pretty(self) else {
            return;
        };
        let _ = bd_model::private_fs::write_private_atomic(path, &text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_tolerates_unknown_content() {
        let dir = std::env::temp_dir().join(format!("bd-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut settings = Settings::load(&dir);
        assert_eq!(settings.appearance, Appearance::System);
        assert_eq!(settings.window_bounds, None);
        assert_eq!(settings.ui_zoom, UiZoom::System);
        settings.appearance = Appearance::Dark;
        settings.language = Language::Fr;
        settings.ui_zoom = UiZoom::percent(150);
        settings.window_bounds = Some(SavedWindowBounds {
            x: 120.5,
            y: 80.0,
            width: 1080.0,
            height: 720.0,
            maximized: true,
        });
        settings.save();
        let again = Settings::load(&dir);
        assert_eq!(
            (again.appearance, again.language, again.ui_zoom),
            (Appearance::Dark, Language::Fr, UiZoom::Percent(150))
        );
        assert_eq!(
            again.window_bounds,
            Some(SavedWindowBounds {
                x: 120.5,
                y: 80.0,
                width: 1080.0,
                height: 720.0,
                maximized: true,
            })
        );
        // Legacy / forward-compatible JSON with unknown fields and missing ui_zoom defaults cleanly.
        std::fs::write(
            dir.join("settings.json"),
            br#"{"appearance":"light","unknown_future_flag":true,"nested":{"a":1}}"#,
        )
        .unwrap();
        let legacy = Settings::load(&dir);
        assert_eq!(legacy.appearance, Appearance::Light);
        assert_eq!(legacy.ui_zoom, UiZoom::System);

        // Out-of-range numeric zoom values clamp into 85..=200; invalid values fall back to System.
        std::fs::write(dir.join("settings.json"), br#"{"ui_zoom":350}"#).unwrap();
        assert_eq!(Settings::load(&dir).ui_zoom, UiZoom::Percent(200));
        std::fs::write(dir.join("settings.json"), br#"{"ui_zoom":40}"#).unwrap();
        assert_eq!(Settings::load(&dir).ui_zoom, UiZoom::Percent(85));
        std::fs::write(dir.join("settings.json"), br#"{"ui_zoom":"bogus"}"#).unwrap();
        assert_eq!(Settings::load(&dir).ui_zoom, UiZoom::System);
        std::fs::write(dir.join("settings.json"), b"not json").unwrap();
        assert_eq!(Settings::load(&dir).language, Language::Auto);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_legacy_settings_without_window_bounds() {
        let dir = std::env::temp_dir().join(format!("bd-settings-legacy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let legacy_json = r#"{
            "appearance": "light",
            "language": "en",
            "onboarded": true,
            "notify_refused": true,
            "notify_sign_in": false,
            "notify_paused": true
        }"#;
        std::fs::write(dir.join("settings.json"), legacy_json).unwrap();
        let loaded = Settings::load(&dir);
        assert_eq!(loaded.appearance, Appearance::Light);
        assert_eq!(loaded.language, Language::En);
        assert!(loaded.onboarded);
        assert!(!loaded.notify_sign_in);
        assert_eq!(loaded.window_bounds, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ui_zoom_steps_and_resolution_clamp_cleanly() {
        assert_eq!(UiZoom::System.resolve(1.5), 1.5);
        assert_eq!(UiZoom::System.resolve(3.0), 2.0);
        assert_eq!(UiZoom::System.resolve(0.5), 0.85);
        assert_eq!(UiZoom::System.effective_percent(1.25), 125);

        assert_eq!(UiZoom::System.step_up(1.0), UiZoom::Percent(110));
        assert_eq!(UiZoom::Percent(110).step_up(1.0), UiZoom::Percent(125));
        assert_eq!(UiZoom::Percent(125).step_up(1.0), UiZoom::Percent(150));
        assert_eq!(UiZoom::Percent(200).step_up(1.0), UiZoom::Percent(200));

        assert_eq!(UiZoom::System.step_down(1.0), UiZoom::Percent(90));
        assert_eq!(UiZoom::Percent(90).step_down(1.0), UiZoom::Percent(85));
        assert_eq!(UiZoom::Percent(85).step_down(1.0), UiZoom::Percent(85));
    }

    #[test]
    fn log_level_expires_trace_back_to_info() {
        let mut s = Settings::default();
        assert_eq!(s.log_level, LogLevel::Info);
        assert_eq!(s.effective_log_level(1000), LogLevel::Info);

        s.log_level = LogLevel::Trace;
        s.trace_expires_at = Some(2000);
        assert_eq!(s.effective_log_level(1999), LogLevel::Trace);
        assert_eq!(s.effective_log_level(2000), LogLevel::Info);
        assert_eq!(s.effective_log_level(2500), LogLevel::Info);

        s.log_level = LogLevel::Debug;
        assert_eq!(s.effective_log_level(2500), LogLevel::Debug);
    }
}
