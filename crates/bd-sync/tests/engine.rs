//! Tests du moteur contre un OneDrive simulé et un vrai dossier temporaire.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use bd_graph::MemoryDrive;
use bd_model::AccountKind;
use bd_store::Store;
use bd_sync::{Engine, SyncReport};

const ROOT: &str = "ROOT";

type Tree = BTreeMap<String, Option<Vec<u8>>>;

struct Harness {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    trash: PathBuf,
    engine: Engine<MemoryDrive>,
    clock: u64,
}

impl Harness {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("OneDrive");
        let trash = tmp.path().join("corbeille");
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open_in_memory().unwrap();
        let acc = store.upsert_account(AccountKind::Personal, None, "test@example.invalid").unwrap();
        let drive = store.upsert_drive(acc, "drive").unwrap();
        let engine = Engine::new(store, MemoryDrive::new().page_size(7), drive, &root, &trash, "PC");
        Self { _tmp: tmp, root, trash, engine, clock: 0 }
    }

    fn remote(&mut self) -> &mut MemoryDrive {
        &mut self.engine.remote
    }

    /// Écrit un fichier local avec une date de modification toujours différente.
    fn write_local(&mut self, rel: &str, content: &[u8]) {
        let path = self.root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        self.clock += 1;
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + self.clock * 10);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(t).unwrap();
    }

    fn local_tree(&self) -> Tree {
        fn walk(dir: &Path, prefix: &str, out: &mut Tree) {
            for e in std::fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let name = e.file_name().into_string().unwrap();
                let rel = if prefix.is_empty() { name.clone() } else { format!("{prefix}/{name}") };
                if e.file_type().unwrap().is_dir() {
                    out.insert(rel.clone(), None);
                    walk(&e.path(), &rel, out);
                } else {
                    out.insert(rel, Some(std::fs::read(e.path()).unwrap()));
                }
            }
        }
        let mut out = Tree::new();
        walk(&self.root, "", &mut out);
        out
    }

    fn trash_contents(&self) -> BTreeSet<Vec<u8>> {
        match std::fs::read_dir(&self.trash) {
            Ok(rd) => rd.map(|e| std::fs::read(e.unwrap().path()).unwrap()).collect(),
            Err(_) => BTreeSet::new(),
        }
    }

    async fn sync_once(&mut self) -> SyncReport {
        match self.engine.sync_once().await {
            Ok(r) => r,
            Err(e) => panic!("erreur du moteur : {e}\nen attente :\n  {}", self.engine.pending().unwrap().join("\n  ")),
        }
    }

    /// Synchronise jusqu'à ce qu'il n'y ait plus rien à faire ; renvoie le cumul.
    async fn sync(&mut self) -> SyncReport {
        let mut total = SyncReport::default();
        for _ in 0..12 {
            let r = self.sync_once().await;
            if std::env::var("BD_TRACE").is_ok() {
                eprintln!("    passe : {r:?}");
            }
            total.downloaded += r.downloaded;
            total.uploaded += r.uploaded;
            total.moved_local += r.moved_local;
            total.moved_remote += r.moved_remote;
            total.deleted_local += r.deleted_local;
            total.deleted_remote += r.deleted_remote;
            total.conflicts += r.conflicts;
            total.folders_created_local += r.folders_created_local;
            total.folders_created_remote += r.folders_created_remote;
            total.blocked = r.blocked;
            if r.actions() == 0 && r.deferred == 0 {
                return total;
            }
        }
        panic!(
            "pas de point fixe après 12 passes\nlocal  : {:?}\ndistant : {:?}\nen attente :\n  {}",
            keys(&self.local_tree()),
            keys(&self.engine.remote.snapshot()),
            self.engine.pending().unwrap().join("\n  ")
        );
    }

    fn assert_same(&self) {
        let local = self.local_tree();
        let remote = self.engine.remote.snapshot();
        assert_eq!(keys(&local), keys(&remote), "les deux arbres n'ont pas les mêmes chemins");
        assert_eq!(local, remote, "les contenus diffèrent");
    }
}

fn keys(t: &Tree) -> Vec<&String> {
    t.keys().collect()
}

fn contents(t: &Tree) -> BTreeSet<Vec<u8>> {
    t.values().flatten().cloned().collect()
}

#[tokio::test]
async fn first_sync_downloads_then_nothing_to_do() {
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    h.remote().put_file(&docs, "a.txt", b"alpha").unwrap();
    h.remote().put_file(ROOT, "b.txt", b"beta").unwrap();
    let r = h.sync().await;
    assert_eq!((r.downloaded, r.folders_created_local), (2, 1));
    h.assert_same();
    let again = h.sync_once().await;
    assert_eq!(again, SyncReport::default(), "une seconde passe ne fait rien");
}

