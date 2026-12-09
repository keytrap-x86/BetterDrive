//! OneDrive simulated in memory, to test the engine without a network: stable
//! identifiers, eTags, unique names per folder, and a delta feed faithful to
//! Graph's quirks (last occurrence only, deletions without metadata,
//! descendants of a renamed folder not returned).

use std::collections::BTreeMap;
use std::path::Path;

use async_trait::async_trait;
use bd_model::{DeltaPage, RemoteChange, RemoteItem};

use crate::{DeltaSource, DownloadExpectation, DownloadReceipt, GraphError, RemoteDrive, Result};

#[derive(Clone)]
struct Node {
    parent: Option<String>,
    name: String,
    /// `None` for a folder.
    content: Option<Vec<u8>>,
    version: u64,
    deleted: bool,
    /// Sequence number of the last change, for the delta feed.
    changed_at: u64,
    package: bool,
    shared: bool,
    remote_drive_id: Option<String>,
    remote_item_id: Option<String>,
    shortcut_size: Option<u64>,
}

pub struct MemoryDrive {
    nodes: BTreeMap<String, Node>,
    seq: u64,
    next_id: u64,
    page_size: usize,
    omit_hashes: bool,
    /// Journal of the writes received through the RemoteDrive interface, for ordering tests.
    pub log: Vec<String>,
    /// Secondary drives attached by remote `drive_id`, for cross-drive shortcut/shared-folder tests.
    remote_drives: BTreeMap<String, MemoryDrive>,
    /// Items returned by `shared_with_me()`.
    shared_items: Vec<RemoteItem>,
    /// When true, `item_delta_page` returns HTTP 501 (simulating Personal OneDrive).
    reject_item_delta: bool,
    /// When true, reads and writes fail with `GraphError::AccessDenied` (simulating a revoked share).
    revoked: bool,
    /// When true, writes fail with `GraphError::AccessDenied` (simulating a read-only share).
    read_only: bool,
}

pub const ROOT_ID: &str = "ROOT";

impl Default for MemoryDrive {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryDrive {
    pub fn new() -> Self {
        let mut nodes = BTreeMap::new();
        nodes.insert(
            ROOT_ID.to_owned(),
            Node {
                parent: None,
                name: "root".into(),
                content: None,
                version: 1,
                deleted: false,
                changed_at: 1,
                package: false,
                shared: false,
                remote_drive_id: None,
                remote_item_id: None,
                shortcut_size: None,
            },
        );
        Self {
            nodes,
            seq: 1,
            next_id: 1,
            page_size: 50,
            omit_hashes: false,
            log: Vec::new(),
            remote_drives: BTreeMap::new(),
            shared_items: Vec::new(),
            reject_item_delta: false,
            revoked: false,
            read_only: false,
        }
    }

    pub fn page_size(mut self, n: usize) -> Self {
        self.page_size = n.max(1);
        self
    }

    /// Attaches a secondary drive reachable via `drives/{drive_id}/items/...`.
    pub fn attach_remote_drive(&mut self, drive_id: impl Into<String>, drive: MemoryDrive) {
        self.remote_drives.insert(drive_id.into(), drive);
    }

    /// Mutable access to an attached secondary drive for mutating remote state between sync passes.
    pub fn remote_drive_mut(&mut self, drive_id: &str) -> Option<&mut MemoryDrive> {
        self.remote_drives.get_mut(drive_id)
    }

    /// Simulates Personal OneDrive rejecting item-scoped delta (`501`).
    pub fn set_reject_item_delta(&mut self, reject: bool) {
        self.reject_item_delta = reject;
    }

    /// Simulates a revoked share returning `403 AccessDenied` on all operations.
    pub fn set_revoked(&mut self, revoked: bool) {
        self.revoked = revoked;
    }

    /// Simulates a read-only share returning `403 AccessDenied` on writes.
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    /// Adds an item returned by `shared_with_me()`.
    pub fn add_shared_with_me(&mut self, item: RemoteItem) {
        self.shared_items.push(item);
    }

