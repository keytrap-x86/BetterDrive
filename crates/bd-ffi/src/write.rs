//! Écritures demandées par l'intégration système (Finder, Explorateur).
//!
//! Garde-fou : tout se passe à l'intérieur d'un seul dossier, le « dossier
//! d'écriture », choisi explicitement par la personne. Hors de ce dossier, ou
//! tant qu'aucun n'est choisi, chaque écriture est refusée avant tout appel
//! réseau. Le dossier d'écriture lui-même ne peut être ni renommé, ni déplacé,
//! ni supprimé.

use std::path::Path;

use bd_graph::{GraphError, RemoteDrive};
use bd_model::names::{check_name, is_ignored, NameProblem};
use bd_model::RemoteItem;
use bd_store::{RemoteRow, Store};

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("écriture refusée : aucun dossier d'écriture n'est choisi (lecture seule)")]
    ReadOnly,
    #[error("écriture refusée : « {0} » est hors du dossier d'écriture")]
    OutOfScope(String),
    #[error("nom refusé par OneDrive : {0}")]
    BadName(NameProblem),
    #[error("« {0} » fait partie des fichiers qu'on ne synchronise pas")]
    Ignored(String),
    #[error("{0}")]
    NotSignedIn(String),
    #[error("élément inconnu : {0}")]
    NotFound(String),
    #[error("un élément de ce nom existe déjà")]
    NameTaken,
    #[error("l'élément a changé sur OneDrive depuis la version connue")]
    Changed,
    #[error("« {0} » n'est pas un dossier")]
    NotAFolder(String),
    #[error("déplacement d'un dossier dans lui-même")]
    Cycle,
    #[error(transparent)]
    Remote(GraphError),
    #[error(transparent)]
    Store(#[from] bd_store::StoreError),
}

impl From<GraphError> for WriteError {
    fn from(e: GraphError) -> Self {
        match e {
            GraphError::NameConflict => WriteError::NameTaken,
            GraphError::PreconditionFailed => WriteError::Changed,
            other => WriteError::Remote(other),
        }
    }
}

type Result<T> = std::result::Result<T, WriteError>;

pub struct Writer<'a, R> {
    pub store: &'a Store,
    pub drive: i64,
    /// Identifiant OneDrive du dossier d'écriture ; `None` = lecture seule.
    pub scope: Option<&'a str>,
    pub remote: &'a mut R,
}

