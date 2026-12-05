//! Ce que les intégrations système demandent au moteur.
//!
//! File Provider (macOS) et Cloud Files (Windows) fonctionnent à l'envers d'un
//! dossier synchronisé classique : c'est le système qui pose les questions
//! (« que contient ce dossier ? », « quoi de neuf depuis tel point ? ») et le
//! moteur qui répond, à partir de l'arbre distant tenu à jour par le flux delta.
//! Cette crate donne ces réponses, sans rien savoir de l'OS ni du réseau.
//!
//! Les carnets OneNote et leur contenu ne sont pas montrés : comme le client
//! officiel, on les laisse à OneNote.

use std::cell::RefCell;
use std::collections::HashMap;

use bd_store::{RemoteRow, Store};

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error(transparent)]
    Store(#[from] bd_store::StoreError),
    #[error("le drive n'a pas encore été lu : aucune racine connue")]
    NotEnumerated,
}

type Result<T> = std::result::Result<T, ProviderError>;

/// Un élément tel que le système le voit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    /// `None` pour la racine seulement.
    pub parent_id: Option<String>,
    pub name: String,
    pub is_folder: bool,
    pub size: u64,
    /// Date de modification, ISO 8601.
    pub modified: Option<String>,
    /// Change dès que l'élément change (nom, place ou contenu).
    pub version: String,
    /// Ne change que si le contenu change : sert à savoir s'il faut retélécharger.
    pub content_version: String,
}

/// Une page d'enfants d'un dossier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub items: Vec<Item>,
    /// À repasser pour obtenir la page suivante ; `None` quand c'est fini.
    pub next: Option<i64>,
}

/// Ce qui a changé depuis un point donné.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    pub updated: Vec<Item>,
    pub deleted: Vec<String>,
    /// Le nouveau point, à repasser la prochaine fois.
    pub anchor: i64,
    /// Vrai s'il reste des changements après ce lot.
    pub more: bool,
}

pub struct Provider {
    store: Store,
    drive: i64,
    /// Ce dossier distant est-il un carnet OneNote, ou dans un carnet ?
    packages: RefCell<HashMap<String, bool>>,
}

impl Provider {
    pub fn new(store: Store, drive: i64) -> Self {
        Self { store, drive, packages: RefCell::new(HashMap::new()) }
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Pour mettre l'arbre distant à jour (flux delta).
    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }

    pub fn root(&self) -> Result<Item> {
        let id = self.store.remote_root(self.drive)?.ok_or(ProviderError::NotEnumerated)?;
        let row = self.store.remote_get(self.drive, &id)?.ok_or(ProviderError::NotEnumerated)?;
        Ok(to_item(row))
    }

    /// Un élément par son identifiant ; `None` s'il est inconnu, supprimé ou caché.
    pub fn item(&self, id: &str) -> Result<Option<Item>> {
        match self.store.remote_get(self.drive, id)? {
            Some(r) if !r.deleted && !self.hidden(&r)? => Ok(Some(to_item(r))),
            _ => Ok(None),
        }
    }

    /// Les enfants d'un dossier, page par page. `cursor` vaut `None` au début,
    /// puis le `next` de la page précédente.
    pub fn children(&self, parent_id: &str, cursor: Option<i64>, limit: u32) -> Result<Page> {
        let rows = self.store.remote_children_page(self.drive, parent_id, cursor.unwrap_or(0), limit)?;
        let next = (rows.len() as u32 == limit).then(|| rows.last().map(|r| r.local_id)).flatten();
        let mut items = Vec::with_capacity(rows.len());
        for r in rows {
            if !self.hidden(&r)? {
                items.push(to_item(r));
            }
        }
        Ok(Page { items, next })
    }

    /// Le point courant : tout ce qui est déjà en base est « avant ».
    pub fn anchor(&self) -> Result<i64> {
        Ok(self.store.change_anchor(self.drive)?)
    }

    /// Les changements distants enregistrés après `anchor`.
    pub fn changes_since(&self, anchor: i64, limit: u32) -> Result<Changes> {
        // Un dossier a pu devenir ou cesser d'être visible entre-temps.
        self.packages.borrow_mut().clear();
        let rows = self.store.remote_changes_since(self.drive, anchor, limit)?;
        let more = rows.len() as u32 == limit;
        let mut out = Changes { updated: Vec::new(), deleted: Vec::new(), anchor, more };
        for (seq, r) in rows {
            out.anchor = seq;
            if r.deleted {
                out.deleted.push(r.id);
            } else if r.parent_id.is_some() && !self.hidden(&r)? {
                out.updated.push(to_item(r));
            }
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
            let Some(p) = self.store.remote_get(self.drive, &id)? else { break };
            chain.push(id);
            if p.package {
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
    let version = r.etag.clone().unwrap_or_else(|| format!("{}:{}", r.name, r.size));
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
        })
    }

    fn provider(changes: &[RemoteChange]) -> (tempfile::TempDir, Provider) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("etat.db")).unwrap();
        let acc = store.upsert_account(AccountKind::Personal, None, "test@example.invalid").unwrap();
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
        let second = p.children("D", first.next, 2).unwrap();
        assert_eq!(names(&second.items), vec!["c.txt"], "le carnet est caché");
        let third = p.children("D", second.next, 2).unwrap();
        assert!(third.items.is_empty() && third.next.is_none());

        assert!(p.item("N").unwrap().is_none());
        assert!(p.item("S").unwrap().is_none(), "le contenu du carnet aussi");
        assert!(p.children("N", None, 10).unwrap().items.is_empty());
        let a = p.item("A").unwrap().unwrap();
        assert_eq!((a.size, a.version.as_str(), a.content_version.as_str()), (10, "e-A", "h-A"));
        assert_eq!(p.item("D").unwrap().unwrap().size, 0, "pas de taille pour un dossier");
    }

    #[test]
    fn reports_changes_since_an_anchor() {
        let (_dir, mut p) = provider(&[
            item("R", None, "root", true, false),
            item("A", Some("R"), "a.txt", false, false),
            item("B", Some("R"), "b.txt", false, false),
        ]);
        let start = p.anchor().unwrap();
        assert!(p.changes_since(start, 100).unwrap().updated.is_empty());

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

        let first = p.changes_since(start, 2).unwrap();
        assert_eq!(names(&first.updated), vec!["renomme.txt"]);
        assert_eq!(first.deleted, vec!["B"]);
        assert!(first.more);
        let rest = p.changes_since(first.anchor, 2).unwrap();
        assert_eq!(names(&rest.updated), vec!["c.txt"]);
        assert!(!rest.more);
        assert_eq!(rest.anchor, p.anchor().unwrap());
        assert!(p.changes_since(rest.anchor, 2).unwrap().updated.is_empty());
    }
}