    /// Omit `quick_xor_hash` on file items, simulating SharePoint / OneDrive for
    /// Business accounts that do not populate `file.hashes.quickXorHash`.
    pub fn without_hashes(mut self) -> Self {
        self.omit_hashes = true;
        self
    }

    fn etag(id: &str, version: u64) -> String {
        format!("\"{id},{version}\"")
    }

    fn to_item(&self, id: &str, n: &Node) -> RemoteItem {
        RemoteItem {
            id: id.to_owned(),
            parent_id: n.parent.clone(),
            name: n.name.clone(),
            is_folder: n.content.is_none(),
            size: n
                .shortcut_size
                .unwrap_or_else(|| n.content.as_ref().map(|c| c.len() as u64).unwrap_or(0)),
            etag: Some(Self::etag(id, n.version)),
            ctag: Some(format!("c{}", n.version)),
            quick_xor_hash: if self.omit_hashes || n.remote_drive_id.is_some() {
                None
            } else {
                n.content.as_ref().map(|c| bd_hash::hash_bytes(c))
            },
            modified: None,
            package: n.package,
            shared: n.shared,
            checked_out_by: None,
            remote_drive_id: n.remote_drive_id.clone(),
            remote_item_id: n.remote_item_id.clone(),
        }
    }

    fn live(&self, id: &str) -> Result<&Node> {
        self.nodes.get(id).filter(|n| !n.deleted).ok_or(GraphError::NotFound)
    }

    fn bump(&mut self, id: &str) {
        self.seq += 1;
        let seq = self.seq;
        let n = self.nodes.get_mut(id).expect("existing node");
        n.version += 1;
        n.changed_at = seq;
    }

    fn child_named(&self, parent: &str, name: &str) -> Option<&str> {
        // OneDrive is case-insensitive.
        let wanted = name.to_lowercase();
        self.nodes
            .iter()
            .find(|(_, n)| !n.deleted && n.parent.as_deref() == Some(parent) && n.name.to_lowercase() == wanted)
            .map(|(id, _)| id.as_str())
    }

    fn insert(&mut self, parent: &str, name: &str, content: Option<Vec<u8>>) -> Result<String> {
        let p = self.live(parent)?;
        if p.content.is_some() {
            return Err(GraphError::Status {
                status: 400,
                body: "the parent is not a folder".into(),
            });
        }
        if self.child_named(parent, name).is_some() {
            return Err(GraphError::NameConflict);
        }
        let id = format!("ITEM{:06}", self.next_id);
        self.next_id += 1;
        self.seq += 1;
        self.nodes.insert(
            id.clone(),
            Node {
                parent: Some(parent.to_owned()),
                name: name.to_owned(),
                content,
                version: 1,
                deleted: false,
                changed_at: self.seq,
                package: false,
                shared: false,
                remote_drive_id: None,
                remote_item_id: None,
                shortcut_size: None,
            },
        );
        Ok(id)
    }

    // --- “User” operations: what another device or the website would do. ---

    pub fn put_file(&mut self, parent: &str, name: &str, content: &[u8]) -> Result<String> {
        self.insert(parent, name, Some(content.to_vec()))
    }

    pub fn put_folder(&mut self, parent: &str, name: &str) -> Result<String> {
        self.insert(parent, name, None)
    }

    /// Creates a cross-drive shortcut (`remoteItem`) pointing to `(target_drive_id, target_item_id)`.
    pub fn put_shortcut(
        &mut self,
        parent: &str,
        name: &str,
        target_drive_id: &str,
        target_item_id: &str,
        is_folder: bool,
        size: u64,
    ) -> Result<String> {
        let content = if is_folder { None } else { Some(Vec::new()) };
        let id = self.insert(parent, name, content)?;
        let n = self.nodes.get_mut(&id).unwrap();
        n.shared = true;
        n.remote_drive_id = Some(target_drive_id.to_owned());
        n.remote_item_id = Some(target_item_id.to_owned());
        n.shortcut_size = Some(size);
        Ok(id)
    }

