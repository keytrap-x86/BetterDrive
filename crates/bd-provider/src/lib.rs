//! What system integrations ask of the engine.
//!
//! File Provider (macOS) and Cloud Files (Windows) work the other way round
//! from a classic synced folder: the system asks the questions (“what does
//! this folder contain?”, “what is new since this point?”) and the engine
//! answers, from the remote tree kept up to date by the delta feed.
//! This crate gives those answers, knowing nothing of the OS or the network.
//!
//! OneNote notebooks and their content are not shown: like the official
//! client, we leave them to OneNote.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use bd_model::ItemPermissions;
use bd_store::{RemoteRow, Store};

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error(transparent)]
    Store(#[from] bd_store::StoreError),
    #[error("the drive has not been read yet: no known root")]
    NotEnumerated,
}

type Result<T> = std::result::Result<T, ProviderError>;

/// An item as the system sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    /// `None` for the root only.
    pub parent_id: Option<String>,
    pub name: String,
    pub is_folder: bool,
    pub size: u64,
    /// Modification timestamp, ISO 8601.
    pub modified: Option<String>,
    /// Changes whenever the item changes (name, place or content).
    pub version: String,
    /// Changes only when the content changes: tells whether to download again.
    pub content_version: String,
    /// `quickXorHash` reported by OneDrive, when present.
    pub hash: Option<String>,
    /// True when OneDrive/SharePoint denied write permission on this item or folder.
    pub read_only: bool,
    /// Granular effective SharePoint/OneDrive permissions (`Add`, `Edit`, `Delete`, checkout lock).
    pub perms: ItemPermissions,
    /// True when Graph reports a `shared` facet on this item or folder.
    pub shared: bool,
    /// Target drive ID for cross-drive shortcuts and mounted shared items.
    pub remote_drive_id: Option<String>,
    /// Target item ID in `remote_drive_id` for cross-drive shortcuts and mounted shared items.
    pub remote_item_id: Option<String>,
}

/// One page of a folder's children.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub items: Vec<Item>,
    /// Pass it back to get the next page; `None` when done.
    pub next: Option<i64>,
}

/// What changed since a given point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    pub updated: Vec<Item>,
    pub deleted: Vec<String>,
    /// The new point, to pass back next time.
    pub anchor: i64,
    /// True if more changes remain after this batch.
    pub more: bool,
}

pub struct Provider {
    store: Store,
    drive: i64,
    /// Is this remote folder a OneNote notebook, or inside one?
    packages: RefCell<HashMap<String, bool>>,
    /// `change_anchor` when `packages` was last populated; invalidated automatically on change.
    packages_anchor: Cell<i64>,
}

impl Provider {
    pub fn new(store: Store, drive: i64) -> Self {
        Self {
            store,
            drive,
            packages: RefCell::new(HashMap::new()),
            packages_anchor: Cell::new(-1),
        }
    }