#[tokio::test]
async fn local_changes_go_up() {
    let mut h = Harness::new();
    h.sync().await;
    h.write_local("Projets/2026/plan.md", b"v1");
    let r = h.sync().await;
    assert_eq!((r.uploaded, r.folders_created_remote), (1, 2));
    h.assert_same();

    h.write_local("Projets/2026/plan.md", b"v2 plus long");
    let r = h.sync().await;
    assert_eq!((r.uploaded, r.downloaded, r.conflicts), (1, 0, 0));
    h.assert_same();

    std::fs::remove_dir_all(h.root.join("Projets/2026")).unwrap();
    let r = h.sync().await;
    assert_eq!(r.deleted_remote, 2);
    h.assert_same();
}

#[tokio::test]
async fn remote_changes_come_down_and_deletions_go_to_trash() {
    let mut h = Harness::new();
    let a = h.remote().put_file(ROOT, "a.txt", b"v1").unwrap();
    h.sync().await;
    h.remote().write(&a, b"v2").unwrap();
    let r = h.sync().await;
    assert_eq!((r.downloaded, r.uploaded), (1, 0));
    h.assert_same();

    h.remote().remove(&a).unwrap();
    let r = h.sync().await;
    assert_eq!(r.deleted_local, 1);
    h.assert_same();
    assert!(h.trash_contents().contains(&b"v2".to_vec()), "le fichier retiré est dans la corbeille");
}

#[tokio::test]
async fn touching_a_file_without_changing_it_uploads_nothing() {
    let mut h = Harness::new();
    h.remote().put_file(ROOT, "a.txt", b"same").unwrap();
    h.sync().await;
    h.write_local("a.txt", b"same");
    let r = h.sync().await;
    assert_eq!(r.actions(), 0);
}

#[tokio::test]
async fn edits_on_both_sides_keep_both_versions() {
    let mut h = Harness::new();
    let a = h.remote().put_file(ROOT, "rapport.docx", b"base").unwrap();
    h.sync().await;
    h.remote().write(&a, b"version du serveur").unwrap();
    h.write_local("rapport.docx", b"version locale");
    let r = h.sync().await;
    assert_eq!(r.conflicts, 1);
    h.assert_same();
    let tree = h.local_tree();
    assert_eq!(tree["rapport.docx"].as_deref(), Some(&b"version du serveur"[..]));
    assert_eq!(tree["rapport (conflit PC).docx"].as_deref(), Some(&b"version locale"[..]));
}

#[tokio::test]
async fn same_edit_on_both_sides_is_not_a_conflict() {
    let mut h = Harness::new();
    let a = h.remote().put_file(ROOT, "a.txt", b"base").unwrap();
    h.sync().await;
    h.remote().write(&a, b"identique").unwrap();
    h.write_local("a.txt", b"identique");
    let r = h.sync().await;
    assert_eq!(r.actions(), 0);
    h.assert_same();
}

#[tokio::test]
async fn edit_beats_delete_in_both_directions() {
    let mut h = Harness::new();
    let a = h.remote().put_file(ROOT, "a.txt", b"a0").unwrap();
    let b = h.remote().put_file(ROOT, "b.txt", b"b0").unwrap();
    h.sync().await;

    // a : modifié ici, supprimé là-bas. b : supprimé ici, modifié là-bas.
    h.write_local("a.txt", b"a1 local");
    h.remote().remove(&a).unwrap();
    std::fs::remove_file(h.root.join("b.txt")).unwrap();
    h.remote().write(&b, b"b1 distant").unwrap();

    h.sync().await;
    h.assert_same();
    let tree = h.local_tree();
    assert_eq!(tree["a.txt"].as_deref(), Some(&b"a1 local"[..]));
    assert_eq!(tree["b.txt"].as_deref(), Some(&b"b1 distant"[..]));
}

#[tokio::test]
async fn remote_folder_rename_moves_files_without_downloading() {
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    let sub = h.remote().put_folder(&docs, "Sous").unwrap();
    h.remote().put_file(&sub, "gros.bin", &vec![7u8; 100_000]).unwrap();
    h.sync().await;

    h.remote().rename(&docs, ROOT, "Papiers").unwrap();
    let r = h.sync().await;
    assert_eq!((r.moved_local, r.downloaded, r.uploaded), (1, 0, 0));
    h.assert_same();
    assert!(h.root.join("Papiers/Sous/gros.bin").exists());
}

#[tokio::test]
async fn existing_identical_files_are_adopted_without_transfer() {
    // Reprise d'un dossier déjà synchronisé par un autre client.
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    h.remote().put_file(&docs, "a.txt", b"alpha").unwrap();
    h.remote().put_file(&docs, "b.txt", b"beta").unwrap();
    h.write_local("Docs/a.txt", b"alpha");
    h.write_local("Docs/b.txt", b"beta modifiee hors ligne");
    let r = h.sync().await;
    assert_eq!(r.downloaded, 1, "seule la version distante de b est téléchargée");
    assert_eq!(r.conflicts, 1, "la version locale de b est gardée à côté");
    h.assert_same();
    assert_eq!(contents(&h.local_tree()).len(), 3);
}

