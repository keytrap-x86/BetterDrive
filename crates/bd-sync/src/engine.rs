//! Réconciliation à trois arbres.
//!
//! Pour chaque élément on compare l'état distant (R), l'état local (L) et le
//! dernier état synchronisé (S). Une différence d'un seul côté se propage à
//! l'autre ; une différence des deux côtés est un conflit, résolu sans jamais
//! détruire de contenu : en cas de doute on garde les deux versions.
//!
//! Limites connues du prototype :
//! - un renommage local n'est reconnu que si le système fournit un identifiant
//!   de fichier stable (fait sous Unix, à faire sous Windows) ;
//! - les noms sont comparés tels quels côté local (pas de gestion de la casse) ;
//! - le disque est parcouru en entier à chaque passe (pas encore d'événements).

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use bd_graph::{GraphError, RemoteDrive};
use bd_model::RemoteItem;
use bd_store::{LocalRow, RemoteRow, Store, SyncedRow};

use bd_model::names::{self, NameProblem};
use unicode_normalization::UnicodeNormalization;

use crate::{observe_remote, SyncError};

type Result<T> = std::result::Result<T, SyncError>;

/// Préfixe des fichiers temporaires du moteur, ignorés par le parcours.
const TMP_PREFIX: &str = ".~bd-";
const BATCH: u32 = 500;
const MAX_PASSES: u32 = 10_000;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SyncReport {
    pub downloaded: u64,
    pub uploaded: u64,
    pub folders_created_local: u64,
    pub folders_created_remote: u64,
    pub moved_local: u64,
    /// Renommages et déplacements locaux envoyés au serveur.
    pub moved_remote: u64,
    pub deleted_local: u64,
    pub deleted_remote: u64,
    pub conflicts: u64,
    /// Éléments laissés pour la prochaine passe (changement concurrent, dépendance non résolue).
    pub deferred: u64,
    /// Éléments locaux non envoyés parce que OneDrive refuse leur nom (voir `Engine::blocked`).
    pub blocked: u64,
}

impl SyncReport {
    pub fn actions(&self) -> u64 {
        self.downloaded
            + self.uploaded
            + self.folders_created_local
            + self.folders_created_remote
            + self.moved_local
            + self.moved_remote
            + self.deleted_local
            + self.deleted_remote
            + self.conflicts
    }
}

/// Ce qu'une synchronisation ferait, par catégorie.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// Fichier à télécharger.
    Download,
    /// Fichier à envoyer.
    Upload,
    /// Présent des deux côtés sans lien connu : comparé par hash, adopté sans
    /// transfert si identique, sinon les deux versions sont gardées.
    Compare,
    /// Dossier à créer localement.
    FolderLocal,
    /// Dossier à créer sur le serveur.
    FolderRemote,
    /// Renommage ou déplacement à rejouer localement.
    MoveLocal,
    /// Renommage ou déplacement à envoyer au serveur.
    MoveRemote,
    /// Supprimé sur le serveur : ira dans la corbeille BetterDrive locale.
    TrashLocal,
    /// Supprimé localement : ira dans la corbeille OneDrive.
    DeleteRemote,
    /// Modifié des deux côtés : les deux versions seront gardées.
    Conflict,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Tally {
    pub count: u64,
    pub bytes: u64,
}

/// Résultat d'un aperçu « à blanc ».
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Plan {
    pub totals: std::collections::BTreeMap<Kind, Tally>,
    /// Quelques chemins par catégorie, pour illustrer.
    pub samples: std::collections::BTreeMap<Kind, Vec<String>>,
    /// Éléments que OneDrive refuserait : chemin et raison.
    pub blocked: std::collections::BTreeMap<String, NameProblem>,
    /// Dossiers locaux qui n'ont pas répondu : leur contenu n'est pas compté dans l'aperçu.
    pub unreadable: std::collections::BTreeMap<String, String>,
}

impl Plan {
    pub const SAMPLES: usize = 10;

    fn note(&mut self, kind: Kind, path: String, bytes: u64) {
        let t = self.totals.entry(kind).or_default();
        t.count += 1;
        t.bytes += bytes;
        let s = self.samples.entry(kind).or_default();
        if s.len() < Self::SAMPLES {
            s.push(path);
        }
    }

    pub fn count(&self, kind: Kind) -> u64 {
        self.totals.get(&kind).map_or(0, |t| t.count)
    }

    pub fn is_empty(&self) -> bool {
        self.totals.is_empty() && self.blocked.is_empty() && self.unreadable.is_empty()
    }
}

enum Outcome {
    /// L'élément est réglé.
    Done,
    /// L'état a changé mais il reste du travail : compte comme un progrès.
    Requeued,
    /// Rien n'a pu être fait pour l'instant.
    Deferred,
    /// Suppression côté serveur remise à la seconde moitié de la passe, après les envois.
    Postponed,
    /// Nom refusé par OneDrive : signalé, laissé en place, jamais renommé.
    Blocked,
}

pub struct Engine<R: RemoteDrive> {
    pub store: Store,
    pub remote: R,
    drive: i64,
    root: PathBuf,
    trash: PathBuf,
    conflict_label: String,
    trash_seq: u64,
    report: SyncReport,
    /// Les suppressions côté serveur ne partent qu'après les envois et les
    /// déplacements de la même passe : un renommage non reconnu ne laisse ainsi
    /// jamais le serveur sans aucune copie du fichier.
    deletes_open: bool,
    /// Éléments signalés pendant la dernière synchronisation : chemin relatif et raison.
    blocked: std::collections::BTreeMap<String, NameProblem>,
    /// Dossiers ou fichiers locaux que le dernier parcours n'a pas pu lire : chemin et erreur.
    unreadable: std::collections::BTreeMap<String, String>,
    #[doc(hidden)]
    pub simulate_unreadable: Vec<PathBuf>,
    /// Ramener les noms locaux à la forme Unicode composée (NFC), celle du
    /// serveur. macOS rend souvent les noms décomposés (« e » + accent) : sans
    /// cela, « Vidéos » local et « Vidéos » distant passent pour deux noms.
    /// Activé par défaut sous macOS seulement, dont le système de fichiers
    /// retrouve un fichier quelle que soit la forme du nom demandé.
    pub normalize_names: bool,
    /// Mémoire, le temps d'une synchronisation : ce dossier distant est-il un
    /// carnet OneNote ou dans un carnet ?
    package_cache: std::collections::HashMap<String, bool>,
}

struct Stat {
    is_folder: bool,
    size: u64,
    mtime_ns: i64,
    file_id: u64,
}

/// Identifiant stable du fichier sur son volume : il survit aux renommages et
/// aux déplacements, ce qui permet de les reconnaître. 0 s'il est inconnu.
#[cfg(unix)]
fn file_id(_: &Path, m: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(m)
}

/// Sous Windows : l'index de fichier NTFS. Il faut ouvrir l'élément (sans lire
/// son contenu, donc sans rapatrier un fichier « en ligne uniquement »).
#[cfg(windows)]
fn file_id(path: &Path, _: &std::fs::Metadata) -> u64 {
    winapi_util::Handle::from_path_any(path)
        .and_then(|h| winapi_util::file::information(&h))
        .map(|info| info.file_index())
        .unwrap_or(0)
}

#[cfg(not(any(unix, windows)))]
fn file_id(_: &Path, _: &std::fs::Metadata) -> u64 {
    0
}

fn stat(path: &Path) -> std::io::Result<Stat> {
    let m = std::fs::symlink_metadata(path)?;
    let mtime_ns = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0);
    Ok(Stat { is_folder: m.is_dir(), size: if m.is_dir() { 0 } else { m.len() }, mtime_ns, file_id: file_id(path, &m) })
}