    fn sync_package_cache(&self) -> Result<()> {
        let anchor = self.store.change_anchor(self.drive)?;
        if self.packages_anchor.get() != anchor || self.packages.borrow().len() > 4096 {
            self.packages.borrow_mut().clear();
            self.packages_anchor.set(anchor);
        }
        Ok(())
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Gives the database back, to start over without an account.
    pub fn into_store(self) -> Store {
        self.store
    }

    /// To bring the remote tree up to date (delta feed).
    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    pub fn root(&self) -> Result<Item> {
        let id = self
            .store
            .remote_root(self.drive)?
            .ok_or(ProviderError::NotEnumerated)?;
        let row = self
            .store
            .remote_get(self.drive, &id)?
            .ok_or(ProviderError::NotEnumerated)?;
        Ok(to_item(row))
    }

    /// An item by its identifier; `None` if unknown, deleted or hidden.
    pub fn item(&self, id: &str) -> Result<Option<Item>> {
        self.sync_package_cache()?;
        let overlay = self.store.pending_overlay(self.drive)?;
        let resolved = self.store.resolve_id(self.drive, id)?;
        let row = if overlay.is_empty() {
            self.store.remote_get(self.drive, &resolved)?
        } else {
            self.store.effective_get_with_overlay(self.drive, &resolved, &overlay)?
        };
        match row {
            Some(r) if !r.deleted && !self.hidden_with_overlay(&r, &overlay)? => Ok(Some(to_item(r))),
            _ => Ok(None),
        }
    }

    /// A folder's child by name (ASCII case-insensitive); `None` if unknown, deleted or hidden.
    pub fn child(&self, parent_id: &str, name: &str) -> Result<Option<Item>> {
        self.sync_package_cache()?;
        let overlay = self.store.pending_overlay(self.drive)?;
        let row = if overlay.is_empty() {
            self.store.remote_child(self.drive, parent_id, name)?
        } else {
            let parent_id = self.store.resolve_id(self.drive, parent_id)?;
            self.store.effective_child(self.drive, &parent_id, name)?
        };
        match row {
            Some(r) if !r.deleted && !self.hidden_with_overlay(&r, &overlay)? => Ok(Some(to_item(r))),
            _ => Ok(None),
        }
    }

    /// A folder's children, page by page. `cursor` is `None` at first,
    /// then the `next` of the previous page.
    pub fn children(&self, parent_id: &str, cursor: Option<i64>, limit: u32) -> Result<Page> {
        if limit == 0 {
            return Ok(Page {
                items: Vec::new(),
                next: None,
            });
        }
        self.sync_package_cache()?;
        let parent_id = self.store.resolve_id(self.drive, parent_id)?;
        let overlay = self.store.pending_overlay(self.drive)?;
        // If the parent itself is deleted or a OneNote package (or inside one) or an inaccessible shared mount,
        // none of its children are shown.
        let parent_row = if overlay.is_empty() {
            self.store.remote_get(self.drive, &parent_id)?
        } else {
            self.store
                .effective_get_with_overlay(self.drive, &parent_id, &overlay)?
        };
        if let Some(parent) = parent_row {
            if parent.deleted || self.hidden_with_overlay(&parent, &overlay)? {
                return Ok(Page {
                    items: Vec::new(),
                    next: None,
                });
            }
        } else if !overlay.is_empty() && overlay.is_explicitly_deleted(&parent_id) {
            return Ok(Page {
                items: Vec::new(),
                next: None,
            });
        }
        if let Some(mount) = self.store.get_mount_by_anchor(self.drive, &parent_id)? {
            if mount.inaccessible {
                return Ok(Page {
                    items: Vec::new(),
                    next: None,
                });
            }
        }
        let mut after = cursor.unwrap_or(0);
        let fetch_limit = limit.saturating_add(1);
        loop {
            let mut rows = self
                .store
                .remote_children_page(self.drive, &parent_id, after, fetch_limit)?;
            let has_more = rows.len() > limit as usize;
            if has_more {
                rows.truncate(limit as usize);
            }
            let next = has_more.then(|| rows.last().map(|r| r.local_id)).flatten();
            let mut items = Vec::with_capacity(rows.len());
            if overlay.is_empty() {
                for r in rows {
                    if !self.hidden_with_overlay(&r, &overlay)? {
                        items.push(to_item(r));
                    }
                }
            } else {
                for r in rows {
                    if let Some(eff) = self.store.effective_get_with_overlay(self.drive, &r.id, &overlay)? {
                        if !eff.deleted
                            && eff.parent_id.as_deref() == Some(parent_id.as_str())
                            && !self.hidden_with_overlay(&eff, &overlay)?
                        {
                            items.push(to_item(eff));
                        }
                    }
                }
                if next.is_none() {
                    for add in self.store.overlay_additions_in(self.drive, &parent_id, &overlay)? {
                        if !self.hidden_with_overlay(&add, &overlay)? {
                            items.push(to_item(add));
                        }
                    }
                }
            }
            // Never return an empty page with `next: Some(...)` if filtering hid every row.
            if !items.is_empty() || next.is_none() {
                return Ok(Page { items, next });
            }
            after = next.unwrap();
        }
    }

    /// The current point: everything already stored is “before”.
    pub fn anchor(&self) -> Result<i64> {
        Ok(self.store.change_anchor(self.drive)?)
    }

    /// Remote changes recorded after `anchor`, with the optimistic `pending_ops` overlay applied
    /// and optionally scoped to a single `parent` folder.
    /// When `parent` is `Some`, only items updated/deleted in `parent` or moved out of `parent`
    /// are returned (moved-out items appear in `deleted`), and `anchor` advances to the current
    /// drive anchor when no further pages remain.
    pub fn changes_since(&self, anchor: i64, limit: u32, parent: Option<&str>) -> Result<Changes> {
        if limit == 0 {
            return Ok(Changes {
                updated: Vec::new(),
                deleted: Vec::new(),
                anchor,
                more: false,
            });
        }
        // A folder may have become visible or hidden in the meantime.
        self.packages.borrow_mut().clear();
        let resolved_parent = match parent {
            Some(p) => Some(self.store.resolve_id(self.drive, p)?),
            None => None,
        };
        let parent_ref = resolved_parent.as_deref();
        let fetch_limit = limit.saturating_add(1);
        let overlay = self.store.pending_overlay(self.drive)?;
        let remaps = self.store.pending_id_remaps_since(self.drive, anchor)?;
        let mut rows = match parent_ref {
            Some(parent_id) => self
                .store
                .remote_changes_since_in_parent(self.drive, parent_id, anchor, fetch_limit)?,
            None => self.store.remote_changes_since(self.drive, anchor, fetch_limit)?,
        };
        if overlay.is_empty() && remaps.is_empty() {
            let more = rows.len() > limit as usize;
            if more {
                rows.truncate(limit as usize);
            }
            let mut out = Changes {
                updated: Vec::new(),
                deleted: Vec::new(),
                anchor,
                more,
            };
            for (seq, r) in rows {
                out.anchor = seq;
                let moved_out = parent_ref.is_some_and(|p| r.parent_id.as_deref() != Some(p));
                if r.deleted || moved_out {
                    out.deleted.push(r.id);
                } else if r.parent_id.is_some() && !self.hidden_with_overlay(&r, &overlay)? {
                    out.updated.push(to_item(r));
                }
            }
            if parent_ref.is_some() && !more {
                let current = self.store.change_anchor(self.drive)?;
                out.anchor = out.anchor.max(current);
            }
            return Ok(out);
        }

        enum ChangeEv {
            Item(String),
            RemapDeleted(String),
        }
        let remote_had_more = rows.len() > limit as usize;
        let mut events: Vec<(i64, ChangeEv)> = Vec::new();
        for (seq, r) in rows {
            events.push((seq, ChangeEv::Item(r.id)));
        }
        for op in self.store.pending_ops_since(self.drive, anchor)? {
            let relevant = match parent_ref {
                None => true,
                Some(p) => {
                    op.parent_id.as_deref() == Some(p)
                        || self
                            .store
                            .remote_get(self.drive, &op.target_id)?
                            .is_some_and(|r| r.parent_id.as_deref() == Some(p))
                }
            };
            if relevant {
                events.push((op.change_seq, ChangeEv::Item(op.target_id)));
            }
        }
        for remap in remaps {
            let relevant = match parent_ref {
                None => true,
                Some(p) => self
                    .store
                    .effective_get_with_overlay(self.drive, &remap.remote_id, &overlay)?
                    .is_none_or(|r| r.parent_id.as_deref() == Some(p)),
            };
            if relevant {
                events.push((remap.change_seq, ChangeEv::RemapDeleted(remap.local_id)));
            }
        }
        events.sort_by_key(|(seq, _)| *seq);
        let more = remote_had_more || events.len() > limit as usize;
        if events.len() > limit as usize {
            events.truncate(limit as usize);
        }
        let mut out = Changes {
            updated: Vec::new(),
            deleted: Vec::new(),
            anchor,
            more,
        };
        for (seq, ev) in events {
            out.anchor = seq;
            match ev {
                ChangeEv::RemapDeleted(local_id) => {
                    out.deleted.push(local_id);
                }
                ChangeEv::Item(id) => {
                    let eff = self.store.effective_get_with_overlay(self.drive, &id, &overlay)?;
                    match eff {
                        None => out.deleted.push(id),
                        Some(r) if r.deleted || parent_ref.is_some_and(|p| r.parent_id.as_deref() != Some(p)) => {
                            out.deleted.push(r.id);
                        }
                        Some(r) if r.parent_id.is_some() && !self.hidden_with_overlay(&r, &overlay)? => {
                            out.updated.push(to_item(r));
                        }
                        Some(_) => {}
                    }
                }
            }
        }
        if parent_ref.is_some() && !more {
            let current = self.store.change_anchor(self.drive)?;
            out.anchor = out.anchor.max(current);
        }
        Ok(out)
    }

    fn hidden_with_overlay(&self, r: &RemoteRow, overlay: &bd_store::PendingOverlay) -> Result<bool> {
        if r.package || (r.parent_id.is_some() && !bd_model::names::is_safe_filename(&r.name)) {
            return Ok(true);
        }
        if let Some(mid) = r.mount_id {
            if self.store.is_mount_inaccessible(mid)? {
                return Ok(true);
            }
        }
        let mut chain = Vec::new();
        let mut cur = r.parent_id.clone();
        let mut found = false;
        while let Some(id) = cur {
            if overlay.is_empty() {
                if let Some(&known) = self.packages.borrow().get(&id) {
                    found = known;
                    break;
                }
            }
            let p = if overlay.is_empty() {
                self.store.remote_get(self.drive, &id)?
            } else {
                self.store.effective_get_with_overlay(self.drive, &id, overlay)?
            };
            let Some(p) = p else {
                if !overlay.is_empty() && overlay.is_explicitly_deleted(&id) {
                    found = true;
                }
                break;
            };
            chain.push(id);
            if p.package || p.deleted || (p.parent_id.is_some() && !bd_model::names::is_safe_filename(&p.name)) {
                found = true;
                break;
            }
            if chain.len() > 4096 {
                break;
            }
            cur = p.parent_id;
        }
        if overlay.is_empty() {
            let mut cache = self.packages.borrow_mut();
            for id in chain {
                cache.insert(id, found);
            }
        }
        Ok(found)
    }
}

fn to_item(r: RemoteRow) -> Item {
    let version = r.etag.clone().unwrap_or_else(|| {
        format!(
            "{}:{}:{}:{}",
            r.parent_id.as_deref().unwrap_or(""),
            r.name,
            r.size,
            r.modified.as_deref().unwrap_or("")
        )
    });
    let content_version = r.hash.clone().unwrap_or_else(|| version.clone());
    Item {
        id: r.id,
        parent_id: r.parent_id,
        name: r.name,
        is_folder: r.is_folder,
        size: if r.is_folder { 0 } else { r.size },
        modified: r.modified,
        version,
        content_version,
        hash: r.hash,
        read_only: r.read_only || r.perms.is_read_only(r.is_folder),
        perms: r.perms,
        shared: r.shared,
        remote_drive_id: r.remote_drive_id,
        remote_item_id: r.remote_item_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bd_model::{AccountKind, RemoteChange, RemoteItem};

    fn item(id: &str, parent: Option<&str>, name: &str, folder: bool, package: bool) -> RemoteChange {
        RemoteChange::Upsert(RemoteItem {
            id: id.into(),
            parent_id: parent.map(Into::into),
            name: name.into(),
            is_folder: folder,
            size: if folder { 999 } else { 10 },
            etag: Some(format!("e-{id}")),
            ctag: None,
            quick_xor_hash: (!folder).then(|| format!("h-{id}")),
            modified: Some("2026-12-05T10:00:00Z".into()),
            package,
            shared: false,
            checked_out_by: None,
            remote_drive_id: None,
            remote_item_id: None,
        })
    }

    fn provider(changes: &[RemoteChange]) -> (tempfile::TempDir, Provider) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("etat.db")).unwrap();
        let acc = store
            .upsert_account(AccountKind::Personal, None, "test@example.invalid")
            .unwrap();
        let drive = store.upsert_drive(acc, "d").unwrap();
        store.apply_delta_page(drive, changes, None, Some("fin")).unwrap();
        (dir, Provider::new(store, drive))
    }

