//! Client Microsoft Graph : énumération delta page par page, respect de
//! `Retry-After`, et un faux drive déterministe pour les tests et les mesures.

mod fake;
mod http;
mod memory;
mod readonly;
mod wire;

pub use fake::FakeDrive;
pub use http::{DriveInfo, GraphClient, GRAPH_BASE};
pub use memory::{MemoryDrive, ROOT_ID as MEMORY_ROOT_ID};
pub use readonly::ReadOnly;
pub use wire::parse_delta_page;

use async_trait::async_trait;
use bd_model::DeltaPage;

#[derive(Debug, thiserror::Error)]
pub enum GraphError {
    /// 410 Gone : le jeton delta n'est plus valable, il faut réénumérer.
    #[error("jeton delta expiré (410 Gone), réénumération complète nécessaire")]
    DeltaTokenExpired,
    #[error("limitation de débit persistante après {attempts} tentatives")]
    Throttled { attempts: u32 },
    #[error("authentification : {0}")]
    Auth(#[from] bd_auth::AuthError),
    #[error("http : {0}")]
    Http(#[from] reqwest::Error),
    /// 412 : l'élément a changé côté serveur depuis l'eTag connu.
    #[error("l'élément a changé côté serveur (412 Precondition Failed)")]
    PreconditionFailed,
    /// 409 : un élément de ce nom existe déjà dans le dossier.
    #[error("un élément de ce nom existe déjà (409 Conflict)")]
    NameConflict,
    #[error("élément introuvable (404)")]
    NotFound,
    #[error("io : {0}")]
    Io(#[from] std::io::Error),
    #[error("réponse Graph {status} : {body}")]
    Status { status: u16, body: String },
    #[error("réponse Graph illisible : {0}")]
    Decode(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, GraphError>;

/// Source de pages delta. `link` vaut `None` pour une première énumération,
/// sinon le `nextLink` ou `deltaLink` enregistré.
#[async_trait]
pub trait DeltaSource: Send {
    async fn delta_page(&mut self, link: Option<&str>) -> Result<DeltaPage>;
}

/// Un drive complet : flux delta plus lectures et écritures de contenu.
///
/// Le contenu passe toujours par un fichier, jamais par un tampon en mémoire.
#[async_trait]
pub trait RemoteDrive: DeltaSource {
    async fn download(&mut self, id: &str, dest: &std::path::Path) -> Result<()>;

    /// Crée un fichier. Échoue avec `NameConflict` si le nom est déjà pris.
    async fn upload_new(
        &mut self,
        parent_id: &str,
        name: &str,
        src: &std::path::Path,
    ) -> Result<bd_model::RemoteItem>;

    /// Remplace le contenu d'un fichier, seulement s'il porte encore `if_match`
    /// (sinon `PreconditionFailed`) : on n'écrase jamais une version non vue.
    async fn upload_replace(
        &mut self,
        id: &str,
        if_match: &str,
        src: &std::path::Path,
    ) -> Result<bd_model::RemoteItem>;

    async fn create_folder(&mut self, parent_id: &str, name: &str) -> Result<bd_model::RemoteItem>;

    /// Renomme ou déplace un élément en gardant son identité (historique, partages).
    /// Échoue avec `NameConflict` si le nom est déjà pris à destination.
    async fn move_item(&mut self, id: &str, new_parent_id: &str, new_name: &str) -> Result<bd_model::RemoteItem>;

    /// Supprime un élément. Avec `if_match`, seulement s'il porte encore cet eTag.
    /// Les dossiers se suppriment sans eTag : le leur change dès qu'un enfant change.
    async fn delete(&mut self, id: &str, if_match: Option<&str>) -> Result<()>;
}
