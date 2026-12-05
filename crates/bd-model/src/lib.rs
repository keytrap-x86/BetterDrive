//! Types partagés par toutes les crates du cœur. Aucune dépendance d'OS ni de réseau.

pub mod names;

use serde::{Deserialize, Serialize};

/// Type de compte Microsoft : les deux n'ont pas le même comportement Graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountKind {
    /// Compte Microsoft personnel (MSA).
    Personal,
    /// Compte professionnel ou scolaire (Entra ID), OneDrive Entreprise et SharePoint.
    Business,
}

impl AccountKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AccountKind::Personal => "personal",
            AccountKind::Business => "business",
        }
    }
}

/// État d'un élément tel que vu dans Graph par une page delta.
///
/// Les éléments sont suivis par `id`, jamais par chemin : delta ne fournit pas
/// de chemin fiable et ne renvoie pas les descendants d'un dossier renommé.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteItem {
    pub id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub is_folder: bool,
    pub size: u64,
    pub etag: Option<String>,
    pub ctag: Option<String>,
    pub quick_xor_hash: Option<String>,
    /// Date de modification, ISO 8601 telle que renvoyée par Graph.
    pub modified: Option<String>,
    /// Paquet (carnet OneNote) : un dossier côté serveur que les clients ne
    /// synchronisent pas comme un dossier. Son contenu ne doit pas être touché.
    pub package: bool,
}

/// Un changement dans le flux delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteChange {
    Upsert(RemoteItem),
    /// Graph n'envoie que l'id (et pas toujours le nom) pour une suppression.
    Deleted { id: String },
}

/// Une page du flux delta. On la traite, on l'écrit, puis on la libère.
#[derive(Debug, Default)]
pub struct DeltaPage {
    pub changes: Vec<RemoteChange>,
    /// Lien vers la page suivante de la même énumération.
    pub next_link: Option<String>,
    /// Présent sur la dernière page : jeton à rejouer pour les changements futurs.
    pub delta_link: Option<String>,
}