    fn names(items: &[Item]) -> Vec<&str> {
        items.iter().map(|i| i.name.as_str()).collect()
    }

    #[test]
    fn lists_children_in_pages_and_hides_onenote() {
        let (_dir, p) = provider(&[
            item("R", None, "root", true, false),
            item("D", Some("R"), "Documents", true, false),
            item("A", Some("D"), "a.txt", false, false),
            item("B", Some("D"), "b.txt", false, false),
            item("N", Some("D"), "Carnet", true, true),
            item("S", Some("N"), "Section.one", false, false),
            item("C", Some("D"), "c.txt", false, false),
        ]);
        let root = p.root().unwrap();
        assert_eq!((root.id.as_str(), root.parent_id.as_deref()), ("R", None));
        assert_eq!(names(&p.children("R", None, 100).unwrap().items), vec!["Documents"]);

        let first = p.children("D", None, 2).unwrap();
        assert_eq!(names(&first.items), vec!["a.txt", "b.txt"]);
        assert!(first.next.is_some());
        let second = p.children("D", first.next, 2).unwrap();
        assert_eq!(names(&second.items), vec!["c.txt"], "the notebook is hidden");
        assert!(second.next.is_none());

        assert!(p.item("N").unwrap().is_none());
        assert!(p.item("S").unwrap().is_none(), "so is the notebook's content");
        assert!(p.children("N", None, 10).unwrap().items.is_empty());
        let a = p.item("A").unwrap().unwrap();
        assert_eq!(
            (a.size, a.version.as_str(), a.content_version.as_str()),
            (10, "e-A", "h-A")
        );
        assert_eq!(p.item("D").unwrap().unwrap().size, 0, "no size for a folder");
    }

