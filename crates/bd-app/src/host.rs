//! Ce que la fenêtre demande au système. Chaque plateforme fournit le sien ;
//! la fenêtre elle-même ne connaît ni le Finder ni l'Explorateur.

use std::path::PathBuf;

pub trait Host: Send + Sync + 'static {
    /// Dossier des données, partagé avec l'extension du gestionnaire de fichiers.
    fn data_dir(&self) -> Result<PathBuf, String>;
    /// Identifiant de l'application chez Microsoft (public).
    fn client_id(&self) -> String;
    fn version(&self) -> String;

    /// Le dossier BetterDrive est-il présent dans le gestionnaire de fichiers ?
    /// `None` : on ne sait pas.
    fn folder_enabled(&self) -> Option<bool>;
    /// Ajoute ou retire le dossier. Peut attendre : jamais depuis le fil principal.
    fn set_folder(&self, enabled: bool) -> Result<(), String>;
    /// Prévient le gestionnaire de fichiers qu'il y a du nouveau.
    fn signal(&self);

    fn updates_available(&self) -> bool;
    fn check_updates(&self);

    fn launch_at_login(&self) -> bool;
    /// Renvoie l'état réellement en vigueur après la demande.
    fn set_launch_at_login(&self, wanted: bool) -> Result<bool, String>;

    /// Met à jour l'icône de la barre des menus (résumé, et alerte s'il y a des refus).
    fn set_menu(&self, summary: &str, alert: bool);
    /// L'app est lancée : le système peut installer son icône de barre des menus.
    fn ready(&self) {}
    /// Faut-il quitter quand la fenêtre se ferme ? Non là où l'app vit dans la barre des menus.
    fn quit_on_close(&self) -> bool {
        false
    }
}

/// Hôte sans système derrière lui : pour lancer la fenêtre seule, en développement.
pub struct StubHost {
    pub data_dir: PathBuf,
}

impl Host for StubHost {
    fn data_dir(&self) -> Result<PathBuf, String> {
        std::fs::create_dir_all(&self.data_dir).map_err(|e| e.to_string())?;
        Ok(self.data_dir.clone())
    }
    fn client_id(&self) -> String {
        std::env::var("BD_CLIENT_ID").unwrap_or_default()
    }
    fn version(&self) -> String {
        format!("{} (développement)", env!("CARGO_PKG_VERSION"))
    }
    fn folder_enabled(&self) -> Option<bool> {
        None
    }
    fn set_folder(&self, _: bool) -> Result<(), String> {
        Err("le dossier n'existe que dans l'app installée".into())
    }
    fn signal(&self) {}
    fn updates_available(&self) -> bool {
        false
    }
    fn check_updates(&self) {}
    fn launch_at_login(&self) -> bool {
        false
    }
    fn set_launch_at_login(&self, _: bool) -> Result<bool, String> {
        Err("réglage indisponible hors de l'app installée".into())
    }
    fn set_menu(&self, _: &str, _: bool) {}
    fn quit_on_close(&self) -> bool {
        true
    }
}
