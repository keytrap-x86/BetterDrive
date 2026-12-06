//! La fenêtre seule, pour le développement (aucun service du système derrière).
//!
//!   betterdrive-app --demo          état d'exemple, sans moteur
//!   BD_DATA=dossier betterdrive-app données de la ligne de commande

use std::path::PathBuf;
use std::sync::Arc;

fn main() {
    let demo = std::env::args().any(|a| a == "--demo");
    let data_dir = std::env::var_os("BD_DATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".bd-data"));
    bd_app::run(Arc::new(bd_app::StubHost { data_dir }), demo);
}