    /// A OneNote notebook: a folder marked as a package.
    pub fn put_package(&mut self, parent: &str, name: &str) -> Result<String> {
        let id = self.insert(parent, name, None)?;
        self.nodes.get_mut(&id).unwrap().package = true;
        Ok(id)
    }

    pub fn write(&mut self, id: &str, content: &[u8]) -> Result<()> {
        if self.live(id)?.content.is_none() {
            return Err(GraphError::Status {
                status: 400,
                body: "this is a folder".into(),
            });
        }
        self.nodes.get_mut(id).unwrap().content = Some(content.to_vec());
        self.bump(id);
        Ok(())
    }

    /// Bumps an item's eTag/version without changing its content (e.g. a SharePoint metadata edit).
    pub fn bump_etag(&mut self, id: &str) -> Result<()> {
        self.live(id)?;
        self.bump(id);
        Ok(())
    }

    pub fn rename(&mut self, id: &str, new_parent: &str, new_name: &str) -> Result<()> {
        self.live(id)?;
        self.live(new_parent)?;
        // A folder cannot be moved into itself.
        let mut cursor = Some(new_parent.to_owned());
        while let Some(c) = cursor {
            if c == id {
                return Err(GraphError::Status {
                    status: 400,
                    body: "move into itself".into(),
                });
            }
            cursor = self.nodes.get(&c).and_then(|n| n.parent.clone());
        }
        if let Some(other) = self.child_named(new_parent, new_name) {
            if other != id {
                return Err(GraphError::NameConflict);
            }
        }
        let n = self.nodes.get_mut(id).unwrap();
        n.parent = Some(new_parent.to_owned());
        n.name = new_name.to_owned();
        self.bump(id);
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Result<()> {
        if id == ROOT_ID {
            return Err(GraphError::Status {
                status: 400,
                body: "the root cannot be deleted".into(),
            });
        }
        self.live(id)?;
        let mut stack = vec![id.to_owned()];
        while let Some(cur) = stack.pop() {
            let children: Vec<String> = self
                .nodes
                .iter()
                .filter(|(_, n)| !n.deleted && n.parent.as_deref() == Some(cur.as_str()))
                .map(|(i, _)| i.clone())
                .collect();
            stack.extend(children);
            self.nodes.get_mut(&cur).unwrap().deleted = true;
            self.bump(&cur);
        }
        Ok(())
    }

    // --- Inspection, for tests. ---

    pub fn etag_of(&self, id: &str) -> Option<String> {
        self.nodes
            .get(id)
            .filter(|n| !n.deleted)
            .map(|n| Self::etag(id, n.version))
    }

    pub fn id_at(&self, path: &str) -> Option<String> {
        let mut cur = ROOT_ID.to_owned();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            cur = self.child_named(&cur, part)?.to_owned();
        }
        Some(cur)
    }

    /// Every live item: path → content (`None` for a folder).
    pub fn snapshot(&self) -> BTreeMap<String, Option<Vec<u8>>> {
        let mut out = BTreeMap::new();
        for (id, n) in &self.nodes {
            if n.deleted || id == ROOT_ID {
                continue;
            }
            let mut parts = vec![n.name.clone()];
            let mut cur = n.parent.clone();
            while let Some(p) = cur {
                if p == ROOT_ID {
                    break;
                }
                let pn = &self.nodes[&p];
                parts.push(pn.name.clone());
                cur = pn.parent.clone();
            }
            parts.reverse();
            out.insert(parts.join("/"), n.content.clone());
        }
        out
    }
    /// Returns true if `id` is `root_id` or a descendant of `root_id` (including deleted items).
    fn in_subtree(&self, id: &str, root_id: &str) -> bool {
        let mut cur = Some(id.to_owned());
        for _ in 0..4096 {
            let Some(c) = cur else { return false };
            if c == root_id {
                return true;
            }
            cur = self.nodes.get(&c).and_then(|n| n.parent.clone());
        }
        false
    }