#[tokio::test]
async fn new_file_in_a_folder_deleted_on_the_other_side_survives() {
    let mut h = Harness::new();
    let f = h.remote().put_folder(ROOT, "F").unwrap();
    h.remote().put_file(&f, "ancien.txt", b"ancien").unwrap();
    let g = h.remote().put_folder(ROOT, "G").unwrap();
    h.remote().put_file(&g, "ancien.txt", b"ancien g").unwrap();
    h.sync().await;

    // F supprimé côté serveur pendant qu'un fichier y est créé localement.
    h.remote().remove(&f).unwrap();
    h.write_local("F/nouveau.txt", b"nouveau local");
    // G supprimé localement pendant qu'un fichier y est créé côté serveur.
    std::fs::remove_dir_all(h.root.join("G")).unwrap();
    h.remote().put_file(&g, "nouveau.txt", b"nouveau distant").unwrap();

    h.sync().await;
    h.assert_same();
    let tree = h.local_tree();
    assert_eq!(tree["F/nouveau.txt"].as_deref(), Some(&b"nouveau local"[..]));
    assert_eq!(tree["G/nouveau.txt"].as_deref(), Some(&b"nouveau distant"[..]));
    assert!(!tree.contains_key("F/ancien.txt") && !tree.contains_key("G/ancien.txt"));
}

#[tokio::test]
async fn file_replaced_by_folder_keeps_both() {
    let mut h = Harness::new();
    let x = h.remote().put_file(ROOT, "x", b"fichier").unwrap();
    h.sync().await;
    h.remote().remove(&x).unwrap();
    let d = h.remote().put_folder(ROOT, "x").unwrap();
    h.remote().put_file(&d, "dedans", b"dedans").unwrap();
    h.write_local("x", b"fichier modifie");
    h.sync().await;
    h.assert_same();
    assert!(contents(&h.local_tree()).contains(&b"fichier modifie".to_vec()));
}

#[tokio::test]
async fn local_rename_is_one_move_and_keeps_the_remote_identity() {
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    let a = h.remote().put_file(&docs, "a.txt", b"alpha").unwrap();
    h.remote().put_folder(ROOT, "Archives").unwrap();
    h.sync().await;

    std::fs::rename(h.root.join("Docs/a.txt"), h.root.join("Archives/b.txt")).unwrap();
    let r = h.sync().await;
    assert_eq!((r.moved_remote, r.uploaded, r.deleted_remote, r.downloaded), (1, 0, 0, 0));
    h.assert_same();
    assert_eq!(h.remote().id_at("Archives/b.txt").as_deref(), Some(a.as_str()), "même élément côté serveur");
}

#[tokio::test]
async fn local_folder_rename_moves_the_whole_tree_without_transfer() {
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    let sub = h.remote().put_folder(&docs, "Sous").unwrap();
    let big = h.remote().put_file(&sub, "gros.bin", &vec![3u8; 50_000]).unwrap();
    h.sync().await;

    std::fs::rename(h.root.join("Docs"), h.root.join("Papiers")).unwrap();
    let r = h.sync().await;
    assert_eq!(r.moved_remote, 1, "un seul déplacement pour tout le dossier");
    assert_eq!((r.uploaded, r.downloaded, r.deleted_remote, r.folders_created_remote), (0, 0, 0, 0));
    h.assert_same();
    assert_eq!(h.remote().id_at("Papiers").as_deref(), Some(docs.as_str()));
    assert_eq!(h.remote().id_at("Papiers/Sous/gros.bin").as_deref(), Some(big.as_str()));
}

#[tokio::test]
async fn file_moved_into_a_new_folder_of_the_same_name_keeps_its_identity() {
    let mut h = Harness::new();
    let projet = h.remote().put_file(ROOT, "Projet", b"le contenu").unwrap();
    h.sync().await;

    // « Projet » devient « Projet/Projet ».
    std::fs::rename(h.root.join("Projet"), h.root.join("tmp")).unwrap();
    std::fs::create_dir(h.root.join("Projet")).unwrap();
    std::fs::rename(h.root.join("tmp"), h.root.join("Projet/Projet")).unwrap();
    let r = h.sync().await;
    assert_eq!((r.uploaded, r.deleted_remote, r.downloaded, r.conflicts), (0, 0, 0, 0));
    h.assert_same();
    assert_eq!(h.remote().id_at("Projet/Projet").as_deref(), Some(projet.as_str()), "même élément côté serveur");
}

#[tokio::test]
async fn folder_renamed_then_replaced_by_a_file_is_still_one_move() {
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    let big = h.remote().put_file(&docs, "gros.bin", &vec![7u8; 20_000]).unwrap();
    h.sync().await;

    std::fs::rename(h.root.join("Docs"), h.root.join("Papiers")).unwrap();
    std::fs::write(h.root.join("Docs"), b"un fichier a pris le nom").unwrap();
    let r = h.sync().await;
    assert_eq!((r.moved_remote, r.uploaded, r.deleted_remote, r.downloaded), (1, 1, 0, 0));
    h.assert_same();
    assert_eq!(h.remote().id_at("Papiers").as_deref(), Some(docs.as_str()));
    assert_eq!(h.remote().id_at("Papiers/gros.bin").as_deref(), Some(big.as_str()));
}

