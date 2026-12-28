//! BetterDrive for Windows and Linux, and on other systems the window
//! alone, for development (no system services behind it).
//!
//!   betterdrive-app --demo            sample state, no engine
//!   BD_DATA=folder betterdrive-app    data folder of the command-line tool
//!   BD_LANG=fr BD_THEME=dark          force a language or an appearance

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::Arc;

fn resolve_process_role(demo: bool) -> &'static str {
    let first_arg = std::env::args().nth(1).unwrap_or_default();
    if matches!(
        first_arg.as_str(),
        "--download-all"
            | "--hydrate-profile"
            | "--apply-update"
            | "--release-links"
            | "--restore-on-uninstall"
            | "--office-com-server"
            | "--office-takeover-off"
            | "--status-ui-server"
            | "--open-office-smart"
            | "--open-office"
            | "--hydrate-file"
            | "--share"
            | "--copy-link"
            | "--manage-access"
            | "--view-online"
            | "--version-history"
            | "--free-file"
            | "--status"
    ) {
        "helper"
    } else if demo {
        "demo"
    } else {
        "app"
    }
}

fn resolve_logs_dir() -> PathBuf {
    if let Some(bd_data) = std::env::var_os("BD_DATA") {
        return PathBuf::from(bd_data).join("logs");
    }
    #[cfg(any(windows, target_os = "linux"))]
    if let Some(local) = dirs::data_local_dir() {
        return local.join("BetterDrive").join("logs");
    }
    PathBuf::from(".bd-data").join("logs")
}

fn main() {
    let demo = std::env::args().any(|a| a == "--demo");
    let default_spec = std::env::var("BETTERDRIVE_LOG").unwrap_or_else(|_| "info".to_owned());
    bd_log::init(bd_log::LogConfig {
        logs_dir: resolve_logs_dir(),
        process: resolve_process_role(demo),
        version: env!("CARGO_PKG_VERSION"),
        default_spec,
        stderr: cfg!(debug_assertions),
    });
    #[cfg(any(windows, target_os = "linux"))]
    if bd_app::run_helper() {
        bd_log::flush();
        return;
    }
    #[cfg(any(windows, target_os = "linux"))]
    if !demo && std::env::var_os("BD_DATA").is_none() {
        match bd_app::system_host() {
            Ok(host) => bd_app::run(host, false),
            // Already running: that copy shows its window.
            Err(true) => {}
            Err(false) => eprintln!("BetterDrive: the user's data folder was not found"),
        }
        bd_log::flush();
        return;
    }
    let data_dir = std::env::var_os("BD_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".bd-data"));
    bd_app::run(Arc::new(bd_app::StubHost { data_dir }), demo);
    bd_log::flush();
}