    fn item_delta_local(&self, root_id: &str, link: Option<&str>) -> Result<DeltaPage> {
        if self.revoked {
            return Err(GraphError::AccessDenied("share revoked".into()));
        }
        if self.reject_item_delta {
            return Err(GraphError::Status {
                status: 501,
                body: "item-scoped delta not supported on personal drive".into(),
            });
        }
        self.live(root_id)?;
        let (since, until, offset) = match link {
            None => (0, self.seq, 0),
            Some(l) => {
                let parts: Vec<u64> = l
                    .strip_prefix("mem:")
                    .map(|r| r.split(':').filter_map(|p| p.parse().ok()).collect())
                    .unwrap_or_default();
                match parts.as_slice() {
                    [since] => (*since, self.seq, 0),
                    [since, until, offset] => (*since, *until, *offset as usize),
                    _ => {
                        return Err(GraphError::Status {
                            status: 400,
                            body: format!("lien inconnu {l}"),
                        })
                    }
                }
            }
        };
        let mut changed: Vec<(&String, &Node)> = self
            .nodes
            .iter()
            .filter(|(id, _)| self.in_subtree(id, root_id))
            .filter(|(_, n)| n.changed_at > since && n.changed_at <= until)
            .filter(|(_, n)| !(since == 0 && n.deleted))
            .collect();
        changed.sort_by_key(|(id, n)| (n.changed_at, (*id).clone()));
        let total = changed.len();
        let changes = changed
            .into_iter()
            .skip(offset)
            .take(self.page_size)
            .map(|(id, n)| {
                if n.deleted {
                    RemoteChange::Deleted { id: id.clone() }
                } else {
                    RemoteChange::Upsert(self.to_item(id, n))
                }
            })
            .collect();
        let end = (offset + self.page_size).min(total);
        Ok(if end >= total {
            DeltaPage {
                changes,
                next_link: None,
                delta_link: Some(format!("mem:{until}")),
            }
        } else {
            DeltaPage {
                changes,
                next_link: Some(format!("mem:{since}:{until}:{end}")),
                delta_link: None,
            }
        })
    }

    fn list_children_local(&self, parent_id: &str, next_link: Option<&str>) -> Result<(Vec<RemoteItem>, Option<String>)> {
        if self.revoked {
            return Err(GraphError::AccessDenied("share revoked".into()));
        }
        self.live(parent_id)?;
        let offset = match next_link {
            None => 0usize,
            Some(l) => l
                .strip_prefix("memchildren:")
                .and_then(|s| s.parse::<usize>().ok())
                .ok_or_else(|| GraphError::Status {
                    status: 400,
                    body: format!("unknown children link {l}"),
                })?,
        };
        let children: Vec<(&String, &Node)> = self
            .nodes
            .iter()
            .filter(|(_, n)| !n.deleted && n.parent.as_deref() == Some(parent_id))
            .collect();
        let total = children.len();
        let items: Vec<RemoteItem> = children
            .into_iter()
            .skip(offset)
            .take(self.page_size)
            .map(|(id, n)| self.to_item(id, n))
            .collect();
        let end = (offset + self.page_size).min(total);
        let next = (end < total).then(|| format!("memchildren:{end}"));
        Ok((items, next))
    }
}

#[async_trait]
impl DeltaSource for MemoryDrive {
    async fn delta_page(&mut self, link: Option<&str>) -> Result<DeltaPage> {
        if self.revoked {
            return Err(GraphError::AccessDenied("drive revoked".into()));
        }
        // Link: “mem:<from>:<to>:<offset>”. The snapshot is frozen at “to”
        // so that pagination stays consistent.
        let (since, until, offset) = match link {
            None => (0, self.seq, 0),
            Some(l) => {
                let parts: Vec<u64> = l
                    .strip_prefix("mem:")
                    .map(|r| r.split(':').filter_map(|p| p.parse().ok()).collect())
                    .unwrap_or_default();
                match parts.as_slice() {
                    [since] => (*since, self.seq, 0),
                    [since, until, offset] => (*since, *until, *offset as usize),
                    _ => {
                        return Err(GraphError::Status {
                            status: 400,
                            body: format!("lien inconnu {l}"),
                        })
                    }
                }
            }
        };
        let mut changed: Vec<(&String, &Node)> = self
            .nodes
            .iter()
            .filter(|(_, n)| n.changed_at > since && n.changed_at <= until)
            // An item created then deleted between two deltas does not appear in a first enumeration.
            .filter(|(_, n)| !(since == 0 && n.deleted))
            .collect();
        // Parents before children in an enumeration, like Graph; otherwise in order of change.
        changed.sort_by_key(|(id, n)| (n.changed_at, (*id).clone()));
        let total = changed.len();
        let changes = changed
            .into_iter()
            .skip(offset)
            .take(self.page_size)
            .map(|(id, n)| {
                if n.deleted {
                    RemoteChange::Deleted { id: id.clone() }
                } else {
                    RemoteChange::Upsert(self.to_item(id, n))
                }
            })
            .collect();
        let end = (offset + self.page_size).min(total);
        Ok(if end >= total {
            DeltaPage {
                changes,
                next_link: None,
                delta_link: Some(format!("mem:{until}")),
            }
        } else {
            DeltaPage {
                changes,
                next_link: Some(format!("mem:{since}:{until}:{end}")),
                delta_link: None,
            }
        })
    }

