//! Enveloppe en lecture seule : laisse passer le flux delta et refuse toute
//! écriture ou téléchargement. Sert à l'aperçu « à blanc », pour qu'aucun
//! chemin de code ne puisse modifier le compte, même par erreur.

use std::path::Path;

use async_trait::async_trait;
use bd_model::{DeltaPage, RemoteItem};

use crate::{DeltaSource, GraphError, RemoteDrive, Result};

pub struct ReadOnly<R>(pub R);

fn refused<T>(what: &str) -> Result<T> {
    Err(GraphError::Status { status: 0, body: format!("lecture seule : {what} refusé") })
}

#[async_trait]
impl<R: DeltaSource> DeltaSource for ReadOnly<R> {
    async fn delta_page(&mut self, link: Option<&str>) -> Result<DeltaPage> {
        self.0.delta_page(link).await
    }
}

#[async_trait]
impl<R: DeltaSource> RemoteDrive for ReadOnly<R> {
    async fn download(&mut self, _: &str, _: &Path) -> Result<()> {
        refused("téléchargement")
    }
    async fn upload_new(&mut self, _: &str, _: &str, _: &Path) -> Result<RemoteItem> {
        refused("envoi")
    }
    async fn upload_replace(&mut self, _: &str, _: &str, _: &Path) -> Result<RemoteItem> {
        refused("remplacement")
    }
    async fn create_folder(&mut self, _: &str, _: &str) -> Result<RemoteItem> {
        refused("création de dossier")
    }
    async fn move_item(&mut self, _: &str, _: &str, _: &str) -> Result<RemoteItem> {
        refused("déplacement")
    }
    async fn delete(&mut self, _: &str, _: Option<&str>) -> Result<()> {
        refused("suppression")
    }
}
