//! Linux: there is no official OneDrive app, but many people run the open
//! source `onedrive` client. This finds it, reads the settings BetterDrive
//! can take over, stops its background service and brings it back. Its
//! folder and its configuration are never touched.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::host::OneDriveFound;

/// What was changed, kept to put it back.
const UNDO_FILE: &str = "onedrive-stopped.json";

#[derive(Serialize, Deserialize)]
struct Undo {
    /// The service that was stopped, and whether it started at sign-in.
    unit: String,
    enabled: bool,
    active: bool,
}

/// What the client's configuration file says that matters here.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ClientConfig {
    pub sync_dir: Option<String>,
    pub exclude: Vec<String>,
    /// Bytes per second, for downloads and uploads alike. 0: no limit.
    pub rate_limit: u64,
}

/// Reads `key = "value"` lines. `skip_file` and `skip_dir` hold patterns
/// separated by `|`.
pub fn parse_config(text: &str) -> ClientConfig {
    let mut config = ClientConfig::default();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"');
        match key.trim() {
            "sync_dir" => config.sync_dir = Some(value.to_owned()),
            "skip_file" | "skip_dir" => config.exclude.extend(
                value
                    .split('|')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned),
            ),
            "rate_limit" => config.rate_limit = value.parse().unwrap_or(0),
            _ => {}
        }
    }
    config
}

fn expand(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if path == "~" => home.to_owned(),
        None => PathBuf::from(path),
    }
}

fn installed() -> bool {
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("onedrive").is_file()))
}

fn systemctl(args: &[&str]) -> Option<(bool, String)> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some((
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).trim().to_owned(),
    ))
}

fn is_active(unit: &str) -> bool {
    systemctl(&["is-active", unit]).is_some_and(|(_, state)| state == "active")
}

fn is_enabled(unit: &str) -> bool {
    systemctl(&["is-enabled", unit]).is_some_and(|(_, state)| state == "enabled")
}

/// The client's service that runs or starts at sign-in, if any.
fn unit() -> Option<(String, bool, bool)> {
    let mut candidates = vec!["onedrive.service".to_owned()];
    if let Ok(user) = std::env::var("USER") {
        if !user.is_empty() && user.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) {
            candidates.push(format!("onedrive@{user}.service"));
        }
    }
    for candidate in candidates {
        let (enabled, active) = (is_enabled(&candidate), is_active(&candidate));
        if enabled || active {
            return Some((candidate, enabled, active));
        }
    }
    None
}

fn is_known_unit(name: &str) -> bool {
    name == "onedrive.service"
        || name
            .strip_prefix("onedrive@")
            .and_then(|s| s.strip_suffix(".service"))
            .is_some_and(|u| !u.is_empty() && u.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
}

pub fn find() -> Option<OneDriveFound> {
    let home = dirs::home_dir()?;
    let config_file = dirs::config_dir()?.join("onedrive/config");
    let text = std::fs::read_to_string(&config_file).ok();
    let service = unit();
    if !installed() && text.is_none() && service.is_none() {
        return None;
    }
    let config = parse_config(text.as_deref().unwrap_or(""));
    let folder = expand(config.sync_dir.as_deref().unwrap_or("~/OneDrive"), &home);
    Some(OneDriveFound {
        running: service.as_ref().is_some_and(|(_, _, active)| *active),
        autostart: service.as_ref().is_some_and(|(_, enabled, _)| *enabled),
        accounts: Vec::new(),
        folders: if folder.is_dir() { vec![folder] } else { Vec::new() },
        redirected: Vec::new(),
        redirected_folders: Vec::new(),
        download_limit_kbps: config.rate_limit.saturating_add(1023) / 1024,
        upload_limit_kbps: config.rate_limit.saturating_add(1023) / 1024,
        exclude: config.exclude,
    })
}

pub fn stopped(data_dir: &Path) -> bool {
    data_dir.join(UNDO_FILE).exists()
}

/// Stops the client's service and keeps it from starting at sign-in.
pub fn stop(data_dir: &Path) -> Result<(), String> {
    let Some((unit, enabled, active)) = unit() else {
        return Ok(());
    };
    let (ok, _) = systemctl(&["disable", "--now", &unit]).ok_or("systemctl is not available")?;
    if !ok || is_active(&unit) {
        return Err(rust_i18n::t!("error.onedrive_running").into_owned());
    }
    let undo_path = data_dir.join(UNDO_FILE);
    if !undo_path.exists() {
        let undo = Undo { unit, enabled, active };
        let note = serde_json::to_string(&undo).map_err(|e| e.to_string())?;
        std::fs::write(&undo_path, note).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Undoes [`stop`].
pub fn restore(data_dir: &Path) -> Result<(), String> {
    let file = data_dir.join(UNDO_FILE);
    let text = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
    let undo: Undo = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if !is_known_unit(&undo.unit) {
        return Err("unknown service".into());
    }
    if undo.enabled {
        let (ok, _) = systemctl(&["enable", &undo.unit]).ok_or("systemctl is not available")?;
        if !ok {
            return Err("could not re-enable OneDrive service".into());
        }
    }
    if undo.active {
        let (ok, _) = systemctl(&["start", &undo.unit]).ok_or("systemctl is not available")?;
        if !ok {
            return Err("could not restart OneDrive service".into());
        }
    }
    std::fs::remove_file(file).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_settings_worth_taking_over_are_read() {
        let config = parse_config(
            "# OneDrive client\nsync_dir = \"~/Cloud\"\nskip_file = \"~*|.~*|*.tmp\"\nskip_dir = \"node_modules\"\nrate_limit = \"131072\"\nmonitor_interval = \"300\"\n",
        );
        assert_eq!(config.sync_dir.as_deref(), Some("~/Cloud"));
        assert_eq!(config.exclude, ["~*", ".~*", "*.tmp", "node_modules"]);
        assert_eq!(config.rate_limit, 131072);
        assert_eq!(parse_config(""), ClientConfig::default());
    }

    #[test]
    fn the_home_folder_is_spelled_out() {
        let home = Path::new("/home/sam");
        assert_eq!(expand("~/Cloud", home), Path::new("/home/sam/Cloud"));
        assert_eq!(expand("/srv/drive", home), Path::new("/srv/drive"));
    }
}