    #[test]
    fn reports_changes_since_an_anchor() {
        let (_dir, mut p) = provider(&[
            item("R", None, "root", true, false),
            item("A", Some("R"), "a.txt", false, false),
            item("B", Some("R"), "b.txt", false, false),
        ]);
        let start = p.anchor().unwrap();
        assert!(p.changes_since(start, 100, None).unwrap().updated.is_empty());

        let drive = p.drive;
        p.store
            .apply_delta_page(
                drive,
                &[
                    item("A", Some("R"), "renomme.txt", false, false),
                    RemoteChange::Deleted { id: "B".into() },
                    item("C", Some("R"), "c.txt", false, false),
                ],
                None,
                Some("fin2"),
            )
            .unwrap();

        let first = p.changes_since(start, 2, None).unwrap();
        assert_eq!(names(&first.updated), vec!["renomme.txt"]);
        assert_eq!(first.deleted, vec!["B"]);
        assert!(first.more);
        let rest = p.changes_since(first.anchor, 2, None).unwrap();
        assert_eq!(names(&rest.updated), vec!["c.txt"]);
        assert!(!rest.more);
        assert_eq!(rest.anchor, p.anchor().unwrap());
        assert!(p.changes_since(rest.anchor, 2, None).unwrap().updated.is_empty());
    }