impl<R: RemoteDrive> Engine<R> {
    /// `root` est le dossier synchronisé ; `trash` reçoit les fichiers que le
    /// moteur retire du disque (jamais de suppression définitive).
    pub fn new(
        store: Store,
        remote: R,
        drive: i64,
        root: impl Into<PathBuf>,
        trash: impl Into<PathBuf>,
        conflict_label: impl Into<String>,
    ) -> Self {
        Self {
            store,
            remote,
            drive,
            root: root.into(),
            trash: trash.into(),
            conflict_label: conflict_label.into(),
            trash_seq: 0,
            report: SyncReport::default(),
            deletes_open: true,
            blocked: Default::default(),
            unreadable: Default::default(),
            simulate_unreadable: Vec::new(),
            normalize_names: cfg!(target_os = "macos"),
            package_cache: Default::default(),
        }
    }

    /// Une passe complète : lire les changements des deux côtés, puis réconcilier.
    pub async fn sync_once(&mut self) -> Result<SyncReport> {
        self.report = SyncReport::default();
        self.blocked.clear();
        self.package_cache.clear();
        std::fs::create_dir_all(&self.root)?;
        std::fs::create_dir_all(&self.trash)?;
        self.store.local_root(self.drive)?;
        observe_remote(&mut self.remote, &mut self.store, self.drive, |_| {}).await?;
        self.scan_local()?;
        if let Some((path, why)) = self.unreadable.iter().next() {
            // Synchroniser sans voir tout le dossier ferait courir un risque aux
            // fichiers qu'on n'a pas vus : on s'arrête avant toute action.
            return Err(SyncError::Unreadable { path: path.clone(), why: why.clone(), count: self.unreadable.len() });
        }

        for _ in 0..MAX_PASSES {
            let mut progress = false;
            let mut requeued = false;
            let mut deferred = 0u64;

            // Deux moitiés : d'abord tout sauf les suppressions côté serveur, puis elles.
            for deletes_open in [false, true] {
                self.deletes_open = deletes_open;
                deferred = 0;

                let mut after = 0;
                loop {
                    let batch = self.store.dirty_remote(self.drive, after, BATCH)?;
                    let Some(last) = batch.last() else { break };
                    after = last.local_id;
                    for r in batch {
                        match self.reconcile_remote(r).await? {
                            Outcome::Done => progress = true,
                            Outcome::Requeued => requeued = true,
                            Outcome::Deferred => deferred += 1,
                            Outcome::Postponed | Outcome::Blocked => {}
                        }
                    }
                }

                let mut after = 0;
                loop {
                    let batch = self.store.dirty_local(self.drive, after, BATCH)?;
                    let Some(last) = batch.last() else { break };
                    after = last.node_id;
                    for l in batch {
                        match self.reconcile_local(l).await? {
                            Outcome::Done => progress = true,
                            Outcome::Requeued => requeued = true,
                            Outcome::Deferred => deferred += 1,
                            Outcome::Postponed | Outcome::Blocked => {}
                        }
                    }
                }
            }

            if requeued {
                continue;
            }
            if deferred == 0 || !progress {
                self.report.deferred = deferred;
                self.report.blocked = self.blocked.len() as u64;
                return Ok(self.report);
            }
        }
        Err(SyncError::NoConvergence(MAX_PASSES))
    }

    /// Aperçu « à blanc » : lit le serveur (delta) et le dossier local, puis
    /// décrit ce qu'une synchronisation ferait. Rien n'est écrit sur le serveur
    /// ni dans le dossier ; seule la base d'état de BetterDrive est mise à jour.
    ///
    /// C'est une estimation de premier ordre : les effets en cascade (un dossier
    /// recréé parce qu'un fichier y arrive, par exemple) ne sont pas simulés.
    pub async fn preview(&mut self) -> Result<Plan> {
        self.blocked.clear();
        self.package_cache.clear();
        self.store.local_root(self.drive)?;
        observe_remote(&mut self.remote, &mut self.store, self.drive, |_| {}).await?;
        self.scan_local()?;
        let mut plan = Plan::default();

        let mut after = 0;
        loop {
            let batch = self.store.dirty_remote(self.drive, after, BATCH)?;
            let Some(last) = batch.last() else { break };
            after = last.local_id;
            for r in batch {
                if r.parent_id.is_none() {
                    continue;
                }
                let s = self.store.synced_by_remote(self.drive, &r.id)?;
                let l = match &s {
                    Some(s) => self.store.local_get(s.node_id)?.filter(|l| l.present),
                    None => None,
                };
                if s.is_none() && !r.deleted && self.in_package(&r)? {
                    continue;
                }
                let path = || self.store.path_of(self.drive, &r.id).map(|p| p.unwrap_or_else(|| r.name.clone()));
                match (s, l) {
                    (None, _) if r.deleted => {}
                    (None, _) => {
                        match self.preview_local_twin(&r)? {
                            Some(t) if t.is_folder && r.is_folder => {}
                            Some(t) if t.is_folder != r.is_folder => plan.note(Kind::Conflict, path()?, 0),
                            Some(_) => plan.note(Kind::Compare, path()?, r.size),
                            None if r.is_folder => plan.note(Kind::FolderLocal, path()?, 0),
                            None => plan.note(Kind::Download, path()?, r.size),
                        }
                    }
                    (Some(s), None) if r.deleted => drop(s),
                    (Some(s), None) => {
                        if !r.is_folder && self.remote_changed(&r, &s) {
                            plan.note(Kind::Download, path()?, r.size);
                        } else {
                            plan.note(Kind::DeleteRemote, path()?, r.size);
                        }
                    }
                    (Some(s), Some(l)) if r.deleted => {
                        let edited = !l.is_folder && (l.size != s.local_size || l.mtime_ns != s.local_mtime_ns);
                        let p = self.store.local_path(l.node_id)?.join("/");
                        if edited {
                            plan.note(Kind::Upload, p, l.size);
                        } else if !l.is_folder {
                            plan.note(Kind::TrashLocal, p, l.size);
                        } else {
                            plan.note(Kind::TrashLocal, p, 0);
                        }
                    }
                    (Some(s), Some(l)) => self.preview_pair(&mut plan, &r, &s, &l)?,
                }
            }
        }

        let mut after = 0;
        loop {
            let batch = self.store.dirty_local(self.drive, after, BATCH)?;
            let Some(last) = batch.last() else { break };
            after = last.node_id;
            for l in batch {
                let Some(parent) = l.parent_node else { continue };
                let path = self.store.local_path(l.node_id)?.join("/");
                match self.store.synced_by_node(l.node_id)? {
                    Some(s) => {
                        // Déjà compté dans la boucle précédente si le serveur a bougé aussi.
                        if self.store.remote_is_dirty(self.drive, &s.remote_id)? {
                            continue;
                        }
                        let Some(r) = self.store.remote_get(self.drive, &s.remote_id)? else { continue };
                        if !l.present {
                            plan.note(Kind::DeleteRemote, path, r.size);
                        } else {
                            self.preview_pair(&mut plan, &r, &s, &l)?;
                        }
                    }
                    None if !l.present => {}
                    None => {
                        if self.name_block(&l)? {
                            continue;
                        }
                        if let Some(pr) = self.preview_remote_at(parent)? {
                            if self.is_package_shortcut(&l, &pr.id)? {
                                continue;
                            }
                        }
                        match self.preview_remote_twin(&l, parent)? {
                            // Compté côté serveur (comparaison), ou collision de casse.
                            Some(t) if self.store.synced_by_remote(self.drive, &t.id)?.is_none() => {}
                            Some(t) if t.name != l.name => {
                                self.blocked.insert(path, NameProblem::CaseCollision);
                            }
                            Some(_) => {}
                            None if l.is_folder => plan.note(Kind::FolderRemote, path, 0),
                            None => plan.note(Kind::Upload, path, l.size),
                        }
                    }
                }
            }
        }
        plan.blocked = self.blocked.clone();
        plan.unreadable = self.unreadable.clone();
        Ok(plan)
    }

