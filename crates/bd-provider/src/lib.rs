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
    /// True when OneDrive/SharePoint denied write permission on this item or folder.
    pub read_only: bool,
    /// Granular effective SharePoint/OneDrive permissions (`Add`, `Edit`, `Delete`, checkout lock).
    pub perms: ItemPermissions,
    /// True when Graph reports a `shared` facet on this item or folder.
    pub shared: bool,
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
        match self.store.remote_get(self.drive, id)? {
            Some(r) if !r.deleted && !self.hidden(&r)? => Ok(Some(to_item(r))),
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
        // If the parent itself is a OneNote package (or inside one), none of its children are shown.
        if let Some(parent) = self.store.remote_get(self.drive, parent_id)? {
            if self.hidden(&parent)? {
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
                .remote_children_page(self.drive, parent_id, after, fetch_limit)?;
            let has_more = rows.len() > limit as usize;
            if has_more {
                rows.truncate(limit as usize);
            }
            let next = has_more.then(|| rows.last().map(|r| r.local_id)).flatten();
            let mut items = Vec::with_capacity(rows.len());
            for r in rows {
                if !self.hidden(&r)? {
                    items.push(to_item(r));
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

    /// Remote changes recorded after `anchor`, optionally scoped to a single `parent` folder.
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
        let fetch_limit = limit.saturating_add(1);
        let mut rows = match parent {
            Some(parent_id) => self
                .store
                .remote_changes_since_in_parent(self.drive, parent_id, anchor, fetch_limit)?,
            None => self.store.remote_changes_since(self.drive, anchor, fetch_limit)?,
        };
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
            let moved_out = parent.is_some_and(|p| r.parent_id.as_deref() != Some(p));
            if r.deleted || moved_out {
                out.deleted.push(r.id);
            } else if r.parent_id.is_some() && !self.hidden(&r)? {
                out.updated.push(to_item(r));
            }
        }
        if parent.is_some() && !more {
            let current = self.store.change_anchor(self.drive)?;
            out.anchor = out.anchor.max(current);
        }
        Ok(out)
    }

    fn hidden(&self, r: &RemoteRow) -> Result<bool> {
        if r.package {
            return Ok(true);
        }
        let mut chain = Vec::new();
        let mut cur = r.parent_id.clone();
        let mut found = false;
        while let Some(id) = cur {
            if let Some(&known) = self.packages.borrow().get(&id) {
                found = known;
                break;
            }
            let Some(p) = self.store.remote_get(self.drive, &id)? else {
                break;
            };
            chain.push(id);
            if p.package || p.deleted {
                found = true;
                break;
            }
            if chain.len() > 4096 {
                break;
            }
            cur = p.parent_id;
        }
        let mut cache = self.packages.borrow_mut();
        for id in chain {
            cache.insert(id, found);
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
        read_only: r.read_only || r.perms.is_read_only(r.is_folder),
        perms: r.perms,
        shared: r.shared,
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
}