    #[test]
    fn scoped_changes_ignore_unrelated_folders_and_track_moves() {
        let (_dir, mut p) = provider(&[
            item("R", None, "root", true, false),
            item("F1", Some("R"), "Folder1", true, false),
            item("F2", Some("R"), "Folder2", true, false),
            item("A", Some("F1"), "a.txt", false, false),
            item("M", Some("F1"), "move_me.txt", false, false),
            item("U", Some("F2"), "unrelated.txt", false, false),
        ]);
        let start = p.anchor().unwrap();
        let drive = p.drive;

        // Modify and delete in F2 (unrelated to F1), edit A in F1, move M from F1 to F2.
        p.store
            .apply_delta_page(
                drive,
                &[
                    item("U", Some("F2"), "unrelated-edited.txt", false, false),
                    item("U2", Some("F2"), "other.txt", false, false),
                    item("A", Some("F1"), "a-edited.txt", false, false),
                    item("M", Some("F2"), "move_me.txt", false, false),
                ],
                None,
                Some("fin2"),
            )
            .unwrap();

        let f1_changes = p.changes_since(start, 100, Some("F1")).unwrap();
        assert_eq!(names(&f1_changes.updated), vec!["a-edited.txt"]);
        assert_eq!(f1_changes.deleted, vec!["M"]);
        assert!(!f1_changes.more);
        assert_eq!(f1_changes.anchor, p.anchor().unwrap());

        let f2_changes = p.changes_since(start, 100, Some("F2")).unwrap();
        assert_eq!(
            names(&f2_changes.updated),
            vec!["unrelated-edited.txt", "other.txt", "move_me.txt"]
        );
        assert!(f2_changes.deleted.is_empty());

        // Subsequent unrelated edit in F2 must not re-emit M as deleted in F1.
        let after_move = f1_changes.anchor;
        p.store
            .apply_delta_page(
                drive,
                &[
                    item("M", Some("F2"), "move_me_renamed.txt", false, false),
                    RemoteChange::Deleted { id: "U2".into() },
                ],
                None,
                Some("fin3"),
            )
            .unwrap();
        let f1_next = p.changes_since(after_move, 100, Some("F1")).unwrap();
        assert!(f1_next.updated.is_empty());
        assert!(f1_next.deleted.is_empty());
        assert_eq!(f1_next.anchor, p.anchor().unwrap());
    }