    async fn item_delta_page(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        link: Option<&str>,
    ) -> Result<DeltaPage> {
        let drive = self
            .remote_drives
            .get(remote_drive_id)
            .ok_or(GraphError::NotFound)?;
        drive.item_delta_local(remote_item_id, link)
    }

    async fn list_children_page(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        next_link: Option<&str>,
    ) -> Result<(Vec<RemoteItem>, Option<String>)> {
        let drive = self
            .remote_drives
            .get(remote_drive_id)
            .ok_or(GraphError::NotFound)?;
        drive.list_children_local(remote_item_id, next_link)
    }

    async fn shared_with_me(&mut self) -> Result<Vec<RemoteItem>> {
        Ok(self.shared_items.clone())
    }
}

#[async_trait]
impl RemoteDrive for MemoryDrive {
    async fn download(
        &mut self,
        id: &str,
        dest: &Path,
        expected: &DownloadExpectation,
    ) -> Result<DownloadReceipt> {
        if self.revoked {
            return Err(GraphError::AccessDenied("share revoked".into()));
        }
        let n = self.live(id)?;
        if n.remote_drive_id.is_some() && n.remote_item_id.is_some() {
            return Err(GraphError::Status {
                status: 400,
                body: "attempted direct download of shortcut stub instead of target drive".into(),
            });
        }
        if expected
            .if_match
            .as_deref()
            .is_some_and(|m| !m.is_empty() && Self::etag(id, n.version) != m)
        {
            return Err(GraphError::PreconditionFailed);
        }
        let content = n.content.clone().ok_or(GraphError::NotFound)?;
        let bytes = content.len() as u64;
        if let Some(exp_size) = expected.size {
            if bytes != exp_size {
                return Err(GraphError::IntegrityMismatch(format!(
                    "file size mismatch: expected {exp_size} bytes, received {bytes}"
                )));
            }
        }
        let quick_xor_hash = bd_hash::hash_bytes(&content);
        if let Some(exp_hash) = expected.quick_xor_hash.as_deref().filter(|h| !h.is_empty()) {
            if quick_xor_hash != exp_hash {
                return Err(GraphError::IntegrityMismatch(format!(
                    "quickXorHash mismatch: expected {exp_hash}, got {quick_xor_hash}"
                )));
            }
        }
        std::fs::write(dest, content)?;
        Ok(DownloadReceipt { bytes, quick_xor_hash })
    }

    async fn upload_new(&mut self, parent_id: &str, name: &str, src: &Path) -> Result<RemoteItem> {
        if self.revoked || self.read_only {
            return Err(GraphError::AccessDenied("read-only share".into()));
        }
        let content = std::fs::read(src)?;
        let id = self.insert(parent_id, name, Some(content))?;
        self.log.push(format!("upload {name}"));
        Ok(self.to_item(&id, &self.nodes[&id]))
    }

