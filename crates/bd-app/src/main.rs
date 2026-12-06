//! The window alone, for development (no system services behind it).
//!
//!   betterdrive-app --demo            sample state, no engine
//!   BD_DATA=folder betterdrive-app    data folder of the command-line tool
//!   BD_LANG=fr BD_THEME=dark          force a language or an appearance

use std::path::PathBuf;
use std::sync::Arc;

fn main() {
    let demo = std::env::args().any(|a| a == "--demo");
    let data_dir = std::env::var_os("BD_DATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(".bd-data"));
    bd_app::run(Arc::new(bd_app::StubHost { data_dir }), demo);
}