    #[test]
    fn cross_drive_mount_children_changes_and_inaccessible_hiding() {
        let mut shortcut = match item("SC1", Some("R"), "Team Folder", true, false) {
            RemoteChange::Upsert(it) => it,
            _ => unreachable!(),
        };
        shortcut.remote_drive_id = Some("DRV_OWNER".into());
        shortcut.remote_item_id = Some("REMOTE_ROOT".into());
        shortcut.shared = true;

        let (_dir, mut p) = provider(&[item("R", None, "root", true, false), RemoteChange::Upsert(shortcut)]);
        let drive = p.drive;
        let anchor_before = p.anchor().unwrap();

        let mount = p.store.get_mount_by_anchor(drive, "SC1").unwrap().unwrap();
        let mut child = match item(
            &bd_store::mount_item_id(mount.mount_id, "F1"),
            Some("SC1"),
            "Budget.xlsx",
            false,
            false,
        ) {
            RemoteChange::Upsert(it) => it,
            _ => unreachable!(),
        };
        child.shared = true;
        child.remote_drive_id = Some("DRV_OWNER".into());
        child.remote_item_id = Some("F1".into());
        p.store
            .apply_mount_delta_page(
                drive,
                mount.mount_id,
                &[RemoteChange::Upsert(child)],
                None,
                Some("d-mount-1"),
            )
            .unwrap();

        let children = p.children("SC1", None, 100).unwrap().items;
        assert_eq!(names(&children), vec!["Budget.xlsx"]);
        assert_eq!(children[0].remote_drive_id.as_deref(), Some("DRV_OWNER"));
        assert_eq!(children[0].remote_item_id.as_deref(), Some("F1"));

        let diff = p.changes_since(anchor_before, 100, None).unwrap();
        assert_eq!(names(&diff.updated), vec!["Budget.xlsx"]);

        // Marking the mount inaccessible hides its items from browsing and item lookup.
        p.store
            .mark_mount_inaccessible(mount.mount_id, "403 Forbidden")
            .unwrap();
        assert!(p.children("SC1", None, 100).unwrap().items.is_empty());
        assert!(p.item(&children[0].id).unwrap().is_none());
    }

    #[test]
    fn optimistic_overlay_projects_creates_moves_deletes_and_id_remaps() {
        let (_dir, p) = provider(&[
            item("R", None, "root", true, false),
            item("D", Some("R"), "Docs", true, false),
            item("A", Some("D"), "a.txt", false, false),
            item("B", Some("D"), "b.txt", false, false),
        ]);
        let before = p.anchor().unwrap();

        // Offline create folder, move A into it, delete B.
        let created = p.store.enqueue_create_folder(p.drive, "R", "Offline", None).unwrap();
        let local_id = created.target_id.clone();
        p.store
            .enqueue_move(p.drive, "A", &local_id, "a-moved.txt", Some(created.seq))
            .unwrap();
        p.store.enqueue_delete(p.drive, "B", None, true, None).unwrap();

        // item() reflects all three mutations.
        let folder = p.item(&local_id).unwrap().unwrap();
        assert_eq!(folder.name, "Offline");
        assert!(folder.is_folder);
        let moved = p.item("A").unwrap().unwrap();
        assert_eq!(moved.parent_id.as_deref(), Some(local_id.as_str()));
        assert_eq!(moved.name, "a-moved.txt");
        assert!(p.item("B").unwrap().is_none(), "queued delete must hide item");

        // children() reflects all three mutations without reverting or resurrecting.
        assert_eq!(
            names(&p.children("R", None, 100).unwrap().items),
            vec!["Docs", "Offline"]
        );
        assert!(p.children("D", None, 100).unwrap().items.is_empty());
        assert_eq!(
            names(&p.children(&local_id, None, 100).unwrap().items),
            vec!["a-moved.txt"]
        );

        // changes_since() emits queued create, move, and delete.
        let changes = p.changes_since(before, 100, None).unwrap();
        assert!(changes.updated.iter().any(|i| i.id == local_id && i.name == "Offline"));
        assert!(changes.updated.iter().any(|i| i.id == "A" && i.name == "a-moved.txt"));
        assert!(changes.deleted.contains(&"B".to_owned()));

        // Completing create_folder remaps local_id -> real_id and emits local_id deletion.
        let after_queue = changes.anchor;
        let real_folder = RemoteItem {
            id: "REAL_OFFLINE".into(),
            parent_id: Some("R".into()),
            name: "Offline".into(),
            is_folder: true,
            size: 0,
            etag: Some("e-real".into()),
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
            shared: false,
            checked_out_by: None,
            remote_drive_id: None,
            remote_item_id: None,
        };
        p.store
            .complete_pending_create_folder(p.drive, created.seq, &local_id, &real_folder)
            .unwrap();
        assert_eq!(p.item(&local_id).unwrap().unwrap().id, "REAL_OFFLINE");
        assert_eq!(
            names(&p.children("REAL_OFFLINE", None, 100).unwrap().items),
            vec!["a-moved.txt"]
        );
        let remap_changes = p.changes_since(after_queue, 100, None).unwrap();
        assert!(remap_changes.deleted.contains(&local_id));
        assert!(remap_changes.updated.iter().any(|i| i.id == "REAL_OFFLINE"));
    }

