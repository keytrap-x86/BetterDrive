//! Live Graph confirmation for an opt-in Windows folder move. The SQLite
//! inventory can include provisional writes and stale deltas. It must not be
//! used as evidence that an original file may be retired.
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};

pub use bd_graph::CancelToken;
use bd_graph::GraphClient;
use bd_model::RemoteItem;
pub use bd_provider::Item as ProviderItem;
use sha2::{Digest, Sha256};

use super::Record;
use crate::Bridge;

pub trait Remote {
    /// Fresh drive, root and exact reserved folder. No cached account fallback.
    fn reserved(&self, record: &Record) -> Result<RemoteItem, String>;
    fn children(&self, folder_id: &str, cancel: &AtomicBool) -> Result<Vec<RemoteItem>, String>;
    /// Fallback for providers that did not send a content checksum.
    fn read_digest(&self, item: &RemoteItem, cancel: &AtomicBool) -> Result<String, String>;
}

pub struct Online<'a> {
    bridge: &'a Bridge,
    graph: GraphClient,
    network: &'a CancelToken,
}

impl<'a> Online<'a> {
    pub fn new(bridge: &'a Bridge, network: &'a CancelToken) -> Result<Self, String> {
        if crate::library::load(bridge.data_dir()).is_some() || bridge.needs_sign_in_active() {
            return Err("unavailable account".into());
        }
        let graph = bridge.graph().map_err(|e| e.message)?;
        Ok(Self { bridge, graph, network })
    }

    /// Interrupt reads even when Graph is in a retry delay. Writes use the
    /// transfer API's cooperative cancellation to preserve committed receipts.
    fn read<T>(&self, request: impl std::future::Future<Output = Result<T, String>>) -> Result<T, String> {
        self.bridge.runtime.block_on(async {
            tokio::select! {
                biased;
                _ = self.network.cancelled() => Err("cancelled".into()),
                result = request => result,
            }
        })
    }
}

fn check_cancel(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".into());
    }
    Ok(())
}

impl Remote for Online<'_> {
    fn reserved(&self, record: &Record) -> Result<RemoteItem, String> {
        if !record.belongs_to(self.bridge.data_dir())
            || !record.movement.pending()
            || !super::read(self.bridge.data_dir())
                .map_err(|e| e.to_string())?
                .contains(record)
        {
            return Err("unknown folder move".into());
        }
        self.read(async {
            let drive = self.graph.drive_info().await.map_err(|e| e.to_string())?;
            if drive.id != record.drive_id {
                return Err("wrong drive".into());
            }
            let root = self.graph.root_item().await.map_err(|e| e.to_string())?;
            let item = self
                .graph
                .get_item(&record.remote_id)
                .await
                .map_err(|e| e.to_string())?;
            if root.id.is_empty()
                || !root.is_folder
                || root.parent_id.is_some()
                || item.parent_id.as_ref() != Some(&root.id)
                || item.id != record.remote_id
            {
                return Err("folder identity or location changed".into());
            }
            Ok(item)
        })
    }

    fn children(&self, folder_id: &str, cancel: &AtomicBool) -> Result<Vec<RemoteItem>, String> {
        self.read(async {
            let mut seen = HashSet::new();
            let mut items = Vec::new();
            let mut next = None;
            loop {
                check_cancel(cancel)?;
                let (page, more) = self
                    .graph
                    .list_children_page(folder_id, next.as_deref())
                    .await
                    .map_err(|e| e.to_string())?;
                items.extend(page);
                let Some(link) = more else { return Ok(items) };
                if !seen.insert(link.clone()) {
                    return Err("repeated page".into());
                }
                next = Some(link);
            }
        })
    }

    fn read_digest(&self, item: &RemoteItem, cancel: &AtomicBool) -> Result<String, String> {
        let version = item.etag.as_deref().filter(|v| !v.is_empty()).ok_or("missing eTag")?;
        self.read(async {
            let mut sha = Sha256::new();
            let mut offset = 0;
            while offset < item.size {
                check_cancel(cancel)?;
                let len = (item.size - offset).min(4 * 1024 * 1024);
                let bytes = self
                    .graph
                    .download_range_matching(&item.id, offset, len, Some(version))
                    .await
                    .map_err(|e| e.to_string())?;
                if bytes.len() as u64 != len {
                    return Err("short download".into());
                }
                sha.update(bytes);
                offset += len;
            }
            check_cancel(cancel)?;
            let current = self.graph.get_item(&item.id).await.map_err(|e| e.to_string())?;
            if current.id != item.id
                || current.etag != item.etag
                || current.parent_id != item.parent_id
                || current.size != item.size
                || current.is_folder
                || current.name != item.name
            {
                return Err("remote content changed".into());
            }
            Ok(format!("{:x}", sha.finalize()))
        })
    }
}

