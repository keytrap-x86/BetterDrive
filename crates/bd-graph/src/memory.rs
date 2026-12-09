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
}

pub struct MemoryDrive {
    nodes: BTreeMap<String, Node>,
    seq: u64,
    next_id: u64,
    page_size: usize,
    omit_hashes: bool,
    /// Journal of the writes received through the RemoteDrive interface, for ordering tests.
    pub log: Vec<String>,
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
            },
        );
        Self {
            nodes,
            seq: 1,
            next_id: 1,
            page_size: 50,
            omit_hashes: false,
            log: Vec::new(),
        }
    }

    pub fn page_size(mut self, n: usize) -> Self {
        self.page_size = n.max(1);
        self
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
            size: n.content.as_ref().map(|c| c.len() as u64).unwrap_or(0),
            etag: Some(Self::etag(id, n.version)),
            ctag: Some(format!("c{}", n.version)),
            quick_xor_hash: if self.omit_hashes {
                None
            } else {
                n.content.as_ref().map(|c| bd_hash::hash_bytes(c))
            },
            modified: None,
            package: n.package,
            shared: false,
            checked_out_by: None,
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

    /// Simulates a metadata-only eTag bump (such as SharePoint property indexing)
    /// without changing the item's content bytes.
    pub fn bump_etag(&mut self, id: &str) -> Result<()> {
        self.live(id)?;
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
}

#[async_trait]
impl DeltaSource for MemoryDrive {
    async fn delta_page(&mut self, link: Option<&str>) -> Result<DeltaPage> {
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
}

#[async_trait]
impl RemoteDrive for MemoryDrive {
    async fn download(
        &mut self,
        id: &str,
        dest: &Path,
        expected: &DownloadExpectation,
    ) -> Result<DownloadReceipt> {
        let n = self.live(id)?;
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
        let content = std::fs::read(src)?;
        let id = self.insert(parent_id, name, Some(content))?;
        self.log.push(format!("upload {name}"));
        Ok(self.to_item(&id, &self.nodes[&id]))
    }

    async fn upload_replace(&mut self, id: &str, if_match: &str, src: &Path) -> Result<RemoteItem> {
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
        let n = self.live(id)?;
        if if_match.is_some_and(|m| Self::etag(id, n.version) != m) {
            return Err(GraphError::PreconditionFailed);
        }
        self.rename(id, new_parent_id, new_name)?;
        self.log.push(format!("move {new_name}"));
        Ok(self.to_item(id, &self.nodes[id]))
    }

    async fn delete(&mut self, id: &str, if_match: Option<&str>) -> Result<()> {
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
        self.live(id)?;
        Ok(self
            .nodes
            .values()
            .any(|n| !n.deleted && n.parent.as_deref() == Some(id)))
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