    async fn upload_replace(&mut self, id: &str, if_match: &str, src: &Path) -> Result<RemoteItem> {
        if self.revoked || self.read_only {
            return Err(GraphError::AccessDenied("read-only share".into()));
        }
        let n = self.live(id)?;
        if Self::etag(id, n.version) != if_match {
            return Err(GraphError::PreconditionFailed);
        }
        let name = n.name.clone();
        let content = std::fs::read(src)?;
        self.write(id, &content)?;
        self.log.push(format!("replace {name}"));
        Ok(self.to_item(id, &self.nodes[id]))
    }

    async fn create_folder(&mut self, parent_id: &str, name: &str) -> Result<RemoteItem> {
        if self.revoked || self.read_only {
            return Err(GraphError::AccessDenied("read-only share".into()));
        }
        let id = self.insert(parent_id, name, None)?;
        Ok(self.to_item(&id, &self.nodes[&id]))
    }

    async fn move_item(
        &mut self,
        id: &str,
        new_parent_id: &str,
        new_name: &str,
        if_match: Option<&str>,
    ) -> Result<RemoteItem> {
        if self.revoked || self.read_only {
            return Err(GraphError::AccessDenied("read-only share".into()));
        }
        let n = self.live(id)?;
        if if_match.is_some_and(|m| Self::etag(id, n.version) != m) {
            return Err(GraphError::PreconditionFailed);
        }
        self.rename(id, new_parent_id, new_name)?;
        self.log.push(format!("move {new_name}"));
        Ok(self.to_item(id, &self.nodes[id]))
    }

    async fn delete(&mut self, id: &str, if_match: Option<&str>) -> Result<()> {
        if self.revoked || self.read_only {
            return Err(GraphError::AccessDenied("read-only share".into()));
        }
        let n = self.live(id)?;
        if if_match.is_some_and(|m| Self::etag(id, n.version) != m) {
            return Err(GraphError::PreconditionFailed);
        }
        self.log.push(format!("delete {}", n.name));
        self.remove(id)
    }

    async fn get_item(&mut self, id: &str) -> Result<RemoteItem> {
        let n = self.live(id)?;
        Ok(self.to_item(id, n))
    }

    async fn has_children(&mut self, id: &str) -> Result<bool> {
        if self.revoked {
            return Err(GraphError::AccessDenied("share revoked".into()));
        }
        self.live(id)?;
        Ok(self
            .nodes
            .values()
            .any(|n| !n.deleted && n.parent.as_deref() == Some(id)))
    }

    async fn download_from_drive(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        dest: &Path,
        expected: &DownloadExpectation,
    ) -> Result<DownloadReceipt> {
        let drive = self
            .remote_drives
            .get_mut(remote_drive_id)
            .ok_or(GraphError::NotFound)?;
        drive.download(remote_item_id, dest, expected).await
    }

    async fn upload_new_in_drive(
        &mut self,
        remote_drive_id: &str,
        parent_item_id: &str,
        name: &str,
        src: &Path,
    ) -> Result<RemoteItem> {
        let drive = self
            .remote_drives
            .get_mut(remote_drive_id)
            .ok_or(GraphError::NotFound)?;
        drive.upload_new(parent_item_id, name, src).await
    }

    async fn upload_replace_in_drive(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        if_match: &str,
        src: &Path,
    ) -> Result<RemoteItem> {
        let drive = self
            .remote_drives
            .get_mut(remote_drive_id)
            .ok_or(GraphError::NotFound)?;
        drive.upload_replace(remote_item_id, if_match, src).await
    }

    async fn create_folder_in_drive(
        &mut self,
        remote_drive_id: &str,
        parent_item_id: &str,
        name: &str,
    ) -> Result<RemoteItem> {
        let drive = self
            .remote_drives
            .get_mut(remote_drive_id)
            .ok_or(GraphError::NotFound)?;
        drive.create_folder(parent_item_id, name).await
    }

