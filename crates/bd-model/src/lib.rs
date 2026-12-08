//! Types shared by every core crate. No OS or network dependency.

pub mod names;

use serde::{Deserialize, Serialize};

/// Kind of Microsoft account: the two do not behave the same in Graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountKind {
    /// Compte Microsoft personnel (MSA).
    Personal,
    /// Work or school account (Entra ID), OneDrive for Business and SharePoint.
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

/// State of an item as a delta page shows it in Graph.
///
/// Items are tracked by `id`, never by path: delta gives no reliable path
/// and does not return the descendants of a renamed folder.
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
    /// Modification date, ISO 8601 as Graph returns it.
    pub modified: Option<String>,
    /// Package (OneNote notebook): a folder on the server that clients do not
    /// sync as a folder. Its content must not be touched.
    pub package: bool,
    /// True when Graph reports a `shared` facet on this item (shared with others).
    pub shared: bool,
}

/// One change in the delta feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteChange {
    Upsert(RemoteItem),
    /// Graph only sends the id (and not always the name) for a deletion.
    Deleted {
        id: String,
    },
}

/// One page of the delta feed. It is processed, written, then released.
#[derive(Debug, Default)]
pub struct DeltaPage {
    pub changes: Vec<RemoteChange>,
    /// Link to the next page of the same enumeration.
    pub next_link: Option<String>,
    /// Present on the last page: token to replay for future changes.
    pub delta_link: Option<String>,
}