    /// L'élément local présent à la place d'un élément distant pas encore lié.
    /// Tant que le dossier parent n'est pas lié non plus (première
    /// synchronisation d'un dossier déjà rempli), on se repère par le chemin.
    fn preview_local_twin(&self, r: &RemoteRow) -> Result<Option<LocalRow>> {
        if let Some(p) = self.node_of_remote(r.parent_id.as_deref())? {
            return Ok(self.store.local_child(self.drive, p.node_id, &r.name)?.filter(|l| l.present));
        }
        let Some(path) = self.store.path_of(self.drive, &r.id)? else { return Ok(None) };
        let mut node = self.store.local_get(self.store.local_root(self.drive)?)?;
        for part in path.split('/') {
            let Some(n) = node else { return Ok(None) };
            node = self.store.local_child(self.drive, n.node_id, part)?.filter(|l| l.present);
        }
        Ok(node)
    }

    /// L'élément distant qui se trouve à la place d'un élément local pas encore lié.
    fn preview_remote_twin(&self, l: &LocalRow, parent: i64) -> Result<Option<RemoteRow>> {
        match self.preview_remote_at(parent)? {
            Some(pr) => Ok(self.store.remote_child(self.drive, &pr.id, &l.name)?),
            None => Ok(None),
        }
    }

    /// L'élément distant qui correspond à un nœud local : par son lien s'il en
    /// a un, sinon par le même chemin depuis la racine.
    fn preview_remote_at(&self, node: i64) -> Result<Option<RemoteRow>> {
        if let Some(s) = self.store.synced_by_node(node)? {
            return Ok(self.store.remote_get(self.drive, &s.remote_id)?);
        }
        let Some(root) = self.store.remote_root(self.drive)? else { return Ok(None) };
        let mut cur = self.store.remote_get(self.drive, &root)?;
        for part in self.store.local_path(node)? {
            let Some(r) = cur else { return Ok(None) };
            cur = self.store.remote_child(self.drive, &r.id, &part)?;
        }
        Ok(cur)
    }

    fn preview_pair(&mut self, plan: &mut Plan, r: &RemoteRow, s: &SyncedRow, l: &LocalRow) -> Result<()> {
        let path = self.store.local_path(l.node_id)?.join("/");
        let remote_moved = r.parent_id != s.parent_remote_id || r.name != s.name;
        let local_parent = self.node_of_remote(r.parent_id.as_deref())?.map(|p| p.node_id);
        let misplaced = l.parent_node != local_parent || l.name != r.name;
        if remote_moved {
            plan.note(Kind::MoveLocal, path.clone(), 0);
        } else if misplaced {
            if self.name_block(l)? {
                return Ok(());
            }
            plan.note(Kind::MoveRemote, path.clone(), 0);
        }
        if r.is_folder || l.is_folder {
            if r.is_folder != l.is_folder {
                plan.note(Kind::Conflict, path, 0);
            }
            return Ok(());
        }
        let remote_changed = self.remote_changed(r, s);
        let local_changed = l.size != s.local_size || l.mtime_ns != s.local_mtime_ns;
        match (remote_changed, local_changed) {
            (true, true) => plan.note(Kind::Conflict, path, l.size),
            (true, false) => plan.note(Kind::Download, path, r.size),
            (false, true) => plan.note(Kind::Upload, path, l.size),
            (false, false) => {}
        }
        Ok(())
    }

    /// Éléments locaux que OneDrive refuserait, relevés à la dernière
    /// synchronisation : chemin relatif et raison. Ils restent sur le disque,
    /// tels quels, et ne sont pas envoyés.
    pub fn blocked(&self) -> &std::collections::BTreeMap<String, NameProblem> {
        &self.blocked
    }

    /// Cet élément, ou un dossier non encore envoyé qui le contient, porte-t-il
    /// un nom que OneDrive refuse ? Si oui, on le note et rien n'est envoyé.
    fn name_block(&mut self, l: &LocalRow) -> Result<bool> {
        let mut cur = Some(l.clone());
        let mut guard = 0;
        while let Some(n) = cur {
            if n.parent_node.is_none() {
                break;
            }
            // Un ancêtre déjà synchronisé sous ce nom a été accepté par le serveur.
            if n.node_id != l.node_id {
                if let Some(s) = self.store.synced_by_node(n.node_id)? {
                    if s.name == n.name {
                        break;
                    }
                }
            }
            if let Some(problem) = names::check_name(&n.name) {
                self.blocked.insert(self.store.local_path(n.node_id)?.join("/"), problem);
                return Ok(true);
            }
            guard += 1;
            if guard > 4096 {
                break;
            }
            cur = match n.parent_node {
                Some(p) => self.store.local_get(p)?,
                None => None,
            };
        }
        let path = self.store.local_path(l.node_id)?;
        if let Some(problem) = names::check_path(&path) {
            self.blocked.insert(path.join("/"), problem);
            return Ok(true);
        }
        Ok(false)
    }