#[tokio::test]
async fn unrecognised_rename_uploads_the_new_copy_before_deleting_the_old_one() {
    let mut h = Harness::new();
    h.remote().put_file(ROOT, "a.txt", b"alpha").unwrap();
    h.sync().await;

    // Modifié et renommé entre deux parcours : ce n'est plus reconnu comme un renommage.
    std::fs::remove_file(h.root.join("a.txt")).unwrap();
    std::fs::write(h.root.join("z.txt"), b"alpha, version longue").unwrap();
    h.remote().log.clear();
    let r = h.sync().await;
    assert_eq!((r.uploaded, r.deleted_remote), (1, 1));
    assert_eq!(h.remote().log, vec!["upload z.txt", "delete a.txt"], "envoyer d'abord, supprimer ensuite");
    h.assert_same();
}

// Windows refuse lui-même de créer ces noms : le cas ne se présente que sous Unix.
#[cfg(unix)]
#[tokio::test]
async fn names_refused_by_onedrive_are_reported_and_left_alone() {
    let mut h = Harness::new();
    h.remote().put_file(ROOT, "ok.txt", b"ok").unwrap();
    h.sync().await;

    std::fs::write(h.root.join("quoi?.txt"), b"point d'interrogation").unwrap();
    std::fs::write(h.root.join("fin."), b"point final").unwrap();
    std::fs::create_dir(h.root.join("CON")).unwrap();
    std::fs::write(h.root.join("CON/dedans.txt"), b"dans un dossier refuse").unwrap();
    std::fs::write(h.root.join("~$verrou.docx"), b"verrou Office").unwrap();
    std::fs::write(h.root.join("bon.txt"), b"celui-ci part").unwrap();
    let r = h.sync().await;

    assert_eq!((r.uploaded, r.folders_created_remote, r.deleted_local, r.conflicts), (1, 0, 0, 0));
    let blocked: Vec<String> = h.engine.blocked().iter().map(|(p, why)| format!("{p} : {why}")).collect();
    assert_eq!(
        blocked,
        vec!["CON : nom réservé", "fin. : point à la fin du nom", "quoi?.txt : caractère interdit « ? »"]
    );
    assert_eq!(keys(&h.engine.remote.snapshot()), vec!["bon.txt", "ok.txt"]);
    // Rien n'a été renommé ni déplacé sur le disque.
    for kept in ["quoi?.txt", "fin.", "CON/dedans.txt", "~$verrou.docx"] {
        assert!(h.root.join(kept).exists(), "{kept}");
    }

    // L'utilisateur corrige le nom : l'élément part normalement.
    std::fs::rename(h.root.join("quoi?.txt"), h.root.join("quoi.txt")).unwrap();
    std::fs::rename(h.root.join("CON"), h.root.join("Console")).unwrap();
    let r = h.sync().await;
    assert_eq!((r.uploaded, r.folders_created_remote, r.blocked), (2, 1, 1));
    assert_eq!(keys(&h.engine.remote.snapshot()), vec!["Console", "Console/dedans.txt", "bon.txt", "ok.txt", "quoi.txt"]);
}

