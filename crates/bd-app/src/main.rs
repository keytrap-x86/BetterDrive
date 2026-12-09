//! BetterDrive for Windows and Linux, and on other systems the window
//! alone, for development (no system services behind it).
//!
//!   betterdrive-app --demo            sample state, no engine
//!   BD_DATA=folder betterdrive-app    data folder of the command-line tool
//!   BD_LANG=fr BD_THEME=dark          force a language or an appearance

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::Arc;

fn log_level() -> tracing::Level {
    match std::env::var("BETTERDRIVE_LOG").as_deref() {
        Ok("debug") => tracing::Level::DEBUG,
        Ok("info") => tracing::Level::INFO,
        _ => tracing::Level::WARN,
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_max_level(log_level())
        .init();
    let demo = std::env::args().any(|a| a == "--demo");
    #[cfg(any(windows, target_os = "linux"))]
    if bd_app::run_helper() {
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
        return;
    }
    let data_dir = std::env::var_os("BD_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".bd-data"));
    bd_app::run(Arc::new(bd_app::StubHost { data_dir }), demo);
}
