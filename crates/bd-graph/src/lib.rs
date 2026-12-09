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
pub use http::{AccountInfo, DriveInfo, GraphClient, ItemWebActions, GRAPH_BASE};
pub use memory::{MemoryDrive, ROOT_ID as MEMORY_ROOT_ID};
pub use readonly::ReadOnly;
pub use sharepoint::{sharepoint_scope_for_url, SharePointClient, SharePointListMeta, SharePointPermsPage};
pub use wire::parse_delta_page;

use async_trait::async_trait;
use bd_model::DeltaPage;

#[derive(Debug, thiserror::Error)]
pub enum GraphError {
    /// 410 Gone: the delta token is no longer valid, enumerate again.
    #[error("delta token expired (410 Gone), full re-enumeration needed")]
    DeltaTokenExpired,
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
}