// Windows refuse lui-même de créer ces noms : le cas ne se présente que sous Unix.
#[cfg(unix)]
#[tokio::test]
async fn renaming_to_a_refused_name_keeps_the_server_copy() {
    let mut h = Harness::new();
    let a = h.remote().put_file(ROOT, "a.txt", b"alpha").unwrap();
    h.sync().await;

    std::fs::rename(h.root.join("a.txt"), h.root.join("a:b.txt")).unwrap();
    let r = h.sync().await;
    assert_eq!((r.moved_remote, r.deleted_remote, r.uploaded, r.blocked), (0, 0, 0, 1));
    assert_eq!(h.remote().id_at("a.txt").as_deref(), Some(a.as_str()), "le serveur garde l'ancien nom");
    assert!(h.root.join("a:b.txt").exists());

    std::fs::rename(h.root.join("a:b.txt"), h.root.join("b.txt")).unwrap();
    let r = h.sync().await;
    assert_eq!((r.moved_remote, r.blocked), (1, 0));
    assert_eq!(h.remote().id_at("b.txt").as_deref(), Some(a.as_str()));
    h.assert_same();
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn names_differing_only_by_case_are_reported() {
    let mut h = Harness::new();
    h.remote().put_file(ROOT, "rapport.txt", b"minuscules").unwrap();
    h.sync().await;

    std::fs::write(h.root.join("Rapport.txt"), b"majuscule").unwrap();
    let r = h.sync().await;
    assert_eq!((r.uploaded, r.conflicts, r.blocked), (0, 0, 1));
    assert_eq!(
        h.engine.blocked().get("Rapport.txt").map(|p| p.to_string()).as_deref(),
        Some("un autre élément du dossier porte le même nom, aux majuscules près")
    );
    assert_eq!(std::fs::read(h.root.join("rapport.txt")).unwrap(), b"minuscules");
    assert_eq!(std::fs::read(h.root.join("Rapport.txt")).unwrap(), b"majuscule");
    assert_eq!(keys(&h.engine.remote.snapshot()), vec!["rapport.txt"]);
}

#[tokio::test]
async fn preview_describes_the_sync_and_changes_nothing() {
    use bd_sync::Kind;
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    let keep = h.remote().put_file(&docs, "garde.txt", b"inchange").unwrap();
    let gone = h.remote().put_file(&docs, "part.txt", b"sera supprime la-bas").unwrap();
    let edited = h.remote().put_file(&docs, "modif.txt", b"v1").unwrap();
    h.remote().put_file(ROOT, "renomme.txt", b"change de nom ici").unwrap();
    h.remote().put_file(ROOT, "efface.txt", b"efface ici").unwrap();
    h.sync().await;
    let _ = keep;

    // Côté serveur.
    h.remote().remove(&gone).unwrap();
    h.remote().write(&edited, b"v2 plus longue").unwrap();
    h.remote().put_file(ROOT, "nouveau-distant.txt", b"12345").unwrap();
    // Côté local.
    std::fs::write(h.root.join("nouveau-local.txt"), b"1234567").unwrap();
    std::fs::rename(h.root.join("renomme.txt"), h.root.join("nouveau-nom.txt")).unwrap();
    std::fs::remove_file(h.root.join("efface.txt")).unwrap();
    std::fs::write(h.root.join("mon_vti_fichier"), b"nom refuse").unwrap();

    let local_before = h.local_tree();
    let remote_before = h.engine.remote.snapshot();
    h.remote().log.clear();
    let plan = h.engine.preview().await.unwrap();

    assert_eq!(h.local_tree(), local_before, "le dossier local n'a pas bougé");
    assert_eq!(h.engine.remote.snapshot(), remote_before, "le serveur n'a pas bougé");
    assert!(h.remote().log.is_empty());
    assert_eq!(plan.count(Kind::Download), 2, "modif.txt et nouveau-distant.txt");
    assert_eq!(plan.totals[&Kind::Download].bytes, 14 + 5);
    assert_eq!(plan.count(Kind::Upload), 1);
    assert_eq!(plan.samples[&Kind::Upload], vec!["nouveau-local.txt"]);
    assert_eq!(plan.count(Kind::MoveRemote), 1);
    assert_eq!(plan.count(Kind::TrashLocal), 1);
    assert_eq!(plan.samples[&Kind::TrashLocal], vec!["Docs/part.txt"]);
    assert_eq!(plan.count(Kind::DeleteRemote), 1);
    assert_eq!(plan.count(Kind::Conflict), 0);
    assert_eq!(plan.blocked.keys().collect::<Vec<_>>(), vec!["mon_vti_fichier"]);

    // La vraie synchronisation fait ensuite ce que l'aperçu annonçait.
    let r = h.sync().await;
    assert_eq!(
        (r.downloaded, r.uploaded, r.moved_remote, r.deleted_local, r.deleted_remote, r.conflicts, r.blocked),
        (2, 1, 1, 1, 1, 0, 1)
    );
    let again = h.engine.preview().await.unwrap();
    assert!(again.totals.is_empty(), "plus rien à faire : {:?}", again.totals);
}

#[tokio::test]
async fn preview_of_a_folder_already_in_place_only_compares() {
    use bd_sync::Kind;
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    h.remote().put_file(&docs, "a.txt", b"alpha").unwrap();
    h.remote().put_file(&docs, "b.txt", b"beta").unwrap();
    // Le dossier a déjà été synchronisé par le client officiel.
    std::fs::create_dir_all(h.root.join("Docs")).unwrap();
    std::fs::write(h.root.join("Docs/a.txt"), b"alpha").unwrap();
    std::fs::write(h.root.join("Docs/b.txt"), b"beta").unwrap();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(plan.count(Kind::Compare), 2);
    assert_eq!(plan.totals.len(), 1, "aucun transfert annoncé : {:?}", plan.totals);
}

#[tokio::test]
async fn a_folder_that_cannot_be_read_is_never_taken_for_a_deletion() {
    use bd_sync::Kind;
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    h.remote().put_file(&docs, "a.txt", b"alpha").unwrap();
    let sub = h.remote().put_folder(&docs, "Sous").unwrap();
    h.remote().put_file(&sub, "b.txt", b"beta").unwrap();
    h.remote().put_file(ROOT, "ailleurs.txt", b"lisible").unwrap();
    h.sync().await;
    let remote_before = h.engine.remote.snapshot();

    // « Docs » ne répond plus (délai dépassé d'un File Provider, droits…).
    h.engine.simulate_unreadable = vec![h.root.join("Docs")];
    h.remote().log.clear();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(plan.unreadable.keys().collect::<Vec<_>>(), vec!["Docs"]);
    assert_eq!(plan.count(Kind::DeleteRemote), 0, "rien n'est annoncé comme supprimé");
    assert!(plan.totals.is_empty(), "{:?}", plan.totals);

    // La vraie synchronisation refuse de partir, sans avoir rien fait.
    let err = h.engine.sync_once().await.unwrap_err();
    assert!(err.to_string().contains("Docs"), "{err}");
    assert!(h.remote().log.is_empty());
    assert_eq!(h.engine.remote.snapshot(), remote_before);

    // Le dossier répond de nouveau : tout est en ordre, rien à faire.
    h.engine.simulate_unreadable.clear();
    let r = h.sync().await;
    assert_eq!(r.actions(), 0);
    h.assert_same();
}

// Les noms décomposés (NFD) ne restent tels quels sur le disque que sous Unix ;
// l'aperçu ne fait que lire, donc le cas macOS se vérifie aussi sous Linux.
#[cfg(unix)]
#[tokio::test]
async fn accented_names_match_whatever_their_unicode_form() {
    use bd_sync::Kind;
    let mut h = Harness::new();
    h.engine.normalize_names = true;
    // Serveur : forme composée (un seul caractère pour « é »).
    let videos = h.remote().put_folder(ROOT, "Vid\u{e9}os").unwrap();
    h.remote().put_file(&videos, "\u{e9}t\u{e9}.mp4", b"film").unwrap();
    // Disque : forme décomposée, comme la rend macOS (« e » + accent combinant).
    std::fs::create_dir(h.root.join("Vide\u{301}os")).unwrap();
    std::fs::write(h.root.join("Vide\u{301}os/e\u{301}te\u{301}.mp4"), b"film").unwrap();
    std::fs::write(h.root.join("Vide\u{301}os/nouveau cliche\u{301}.jpg"), b"photo").unwrap();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(plan.count(Kind::Compare), 1, "{:?}", plan.totals);
    assert_eq!(plan.count(Kind::Upload), 1);
    assert_eq!(plan.samples[&Kind::Upload], vec!["Vid\u{e9}os/nouveau clich\u{e9}.jpg"], "envoyé sous la forme du serveur");
    assert_eq!(plan.totals.len(), 2, "ni dossier à créer ni téléchargement : {:?}", plan.totals);
}

#[tokio::test]
async fn ignored_files_already_recorded_are_dropped_too() {
    use bd_sync::Kind;
    let mut h = Harness::new();
    h.remote().put_file(ROOT, "a.txt", b"alpha").unwrap();
    // Un fichier enregistré par une version qui ne l'ignorait pas encore…
    std::fs::write(h.root.join("marqueur"), b"interne").unwrap();
    h.engine.preview().await.unwrap();
    // … puis reconnu comme fichier à ignorer.
    std::fs::rename(h.root.join("marqueur"), h.root.join(".849C9593-D756-4E56-8D6E-42412F2A707B")).unwrap();
    let plan = h.engine.preview().await.unwrap();
    assert_eq!(plan.count(Kind::Upload), 0, "{:?}", plan.samples);
    let r = h.sync().await;
    assert_eq!((r.uploaded, r.deleted_remote), (0, 0));
    assert!(h.root.join(".849C9593-D756-4E56-8D6E-42412F2A707B").exists());
}

#[tokio::test]
async fn onenote_notebooks_are_left_to_onenote() {
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Documents").unwrap();
    h.remote().put_file(&docs, "lettre.txt", b"une lettre").unwrap();
    let carnet = h.remote().put_package(&docs, "Mon carnet").unwrap();
    h.remote().put_file(&carnet, "Notes rapides.one", b"section").unwrap();
    let bin = h.remote().put_folder(&carnet, "OneNote_RecycleBin").unwrap();
    h.remote().put_file(&bin, "Pages.one", b"corbeille").unwrap();
    // Le client officiel a laissé un raccourci à la place du carnet.
    std::fs::create_dir(h.root.join("Documents")).unwrap();
    std::fs::write(h.root.join("Documents/Mon carnet.url"), b"[InternetShortcut]").unwrap();
    std::fs::write(h.root.join("Documents/autre.url"), b"[InternetShortcut] un vrai raccourci").unwrap();
    let remote_before = h.engine.remote.snapshot();

    // Aperçu d'un dossier déjà en place : seuls les vrais écarts sont annoncés.
    let plan = h.engine.preview().await.unwrap();
    assert_eq!(plan.count(bd_sync::Kind::Download), 1, "lettre.txt seulement : {:?}", plan.samples);
    assert_eq!(plan.samples[&bd_sync::Kind::Upload], vec!["Documents/autre.url"]);
    assert_eq!(plan.count(bd_sync::Kind::FolderLocal), 0, "{:?}", plan.samples);

    let r = h.sync().await;
    assert_eq!((r.downloaded, r.uploaded, r.folders_created_local, r.deleted_remote), (1, 1, 0, 0));
    assert!(!h.root.join("Documents/Mon carnet").exists(), "le carnet n'est pas recopié en dossier");
    assert!(h.root.join("Documents/Mon carnet.url").exists());
    // Côté serveur : le carnet est intact, et son raccourci n'a pas été envoyé.
    let mut expected = remote_before;
    expected.insert("Documents/autre.url".into(), Some(b"[InternetShortcut] un vrai raccourci".to_vec()));
    assert_eq!(h.engine.remote.snapshot(), expected);

    // Stable : une nouvelle section dans le carnet ne déclenche rien non plus.
    h.remote().put_file(&carnet, "Nouvelle section.one", b"plus").unwrap();
    let r = h.sync().await;
    assert_eq!(r.actions(), 0);
    assert!(h.engine.preview().await.unwrap().totals.is_empty());
}

#[tokio::test]
async fn rename_on_both_sides_follows_the_server() {
    let mut h = Harness::new();
    let a = h.remote().put_file(ROOT, "a.txt", b"alpha").unwrap();
    h.sync().await;
    std::fs::rename(h.root.join("a.txt"), h.root.join("local.txt")).unwrap();
    h.remote().rename(&a, ROOT, "serveur.txt").unwrap();
    let r = h.sync().await;
    assert_eq!((r.uploaded, r.downloaded), (0, 0));
    h.assert_same();
    assert!(h.root.join("serveur.txt").exists());
}

#[tokio::test]
async fn local_rename_onto_a_name_taken_on_the_server_keeps_both() {
    let mut h = Harness::new();
    let a = h.remote().put_file(ROOT, "a.txt", b"alpha").unwrap();
    h.sync().await;
    std::fs::rename(h.root.join("a.txt"), h.root.join("b.txt")).unwrap();
    h.remote().put_file(ROOT, "b.txt", b"autre fichier").unwrap();
    h.sync().await;
    h.assert_same();
    let tree = h.local_tree();
    assert_eq!(tree["b.txt"].as_deref(), Some(&b"autre fichier"[..]));
    assert_eq!(tree["b (conflit PC).txt"].as_deref(), Some(&b"alpha"[..]));
    assert_eq!(h.remote().id_at("b (conflit PC).txt").as_deref(), Some(a.as_str()));
}

#[tokio::test]
async fn rename_then_edit_on_the_server_brings_the_new_content() {
    let mut h = Harness::new();
    let a = h.remote().put_file(ROOT, "a.txt", b"v1").unwrap();
    h.sync().await;
    std::fs::rename(h.root.join("a.txt"), h.root.join("b.txt")).unwrap();
    h.remote().write(&a, b"v2 du serveur").unwrap();
    let r = h.sync().await;
    assert_eq!((r.moved_remote, r.downloaded, r.conflicts), (1, 1, 0));
    h.assert_same();
    assert_eq!(h.local_tree()["b.txt"].as_deref(), Some(&b"v2 du serveur"[..]));
}

// ----- Test aléatoire de convergence -----

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> Option<&'a T> {
        if xs.is_empty() {
            None
        } else {
            Some(&xs[self.below(xs.len())])
        }
    }
}