    #[test]
    fn child_lookup_handles_case_missing_deleted_and_onenote() {
        let (_dir, mut p) = provider(&[
            item("R", None, "root", true, false),
            item("D", Some("R"), "Documents", true, false),
            item("A", Some("D"), "Report.docx", false, false),
            item("B", Some("D"), "Deleted.txt", false, false),
            item("F", Some("D"), "OldFolder", true, false),
            item("G", Some("F"), "inside.txt", false, false),
            item("N", Some("D"), "Notebook", true, true),
            item("S", Some("N"), "Section.one", false, false),
        ]);
        let drive = p.drive;
        p.store
            .apply_delta_page(
                drive,
                &[
                    RemoteChange::Deleted { id: "B".into() },
                    RemoteChange::Deleted { id: "F".into() },
                ],
                None,
                Some("fin2"),
            )
            .unwrap();

        // Exact and ASCII case-insensitive match
        assert_eq!(p.child("D", "Report.docx").unwrap().unwrap().id, "A");
        assert_eq!(p.child("D", "report.DOCX").unwrap().unwrap().id, "A");
        assert_eq!(p.child("R", "DOCUMENTS").unwrap().unwrap().id, "D");

        // Missing name
        assert!(p.child("D", "missing.txt").unwrap().is_none());

        // Deleted item and item inside a deleted parent folder
        assert!(p.child("D", "Deleted.txt").unwrap().is_none());
        assert!(p.child("D", "OldFolder").unwrap().is_none());
        assert!(p.child("F", "inside.txt").unwrap().is_none());

        // OneNote package and items inside it are hidden
        assert!(p.child("D", "Notebook").unwrap().is_none());
        assert!(p.child("N", "Section.one").unwrap().is_none());
    }

    #[test]
    fn child_lookup_matches_full_scan_and_benchmarks_5000_siblings() {
        let mut changes = Vec::with_capacity(5_002);
        changes.push(item("R", None, "root", true, false));
        changes.push(item("D", Some("R"), "Photos", true, false));
        for i in 0..5_000 {
            let id = format!("F{i:04}");
            let name = format!("Photo_{i:04}.jpg");
            changes.push(item(&id, Some("D"), &name, false, false));
        }
        let (_dir, p) = provider(&changes);

        let queries: Vec<String> = (0..200)
            .map(|i| {
                if i % 4 == 0 {
                    format!("missing_{i:04}.jpg")
                } else {
                    format!("photo_{:04}.JPG", (i * 25) % 5_000)
                }
            })
            .collect();

        let scan_start = std::time::Instant::now();
        let mut scan_results = Vec::with_capacity(queries.len());
        for name in &queries {
            let mut cursor = None;
            let mut found = None;
            loop {
                let page = p.children("D", cursor, 500).unwrap();
                if let Some(hit) = page
                    .items
                    .into_iter()
                    .find(|e| e.name.to_lowercase() == name.to_lowercase())
                {
                    found = Some(hit.id);
                    break;
                }
                match page.next {
                    Some(next) => cursor = Some(next),
                    None => break,
                }
            }
            scan_results.push(found);
        }
        let scan_elapsed = scan_start.elapsed();

        let indexed_start = std::time::Instant::now();
        let mut indexed_results = Vec::with_capacity(queries.len());
        for name in &queries {
            indexed_results.push(p.child("D", name).unwrap().map(|i| i.id));
        }
        let indexed_elapsed = indexed_start.elapsed();

        eprintln!(
            "5000 siblings x 200 lookups: full scan = {:?}, indexed Provider::child = {:?}",
            scan_elapsed, indexed_elapsed
        );
        assert_eq!(indexed_results, scan_results);
    }

