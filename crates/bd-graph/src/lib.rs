//! Microsoft Graph client: delta enumeration page by page, honouring
//! `Retry-After`, and a deterministic fake drive for tests and measurements.

mod fake;
mod http;
pub mod limits;
mod memory;
mod readonly;
pub mod sharepoint;
mod wire;

pub use fake::FakeDrive;
pub use http::{
    AccountInfo, DriveInfo, GraphClient, ItemWebActions, ResolvedLibraryDrive, DOWNLOAD_PIPELINE_CONCURRENCY,
    GRAPH_BASE,
};
pub use memory::{MemoryDrive, ROOT_ID as MEMORY_ROOT_ID};
pub use readonly::ReadOnly;
pub use sharepoint::{
    sharepoint_scope_for_url, SharePointChanges, SharePointClient, SharePointListMeta, SharePointPermsPage,
};
pub use wire::{parse_children_page, parse_delta_page, parse_items_page, ChildrenPage};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use bd_model::DeltaPage;

/// Cooperative cancellation token for in-flight HTTP transfers.
/// Safe to clone and cancel from any thread, including C/Swift FFI callbacks.
#[derive(Clone, Default)]
pub struct CancelToken {
    cancelled: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        if !self.cancelled.swap(true, Ordering::SeqCst) {
            self.notify.notify_waiters();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    /// Resolves immediately if already cancelled, or as soon as [`Self::cancel`] is called.
    pub async fn cancelled(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GraphError {
    /// 410 Gone: the delta token is no longer valid, enumerate again.
    #[error("delta token expired (410 Gone), full re-enumeration needed")]
    DeltaTokenExpired,
    /// SharePoint change token expired or invalid: full permission sweep needed.
    #[error("SharePoint change token expired, full permission sweep needed")]
    ChangeTokenExpired,
    #[error("still throttled after {attempts} attempts")]
    Throttled { attempts: u32 },
    #[error("authentification : {0}")]
    Auth(#[from] bd_auth::AuthError),
    #[error("http : {0}")]
    Http(#[from] reqwest::Error),
    /// 412: the item changed on the server since the known eTag.
    #[error("the item changed on the server (412 Precondition Failed)")]
    PreconditionFailed,
    /// 409: an item with this name already exists in the folder.
    #[error("an item with this name already exists (409 Conflict)")]
    NameConflict,
    #[error("item not found (404)")]
    NotFound,
    /// 403: the signed-in user does not have permission to modify this item.
    #[error("permission denied (403): {0}")]
    AccessDenied(String),
    /// 423 (or 403 itemLocked): the item is locked or checked out on OneDrive/SharePoint.
    #[error("item is locked (423): {0}")]
    Locked(String),
    /// 507: OneDrive storage quota exceeded.
    #[error("storage quota exceeded (507): {0}")]
    QuotaExceeded(String),
    /// The local source file changed (size, mtime, or identity) while uploading.
    #[error("the local file changed during upload")]
    LocalFileChanged,
    /// Downloaded bytes failed size, range, or quickXorHash verification.
    #[error("download integrity mismatch: {0}")]
    IntegrityMismatch(String),
    #[error("io : {0}")]
    Io(#[from] std::io::Error),
    #[error("Graph response {status}: {body}")]
    Status { status: u16, body: String },
    #[error("unreadable Graph response: {0}")]
    Decode(#[from] serde_json::Error),
    /// Transfer was cancelled by the caller.
    #[error("transfer cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, GraphError>;

/// Subscription metadata returned by Microsoft Graph's Socket.IO endpoint
/// (`/me/drive/root/subscriptions/socketIo` or `/drives/{drive_id}/root/subscriptions/socketIo`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocketIoSubscription {
    pub id: Option<String>,
    pub notification_url: String,
    /// RFC 3339 / ISO-8601 UTC expiration timestamp, if provided by Graph.
    pub expiration_date_time: Option<String>,
}

/// Optional push-notification subscription source.
///
/// Separate from [`DeltaSource`] so test doubles (`FakeDrive`, `MemoryDrive`)
/// remain compatible without implementing push notifications, and so a watcher
/// can request/renew subscriptions concurrently with delta reads.
#[async_trait]
pub trait PushSubscriptionSource: Send + Sync {
    /// Requests a Socket.IO notification URL and expiration timestamp.
    /// Returns `Ok(None)` when push notifications are unsupported by this source.
    async fn socket_io_subscription(&self) -> Result<Option<SocketIoSubscription>>;

    /// Remaining `Retry-After` throttle duration, if the Graph client is currently
    /// paused by a 429/503 response.
    fn throttle_remaining(&self) -> Option<std::time::Duration> {
        None
    }
}

#[async_trait]
impl PushSubscriptionSource for FakeDrive {
    async fn socket_io_subscription(&self) -> Result<Option<SocketIoSubscription>> {
        Ok(None)
    }
}

#[async_trait]
impl PushSubscriptionSource for MemoryDrive {
    async fn socket_io_subscription(&self) -> Result<Option<SocketIoSubscription>> {
        Ok(None)
    }
}

/// Expected metadata for a verified full-file download.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DownloadExpectation {
    pub size: Option<u64>,
    pub quick_xor_hash: Option<String>,
    pub if_match: Option<String>,
}

/// Verified byte count and computed `quickXorHash` returned by a completed download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadReceipt {
    pub bytes: u64,
    pub quick_xor_hash: String,
}

/// Source of delta pages. `link` is `None` for a first enumeration,
/// otherwise the stored `nextLink` or `deltaLink`.
#[async_trait]
pub trait DeltaSource: Send {
    async fn delta_page(&mut self, link: Option<&str>) -> Result<DeltaPage>;

    /// Item-scoped delta page on a target drive (used for Business/SharePoint mounted shares).
    async fn item_delta_page(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        link: Option<&str>,
    ) -> Result<DeltaPage> {
        let _ = (remote_drive_id, remote_item_id, link);
        Err(GraphError::Status {
            status: 501,
            body: "item-scoped delta not supported".into(),
        })
    }

    /// Paged children listing on a target drive (fallback for Personal OneDrive shares).
    async fn list_children_page(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        next_link: Option<&str>,
    ) -> Result<(Vec<bd_model::RemoteItem>, Option<String>)> {
        let _ = (remote_drive_id, remote_item_id, next_link);
        Err(GraphError::NotFound)
    }

    /// Discovers items shared directly with the signed-in user (`/me/drive/sharedWithMe`).
    async fn shared_with_me(&mut self) -> Result<Vec<bd_model::RemoteItem>> {
        Ok(Vec::new())
    }
}

/// A whole drive: delta feed plus content reads and writes.
///
/// Content always goes through a file, never through an in-memory buffer.
#[async_trait]
pub trait RemoteDrive: DeltaSource {
    async fn download(
        &mut self,
        id: &str,
        dest: &std::path::Path,
        expected: &DownloadExpectation,
    ) -> Result<DownloadReceipt>;

    /// Creates a file. Fails with `NameConflict` if the name is already taken.
    async fn upload_new(&mut self, parent_id: &str, name: &str, src: &std::path::Path) -> Result<bd_model::RemoteItem>;

    /// Replaces a file's content, only if it still carries `if_match`
    /// (otherwise `PreconditionFailed`): an unseen version is never overwritten.
    async fn upload_replace(&mut self, id: &str, if_match: &str, src: &std::path::Path)
        -> Result<bd_model::RemoteItem>;

    async fn create_folder(&mut self, parent_id: &str, name: &str) -> Result<bd_model::RemoteItem>;

    /// Renames or moves an item, keeping its identity (history, shares).
    /// With `if_match`, only if it still carries that eTag (otherwise `PreconditionFailed`).
    /// Fails with `NameConflict` if the name is taken at the destination.
    async fn move_item(
        &mut self,
        id: &str,
        new_parent_id: &str,
        new_name: &str,
        if_match: Option<&str>,
    ) -> Result<bd_model::RemoteItem>;

    /// Deletes an item. With `if_match`, only if it still carries that eTag.
    /// Folders are deleted without an eTag: theirs changes whenever a child changes.
    async fn delete(&mut self, id: &str, if_match: Option<&str>) -> Result<()>;

    /// Fetches the current metadata for one item by ID.
    async fn get_item(&mut self, id: &str) -> Result<bd_model::RemoteItem>;

    /// Returns `true` if a remote folder currently has at least one live child.
    /// Used before non-recursive folder deletes so unseen remote children are never destroyed.
    async fn has_children(&mut self, id: &str) -> Result<bool>;

    /// Downloads an item from another drive (`drives/{remote_drive_id}/items/{remote_item_id}`).
    async fn download_from_drive(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        dest: &std::path::Path,
        expected: &DownloadExpectation,
    ) -> Result<DownloadReceipt> {
        let _ = (remote_drive_id, remote_item_id, dest, expected);
        Err(GraphError::NotFound)
    }

    /// Creates a new file inside a folder on another drive.
    async fn upload_new_in_drive(
        &mut self,
        remote_drive_id: &str,
        parent_item_id: &str,
        name: &str,
        src: &std::path::Path,
    ) -> Result<bd_model::RemoteItem> {
        let _ = (remote_drive_id, parent_item_id, name, src);
        Err(GraphError::NotFound)
    }

    /// Replaces a file's content on another drive.
    async fn upload_replace_in_drive(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        if_match: &str,
        src: &std::path::Path,
    ) -> Result<bd_model::RemoteItem> {
        let _ = (remote_drive_id, remote_item_id, if_match, src);
        Err(GraphError::NotFound)
    }

    /// Creates a folder inside a parent folder on another drive.
    async fn create_folder_in_drive(
        &mut self,
        remote_drive_id: &str,
        parent_item_id: &str,
        name: &str,
    ) -> Result<bd_model::RemoteItem> {
        let _ = (remote_drive_id, parent_item_id, name);
        Err(GraphError::NotFound)
    }

    /// Renames or moves an item within another drive.
    async fn move_item_in_drive(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        new_parent_item_id: &str,
        new_name: &str,
        if_match: Option<&str>,
    ) -> Result<bd_model::RemoteItem> {
        let _ = (remote_drive_id, remote_item_id, new_parent_item_id, new_name, if_match);
        Err(GraphError::NotFound)
    }

    /// Deletes an item on another drive.
    async fn delete_in_drive(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        if_match: Option<&str>,
    ) -> Result<()> {
        let _ = (remote_drive_id, remote_item_id, if_match);
        Err(GraphError::NotFound)
    }

    /// Fetches the current metadata for one item on another drive.
    async fn get_item_in_drive(&mut self, remote_drive_id: &str, remote_item_id: &str) -> Result<bd_model::RemoteItem> {
        let _ = (remote_drive_id, remote_item_id);
        Err(GraphError::NotFound)
    }

    /// Checks whether a folder on another drive currently has live children.
    async fn has_children_in_drive(&mut self, remote_drive_id: &str, remote_item_id: &str) -> Result<bool> {
        let _ = (remote_drive_id, remote_item_id);
        Err(GraphError::NotFound)
    }
}