const NAMES: &[&str] = &["a", "b", "c", "notes.txt", "plan.md", "photo.jpg"];

fn dirs_of(t: &Tree) -> Vec<String> {
    let mut d: Vec<String> = t.iter().filter(|(_, v)| v.is_none()).map(|(k, _)| k.clone()).collect();
    d.push(String::new());
    d
}

fn files_of(t: &Tree) -> Vec<String> {
    t.iter().filter(|(_, v)| v.is_some()).map(|(k, _)| k.clone()).collect()
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

fn mutate_local(h: &mut Harness, rng: &mut Rng, counter: &mut u64) {
    let tree = h.local_tree();
    *counter += 1;
    let fresh = format!("contenu local {counter} {}", "x".repeat(rng.below(40))).into_bytes();
    match rng.below(11) {
        0..=2 => {
            let dir = rng.pick(&dirs_of(&tree)).unwrap().clone();
            let path = join(&dir, rng.pick(NAMES).unwrap());
            if !h.root.join(&path).is_dir() {
                h.write_local(&path, &fresh);
            }
        }
        3..=4 => {
            if let Some(f) = rng.pick(&files_of(&tree)) {
                h.write_local(f, &fresh);
            }
        }
        5 => {
            let dir = rng.pick(&dirs_of(&tree)).unwrap().clone();
            let path = h.root.join(join(&dir, rng.pick(NAMES).unwrap()));
            if !path.exists() {
                std::fs::create_dir(path).unwrap();
            }
        }
        6..=7 => {
            if let Some(f) = rng.pick(&files_of(&tree)) {
                std::fs::remove_file(h.root.join(f)).unwrap();
            }
        }
        8 => {
            let dirs = dirs_of(&tree);
            if let Some(d) = rng.pick(&dirs).filter(|d| !d.is_empty()) {
                std::fs::remove_dir_all(h.root.join(d)).unwrap();
            }
        }
        _ => {
            // Renommage ou déplacement local d'un fichier ou d'un dossier.
            let all: Vec<String> = tree.keys().cloned().collect();
            if let Some(f) = rng.pick(&all) {
                let dir = rng.pick(&dirs_of(&tree)).unwrap().clone();
                let to = h.root.join(join(&dir, rng.pick(NAMES).unwrap()));
                let from = h.root.join(f);
                if !to.exists() && !to.starts_with(&from) {
                    std::fs::rename(from, to).unwrap();
                }
            }
        }
    }
}

fn mutate_remote(h: &mut Harness, rng: &mut Rng, counter: &mut u64) {
    let tree = h.engine.remote.snapshot();
    *counter += 1;
    let fresh = format!("contenu distant {counter} {}", "y".repeat(rng.below(40))).into_bytes();
    let id = |h: &Harness, p: &str| h.engine.remote.id_at(p).unwrap();
    match rng.below(10) {
        0..=2 => {
            let dir = id(h, rng.pick(&dirs_of(&tree)).unwrap());
            let _ = h.remote().put_file(&dir, rng.pick(NAMES).unwrap(), &fresh);
        }
        3..=4 => {
            if let Some(f) = rng.pick(&files_of(&tree)) {
                let f = id(h, f);
                h.remote().write(&f, &fresh).unwrap();
            }
        }
        5 => {
            let dir = id(h, rng.pick(&dirs_of(&tree)).unwrap());
            let _ = h.remote().put_folder(&dir, rng.pick(NAMES).unwrap());
        }
        6 => {
            if let Some(f) = rng.pick(&files_of(&tree)) {
                let f = id(h, f);
                h.remote().remove(&f).unwrap();
            }
        }
        7 => {
            let dirs = dirs_of(&tree);
            if let Some(d) = rng.pick(&dirs).filter(|d| !d.is_empty()) {
                let d = id(h, d);
                h.remote().remove(&d).unwrap();
            }
        }
        _ => {
            // Renommage ou déplacement distant d'un fichier ou d'un dossier.
            let all: Vec<String> = tree.keys().cloned().collect();
            if let Some(p) = rng.pick(&all) {
                let item = id(h, p);
                let dest = id(h, rng.pick(&dirs_of(&tree)).unwrap());
                let _ = h.remote().rename(&item, &dest, rng.pick(NAMES).unwrap());
            }
        }
    }
}

async fn run_seed(seed: u64) {
    let mut h = Harness::new();
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut counter = 0u64;
    let mut known = BTreeSet::<Vec<u8>>::new();
    for round in 0..6 {
        let ops = 1 + rng.below(8);
        for _ in 0..ops {
            if std::env::var("BD_TRACE").is_ok() {
                eprintln!("  tour {round}\n    local   {:?}\n    distant {:?}", describe(&h.local_tree()), describe(&h.engine.remote.snapshot()));
            }
            if rng.below(2) == 0 {
                mutate_local(&mut h, &mut rng, &mut counter);
            } else {
                mutate_remote(&mut h, &mut rng, &mut counter);
            }
        }
        // Tout contenu nouveau depuis la dernière convergence doit survivre à la synchro.
        let mut fresh = contents(&h.local_tree());
        fresh.extend(contents(&h.engine.remote.snapshot()));
        let fresh: BTreeSet<_> = fresh.difference(&known).cloned().collect();

        h.sync().await;

        let local = h.local_tree();
        let remote = h.engine.remote.snapshot();
        if std::env::var("BD_TRACE").is_ok() {
            eprintln!("  après synchro\n    local   {:?}\n    distant {:?}", describe(&local), describe(&remote));
        }
        assert_eq!(describe(&local), describe(&remote), "graine {seed}, tour {round} : les arbres divergent");
        let after = contents(&remote);
        for c in &fresh {
            assert!(
                after.contains(c),
                "graine {seed}, tour {round} : contenu perdu : {:?}",
                String::from_utf8_lossy(c)
            );
        }
        known = after;
    }
}

#[tokio::test]
async fn random_edits_on_both_sides_always_converge_without_losing_content() {
    let seeds: u64 = std::env::var("BD_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(300);
    let first: u64 = std::env::var("BD_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or(0);
    for seed in first..first + seeds {
        eprintln!("graine {seed}");
        run_seed(seed).await;
    }
}

#[allow(dead_code)]
fn describe(t: &Tree) -> Vec<String> {
    t.iter()
        .map(|(k, v)| match v {
            None => format!("{k}/"),
            Some(c) => format!("{k}={}", String::from_utf8_lossy(c).chars().take(22).collect::<String>()),
        })
        .collect()
}

/// Mesure, pas un test de non-régression : `cargo test --release -p bd-sync --test engine big_flat -- --ignored --nocapture`.
#[ignore]
#[tokio::test]
async fn big_flat_folder_preview_timing() {
    let n: usize = std::env::var("BD_FLAT").ok().and_then(|s| s.parse().ok()).unwrap_or(20_000);
    let mut h = Harness::new();
    let photos = h.remote().put_folder(ROOT, "Pellicule").unwrap();
    std::fs::create_dir(h.root.join("Pellicule")).unwrap();
    for i in 0..n {
        let name = format!("IMG_{i:06}.jpg");
        h.remote().put_file(&photos, &name, b"x").unwrap();
        std::fs::write(h.root.join("Pellicule").join(&name), b"x").unwrap();
    }
    let t = std::time::Instant::now();
    let plan = h.engine.preview().await.unwrap();
    eprintln!("aperçu de {n} fichiers dans un seul dossier : {:.2} s", t.elapsed().as_secs_f64());
    assert_eq!(plan.count(bd_sync::Kind::Compare), n as u64);
    let t = std::time::Instant::now();
    h.sync().await;
    eprintln!("synchro (adoption) : {:.2} s", t.elapsed().as_secs_f64());
}