/// Caller-facing failures for progressive creation. Server responses and
/// account details stay out of user-visible status messages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UploadFailure {
    Quota,
    Conflict,
    Access,
    Changed,
    Unavailable,
}

/// A progressive upload must use the ordinary write guard, bandwidth limits
/// and Activity reporting. It may never replace an item or enqueue an offline
/// operation. The ID in the write response is not proof of synchronization.
pub trait Transfer: Remote {
    fn fresh(&self, id: &str) -> Result<RemoteItem, String>;
    fn create_new(
        &self,
        parent: &str,
        name: &str,
        file: Option<&std::path::Path>,
        cancel: &AtomicBool,
        progress: crate::TransferProgress<'_>,
    ) -> Result<String, UploadFailure>;
    /// A cloud-only file is usable only if the serving provider also knows
    /// the item on this drive. The live Graph reads are still mandatory.
    fn known(&self, record: &Record, item: &RemoteItem) -> Result<ProviderItem, String>;
}

impl Transfer for Online<'_> {
    fn fresh(&self, id: &str) -> Result<RemoteItem, String> {
        self.read(async { self.graph.get_item(id).await.map_err(|e| e.to_string()) })
    }

    fn create_new(
        &self,
        parent: &str,
        name: &str,
        file: Option<&std::path::Path>,
        cancel: &AtomicBool,
        progress: crate::TransferProgress<'_>,
    ) -> Result<String, UploadFailure> {
        use crate::write::Op;
        check_cancel(cancel).map_err(|_| UploadFailure::Unavailable)?;
        let name = crate::normalize_nfc(name.to_owned());
        let op = if let Some(src) = file {
            Op::CreateFile {
                parent: parent.to_owned(),
                name,
                src: src.to_owned(),
            }
        } else {
            Op::CreateFolder {
                parent: parent.to_owned(),
                name,
            }
        };
        let token = self.network;
        let report = |done, total| {
            if cancel.load(Ordering::Acquire) {
                token.cancel();
            }
            progress(done, total);
        };
        let created = self
            .bridge
            .write_with_control(op, Some(token), Some(&report), true)
            .map_err(|e| match e.code {
                "quota_exceeded" => UploadFailure::Quota,
                "name_taken" | "changed" | "bad_name" => UploadFailure::Conflict,
                "access_denied" | "read_only" | "locked" => UploadFailure::Access,
                "local_file_changed" => UploadFailure::Changed,
                _ => UploadFailure::Unavailable,
            })?;
        let id = created["id"]
            .as_str()
            .filter(|id| !id.is_empty() && !bd_store::is_provisional_id(id))
            .ok_or(UploadFailure::Unavailable)?;
        if created["parent"] != parent || created["folder"] != file.is_none() {
            return Err(UploadFailure::Conflict);
        }
        Ok(id.to_owned())
    }

    fn known(&self, record: &Record, item: &RemoteItem) -> Result<ProviderItem, String> {
        let inner = self.bridge.locked().map_err(|e| e.message)?;
        let provider = inner.provider().map_err(|e| e.message)?;
        let drive = inner.drive().map_err(|e| e.message)?;
        if provider
            .store()
            .drive_remote_id(drive)
            .map_err(|e| e.to_string())?
            .as_deref()
            != Some(&record.drive_id)
        {
            return Err("different drive".into());
        }
        let current = provider
            .item(&item.id)
            .map_err(|e| e.to_string())?
            .ok_or("item not visible yet")?;
        if current.id != item.id
            || current.parent_id != item.parent_id
            || current.name != item.name
            || current.is_folder != item.is_folder
            || current.shared
            || current.remote_item_id.is_some()
            || current.remote_drive_id.is_some()
            || current.perms.is_locked()
            || (current.is_folder && !current.perms.can_add())
            || (!current.is_folder
                && (current.size != item.size
                    || (item.quick_xor_hash.as_ref() != Some(&current.content_version)
                        && item.etag.as_ref() != Some(&current.version))))
        {
            return Err("different provider item".into());
        }
        // Graph may omit the hash while the writer has calculated it. Use
        // the actual provider version and rights when publishing metadata.
        // The caller independently verifies the content against the inventory.
        Ok(current)
    }
}