    /// Ce qui reste à réconcilier, pour le diagnostic.
    pub fn pending(&self) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for r in self.store.dirty_remote(self.drive, 0, 200)? {
            let linked = self.store.synced_by_remote(self.drive, &r.id)?.is_some();
            out.push(format!(
                "distant {} « {} » parent={:?} dossier={} supprimé={} lié={}",
                r.id, r.name, r.parent_id, r.is_folder, r.deleted, linked
            ));
        }
        for l in self.store.dirty_local(self.drive, 0, 200)? {
            let linked = self.store.synced_by_node(l.node_id)?.map(|s| s.remote_id);
            out.push(format!(
                "local #{} « {} » dossier={} présent={} lié={:?}",
                l.node_id,
                self.store.local_path(l.node_id)?.join("/"),
                l.is_folder,
                l.present,
                linked
            ));
        }
        Ok(out)
    }

    // ----- Parcours du disque -----

    /// Chemin relatif au dossier synchronisé, pour les messages.
    fn rel(&self, path: &Path) -> String {
        let rel = path.strip_prefix(&self.root).unwrap_or(path);
        if rel.as_os_str().is_empty() { ".".into() } else { rel.to_string_lossy().replace('\\', "/") }
    }

    fn scan_local(&mut self) -> Result<()> {
        self.unreadable.clear();
        let scan = self.store.next_scan_id(self.drive)?;
        let root = self.store.local_root(self.drive)?;
        let mut stack = vec![(self.root.clone(), root)];
        let mut in_tx = 0u32;
        self.store.begin()?;
        let result = (|| -> Result<()> {
            while let Some((dir, node)) = stack.pop() {
                let listing = if self.simulate_unreadable.contains(&dir) {
                    Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "simulé"))
                } else {
                    std::fs::read_dir(&dir)
                };
                let entries = match listing {
                    Ok(e) => e,
                    // Dossier disparu pendant le parcours : il sera vu comme supprimé.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        // Le dossier existe mais ne répond pas (droits, délai dépassé d'un
                        // disque réseau ou d'un File Provider). Ne rien conclure : tout ce
                        // qu'on y connaissait est gardé tel quel, et le dossier est signalé.
                        self.unreadable.insert(self.rel(&dir), e.to_string());
                        self.store.local_keep_subtree(self.drive, node, scan)?;
                        continue;
                    }
                };
                for entry in entries {
                    let entry = match entry {
                        Ok(e) => e,
                        Err(e) => {
                            self.unreadable.insert(self.rel(&dir), e.to_string());
                            self.store.local_keep_subtree(self.drive, node, scan)?;
                            break;
                        }
                    };
                    let Ok(mut name) = entry.file_name().into_string() else { continue };
                    if self.normalize_names && !unicode_normalization::is_nfc(&name) {
                        name = name.nfc().collect();
                    }
                    if name.starts_with(TMP_PREFIX) {
                        continue;
                    }
                    // Temporaires et fichiers système : jamais envoyés. Seule exception,
                    // ceux qui viennent du serveur et sont déjà synchronisés à cette place.
                    if names::is_ignored(&name) {
                        let synced = match self.store.local_child(self.drive, node, &name)? {
                            Some(known) => self.store.synced_by_node(known.node_id)?.is_some(),
                            None => false,
                        };
                        if !synced {
                            continue;
                        }
                    }
                    let st = match stat(&entry.path()) {
                        Ok(st) => st,
                        // Disparu entre la liste et la lecture : sera vu comme supprimé.
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => {
                            // Illisible n'est pas supprimé : on garde ce qu'on en savait.
                            self.unreadable.insert(self.rel(&entry.path()), e.to_string());
                            if let Some(known) = self.store.local_child(self.drive, node, &name)? {
                                self.store.local_keep_subtree(self.drive, known.node_id, scan)?;
                            }
                            continue;
                        }
                    };
                    let ft = entry.file_type()?;
                    if ft.is_symlink() || !(ft.is_dir() || ft.is_file()) {
                        continue;
                    }
                    let child = match self.renamed_from(node, &name, &st, scan)? {
                        Some(moved) => moved,
                        None => self.store.local_seen(
                            self.drive, node, &name, st.is_folder, st.size, st.mtime_ns, st.file_id, scan,
                        )?,
                    };
                    if st.is_folder {
                        stack.push((entry.path(), child));
                    }
                    in_tx += 1;
                    if in_tx >= 2000 {
                        self.store.commit()?;
                        self.store.begin()?;
                        in_tx = 0;
                    }
                }
            }
            self.store.local_finish_scan(self.drive, scan)?;
            Ok(())
        })();
        self.store.commit()?;
        result
    }

    /// Une entrée inconnue à cette place est-elle un élément connu, renommé ou
    /// déplacé ? Oui si elle porte l'identifiant de fichier d'un nœud qui n'est
    /// plus à son ancienne place. Pour un fichier on exige aussi la même taille
    /// et la même date : un identifiant réutilisé par un fichier neuf ne passe pas.
    fn renamed_from(&mut self, parent: i64, name: &str, st: &Stat, scan: i64) -> Result<Option<i64>> {
        if st.file_id == 0 || self.store.local_child(self.drive, parent, name)?.is_some() {
            return Ok(None);
        }
        for cand in self.store.local_rename_candidates(self.drive, st.file_id, st.is_folder, scan)? {
            if !st.is_folder && (cand.size != st.size || cand.mtime_ns != st.mtime_ns) {
                continue;
            }
            // L'ancienne place existe encore avec le même identifiant : lien physique, pas un renommage.
            let still_there = stat(&self.path_of(cand.node_id)?).is_ok_and(|old| old.file_id == st.file_id);
            if still_there {
                continue;
            }
            self.store.local_renamed(cand.node_id, parent, name, st.mtime_ns, scan)?;
            return Ok(Some(cand.node_id));
        }
        Ok(None)
    }

    // ----- Points d'entrée de la réconciliation -----

    async fn reconcile_remote(&mut self, r: RemoteRow) -> Result<Outcome> {
        let s = self.store.synced_by_remote(self.drive, &r.id)?;
        if r.parent_id.is_none() && !r.deleted {
            // La racine du drive correspond à la racine du dossier local.
            if s.is_none() {
                let root = self.store.local_root(self.drive)?;
                let l = self.store.local_get(root)?.expect("racine locale");
                self.link(&r, &l)?;
            } else {
                self.store.remote_set_dirty(self.drive, &r.id, false)?;
            }
            return Ok(Outcome::Done);
        }
        if s.is_none() && !r.deleted && self.in_package(&r)? {
            self.store.remote_set_dirty(self.drive, &r.id, false)?;
            return Ok(Outcome::Done);
        }
        let l = match &s {
            Some(s) => self.store.local_get(s.node_id)?,
            None if r.deleted => None,
            None => match self.node_of_remote(r.parent_id.as_deref())? {
                Some(parent) => self
                    .store
                    .local_child(self.drive, parent.node_id, &r.name)?
                    .filter(|l| l.present),
                None => None,
            },
        };
        // Un homonyme local déjà lié à un autre élément distant n'est pas « le même ».
        let l = match (l, &s) {
            (Some(l), None) if self.store.synced_by_node(l.node_id)?.is_some() => {
                return self.make_room(&l);
            }
            (l, _) => l,
        };
        self.resolve(Some(r), s, l).await
    }

    async fn reconcile_local(&mut self, l: LocalRow) -> Result<Outcome> {
        let Some(parent) = l.parent_node else {
            self.store.local_set_dirty(l.node_id, false)?;
            return Ok(Outcome::Done);
        };
        let s = self.store.synced_by_node(l.node_id)?;
        let r = match &s {
            Some(s) => self.store.remote_get(self.drive, &s.remote_id)?,
            None if !l.present => None,
            None => match self.store.synced_by_node(parent)? {
                Some(ps) => self.store.remote_child(self.drive, &ps.remote_id, &l.name)?,
                None => None,
            },
        };
        let r = match (r, &s) {
            (Some(r), None) => match self.store.synced_by_remote(self.drive, &r.id)? {
                Some(mut os) => {
                    let gone = self.store.local_get(os.node_id)?.filter(|o| o.present).is_none();
                    if gone && l.present && l.is_folder && r.is_folder && !r.deleted {
                        // Le dossier lié a disparu du disque et un dossier inconnu se
                        // trouve exactement là où le serveur place le sien : c'est le
                        // même dossier (renommage non reconnu au parcours). Il reprend le lien.
                        let old = os.node_id;
                        os.node_id = l.node_id;
                        os.parent_remote_id = r.parent_id.clone();
                        os.name = r.name.clone();
                        self.store.synced_put(self.drive, &os)?;
                        if !self.store.local_has_children(old)? {
                            self.store.local_forget(old)?;
                        } else {
                            self.store.local_set_dirty(old, true)?;
                        }
                        self.store.local_set_dirty(l.node_id, true)?;
                        self.store.remote_set_dirty(self.drive, &r.id, true)?;
                        return Ok(Outcome::Requeued);
                    }
                    if l.present && r.name != l.name {
                        // OneDrive ne distingue pas les majuscules : « A.txt » ne peut pas
                        // coexister avec « a.txt » déjà synchronisé dans le même dossier.
                        let twin = self.store.local_get(os.node_id)?;
                        if twin.is_some_and(|o| o.present && o.parent_node == l.parent_node && o.name == r.name) {
                            self.blocked
                                .insert(self.store.local_path(l.node_id)?.join("/"), NameProblem::CaseCollision);
                            return Ok(Outcome::Blocked);
                        }
                    }
                    return if l.present && self.holds_name_of_own_container(&r, &os, &l)? {
                        self.park_remote(&r, os).await
                    } else {
                        Ok(Outcome::Deferred)
                    };
                }
                None => Some(r),
            },
            (r, _) => r,
        };
        self.resolve(r, s, Some(l)).await
    }

    fn node_of_remote(&self, remote_id: Option<&str>) -> Result<Option<LocalRow>> {
        let Some(id) = remote_id else { return Ok(None) };
        match self.store.synced_by_remote(self.drive, id)? {
            Some(s) => Ok(self.store.local_get(s.node_id)?),
            None => Ok(None),
        }
    }

    // ----- La table de décision -----

    async fn resolve(
        &mut self,
        r_row: Option<RemoteRow>,
        s: Option<SyncedRow>,
        l_row: Option<LocalRow>,
    ) -> Result<Outcome> {
        let r = r_row.as_ref().filter(|r| !r.deleted);
        let l = l_row.as_ref().filter(|l| l.present);

        let Some(s) = s else {
            return match (r, l) {
                (None, None) => {
                    if self.forget(r_row.as_ref(), None, l_row.as_ref())? {
                        Ok(Outcome::Done)
                    } else {
                        Ok(Outcome::Deferred)
                    }
                }
                (Some(r), Some(l)) => {
                    let same = match (r.is_folder, l.is_folder) {
                        (true, true) => true,
                        (false, false) => self.local_hash(l)?.is_some_and(|h| Some(h) == r.hash),
                        _ => false,
                    };
                    if same {
                        // Même contenu des deux côtés, apparu indépendamment : on adopte.
                        self.link(r, l)?;
                        Ok(Outcome::Done)
                    } else {
                        // Deux éléments différents au même nom : on garde les deux.
                        self.set_aside(l)?;
                        self.store.remote_set_dirty(self.drive, &r.id, true)?;
                        Ok(Outcome::Requeued)
                    }
                }
                (Some(r), None) => {
                    if !self.forget(None, None, l_row.as_ref())? {
                        return Ok(Outcome::Deferred);
                    }
                    self.materialize(r).await
                }
                (None, Some(l)) => {
                    if let Some(tomb) = r_row.as_ref() {
                        self.store.remote_forget(self.drive, &tomb.id)?;
                    }
                    self.push_new(l).await
                }
            };
        };

        match (r, l) {
            (None, None) => {
                self.forget(r_row.as_ref(), Some(&s), l_row.as_ref())?;
                Ok(Outcome::Done)
            }

            // Supprimé côté serveur.
            (None, Some(l)) => {
                if l.is_folder != s.is_folder {
                    // Remplacé localement par un élément d'un autre type : c'est un nouvel élément local.
                    self.store.synced_forget(self.drive, &s.remote_id)?;
                    self.store.remote_forget(self.drive, &s.remote_id)?;
                    self.store.local_set_dirty(l.node_id, true)?;
                    return Ok(Outcome::Requeued);
                }
                if l.is_folder {
                    if self.store.remote_cascade_delete(self.drive, &s.remote_id)? > 0 {
                        return Ok(Outcome::Requeued);
                    }
                    if self.store.local_has_present_children(l.node_id)? {
                        return Ok(Outcome::Deferred);
                    }
                    match std::fs::remove_dir(self.path_of(l.node_id)?) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        // Pas vide : des fichiers sont apparus depuis le parcours.
                        Err(_) => return Ok(Outcome::Deferred),
                    }
                    self.forget(r_row.as_ref(), Some(&s), Some(l))?;
                    self.report.deleted_local += 1;
                    Ok(Outcome::Done)
                } else if self.local_changed(l, &s)? {
                    // Modifié ici, supprimé là-bas : le contenu local survit, comme nouveau fichier.
                    self.store.synced_forget(self.drive, &s.remote_id)?;
                    self.store.remote_forget(self.drive, &s.remote_id)?;
                    self.store.local_set_dirty(l.node_id, true)?;
                    Ok(Outcome::Requeued)
                } else {
                    if !self.unchanged_on_disk(l)? {
                        return Ok(Outcome::Deferred);
                    }
                    self.move_to_trash(l)?;
                    self.forget(r_row.as_ref(), Some(&s), Some(l))?;
                    self.report.deleted_local += 1;
                    Ok(Outcome::Done)
                }
            }

            // Supprimé localement.
            (Some(r), None) => {
                if !self.deletes_open && (r.is_folder || !self.remote_changed(r, &s)) {
                    return Ok(Outcome::Postponed);
                }
                if r.is_folder {
                    if self.store.remote_has_live_children(self.drive, &r.id)? {
                        return Ok(Outcome::Deferred);
                    }
                    match self.remote.delete(&r.id, None).await {
                        Ok(()) | Err(GraphError::NotFound) => {}
                        Err(GraphError::PreconditionFailed) => return Ok(Outcome::Deferred),
                        Err(e) => return Err(e.into()),
                    }
                    self.forget(Some(r), Some(&s), l_row.as_ref())?;
                    self.report.deleted_remote += 1;
                    Ok(Outcome::Done)
                } else if self.remote_changed(r, &s) {
                    // Supprimé ici, modifié là-bas : la nouvelle version distante revient.
                    self.store.synced_forget(self.drive, &s.remote_id)?;
                    if let Some(tomb) = l_row.as_ref() {
                        self.store.local_forget(tomb.node_id)?;
                    }
                    self.store.remote_set_dirty(self.drive, &r.id, true)?;
                    Ok(Outcome::Requeued)
                } else {
                    match self.remote.delete(&r.id, r.etag.as_deref()).await {
                        Ok(()) | Err(GraphError::NotFound) => {}
                        // Modifié entre-temps : le prochain delta nous le dira.
                        Err(GraphError::PreconditionFailed) => return Ok(Outcome::Deferred),
                        Err(e) => return Err(e.into()),
                    }
                    self.forget(Some(r), Some(&s), l_row.as_ref())?;
                    self.report.deleted_remote += 1;
                    Ok(Outcome::Done)
                }
            }

            (Some(r), Some(l)) => self.resolve_both_present(r, s, l).await,
        }
    }

    async fn resolve_both_present(&mut self, r: &RemoteRow, mut s: SyncedRow, l: &LocalRow) -> Result<Outcome> {
        let mut l = l.clone();

        // 1. Renommages et déplacements. Côté serveur : on le rejoue localement
        //    (y compris pour un nœud garé sous un nom provisoire). Côté local
        //    seulement : on envoie un déplacement, qui garde l'identité de
        //    l'élément sur le serveur. Des deux côtés : le serveur l'emporte.
        let Some(new_parent) = self.node_of_remote(r.parent_id.as_deref())? else {
            return Ok(Outcome::Deferred);
        };
        let remote_moved = r.parent_id != s.parent_remote_id || r.name != s.name;
        let misplaced = l.parent_node != Some(new_parent.node_id) || l.name != r.name;
        if misplaced && !remote_moved && !l.parked && !self.move_would_cycle(r, &l)? {
            return self.push_move(r, s, &l).await;
        }
        if remote_moved || misplaced {
            if !new_parent.is_folder {
                return Ok(Outcome::Deferred);
            }
            if !new_parent.present {
                return Ok(if self.revive_local_folder(&new_parent)? { Outcome::Requeued } else { Outcome::Deferred });
            }
            if let Some(occupant) = self.store.local_child(self.drive, new_parent.node_id, &r.name)? {
                if occupant.node_id != l.node_id {
                    let linked = self.store.synced_by_node(occupant.node_id)?.is_some();
                    match (occupant.present, linked) {
                        // Un autre élément synchronisé occupe la place : il doit bouger d'abord.
                        (true, true) => return self.make_room(&occupant),
                        (false, true) => return Ok(Outcome::Deferred),
                        (true, false) => self.set_aside(&occupant)?,
                        (false, false) if self.store.local_has_children(occupant.node_id)? => {
                            return Ok(Outcome::Deferred)
                        }
                        (false, false) => self.store.local_forget(occupant.node_id)?,
                    }
                }
            }
            let from = self.path_of(l.node_id)?;
            let to = self.path_of(new_parent.node_id)?.join(&r.name);
            if to != from && to.starts_with(&from) {
                // La destination est encore sous l'élément à déplacer : son nouveau
                // parent doit d'abord sortir de là (son propre déplacement est en attente).
                return Ok(Outcome::Deferred);
            }
            if to.exists() && from != to {
                // Apparu sur le disque depuis le parcours.
                return Ok(Outcome::Deferred);
            }
            std::fs::rename(&from, &to)?;
            self.store.local_move(l.node_id, new_parent.node_id, &r.name, false)?;
            s.parent_remote_id = r.parent_id.clone();
            s.name = r.name.clone();
            self.store.synced_put(self.drive, &s)?;
            l.parent_node = Some(new_parent.node_id);
            l.name = r.name.clone();
            self.report.moved_local += 1;
        }

        if r.is_folder != l.is_folder {
            // Un fichier remplacé par un dossier (ou l'inverse) d'un côté : on sépare les deux.
            self.store.synced_forget(self.drive, &s.remote_id)?;
            self.set_aside(&l)?;
            self.store.remote_set_dirty(self.drive, &r.id, true)?;
            return Ok(Outcome::Requeued);
        }
        if r.is_folder {
            self.settle(r, &l)?;
            return Ok(Outcome::Done);
        }

        // 2. Contenu.
        let remote_changed = self.remote_changed(r, &s);
        let local_changed = self.local_changed(&l, &s)?;
        match (remote_changed, local_changed) {
            (false, false) => {
                if r.etag != s.etag {
                    s.etag = r.etag.clone();
                    self.store.synced_put(self.drive, &s)?;
                }
                self.settle(r, &l)?;
                Ok(Outcome::Done)
            }
            (true, false) => {
                if !self.unchanged_on_disk(&l)? {
                    return Ok(Outcome::Deferred);
                }
                let dest = self.path_of(l.node_id)?;
                let tmp = self.tmp_beside(&dest, &r.id);
                self.remote.download(&r.id, &tmp).await?;
                std::fs::rename(&tmp, &dest)?;
                let st = stat(&dest)?;
                self.store.local_set_stat(l.node_id, st.size, st.mtime_ns, st.file_id, r.hash.as_deref())?;
                l.size = st.size;
                l.mtime_ns = st.mtime_ns;
                self.link(r, &l)?;
                self.report.downloaded += 1;
                Ok(Outcome::Done)
            }
            (false, true) => {
                let path = self.path_of(l.node_id)?;
                let etag = r.etag.clone().unwrap_or_default();
                match self.remote.upload_replace(&r.id, &etag, &path).await {
                    Ok(item) => {
                        self.after_upload(&item, &l)?;
                        Ok(Outcome::Done)
                    }
                    // Le serveur a une version que nous n'avons pas vue : au prochain delta.
                    Err(GraphError::PreconditionFailed | GraphError::NotFound) => Ok(Outcome::Deferred),
                    Err(GraphError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(Outcome::Deferred),
                    Err(e) => Err(e.into()),
                }
            }
            (true, true) => {
                if self.local_hash(&l)?.is_some_and(|h| Some(h) == r.hash) {
                    // Même modification des deux côtés.
                    self.link(r, &l)?;
                    return Ok(Outcome::Done);
                }
                // Vrai conflit : la version locale est mise de côté sous un autre nom
                // (elle sera envoyée comme nouveau fichier), la version distante prend la place.
                self.store.synced_forget(self.drive, &s.remote_id)?;
                self.set_aside(&l)?;
                self.store.remote_set_dirty(self.drive, &r.id, true)?;
                Ok(Outcome::Requeued)
            }
        }
    }

    /// Renommé ou déplacé localement : un seul déplacement côté serveur.
    /// Cas « Projet » devient « Projet/Projet » : un élément synchronisé a été
    /// déplacé localement dans un nouveau dossier qui porte son ancien nom. Le
    /// dossier ne peut pas être créé tant que l'élément garde ce nom sur le
    /// serveur, et l'élément ne peut pas y entrer tant que le dossier n'existe pas.
    fn holds_name_of_own_container(&self, r: &RemoteRow, os: &SyncedRow, container: &LocalRow) -> Result<bool> {
        if r.deleted || r.parent_id != os.parent_remote_id || r.name != os.name {
            return Ok(false);
        }
        let Some(o) = self.store.local_get(os.node_id)? else { return Ok(false) };
        if !o.present || o.parked {
            return Ok(false);
        }
        let mut cur = o.parent_node;
        let mut guard = 0;
        while let Some(id) = cur {
            if id == container.node_id {
                return Ok(true);
            }
            guard += 1;
            if guard > 4096 {
                break;
            }
            cur = self.store.local_get(id)?.and_then(|p| p.parent_node);
        }
        Ok(false)
    }

    /// Libère un nom sur le serveur en donnant à l'élément un nom provisoire, sans
    /// le changer de dossier. Son vrai déplacement (déjà fait localement) suivra.
    async fn park_remote(&mut self, r: &RemoteRow, mut s: SyncedRow) -> Result<Outcome> {
        let Some(parent) = r.parent_id.clone() else { return Ok(Outcome::Deferred) };
        for n in 1..=20 {
            let name = format!("{} (déplacement en cours {n})", r.name);
            match self.remote.move_item(&r.id, &parent, &name).await {
                Ok(item) => {
                    self.store.remote_put(self.drive, &item)?;
                    s.name = item.name.clone();
                    s.etag = item.etag.clone();
                    self.store.synced_put(self.drive, &s)?;
                    self.store.local_set_dirty(s.node_id, true)?;
                    return Ok(Outcome::Requeued);
                }
                Err(GraphError::NameConflict) => continue,
                Err(GraphError::NotFound) => return Ok(Outcome::Deferred),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(Outcome::Deferred)
    }

    /// L'élément distant est-il un carnet OneNote, ou rangé dans un carnet ?
    /// Comme le client officiel, on ne synchronise pas ces éléments : OneNote
    /// les gère lui-même, et les copier fichier par fichier corromprait le carnet.
    fn in_package(&mut self, r: &RemoteRow) -> Result<bool> {
        if r.package {
            return Ok(true);
        }
        let mut chain: Vec<String> = Vec::new();
        let mut cur = r.parent_id.clone();
        let mut found = false;
        while let Some(id) = cur {
            if let Some(&known) = self.package_cache.get(&id) {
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
        for id in chain {
            self.package_cache.insert(id, found);
        }
        Ok(found)
    }

    /// Le raccourci « Carnet.url » que le client officiel pose à la place d'un
    /// carnet OneNote : il ne doit jamais être envoyé. `parent_remote` est le
    /// dossier distant qui correspond au dossier local du fichier.
    fn is_package_shortcut(&self, l: &LocalRow, parent_remote: &str) -> Result<bool> {
        if l.is_folder || l.name.len() <= 4 || !l.name.is_char_boundary(l.name.len() - 4) {
            return Ok(false);
        }
        let (stem, ext) = l.name.split_at(l.name.len() - 4);
        if !ext.eq_ignore_ascii_case(".url") {
            return Ok(false);
        }
        Ok(self.store.remote_child(self.drive, parent_remote, stem)?.is_some_and(|r| r.package))
    }

    /// Vrai si envoyer ce déplacement mettrait un dossier dans sa propre
    /// descendance côté serveur (l'autre côté a fait le déplacement inverse).
    /// Dans ce cas le serveur l'emporte et le déplacement local est annulé.
    fn move_would_cycle(&self, r: &RemoteRow, l: &LocalRow) -> Result<bool> {
        if !r.is_folder {
            return Ok(false);
        }
        let Some(parent) = l.parent_node else { return Ok(false) };
        let Some(ps) = self.store.synced_by_node(parent)? else { return Ok(false) };
        let mut cur = Some(ps.remote_id);
        let mut guard = 0;
        while let Some(id) = cur {
            if id == r.id {
                return Ok(true);
            }
            guard += 1;
            if guard > 4096 {
                return Ok(true);
            }
            cur = self.store.remote_get(self.drive, &id)?.and_then(|p| p.parent_id);
        }
        Ok(false)
    }

    async fn push_move(&mut self, r: &RemoteRow, mut s: SyncedRow, l: &LocalRow) -> Result<Outcome> {
        if self.name_block(l)? {
            // Renommé vers un nom refusé : le serveur garde l'ancien nom.
            return Ok(Outcome::Blocked);
        }
        let parent = l.parent_node.expect("la racine ne se déplace pas");
        let Some(ps) = self.store.synced_by_node(parent)? else {
            // Déplacé dans un dossier pas encore créé côté serveur.
            return Ok(Outcome::Deferred);
        };
        match self.store.remote_get(self.drive, &ps.remote_id)? {
            Some(p) if !p.deleted && p.is_folder => {}
            Some(p) if !p.deleted => return Ok(Outcome::Deferred),
            _ => {
                // Déplacé dans un dossier supprimé côté serveur : comme pour un
                // nouvel élément, le dossier redevient purement local et sera
                // recréé là-bas, puis le déplacement suivra.
                self.store.synced_forget(self.drive, &ps.remote_id)?;
                self.store.remote_forget(self.drive, &ps.remote_id)?;
                self.store.local_set_dirty(parent, true)?;
                return Ok(Outcome::Requeued);
            }
        }
        match self.remote.move_item(&r.id, &ps.remote_id, &l.name).await {
            Ok(item) => {
                self.store.remote_put(self.drive, &item)?;
                s.parent_remote_id = item.parent_id.clone();
                s.name = item.name.clone();
                s.etag = item.etag.clone();
                self.store.synced_put(self.drive, &s)?;
                // Le contenu a pu changer d'un côté en même temps : on réévalue.
                self.store.local_set_dirty(l.node_id, true)?;
                self.report.moved_remote += 1;
                Ok(Outcome::Requeued)
            }
            Err(GraphError::NameConflict) => {
                // Le nom est pris côté serveur. Si c'est par un élément que nous
                // connaissons, les deux doivent coexister : le nôtre change de nom.
                match self.store.remote_child(self.drive, &ps.remote_id, &l.name)? {
                    Some(other) if other.id != r.id => {
                        self.set_aside(l)?;
                        Ok(Outcome::Requeued)
                    }
                    _ => Ok(Outcome::Deferred),
                }
            }
            Err(GraphError::NotFound) => Ok(Outcome::Deferred),
            Err(e) => Err(e.into()),
        }
    }

    /// Élément présent seulement côté serveur : on le crée localement.
    async fn materialize(&mut self, r: &RemoteRow) -> Result<Outcome> {
        let Some(parent) = self.node_of_remote(r.parent_id.as_deref())? else {
            return Ok(Outcome::Deferred);
        };
        if !parent.is_folder {
            // Le dossier parent a été remplacé localement par un fichier : ce
            // conflit de type se règle d'abord sur le parent.
            return Ok(Outcome::Deferred);
        }
        if !parent.present {
            // Nouveau contenu distant dans un dossier supprimé localement : le dossier revient.
            return Ok(if self.revive_local_folder(&parent)? { Outcome::Requeued } else { Outcome::Deferred });
        }
        if let Some(occupant) = self.store.local_child(self.drive, parent.node_id, &r.name)? {
            if occupant.present
                || self.store.synced_by_node(occupant.node_id)?.is_some()
                || self.store.local_has_children(occupant.node_id)?
            {
                return Ok(Outcome::Deferred);
            }
            self.store.local_forget(occupant.node_id)?;
        }
        let dest = self.path_of(parent.node_id)?.join(&r.name);
        if r.is_folder {
            match std::fs::create_dir(&dest) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dest.is_dir() => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(Outcome::Deferred),
                Err(e) => return Err(e.into()),
            }
            self.report.folders_created_local += 1;
        } else {
            if dest.exists() {
                // Apparu sur le disque depuis le parcours : la prochaine passe comparera.
                return Ok(Outcome::Deferred);
            }
            let tmp = self.tmp_beside(&dest, &r.id);
            match self.remote.download(&r.id, &tmp).await {
                Ok(()) => {}
                Err(GraphError::NotFound) => return Ok(Outcome::Deferred),
                Err(e) => return Err(e.into()),
            }
            std::fs::rename(&tmp, &dest)?;
            self.report.downloaded += 1;
        }
        let st = stat(&dest)?;
        let node = self.store.local_insert(
            self.drive,
            parent.node_id,
            &r.name,
            r.is_folder,
            st.size,
            st.mtime_ns,
            st.file_id,
            r.hash.as_deref(),
        )?;
        let l = self.store.local_get(node)?.expect("nœud inséré");
        self.link(r, &l)?;
        Ok(Outcome::Done)
    }

    /// Élément présent seulement localement : on l'envoie.
    async fn push_new(&mut self, l: &LocalRow) -> Result<Outcome> {
        if self.name_block(l)? {
            return Ok(Outcome::Blocked);
        }
        let parent = l.parent_node.expect("la racine n'est jamais envoyée");
        let Some(ps) = self.store.synced_by_node(parent)? else {
            return Ok(Outcome::Deferred);
        };
        if !ps.is_folder {
            // Un fichier remplacé localement par un dossier : à régler d'abord sur le parent.
            return Ok(Outcome::Deferred);
        }
        if self.is_package_shortcut(l, &ps.remote_id)? {
            self.store.local_set_dirty(l.node_id, false)?;
            return Ok(Outcome::Done);
        }
        match self.store.remote_get(self.drive, &ps.remote_id)? {
            Some(p) if !p.deleted => {}
            _ => {
                // Nouveau contenu local dans un dossier supprimé côté serveur : le
                // dossier redevient un dossier purement local et sera recréé là-bas.
                self.store.synced_forget(self.drive, &ps.remote_id)?;
                self.store.remote_forget(self.drive, &ps.remote_id)?;
                self.store.local_set_dirty(parent, true)?;
                return Ok(Outcome::Requeued);
            }
        }
        let path = self.path_of(l.node_id)?;
        let result = if l.is_folder {
            self.remote.create_folder(&ps.remote_id, &l.name).await
        } else {
            self.remote.upload_new(&ps.remote_id, &l.name, &path).await
        };
        match result {
            Ok(item) => {
                if l.is_folder {
                    self.store.remote_put(self.drive, &item)?;
                    self.link_item(&item, l)?;
                    self.report.folders_created_remote += 1;
                } else {
                    self.after_upload(&item, l)?;
                }
                Ok(Outcome::Done)
            }
            // Nom déjà pris ou parent disparu côté serveur, pas encore vu : au prochain delta.
            Err(GraphError::NameConflict | GraphError::NotFound) => Ok(Outcome::Deferred),
            Err(GraphError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => Ok(Outcome::Deferred),
            Err(e) => Err(e.into()),
        }
    }

    // ----- Briques -----

    fn path_of(&self, node: i64) -> Result<PathBuf> {
        let mut p = self.root.clone();
        p.extend(self.store.local_path(node)?);
        Ok(p)
    }

    fn tmp_beside(&self, dest: &Path, id: &str) -> PathBuf {
        let safe: String = id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        dest.with_file_name(format!("{TMP_PREFIX}{safe}"))
    }

    fn remote_changed(&self, r: &RemoteRow, s: &SyncedRow) -> bool {
        match (&r.hash, &s.hash) {
            (Some(a), Some(b)) => a != b,
            _ => r.etag != s.etag,
        }
    }

    /// Vrai si le contenu local diffère du dernier état synchronisé.
    ///
    /// On compare les hashes, pas la taille et la date : deux fichiers de même
    /// taille écrits au même instant sont indiscernables autrement. Le hash est
    /// gardé en base et n'est recalculé que si le parcours a vu un changement,
    /// donc un fichier seulement « touché » n'est relu qu'une fois.
    fn local_changed(&mut self, l: &LocalRow, s: &SyncedRow) -> Result<bool> {
        if l.is_folder {
            return Ok(false);
        }
        Ok(self.local_hash(l)? != s.hash)
    }

    fn local_hash(&mut self, l: &LocalRow) -> Result<Option<String>> {
        if l.is_folder {
            return Ok(None);
        }
        if let Some(h) = &l.hash {
            return Ok(Some(h.clone()));
        }
        match bd_hash::hash_file(&self.path_of(l.node_id)?) {
            Ok(h) => {
                self.store.local_set_hash(l.node_id, &h)?;
                Ok(Some(h))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Le fichier est-il encore tel que le parcours l'a vu ? Sinon on n'y touche pas.
    fn unchanged_on_disk(&self, l: &LocalRow) -> Result<bool> {
        match stat(&self.path_of(l.node_id)?) {
            Ok(st) => Ok(st.is_folder == l.is_folder
                && st.size == l.size
                && st.mtime_ns == l.mtime_ns
                && st.file_id == l.file_id),
            Err(_) => Ok(false),
        }
    }

    fn link(&mut self, r: &RemoteRow, l: &LocalRow) -> Result<()> {
        self.store.synced_put(
            self.drive,
            &SyncedRow {
                remote_id: r.id.clone(),
                node_id: l.node_id,
                parent_remote_id: r.parent_id.clone(),
                name: r.name.clone(),
                is_folder: r.is_folder,
                hash: r.hash.clone(),
                etag: r.etag.clone(),
                local_size: l.size,
                local_mtime_ns: l.mtime_ns,
            },
        )?;
        self.settle(r, l)
    }

    fn link_item(&mut self, item: &RemoteItem, l: &LocalRow) -> Result<()> {
        self.store.synced_put(
            self.drive,
            &SyncedRow {
                remote_id: item.id.clone(),
                node_id: l.node_id,
                parent_remote_id: item.parent_id.clone(),
                name: item.name.clone(),
                is_folder: item.is_folder,
                hash: item.quick_xor_hash.clone(),
                etag: item.etag.clone(),
                local_size: l.size,
                local_mtime_ns: l.mtime_ns,
            },
        )?;
        self.store.local_set_dirty(l.node_id, false)?;
        Ok(())
    }

    fn after_upload(&mut self, item: &RemoteItem, l: &LocalRow) -> Result<()> {
        self.store.remote_put(self.drive, item)?;
        if let Some(h) = &item.quick_xor_hash {
            self.store.local_set_hash(l.node_id, h)?;
        }
        self.link_item(item, l)?;
        self.report.uploaded += 1;
        Ok(())
    }

    fn settle(&mut self, r: &RemoteRow, l: &LocalRow) -> Result<()> {
        self.store.remote_set_dirty(self.drive, &r.id, false)?;
        self.store.local_set_dirty(l.node_id, false)?;
        Ok(())
    }

    /// Oublie les lignes d'un élément réglé. Une pierre tombale locale qui a
    /// encore des descendants est gardée (renvoie alors `false`) : ils portent
    /// des liens (un enfant a pu être déplacé ailleurs côté serveur) et les
    /// effacer avec elle laisserait des orphelins. Elle s'oubliera après eux.
    fn forget(&mut self, r: Option<&RemoteRow>, s: Option<&SyncedRow>, l: Option<&LocalRow>) -> Result<bool> {
        if let Some(s) = s {
            self.store.synced_forget(self.drive, &s.remote_id)?;
        }
        if let Some(r) = r {
            self.store.remote_forget(self.drive, &r.id)?;
        }
        if let Some(l) = l {
            if self.store.local_has_children(l.node_id)? {
                self.store.local_mark_absent(l.node_id)?;
                return Ok(false);
            }
            self.store.local_forget(l.node_id)?;
        }
        Ok(true)
    }

    /// Recrée sur le disque un dossier supprimé localement dont le serveur a
    /// encore besoin. Renvoie `false` si ce n'est pas possible pour l'instant.
    fn revive_local_folder(&mut self, folder: &LocalRow) -> Result<bool> {
        // Les ancêtres d'abord.
        let mut chain = vec![folder.clone()];
        while let Some(parent) = chain.last().and_then(|n| n.parent_node) {
            match self.store.local_get(parent)? {
                Some(p) if !p.present => chain.push(p),
                Some(p) if !p.is_folder => return Ok(false),
                _ => break,
            }
        }
        for node in chain.iter().rev() {
            let parent = node.parent_node.expect("la racine est toujours présente");
            let name = bd_store::clean_name(&node.name).to_owned();
            let path = self.path_of(parent)?.join(&name);
            // Si un autre élément a pris ce nom depuis la suppression, le dossier
            // revient sous un nom provisoire ; sa propre réconciliation (il est
            // marqué « sale ») le remettra au nom que lui donne le serveur.
            let mut name = name;
            let mut path = path;
            let mut n = 0;
            loop {
                let taken = match self.store.local_child(self.drive, parent, &name)? {
                    Some(o) if o.node_id == node.node_id => false,
                    Some(_) => true,
                    None => path.exists() && !path.is_dir(),
                };
                if !taken {
                    break;
                }
                n += 1;
                name = format!("{} (déplacement en cours {n})", bd_store::clean_name(&node.name));
                path = self.path_of(parent)?.join(&name);
            }
            match std::fs::create_dir(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
                Err(e) => return Err(e.into()),
            }
            self.store.local_move(node.node_id, parent, &name, n > 0)?;
            self.store.local_revive(node.node_id)?;
            self.store.local_set_dirty(node.node_id, true)?;
            self.report.folders_created_local += 1;
        }
        Ok(true)
    }

    /// Un élément synchronisé occupe un nom dont un autre a besoin. S'il doit
    /// lui-même partir (renommé, déplacé ou supprimé côté serveur), on le gare sous un nom
    /// provisoire pour casser le cycle (échange de noms, dossier qui prend le
    /// nom du fichier qu'il va contenir). Son propre déplacement le remettra à
    /// sa place ; il reste lié, donc rien n'est renvoyé ni retéléchargé.
    fn make_room(&mut self, occupant: &LocalRow) -> Result<Outcome> {
        let Some(os) = self.store.synced_by_node(occupant.node_id)? else {
            return Ok(Outcome::Deferred);
        };
        let leaving = match self.store.remote_get(self.drive, &os.remote_id)? {
            // Supprimé côté serveur compte aussi : il peut être retenu par l'élément
            // même qui attend sa place (un fichier qui sort d'un dossier supprimé et en prend le nom).
            Some(o) => o.deleted || o.parent_id != os.parent_remote_id || o.name != os.name,
            None => false,
        };
        let Some(parent) = occupant.parent_node else { return Ok(Outcome::Deferred) };
        if !leaving || !occupant.present {
            return Ok(Outcome::Deferred);
        }
        let dir = self.path_of(parent)?;
        let mut n = 1;
        let parked = loop {
            let candidate = format!("{} (déplacement en cours {n})", occupant.name);
            if !dir.join(&candidate).exists() && self.store.local_child(self.drive, parent, &candidate)?.is_none() {
                break candidate;
            }
            n += 1;
        };
        std::fs::rename(dir.join(&occupant.name), dir.join(&parked))?;
        self.store.local_move(occupant.node_id, parent, &parked, true)?;
        Ok(Outcome::Requeued)
    }

    /// Met de côté un élément local sous un nom de conflit. Il devient un
    /// nouvel élément local, envoyé au serveur à la passe suivante.
    fn set_aside(&mut self, l: &LocalRow) -> Result<()> {
        let parent = l.parent_node.expect("la racine ne se met pas de côté");
        let dir = self.path_of(parent)?;
        let (stem, ext) = match l.name.rfind('.') {
            Some(i) if i > 0 && !l.is_folder => (&l.name[..i], &l.name[i..]),
            _ => (l.name.as_str(), ""),
        };
        let mut n = 1;
        let new_name = loop {
            let candidate = if n == 1 {
                format!("{stem} (conflit {}){ext}", self.conflict_label)
            } else {
                format!("{stem} (conflit {} {n}){ext}", self.conflict_label)
            };
            let taken = dir.join(&candidate).exists()
                || self.store.local_child(self.drive, parent, &candidate)?.is_some();
            if !taken {
                break candidate;
            }
            n += 1;
        };
        std::fs::rename(dir.join(&l.name), dir.join(&new_name))?;
        self.store.local_move(l.node_id, parent, &new_name, false)?;
        self.store.local_set_dirty(l.node_id, true)?;
        self.report.conflicts += 1;
        Ok(())
    }

    /// Retire un fichier du dossier synchronisé sans le détruire.
    fn move_to_trash(&mut self, l: &LocalRow) -> Result<()> {
        let from = self.path_of(l.node_id)?;
        loop {
            self.trash_seq += 1;
            let to = self.trash.join(format!("{:06}-{}", self.trash_seq, l.name));
            if to.exists() {
                continue;
            }
            return match std::fs::rename(&from, &to) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.into()),
            };
        }
    }
}