    #[test]
    fn hides_unsafe_remote_item_names_and_preserves_root_and_safe_siblings() {
        let (_dir, p) = provider(&[
            item("R", None, "root", true, false),
            item("SAFE1", Some("R"), "safe.txt", false, false),
            item("TRAV1", Some("R"), "../../canary.txt", false, false),
            item("TRAV2", Some("R"), "..\\canary.txt", false, false),
            item("TRAV3", Some("R"), "..", true, false),
            item("TRAV3_CHILD", Some("TRAV3"), "inside.txt", false, false),
            item("TRAV4", Some("R"), "C:canary.txt", false, false),
            item("SAFE2", Some("R"), "sibling.docx", false, false),
        ]);

        let root = p.root().unwrap();
        assert_eq!(root.id, "R");
        assert_eq!(root.parent_id, None);

        let children = p.children("R", None, 100).unwrap();
        assert_eq!(names(&children.items), vec!["safe.txt", "sibling.docx"]);
        assert!(children
            .items
            .iter()
            .all(|i| bd_model::names::is_safe_filename(&i.name)));

        for bad_id in ["TRAV1", "TRAV2", "TRAV3", "TRAV3_CHILD", "TRAV4"] {
            assert!(p.item(bad_id).unwrap().is_none(), "expected {bad_id} to be hidden");
        }
        assert!(p.children("TRAV3", None, 10).unwrap().items.is_empty());
        assert_eq!(p.item("SAFE1").unwrap().unwrap().name, "safe.txt");
        assert_eq!(p.item("SAFE2").unwrap().unwrap().name, "sibling.docx");

        let changes = p.changes_since(0, 100, None).unwrap();
        assert_eq!(names(&changes.updated), vec!["safe.txt", "sibling.docx"]);
        assert!(changes
            .updated
            .iter()
            .all(|i| bd_model::names::is_safe_filename(&i.name)));
    }

    #[test]
    fn delta_feed_traversal_item_is_excluded_from_provider_queries() {
        let delta_json_with_traversal_item = r#"{
            "value": [
                {
                    "id": "root-id",
                    "name": "root",
                    "root": {},
                    "folder": {}
                },
                {
                    "id": "safe-id",
                    "name": "report.txt",
                    "size": 42,
                    "parentReference": { "id": "root-id" }
                },
                {
                    "id": "trav-id",
                    "name": "../../canary.txt",
                    "size": 10,
                    "parentReference": { "id": "root-id" }
                },
                {
                    "id": "trav-win-id",
                    "name": "..\\canary.txt",
                    "size": 10,
                    "parentReference": { "id": "root-id" }
                },
                {
                    "id": "trav-dotdot-id",
                    "name": "..",
                    "folder": {},
                    "parentReference": { "id": "root-id" }
                },
                {
                    "id": "trav-drive-id",
                    "name": "C:canary.txt",
                    "size": 10,
                    "parentReference": { "id": "root-id" }
                }
            ],
            "@odata.deltaLink": "https://graph.microsoft.com/delta?token=1"
        }"#;

        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("etat.db")).unwrap();
        let acc = store
            .upsert_account(AccountKind::Personal, None, "test@example.invalid")
            .unwrap();
        let drive = store.upsert_drive(acc, "d").unwrap();
        let page = bd_graph::parse_delta_page(delta_json_with_traversal_item.as_bytes()).unwrap();
        store
            .apply_delta_page(drive, &page.changes, None, page.delta_link.as_deref())
            .unwrap();

        let provider = Provider::new(store, drive);
        assert!(provider
            .children("root-id", None, 100)
            .unwrap()
            .items
            .iter()
            .all(|i| bd_model::names::is_safe_filename(&i.name)));
        assert_eq!(
            names(&provider.children("root-id", None, 100).unwrap().items),
            vec!["report.txt"]
        );
        assert!(provider.item("trav-id").unwrap().is_none());
        assert!(provider.item("trav-win-id").unwrap().is_none());
        assert!(provider.item("trav-dotdot-id").unwrap().is_none());
        assert!(provider.item("trav-drive-id").unwrap().is_none());
        assert!(provider
            .changes_since(0, 100, None)
            .unwrap()
            .updated
            .iter()
            .all(|i| bd_model::names::is_safe_filename(&i.name)));
        assert_eq!(
            names(&provider.changes_since(0, 100, None).unwrap().updated),
            vec!["report.txt"]
        );
    }
}
