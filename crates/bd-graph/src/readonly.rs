//! Read-only wrapper: lets the delta feed through and refuses every write
//! or download. Used by the dry-run preview, so that no code path can
//! change the account, even by mistake.

use std::path::Path;

use async_trait::async_trait;
use bd_model::{DeltaPage, RemoteItem};

use crate::{DeltaSource, DownloadExpectation, DownloadReceipt, GraphError, RemoteDrive, Result};

pub struct ReadOnly<R>(pub R);

fn refused<T>(what: &str) -> Result<T> {
    Err(GraphError::Status {
        status: 0,
        body: format!("read-only: {what} refused"),
    })
}

#[async_trait]
impl<R: DeltaSource> DeltaSource for ReadOnly<R> {
    async fn delta_page(&mut self, link: Option<&str>) -> Result<DeltaPage> {
        self.0.delta_page(link).await
    }
}

#[async_trait]
impl<R: DeltaSource> RemoteDrive for ReadOnly<R> {
    async fn download(&mut self, _: &str, _: &Path, _: &DownloadExpectation) -> Result<DownloadReceipt> {
        refused("download")
    }
    async fn upload_new(&mut self, _: &str, _: &str, _: &Path) -> Result<RemoteItem> {
        refused("upload")
    }
    async fn upload_replace(&mut self, _: &str, _: &str, _: &Path) -> Result<RemoteItem> {
        refused("replace")
    }
    async fn create_folder(&mut self, _: &str, _: &str) -> Result<RemoteItem> {
        refused("folder creation")
    }
    async fn move_item(&mut self, _: &str, _: &str, _: &str, _: Option<&str>) -> Result<RemoteItem> {
        refused("move")
    }
    async fn delete(&mut self, _: &str, _: Option<&str>) -> Result<()> {
        refused("delete")
    }
    async fn get_item(&mut self, _: &str) -> Result<RemoteItem> {
        refused("get item")
    }
    async fn has_children(&mut self, _: &str) -> Result<bool> {
        refused("list children")
    }
}