impl<R: RemoteDrive> Writer<'_, R> {
    /// L'élément, vivant, et dans le dossier d'écriture. Avec `strict`, le
    /// dossier d'écriture lui-même ne convient pas. Rien dans un carnet OneNote.
    fn inside(&self, id: &str, strict: bool) -> Result<RemoteRow> {
        let scope = self.scope.ok_or(WriteError::ReadOnly)?;
        let row = self.store.remote_get(self.drive, id)?.filter(|r| !r.deleted);
        let row = row.ok_or_else(|| WriteError::NotFound(id.to_owned()))?;
        let out = || WriteError::OutOfScope(row.name.clone());
        if row.package || (strict && id == scope) {
            return Err(out());
        }
        let mut cur = row.clone();
        // Borne large : un arbre plus profond que cela serait une boucle en base.
        for _ in 0..4096 {
            if cur.id == scope {
                return Ok(row);
            }
            let Some(parent) = cur.parent_id.as_deref() else { return Err(out()) };
            match self.store.remote_get(self.drive, parent)? {
                Some(p) if !p.deleted && !p.package => cur = p,
                _ => return Err(out()),
            }
        }
        Err(out())
    }

    fn folder(&self, id: &str) -> Result<RemoteRow> {
        let row = self.inside(id, false)?;
        if !row.is_folder {
            return Err(WriteError::NotAFolder(row.name));
        }
        Ok(row)
    }

    fn free_name(&self, parent: &str, name: &str, except: Option<&str>) -> Result<()> {
        // Fichiers système et temporaires (.DS_Store, ._x, ~$x…) : jamais envoyés.
        if is_ignored(name) || name.starts_with("._") {
            return Err(WriteError::Ignored(name.to_owned()));
        }
        if let Some(p) = check_name(name) {
            return Err(WriteError::BadName(p));
        }
        match self.store.remote_child(self.drive, parent, name)? {
            Some(other) if Some(other.id.as_str()) != except => Err(WriteError::NameTaken),
            _ => Ok(()),
        }
    }

    fn record(&self, item: RemoteItem) -> Result<RemoteItem> {
        self.store.remote_record_write(self.drive, &item)?;
        Ok(item)
    }

    pub async fn create_folder(&mut self, parent: &str, name: &str) -> Result<RemoteItem> {
        self.folder(parent)?;
        self.free_name(parent, name, None)?;
        let item = self.remote.create_folder(parent, name).await?;
        self.record(item)
    }

    /// Crée un fichier. N'écrase jamais : si le nom est pris, c'est une erreur.
    pub async fn create_file(&mut self, parent: &str, name: &str, src: &Path) -> Result<RemoteItem> {
        self.folder(parent)?;
        self.free_name(parent, name, None)?;
        let item = self.remote.upload_new(parent, name, src).await?;
        self.record(item)
    }

    /// Remplace le contenu d'un fichier, seulement si `base` (la version que le
    /// système avait sous les yeux) est encore celle du serveur.
    pub async fn replace(&mut self, id: &str, base: Option<&str>, src: &Path) -> Result<RemoteItem> {
        let row = self.inside(id, true)?;
        if row.is_folder {
            return Err(WriteError::OutOfScope(row.name));
        }
        let etag = row.etag.ok_or(WriteError::Changed)?;
        if base.is_some_and(|b| b != etag) {
            return Err(WriteError::Changed);
        }
        let item = self.remote.upload_replace(id, &etag, src).await?;
        self.record(item)
    }

    /// Renomme ou déplace, en un seul appel : l'élément garde son identité.
    pub async fn move_item(&mut self, id: &str, new_parent: &str, new_name: &str) -> Result<RemoteItem> {
        let row = self.inside(id, true)?;
        self.folder(new_parent)?;
        self.free_name(new_parent, new_name, Some(id))?;
        if row.is_folder {
            let mut cur = Some(new_parent.to_owned());
            while let Some(c) = cur {
                if c == id {
                    return Err(WriteError::Cycle);
                }
                cur = self.store.remote_get(self.drive, &c)?.and_then(|r| r.parent_id);
            }
        }
        let item = self.remote.move_item(id, new_parent, new_name).await?;
        self.record(item)
    }

    /// Supprime (OneDrive met l'élément dans sa corbeille). Un fichier n'est
    /// supprimé que s'il porte encore la version connue.
    pub async fn delete(&mut self, id: &str) -> Result<()> {
        let row = self.inside(id, true)?;
        let if_match = if row.is_folder { None } else { row.etag.as_deref() };
        match self.remote.delete(id, if_match).await {
            Ok(()) | Err(GraphError::NotFound) => {}
            Err(e) => return Err(e.into()),
        }
        self.store.remote_record_delete(self.drive, id)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bd_graph::{MemoryDrive, MEMORY_ROOT_ID as ROOT_ID};
    use bd_model::AccountKind;

    struct World {
        store: Store,
        drive: i64,
        remote: MemoryDrive,
        dir: tempfile::TempDir,
        test: String,
        outside: String,
        outside_file: String,
    }

    async fn world() -> World {
        let mut remote = MemoryDrive::new();
        let test = remote.put_folder(ROOT_ID, "BetterDrive-Test").unwrap();
        let outside = remote.put_folder(ROOT_ID, "Documents").unwrap();
        let outside_file = remote.put_file(&outside, "important.txt", b"precieux").unwrap();
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.upsert_account(AccountKind::Personal, None, "moi").unwrap();
        let drive = store.upsert_drive(acc, "d").unwrap();
        bd_sync::observe_remote(&mut remote, &mut store, drive, |_| {}).await.unwrap();
        remote.log.clear();
        World { store, drive, remote, dir: tempfile::tempdir().unwrap(), test, outside, outside_file }
    }

    impl World {
        fn writer(&mut self) -> Writer<'_, MemoryDrive> {
            Writer { store: &self.store, drive: self.drive, scope: Some(&self.test), remote: &mut self.remote }
        }
        fn file(&self, content: &[u8]) -> std::path::PathBuf {
            let p = self.dir.path().join("src");
            std::fs::write(&p, content).unwrap();
            p
        }
    }

    #[tokio::test]
    async fn writes_inside_the_test_folder_reach_the_drive_and_the_store() {
        let mut w = world().await;
        let test = w.test.clone();
        let src = w.file(b"bonjour");
        let sub = w.writer().create_folder(&test, "Sous").await.unwrap();
        let f = w.writer().create_file(&sub.id, "a.txt", &src).await.unwrap();
        let src2 = w.file(b"bonjour encore");
        let f2 = w.writer().replace(&f.id, f.etag.as_deref(), &src2).await.unwrap();
        assert_ne!(f.etag, f2.etag);
        w.writer().move_item(&f.id, &test, "b.txt").await.unwrap();
        let snap = w.remote.snapshot();
        assert_eq!(snap["BetterDrive-Test/b.txt"].as_deref(), Some(&b"bonjour encore"[..]));
        assert_eq!(w.store.remote_child(w.drive, &test, "b.txt").unwrap().unwrap().id, f.id);

        w.writer().delete(&sub.id).await.unwrap();
        w.writer().delete(&f.id).await.unwrap();
        assert!(w.store.remote_get(w.drive, &f.id).unwrap().unwrap().deleted);
        let snap = w.remote.snapshot();
        assert!(!snap.contains_key("BetterDrive-Test/b.txt"));
        assert_eq!(snap["Documents/important.txt"].as_deref(), Some(&b"precieux"[..]));
    }

    #[tokio::test]
    async fn nothing_outside_the_test_folder_can_be_written() {
        let mut w = world().await;
        let (test, outside, file) = (w.test.clone(), w.outside.clone(), w.outside_file.clone());
        let src = w.file(b"x");
        let inner = w.writer().create_file(&test, "dedans.txt", &src).await.unwrap();
        w.remote.log.clear();
        let before = w.remote.snapshot();

        let out = |r: Result<RemoteItem>| assert!(matches!(r, Err(WriteError::OutOfScope(_))), "{r:?}");
        out(w.writer().create_folder(&outside, "x").await);
        out(w.writer().create_folder(ROOT_ID, "x").await);
        out(w.writer().create_file(&outside, "x.txt", &src).await);
        out(w.writer().replace(&file, None, &src).await);
        out(w.writer().move_item(&file, &test, "vole.txt").await);
        out(w.writer().move_item(&inner.id, &outside, "sorti.txt").await);
        out(w.writer().move_item(&test, ROOT_ID, "Renomme").await);
        assert!(matches!(w.writer().delete(&file).await, Err(WriteError::OutOfScope(_))));
        assert!(matches!(w.writer().delete(&outside).await, Err(WriteError::OutOfScope(_))));
        assert!(matches!(w.writer().delete(&test).await, Err(WriteError::OutOfScope(_))));
        assert!(matches!(w.writer().delete(ROOT_ID).await, Err(WriteError::OutOfScope(_))));

        assert!(w.remote.log.is_empty(), "aucun appel d'écriture ne doit partir : {:?}", w.remote.log);
        assert_eq!(w.remote.snapshot(), before);
    }

    #[tokio::test]
    async fn without_a_test_folder_everything_is_read_only() {
        let mut w = world().await;
        let test = w.test.clone();
        let src = w.file(b"x");
        let mut writer = Writer { store: &w.store, drive: w.drive, scope: None, remote: &mut w.remote };
        assert!(matches!(writer.create_file(&test, "a.txt", &src).await, Err(WriteError::ReadOnly)));
        assert!(matches!(writer.delete(&test).await, Err(WriteError::ReadOnly)));
    }

    #[tokio::test]
    async fn stale_versions_bad_names_and_taken_names_are_refused() {
        let mut w = world().await;
        let test = w.test.clone();
        let src = w.file(b"v1");
        let f = w.writer().create_file(&test, "a.txt", &src).await.unwrap();
        assert!(matches!(w.writer().create_file(&test, "A.TXT", &src).await, Err(WriteError::NameTaken)));
        assert!(matches!(w.writer().create_folder(&test, "a:b").await, Err(WriteError::BadName(_))));
        assert!(matches!(w.writer().create_file(&test, ".DS_Store", &src).await, Err(WriteError::Ignored(_))));
        assert!(matches!(w.writer().create_file(&test, "._a.txt", &src).await, Err(WriteError::Ignored(_))));
        assert!(matches!(w.writer().move_item(&f.id, &test, "fin.").await, Err(WriteError::BadName(_))));
        // Version périmée sous les yeux du système : on n'écrase pas.
        assert!(matches!(w.writer().replace(&f.id, Some("vieux"), &src).await, Err(WriteError::Changed)));
        // Changé ailleurs sans que la base le sache : le serveur refuse (eTag).
        w.remote.write(&f.id, b"autre appareil").unwrap();
        assert!(matches!(w.writer().replace(&f.id, f.etag.as_deref(), &src).await, Err(WriteError::Changed)));
        assert!(matches!(w.writer().delete(&f.id).await, Err(WriteError::Changed)));
        assert_eq!(w.remote.snapshot()["BetterDrive-Test/a.txt"].as_deref(), Some(&b"autre appareil"[..]));
        // Un dossier ne se déplace pas dans lui-même.
        let d = w.writer().create_folder(&test, "D").await.unwrap();
        let e = w.writer().create_folder(&d.id, "E").await.unwrap();
        assert!(matches!(w.writer().move_item(&d.id, &e.id, "D").await, Err(WriteError::Cycle)));
    }
}