    async fn move_item_in_drive(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        new_parent_item_id: &str,
        new_name: &str,
        if_match: Option<&str>,
    ) -> Result<RemoteItem> {
        let drive = self
            .remote_drives
            .get_mut(remote_drive_id)
            .ok_or(GraphError::NotFound)?;
        drive
            .move_item(remote_item_id, new_parent_item_id, new_name, if_match)
            .await
    }

    async fn delete_in_drive(
        &mut self,
        remote_drive_id: &str,
        remote_item_id: &str,
        if_match: Option<&str>,
    ) -> Result<()> {
        let drive = self
            .remote_drives
            .get_mut(remote_drive_id)
            .ok_or(GraphError::NotFound)?;
        drive.delete(remote_item_id, if_match).await
    }

    async fn get_item_in_drive(&mut self, remote_drive_id: &str, remote_item_id: &str) -> Result<RemoteItem> {
        let drive = self
            .remote_drives
            .get_mut(remote_drive_id)
            .ok_or(GraphError::NotFound)?;
        drive.get_item(remote_item_id).await
    }

    async fn has_children_in_drive(&mut self, remote_drive_id: &str, remote_item_id: &str) -> Result<bool> {
        let drive = self
            .remote_drives
            .get_mut(remote_drive_id)
            .ok_or(GraphError::NotFound)?;
        drive.has_children(remote_item_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn drain(d: &mut MemoryDrive, mut link: Option<String>) -> (Vec<RemoteChange>, String) {
        let mut all = Vec::new();
        loop {
            let p = d.delta_page(link.as_deref()).await.unwrap();
            all.extend(p.changes);
            if let Some(dl) = p.delta_link {
                return (all, dl);
            }
            link = p.next_link;
        }
    }

    #[tokio::test]
    async fn delta_reports_only_what_changed_and_only_last_state() {
        let mut d = MemoryDrive::new().page_size(2);
        let docs = d.put_folder(ROOT_ID, "Docs").unwrap();
        let a = d.put_file(&docs, "a.txt", b"1").unwrap();
        d.put_file(&docs, "b.txt", b"2").unwrap();
        let (first, link) = drain(&mut d, None).await;
        assert_eq!(first.len(), 4, "root, folder, two files");

        d.write(&a, b"11").unwrap();
        d.write(&a, b"111").unwrap();
        d.rename(&docs, ROOT_ID, "Papiers").unwrap();
        let (second, link2) = drain(&mut d, Some(link)).await;
        assert_eq!(second.len(), 2, "a.txt only once, and the folder without its children");

        let (third, _) = drain(&mut d, Some(link2)).await;
        assert!(third.is_empty());
        assert!(d.snapshot().contains_key("Papiers/a.txt"));
    }

    #[tokio::test]
    async fn names_are_unique_ignoring_case_and_etags_guard_writes() {
        let mut d = MemoryDrive::new();
        let a = d.put_file(ROOT_ID, "A.txt", b"x").unwrap();
        assert!(matches!(
            d.put_file(ROOT_ID, "a.TXT", b"y"),
            Err(GraphError::NameConflict)
        ));
        let stale = d.etag_of(&a).unwrap();
        d.write(&a, b"z").unwrap();
        assert!(matches!(
            d.delete(&a, Some(&stale)).await,
            Err(GraphError::PreconditionFailed)
        ));
        let fresh = d.etag_of(&a).unwrap();
        d.delete(&a, Some(&fresh)).await.unwrap();
        assert!(d.snapshot().is_empty());
    }

    #[tokio::test]
    async fn deleting_a_folder_reports_every_descendant() {
        let mut d = MemoryDrive::new();
        let f = d.put_folder(ROOT_ID, "F").unwrap();
        let g = d.put_folder(&f, "G").unwrap();
        d.put_file(&g, "x", b"x").unwrap();
        let (_, link) = drain(&mut d, None).await;
        d.remove(&f).unwrap();
        let (changes, _) = drain(&mut d, Some(link)).await;
        assert_eq!(
            changes
                .iter()
                .filter(|c| matches!(c, RemoteChange::Deleted { .. }))
                .count(),
            3
        );
    }
}
