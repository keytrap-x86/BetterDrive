//! Client Microsoft Graph : énumération delta page par page, respect de
//! `Retry-After`, et un faux drive déterministe pour les tests et les mesures.

mod fake;
mod http;
mod wire;

pub use fake::FakeDrive;
pub use http::{DriveInfo, GraphClient, GRAPH_BASE};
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
