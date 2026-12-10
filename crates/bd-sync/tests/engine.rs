//! Engine tests against a simulated OneDrive and a real temporary folder.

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
    db_path: Option<PathBuf>,
    drive: i64,
    engine: Engine<MemoryDrive>,
    clock: u64,
}

impl Harness {
    fn new() -> Self {
        Self::with_remote(MemoryDrive::new().page_size(7))
    }

    fn without_hashes() -> Self {
        Self::with_remote(MemoryDrive::new().page_size(7).without_hashes())
    }

    fn with_remote(remote: MemoryDrive) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("OneDrive");
        let trash = tmp.path().join("trash");
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open_in_memory().unwrap();
        let acc = store
            .upsert_account(AccountKind::Personal, None, "test@example.invalid")
            .unwrap();
        let drive = store.upsert_drive(acc, "drive").unwrap();
        let engine = Engine::new(store, remote, drive, &root, &trash, "PC");
        Self {
            _tmp: tmp,
            root,
            trash,
            db_path: None,
            drive,
            engine,
            clock: 0,
        }
    }

    fn new_file_backed() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("OneDrive");
        let trash = tmp.path().join("trash");
        let db_path = tmp.path().join("state.db");
        std::fs::create_dir_all(&root).unwrap();
        let store = Store::open(&db_path).unwrap();
        let acc = store
            .upsert_account(AccountKind::Personal, None, "test@example.invalid")
            .unwrap();
        let drive = store.upsert_drive(acc, "drive").unwrap();
        let engine = Engine::new(store, MemoryDrive::new().page_size(7), drive, &root, &trash, "PC");
        Self {
            _tmp: tmp,
            root,
            trash,
            db_path: Some(db_path),
            drive,
            engine,
            clock: 0,
        }
    }

    fn exec_sql(&self, sql: &str) {
        let db_path = self.db_path.as_ref().expect("requires file-backed harness");
        let conn = rusqlite::Connection::open(db_path).unwrap();
        conn.execute_batch(sql).unwrap();
    }

    fn remote(&mut self) -> &mut MemoryDrive {
        &mut self.engine.remote
    }

    /// Writes a local file with a modification date that always differs.
    fn write_local(&mut self, rel: &str, content: &[u8]) {
        let path = self.root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        self.clock += 1;
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + self.clock * 10);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    fn local_tree(&self) -> Tree {
        fn walk(dir: &Path, prefix: &str, out: &mut Tree) {
            for e in std::fs::read_dir(dir).unwrap() {
                let e = e.unwrap();
                let name = e.file_name().into_string().unwrap();
                let rel = if prefix.is_empty() {
                    name.clone()
                } else {
                    format!("{prefix}/{name}")
                };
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
            Err(e) => panic!(
                "engine error: {e}\npending:\n  {}",
                self.engine.pending().unwrap().join("\n  ")
            ),
        }
    }

    /// Syncs until there is nothing left to do; returns the running total.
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
            "no fixed point after 12 passes\nlocal : {:?}\nremote: {:?}\npending:\n  {}",
            keys(&self.local_tree()),
            keys(&self.engine.remote.snapshot()),
            self.engine.pending().unwrap().join("\n  ")
        );
    }

    fn assert_same(&self) {
        let local = self.local_tree();
        let remote = self.engine.remote.snapshot();
        assert_eq!(keys(&local), keys(&remote), "the two trees do not have the same paths");
        assert_eq!(local, remote, "contents differ");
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
    assert_eq!(again, SyncReport::default(), "a second pass does nothing");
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
    assert!(
        h.trash_contents().contains(b"v2".as_slice()),
        "the removed file is in the trash"
    );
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
    h.remote().write(&a, b"server version").unwrap();
    h.write_local("rapport.docx", b"version locale");
    let r = h.sync().await;
    assert_eq!(r.conflicts, 1);
    h.assert_same();
    let tree = h.local_tree();
    assert_eq!(tree["rapport.docx"].as_deref(), Some(&b"server version"[..]));
    assert_eq!(
        tree["rapport (conflict PC).docx"].as_deref(),
        Some(&b"version locale"[..])
    );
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

    // a: modified here, deleted there. b: deleted here, modified there.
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
    // Taking over a folder already synced by another client.
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    h.remote().put_file(&docs, "a.txt", b"alpha").unwrap();
    h.remote().put_file(&docs, "b.txt", b"beta").unwrap();
    h.write_local("Docs/a.txt", b"alpha");
    h.write_local("Docs/b.txt", b"beta modifiee hors ligne");
    let r = h.sync().await;
    assert_eq!(r.downloaded, 1, "only the remote version of b is downloaded");
    assert_eq!(r.conflicts, 1, "the local version of b is kept next to it");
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

    // F deleted on the server while a file is created in it locally.
    h.remote().remove(&f).unwrap();
    h.write_local("F/nouveau.txt", b"nouveau local");
    // G deleted locally while a file is created in it on the server.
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
    let x = h.remote().put_file(ROOT, "x", b"file").unwrap();
    h.sync().await;
    h.remote().remove(&x).unwrap();
    let d = h.remote().put_folder(ROOT, "x").unwrap();
    h.remote().put_file(&d, "dedans", b"dedans").unwrap();
    h.write_local("x", b"modified file");
    h.sync().await;
    h.assert_same();
    assert!(contents(&h.local_tree()).contains(b"modified file".as_slice()));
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
    assert_eq!(
        (r.moved_remote, r.uploaded, r.deleted_remote, r.downloaded),
        (1, 0, 0, 0)
    );
    h.assert_same();
    assert_eq!(
        h.remote().id_at("Archives/b.txt").as_deref(),
        Some(a.as_str()),
        "same item on the server"
    );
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
    assert_eq!(r.moved_remote, 1, "a single move for the whole folder");
    assert_eq!(
        (r.uploaded, r.downloaded, r.deleted_remote, r.folders_created_remote),
        (0, 0, 0, 0)
    );
    h.assert_same();
    assert_eq!(h.remote().id_at("Papiers").as_deref(), Some(docs.as_str()));
    assert_eq!(h.remote().id_at("Papiers/Sous/gros.bin").as_deref(), Some(big.as_str()));
}

#[tokio::test]
async fn file_moved_into_a_new_folder_of_the_same_name_keeps_its_identity() {
    let mut h = Harness::new();
    let projet = h.remote().put_file(ROOT, "Projet", b"the content").unwrap();
    h.sync().await;

    // “Projet” becomes “Projet/Projet”.
    std::fs::rename(h.root.join("Projet"), h.root.join("tmp")).unwrap();
    std::fs::create_dir(h.root.join("Projet")).unwrap();
    std::fs::rename(h.root.join("tmp"), h.root.join("Projet/Projet")).unwrap();
    let r = h.sync().await;
    assert_eq!((r.uploaded, r.deleted_remote, r.downloaded, r.conflicts), (0, 0, 0, 0));
    h.assert_same();
    assert_eq!(
        h.remote().id_at("Projet/Projet").as_deref(),
        Some(projet.as_str()),
        "same item on the server"
    );
}

#[tokio::test]
async fn folder_renamed_then_replaced_by_a_file_is_still_one_move() {
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    let big = h.remote().put_file(&docs, "gros.bin", &vec![7u8; 20_000]).unwrap();
    h.sync().await;

    std::fs::rename(h.root.join("Docs"), h.root.join("Papiers")).unwrap();
    std::fs::write(h.root.join("Docs"), b"a file took the name").unwrap();
    let r = h.sync().await;
    assert_eq!(
        (r.moved_remote, r.uploaded, r.deleted_remote, r.downloaded),
        (1, 1, 0, 0)
    );
    h.assert_same();
    assert_eq!(h.remote().id_at("Papiers").as_deref(), Some(docs.as_str()));
    assert_eq!(h.remote().id_at("Papiers/gros.bin").as_deref(), Some(big.as_str()));
}

#[tokio::test]
async fn unrecognised_rename_uploads_the_new_copy_before_deleting_the_old_one() {
    let mut h = Harness::new();
    h.remote().put_file(ROOT, "a.txt", b"alpha").unwrap();
    h.sync().await;

    // Modified and renamed between two scans: no longer recognised as a rename.
    std::fs::remove_file(h.root.join("a.txt")).unwrap();
    std::fs::write(h.root.join("z.txt"), b"alpha, version longue").unwrap();
    h.remote().log.clear();
    let r = h.sync().await;
    assert_eq!((r.uploaded, r.deleted_remote), (1, 1));
    assert_eq!(
        h.remote().log,
        vec!["upload z.txt", "delete a.txt"],
        "envoyer d'abord, supprimer ensuite"
    );
    h.assert_same();
}

// Windows itself refuses to create these names: the case only arises on Unix.
#[cfg(unix)]
#[tokio::test]
async fn names_refused_by_onedrive_are_reported_and_left_alone() {
    let mut h = Harness::new();
    h.remote().put_file(ROOT, "ok.txt", b"ok").unwrap();
    h.sync().await;

    std::fs::write(h.root.join("quoi?.txt"), b"point d'interrogation").unwrap();
    std::fs::write(h.root.join("fin."), b"point final").unwrap();
    std::fs::create_dir(h.root.join("CON")).unwrap();
    std::fs::write(h.root.join("CON/dedans.txt"), b"in a refused folder").unwrap();
    std::fs::write(h.root.join("~$verrou.docx"), b"verrou Office").unwrap();
    std::fs::write(h.root.join("bon.txt"), b"celui-ci part").unwrap();
    let r = h.sync().await;

    assert_eq!(
        (r.uploaded, r.folders_created_remote, r.deleted_local, r.conflicts),
        (1, 0, 0, 0)
    );
    let blocked: Vec<String> = h
        .engine
        .blocked()
        .iter()
        .map(|(p, why)| format!("{p} : {why}"))
        .collect();
    assert_eq!(
        blocked,
        vec![
            "CON : reserved name",
            "fin. : trailing dot in the name",
            "quoi?.txt : character “?” not allowed"
        ]
    );
    assert_eq!(keys(&h.engine.remote.snapshot()), vec!["bon.txt", "ok.txt"]);
    // Nothing was renamed or moved on disk.
    for kept in ["quoi?.txt", "fin.", "CON/dedans.txt", "~$verrou.docx"] {
        assert!(h.root.join(kept).exists(), "{kept}");
    }

    // The user fixes the name: the item goes out normally.
    std::fs::rename(h.root.join("quoi?.txt"), h.root.join("quoi.txt")).unwrap();
    std::fs::rename(h.root.join("CON"), h.root.join("Console")).unwrap();
    let r = h.sync().await;
    assert_eq!((r.uploaded, r.folders_created_remote, r.blocked), (2, 1, 1));
    assert_eq!(
        keys(&h.engine.remote.snapshot()),
        vec!["Console", "Console/dedans.txt", "bon.txt", "ok.txt", "quoi.txt"]
    );
}

// Windows itself refuses to create these names: the case only arises on Unix.
#[cfg(unix)]
#[tokio::test]
async fn renaming_to_a_refused_name_keeps_the_server_copy() {
    let mut h = Harness::new();
    let a = h.remote().put_file(ROOT, "a.txt", b"alpha").unwrap();
    h.sync().await;

    std::fs::rename(h.root.join("a.txt"), h.root.join("a:b.txt")).unwrap();
    let r = h.sync().await;
    assert_eq!((r.moved_remote, r.deleted_remote, r.uploaded, r.blocked), (0, 0, 0, 1));
    assert_eq!(
        h.remote().id_at("a.txt").as_deref(),
        Some(a.as_str()),
        "the server keeps the old name"
    );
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
        Some("another item of the folder has the same name, ignoring case")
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
    let gone = h
        .remote()
        .put_file(&docs, "part.txt", b"will be deleted there")
        .unwrap();
    let edited = h.remote().put_file(&docs, "modif.txt", b"v1").unwrap();
    h.remote().put_file(ROOT, "renomme.txt", b"change de nom ici").unwrap();
    h.remote().put_file(ROOT, "efface.txt", b"efface ici").unwrap();
    h.sync().await;
    let _ = keep;

    // Server side.
    h.remote().remove(&gone).unwrap();
    h.remote().write(&edited, b"v2 plus longue").unwrap();
    h.remote().put_file(ROOT, "nouveau-distant.txt", b"12345").unwrap();
    // Local side.
    std::fs::write(h.root.join("nouveau-local.txt"), b"1234567").unwrap();
    std::fs::rename(h.root.join("renomme.txt"), h.root.join("nouveau-nom.txt")).unwrap();
    std::fs::remove_file(h.root.join("efface.txt")).unwrap();
    std::fs::write(h.root.join("mon_vti_fichier"), b"nom refuse").unwrap();

    let local_before = h.local_tree();
    let remote_before = h.engine.remote.snapshot();
    h.remote().log.clear();
    let plan = h.engine.preview().await.unwrap();

    assert_eq!(h.local_tree(), local_before, "the local folder did not change");
    assert_eq!(h.engine.remote.snapshot(), remote_before, "the server did not change");
    assert!(h.remote().log.is_empty());
    assert_eq!(plan.count(Kind::Download), 2, "modif.txt and nouveau-distant.txt");
    assert_eq!(plan.totals[&Kind::Download].bytes, 14 + 5);
    assert_eq!(plan.count(Kind::Upload), 1);
    assert_eq!(plan.samples[&Kind::Upload], vec!["nouveau-local.txt"]);
    assert_eq!(plan.count(Kind::MoveRemote), 1);
    assert_eq!(plan.count(Kind::TrashLocal), 1);
    assert_eq!(plan.samples[&Kind::TrashLocal], vec!["Docs/part.txt"]);
    assert_eq!(plan.count(Kind::DeleteRemote), 1);
    assert_eq!(plan.count(Kind::Conflict), 0);
    assert_eq!(plan.blocked.keys().collect::<Vec<_>>(), vec!["mon_vti_fichier"]);

    // The real sync then does what the preview announced.
    let r = h.sync().await;
    assert_eq!(
        (
            r.downloaded,
            r.uploaded,
            r.moved_remote,
            r.deleted_local,
            r.deleted_remote,
            r.conflicts,
            r.blocked
        ),
        (2, 1, 1, 1, 1, 0, 1)
    );
    let again = h.engine.preview().await.unwrap();
    assert!(again.totals.is_empty(), "nothing left to do: {:?}", again.totals);
}

#[tokio::test]
async fn preview_of_a_folder_already_in_place_only_compares() {
    use bd_sync::Kind;
    let mut h = Harness::new();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    h.remote().put_file(&docs, "a.txt", b"alpha").unwrap();
    h.remote().put_file(&docs, "b.txt", b"beta").unwrap();
    // The folder was already synced by the official client.
    std::fs::create_dir_all(h.root.join("Docs")).unwrap();
    std::fs::write(h.root.join("Docs/a.txt"), b"alpha").unwrap();
    std::fs::write(h.root.join("Docs/b.txt"), b"beta").unwrap();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(plan.count(Kind::Compare), 2);
    assert_eq!(plan.totals.len(), 1, "no transfer announced: {:?}", plan.totals);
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

    // “Docs” no longer answers (File Provider timeout, permissions…).
    h.engine.simulate_unreadable = vec![h.root.join("Docs")];
    h.remote().log.clear();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(plan.unreadable.keys().collect::<Vec<_>>(), vec!["Docs"]);
    assert_eq!(plan.count(Kind::DeleteRemote), 0, "nothing is announced as deleted");
    assert!(plan.totals.is_empty(), "{:?}", plan.totals);

    // The real sync refuses to start, having done nothing.
    let err = h.engine.sync_once().await.unwrap_err();
    assert!(err.to_string().contains("Docs"), "{err}");
    assert!(h.remote().log.is_empty());
    assert_eq!(h.engine.remote.snapshot(), remote_before);

    // The folder answers again: everything is in order, nothing to do.
    h.engine.simulate_unreadable.clear();
    let r = h.sync().await;
    assert_eq!(r.actions(), 0);
    h.assert_same();
}

// Decomposed names (NFD) only stay as they are on disk on Unix; the
// preview only reads, so the macOS case is checked on Linux too.
#[cfg(unix)]
#[tokio::test]
async fn accented_names_match_whatever_their_unicode_form() {
    use bd_sync::Kind;
    let mut h = Harness::new();
    h.engine.normalize_names = true;
    // Server: composed form (a single character for “é”).
    let videos = h.remote().put_folder(ROOT, "Vid\u{e9}os").unwrap();
    h.remote().put_file(&videos, "\u{e9}t\u{e9}.mp4", b"film").unwrap();
    // Disk: decomposed form, as macOS returns it (“e” + combining accent).
    std::fs::create_dir(h.root.join("Vide\u{301}os")).unwrap();
    std::fs::write(h.root.join("Vide\u{301}os/e\u{301}te\u{301}.mp4"), b"film").unwrap();
    std::fs::write(h.root.join("Vide\u{301}os/nouveau cliche\u{301}.jpg"), b"photo").unwrap();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(plan.count(Kind::Compare), 1, "{:?}", plan.totals);
    assert_eq!(plan.count(Kind::Upload), 1);
    assert_eq!(
        plan.samples[&Kind::Upload],
        vec!["Vid\u{e9}os/nouveau clich\u{e9}.jpg"],
        "sent in the server's form"
    );
    assert_eq!(
        plan.totals.len(),
        2,
        "no folder to create and no download: {:?}",
        plan.totals
    );
}

#[tokio::test]
async fn ignored_files_already_recorded_are_dropped_too() {
    use bd_sync::Kind;
    let mut h = Harness::new();
    h.remote().put_file(ROOT, "a.txt", b"alpha").unwrap();
    // A file recorded by a version that did not ignore it yet…
    std::fs::write(h.root.join("marqueur"), b"interne").unwrap();
    h.engine.preview().await.unwrap();
    // … then recognised as a file to ignore.
    std::fs::rename(
        h.root.join("marqueur"),
        h.root.join(".849C9593-D756-4E56-8D6E-42412F2A707B"),
    )
    .unwrap();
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
    h.remote().put_file(&docs, "lettre.txt", b"a letter").unwrap();
    let carnet = h.remote().put_package(&docs, "Mon carnet").unwrap();
    h.remote().put_file(&carnet, "Notes rapides.one", b"section").unwrap();
    let bin = h.remote().put_folder(&carnet, "OneNote_RecycleBin").unwrap();
    h.remote().put_file(&bin, "Pages.one", b"corbeille").unwrap();
    // The official client left a shortcut in place of the notebook.
    std::fs::create_dir(h.root.join("Documents")).unwrap();
    std::fs::write(h.root.join("Documents/Mon carnet.url"), b"[InternetShortcut]").unwrap();
    std::fs::write(
        h.root.join("Documents/autre.url"),
        b"[InternetShortcut] un vrai raccourci",
    )
    .unwrap();
    let remote_before = h.engine.remote.snapshot();

    // Preview of a folder already in place: only real differences are announced.
    let plan = h.engine.preview().await.unwrap();
    assert_eq!(
        plan.count(bd_sync::Kind::Download),
        1,
        "lettre.txt seulement : {:?}",
        plan.samples
    );
    assert_eq!(plan.samples[&bd_sync::Kind::Upload], vec!["Documents/autre.url"]);
    assert_eq!(plan.count(bd_sync::Kind::FolderLocal), 0, "{:?}", plan.samples);

    let r = h.sync().await;
    assert_eq!(
        (r.downloaded, r.uploaded, r.folders_created_local, r.deleted_remote),
        (1, 1, 0, 0)
    );
    assert!(
        !h.root.join("Documents/Mon carnet").exists(),
        "the notebook is not copied as a folder"
    );
    assert!(h.root.join("Documents/Mon carnet.url").exists());
    // Server side: the notebook is intact, and its shortcut was not sent.
    let mut expected = remote_before;
    expected.insert(
        "Documents/autre.url".into(),
        Some(b"[InternetShortcut] un vrai raccourci".to_vec()),
    );
    assert_eq!(h.engine.remote.snapshot(), expected);

    // Stable: a new section in the notebook triggers nothing either.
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
    h.remote().put_file(ROOT, "b.txt", b"another file").unwrap();
    h.sync().await;
    h.assert_same();
    let tree = h.local_tree();
    assert_eq!(tree["b.txt"].as_deref(), Some(&b"another file"[..]));
    assert_eq!(tree["b (conflict PC).txt"].as_deref(), Some(&b"alpha"[..]));
    assert_eq!(h.remote().id_at("b (conflict PC).txt").as_deref(), Some(a.as_str()));
}

#[tokio::test]
async fn rename_then_edit_on_the_server_brings_the_new_content() {
    let mut h = Harness::new();
    let a = h.remote().put_file(ROOT, "a.txt", b"v1").unwrap();
    h.sync().await;
    std::fs::rename(h.root.join("a.txt"), h.root.join("b.txt")).unwrap();
    h.remote().write(&a, b"server v2").unwrap();
    let r = h.sync().await;
    assert_eq!((r.moved_remote, r.downloaded, r.conflicts), (1, 1, 0));
    h.assert_same();
    assert_eq!(h.local_tree()["b.txt"].as_deref(), Some(&b"server v2"[..]));
}

// ----- Random convergence test -----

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
            // Local rename or move of a file or a folder.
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
            // Remote rename or move of a file or a folder.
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
                eprintln!(
                    "  tour {round}\n    local   {:?}\n    distant {:?}",
                    describe(&h.local_tree()),
                    describe(&h.engine.remote.snapshot())
                );
            }
            if rng.below(2) == 0 {
                mutate_local(&mut h, &mut rng, &mut counter);
            } else {
                mutate_remote(&mut h, &mut rng, &mut counter);
            }
        }
        // Any content new since the last convergence must survive the sync.
        let mut fresh = contents(&h.local_tree());
        fresh.extend(contents(&h.engine.remote.snapshot()));
        let fresh: BTreeSet<_> = fresh.difference(&known).cloned().collect();

        h.sync().await;

        let local = h.local_tree();
        let remote = h.engine.remote.snapshot();
        if std::env::var("BD_TRACE").is_ok() {
            eprintln!(
                "  after sync\n    local  {:?}\n    remote {:?}",
                describe(&local),
                describe(&remote)
            );
        }
        assert_eq!(
            describe(&local),
            describe(&remote),
            "seed {seed}, round {round}: the trees diverge"
        );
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
    let seeds: u64 = std::env::var("BD_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(300);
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
            Some(c) => format!(
                "{k}={}",
                String::from_utf8_lossy(c).chars().take(22).collect::<String>()
            ),
        })
        .collect()
}

/// A measurement, not a regression test: `cargo test --release -p bd-sync --test engine big_flat -- --ignored --nocapture`.
#[ignore]
#[tokio::test]
async fn big_flat_folder_preview_timing() {
    let n: usize = std::env::var("BD_FLAT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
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
    eprintln!(
        "preview of {n} files in a single folder: {:.2} s",
        t.elapsed().as_secs_f64()
    );
    assert_eq!(plan.count(bd_sync::Kind::Compare), n as u64);
    let t = std::time::Instant::now();
    h.sync().await;
    eprintln!("synchro (adoption) : {:.2} s", t.elapsed().as_secs_f64());
}

// ----- Preview / sync_once parity regression tests -----

#[tokio::test]
async fn preview_and_sync_agree_on_unsafe_remote_filenames() {
    use bd_sync::Kind;
    let mut h = Harness::new();
    h.sync().await;

    h.remote().put_file(ROOT, "../evil.txt", b"escape").unwrap();
    h.remote().put_folder(ROOT, "a/b").unwrap();
    h.remote().put_file(ROOT, "good.txt", b"safe").unwrap();

    let local_before = h.local_tree();
    let remote_before = h.engine.remote.snapshot();
    h.remote().log.clear();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(h.local_tree(), local_before);
    assert_eq!(h.engine.remote.snapshot(), remote_before);
    assert!(h.remote().log.is_empty());
    assert_eq!(plan.count(Kind::Download), 1, "{:?}", plan.samples);
    assert_eq!(plan.samples[&Kind::Download], vec!["good.txt"]);
    assert_eq!(plan.count(Kind::FolderLocal), 0, "{:?}", plan.samples);

    let r = h.sync_once().await;
    assert_eq!((r.downloaded, r.folders_created_local), (1, 0));
    assert!(h.root.join("good.txt").exists());
    assert!(!h.root.parent().unwrap().join("evil.txt").exists());
}

#[tokio::test]
async fn preview_and_sync_agree_on_type_replacement_after_remote_delete() {
    use bd_sync::Kind;
    let mut h = Harness::new();
    let file_id = h.remote().put_file(ROOT, "x", b"old file").unwrap();
    let dir_id = h.remote().put_folder(ROOT, "d").unwrap();
    h.sync().await;

    // Delete both on the server, and replace each locally with the opposite type.
    h.remote().remove(&file_id).unwrap();
    h.remote().remove(&dir_id).unwrap();
    std::fs::remove_file(h.root.join("x")).unwrap();
    std::fs::create_dir(h.root.join("x")).unwrap();
    std::fs::remove_dir(h.root.join("d")).unwrap();
    h.write_local("d", b"new file");

    let local_before = h.local_tree();
    let remote_before = h.engine.remote.snapshot();
    h.remote().log.clear();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(h.local_tree(), local_before);
    assert_eq!(h.engine.remote.snapshot(), remote_before);
    assert!(h.remote().log.is_empty());
    assert_eq!(plan.count(Kind::FolderRemote), 1, "{:?}", plan.samples);
    assert_eq!(plan.count(Kind::Upload), 1, "{:?}", plan.samples);
    assert_eq!(plan.count(Kind::TrashLocal), 0, "{:?}", plan.samples);

    let r = h.sync().await;
    assert_eq!((r.folders_created_remote, r.uploaded, r.deleted_local), (1, 1, 0));
    h.assert_same();
}

#[tokio::test]
async fn preview_and_sync_agree_on_local_delete_with_remote_deleted_or_modified() {
    use bd_sync::Kind;
    let mut h = Harness::new();
    let both_del = h.remote().put_file(ROOT, "both_deleted.txt", b"v1").unwrap();
    let edited_rem = h.remote().put_file(ROOT, "edited_remote.txt", b"v1").unwrap();
    h.sync().await;

    // Observe remote changes first, then clear remote dirty flags so the
    // dirty_local path is exercised directly.
    h.remote().remove(&both_del).unwrap();
    h.remote().write(&edited_rem, b"v2 remote").unwrap();
    let drive = h.drive;
    bd_sync::observe_remote(&mut h.engine.remote, &mut h.engine.store, drive, |_| {})
        .await
        .unwrap();
    h.engine.store.remote_set_dirty(drive, &both_del, false).unwrap();
    h.engine.store.remote_set_dirty(drive, &edited_rem, false).unwrap();

    // Delete both locally.
    std::fs::remove_file(h.root.join("both_deleted.txt")).unwrap();
    std::fs::remove_file(h.root.join("edited_remote.txt")).unwrap();

    let local_before = h.local_tree();
    let remote_before = h.engine.remote.snapshot();
    h.remote().log.clear();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(h.local_tree(), local_before);
    assert_eq!(h.engine.remote.snapshot(), remote_before);
    assert!(h.remote().log.is_empty());
    assert_eq!(plan.count(Kind::DeleteRemote), 0, "{:?}", plan.samples);
    assert_eq!(plan.count(Kind::Download), 1, "{:?}", plan.samples);

    let r = h.sync().await;
    assert_eq!((r.deleted_remote, r.downloaded), (0, 1));
    h.assert_same();
    let tree = h.local_tree();
    assert!(!tree.contains_key("both_deleted.txt"));
    assert_eq!(tree["edited_remote.txt"].as_deref(), Some(&b"v2 remote"[..]));
}

#[tokio::test]
async fn preview_and_sync_agree_on_move_cycle_and_parked_node() {
    use bd_sync::Kind;

    // Part A: move cycle (remote moves B into A; local moves A into B).
    let mut h = Harness::new();
    let a = h.remote().put_folder(ROOT, "A").unwrap();
    let b = h.remote().put_folder(ROOT, "B").unwrap();
    h.sync().await;

    h.remote().rename(&b, &a, "B").unwrap();
    std::fs::rename(h.root.join("A"), h.root.join("B/A")).unwrap();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(plan.count(Kind::MoveRemote), 0, "{:?}", plan.samples);
    assert!(plan.count(Kind::MoveLocal) >= 1, "{:?}", plan.samples);

    let r = h.sync().await;
    assert_eq!(r.moved_remote, 0);
    assert!(r.moved_local >= 1);
    h.assert_same();
    assert!(h.root.join("A/B").is_dir());

    // Part B: parked local node (temporary move-in-progress name).
    let mut h = Harness::new();
    let p_id = h.remote().put_file(ROOT, "p.txt", b"parked").unwrap();
    h.sync().await;

    let drive = h.drive;
    let root_node = h.engine.store.local_root(drive).unwrap();
    let s = h.engine.store.synced_by_remote(drive, &p_id).unwrap().unwrap();
    let parked_name = "p.txt (move in progress 1)";
    std::fs::rename(h.root.join("p.txt"), h.root.join(parked_name)).unwrap();
    h.engine
        .store
        .local_move(s.node_id, root_node, parked_name, true)
        .unwrap();
    h.engine.store.local_set_dirty(s.node_id, true).unwrap();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(plan.count(Kind::MoveRemote), 0, "{:?}", plan.samples);
    assert_eq!(plan.count(Kind::MoveLocal), 1, "{:?}", plan.samples);

    let r = h.sync().await;
    assert_eq!((r.moved_remote, r.moved_local), (0, 1));
    h.assert_same();
    assert!(h.root.join("p.txt").exists());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn preview_and_sync_agree_on_case_collision_twin_presence() {
    use bd_model::names::NameProblem;
    use bd_sync::Kind;

    // Part A: real case collision (twin present in same folder).
    let mut h = Harness::new();
    h.remote().put_file(ROOT, "rapport.txt", b"lower").unwrap();
    h.sync().await;
    std::fs::write(h.root.join("Rapport.txt"), b"upper").unwrap();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(plan.blocked.get("Rapport.txt"), Some(&NameProblem::CaseCollision));
    assert_eq!(plan.count(Kind::Upload), 0);

    let r = h.sync_once().await;
    assert_eq!((r.blocked, r.uploaded), (1, 0));
    assert_eq!(h.engine.blocked().get("Rapport.txt"), Some(&NameProblem::CaseCollision));

    // Part B: twin deleted locally, new file with different case created -> NOT a case collision.
    let mut h = Harness::new();
    h.remote().put_file(ROOT, "alpha.txt", b"old").unwrap();
    h.sync().await;
    std::fs::remove_file(h.root.join("alpha.txt")).unwrap();
    h.write_local("Alpha.txt", b"brand new content");

    let plan = h.engine.preview().await.unwrap();
    assert!(plan.blocked.is_empty(), "unexpected blocked: {:?}", plan.blocked);

    let r = h.sync().await;
    assert_eq!(r.blocked, 0);
    assert_eq!((r.deleted_remote, r.uploaded), (1, 1));
    h.assert_same();

    // Part C: twin moved to another folder, new file with different case created -> NOT a case collision.
    let mut h = Harness::new();
    h.remote().put_folder(ROOT, "Sub").unwrap();
    h.remote().put_file(ROOT, "beta.txt", b"moved").unwrap();
    h.sync().await;
    std::fs::rename(h.root.join("beta.txt"), h.root.join("Sub/beta.txt")).unwrap();
    h.write_local("Beta.txt", b"fresh in root");

    let plan = h.engine.preview().await.unwrap();
    assert!(plan.blocked.is_empty(), "unexpected blocked: {:?}", plan.blocked);

    let r = h.sync().await;
    assert_eq!(r.blocked, 0);
    assert_eq!((r.moved_remote, r.uploaded), (1, 1));
    h.assert_same();
}

#[tokio::test]
async fn preview_and_sync_agree_on_touched_files_and_identical_concurrent_edits() {
    use bd_sync::Kind;
    let mut h = Harness::new();
    h.remote().put_file(ROOT, "touched.txt", b"same").unwrap();
    let both_same = h.remote().put_file(ROOT, "both_same.txt", b"base").unwrap();
    let touched_del = h.remote().put_file(ROOT, "touched_deleted.txt", b"gone").unwrap();
    h.sync().await;

    // Touch without changing content.
    h.write_local("touched.txt", b"same");
    // Identical concurrent edit on both sides.
    h.remote().write(&both_same, b"identical new content").unwrap();
    h.write_local("both_same.txt", b"identical new content");
    // Deleted remotely, touched locally with unchanged content.
    h.remote().remove(&touched_del).unwrap();
    h.write_local("touched_deleted.txt", b"gone");

    let local_before = h.local_tree();
    let remote_before = h.engine.remote.snapshot();
    h.remote().log.clear();

    let plan = h.engine.preview().await.unwrap();
    assert_eq!(h.local_tree(), local_before);
    assert_eq!(h.engine.remote.snapshot(), remote_before);
    assert!(h.remote().log.is_empty());
    assert_eq!(plan.count(Kind::Upload), 0, "{:?}", plan.samples);
    assert_eq!(plan.count(Kind::Conflict), 0, "{:?}", plan.samples);
    assert_eq!(plan.count(Kind::Download), 0, "{:?}", plan.samples);
    assert_eq!(plan.count(Kind::TrashLocal), 1, "{:?}", plan.samples);
    assert_eq!(plan.samples[&Kind::TrashLocal], vec!["touched_deleted.txt"]);

    let r = h.sync().await;
    assert_eq!((r.uploaded, r.conflicts, r.downloaded, r.deleted_local), (0, 0, 0, 1));
    h.assert_same();
}

// ----- Accounts where Microsoft Graph omits quickXorHash (SharePoint / OneDrive for Business) -----

#[tokio::test]
async fn hashless_download_populates_local_and_synced_hashes_but_not_folders() {
    let mut h = Harness::without_hashes();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    let note = h.remote().put_file(&docs, "note.txt", b"hello sharepoint").unwrap();

    let r = h.sync().await;
    assert_eq!((r.downloaded, r.folders_created_local), (1, 1));
    h.assert_same();

    let expected = Some(bd_hash::hash_bytes(b"hello sharepoint"));
    assert_eq!(h.engine.store.remote_get(h.drive, &note).unwrap().unwrap().hash, None);

    let file_synced = h.engine.store.synced_by_remote(h.drive, &note).unwrap().unwrap();
    let file_local = h.engine.store.local_get(file_synced.node_id).unwrap().unwrap();
    assert_eq!(file_synced.hash, expected);
    assert_eq!(file_local.hash, expected);

    let folder_synced = h.engine.store.synced_by_remote(h.drive, &docs).unwrap().unwrap();
    let folder_local = h.engine.store.local_get(folder_synced.node_id).unwrap().unwrap();
    assert_eq!(folder_synced.hash, None);
    assert_eq!(folder_local.hash, None);
}

#[tokio::test]
async fn hashless_remote_deletion_trashes_local_file_without_resurrection() {
    let mut h = Harness::without_hashes();
    let a = h.remote().put_file(ROOT, "a.txt", b"v1").unwrap();
    h.sync().await;

    h.remote().remove(&a).unwrap();
    h.remote().log.clear();
    let r = h.sync().await;

    assert_eq!(r.deleted_local, 1);
    assert_eq!(r.uploaded, 0);
    assert!(
        h.remote().log.is_empty(),
        "unexpected remote writes: {:?}",
        h.remote().log
    );
    h.assert_same();
    assert!(
        h.trash_contents().contains(b"v1".as_slice()),
        "deleted file must be moved to local trash"
    );
}

#[tokio::test]
async fn hashless_remote_edit_updates_in_place_without_conflict_copies() {
    let mut h = Harness::without_hashes();
    let report = h.remote().put_file(ROOT, "report.txt", b"v1").unwrap();
    h.sync().await;

    h.remote().write(&report, b"v2 updated").unwrap();
    h.remote().log.clear();
    let r = h.sync().await;

    assert_eq!((r.downloaded, r.uploaded, r.conflicts), (1, 0, 0));
    assert!(
        h.remote().log.is_empty(),
        "unexpected remote writes: {:?}",
        h.remote().log
    );
    h.assert_same();
    let tree = h.local_tree();
    assert_eq!(tree.len(), 1, "no conflict copy should be created: {:?}", keys(&tree));
    assert_eq!(tree["report.txt"].as_deref(), Some(&b"v2 updated"[..]));

    let expected = Some(bd_hash::hash_bytes(b"v2 updated"));
    let synced = h.engine.store.synced_by_remote(h.drive, &report).unwrap().unwrap();
    let local = h.engine.store.local_get(synced.node_id).unwrap().unwrap();
    assert_eq!(synced.hash, expected);
    assert_eq!(local.hash, expected);
}

#[tokio::test]
async fn hashless_metadata_etag_update_does_not_upload_replace() {
    let mut h = Harness::without_hashes();
    let meta = h.remote().put_file(ROOT, "meta.txt", b"unchanged content").unwrap();
    h.sync().await;

    h.remote().bump_etag(&meta).unwrap();
    h.remote().log.clear();
    let r = h.sync().await;

    assert_eq!((r.uploaded, r.conflicts), (0, 0));
    assert!(
        h.remote().log.is_empty(),
        "metadata eTag update must not trigger upload_replace: {:?}",
        h.remote().log
    );
    h.assert_same();
    let synced = h.engine.store.synced_by_remote(h.drive, &meta).unwrap().unwrap();
    assert_eq!(synced.hash, Some(bd_hash::hash_bytes(b"unchanged content")));
}

#[tokio::test]
async fn hashless_local_move_does_not_upload_replace() {
    let mut h = Harness::without_hashes();
    let docs = h.remote().put_folder(ROOT, "Docs").unwrap();
    h.remote().put_file(&docs, "a.txt", b"payload").unwrap();
    h.sync().await;

    std::fs::rename(h.root.join("Docs/a.txt"), h.root.join("Docs/b.txt")).unwrap();
    h.remote().log.clear();
    let r = h.sync().await;

    assert_eq!((r.moved_remote, r.uploaded, r.conflicts), (1, 0, 0));
    assert_eq!(
        h.remote().log,
        vec!["move b.txt"],
        "local move must not trigger upload_replace"
    );
    h.assert_same();
}

#[tokio::test]
async fn hashless_legacy_null_baseline_recovers_and_backfills_without_false_edits() {
    let mut h = Harness::without_hashes();
    let keep = h.remote().put_file(ROOT, "keep.txt", b"keep").unwrap();
    let del = h.remote().put_file(ROOT, "del.txt", b"del").unwrap();
    let edit = h.remote().put_file(ROOT, "edit.txt", b"old").unwrap();
    let local_mod = h.remote().put_file(ROOT, "local_mod.txt", b"orig").unwrap();
    h.sync().await;

    // Simulate legacy rows from before local hash baselines were persisted on download.
    for id in [&keep, &del, &edit, &local_mod] {
        let mut s = h.engine.store.synced_by_remote(h.drive, id).unwrap().unwrap();
        let l = h.engine.store.local_get(s.node_id).unwrap().unwrap();
        s.hash = None;
        h.engine.store.synced_put(h.drive, &s).unwrap();
        h.engine
            .store
            .local_set_stat(l.node_id, l.size, l.mtime_ns, l.file_id, None)
            .unwrap();
    }

    // 1. Untouched file forced through reconciliation backfills synced.hash and local_nodes.hash.
    let keep_node = h
        .engine
        .store
        .synced_by_remote(h.drive, &keep)
        .unwrap()
        .unwrap()
        .node_id;
    h.engine.store.local_set_dirty(keep_node, true).unwrap();
    // 2. Remote delete of untouched legacy file trashes locally instead of resurrecting.
    h.remote().remove(&del).unwrap();
    // 3. Remote edit of untouched legacy file downloads cleanly without conflict copy.
    h.remote().write(&edit, b"new").unwrap();
    // 4. Real local edit on a legacy row is still detected via (size, mtime_ns) and uploaded.
    h.write_local("local_mod.txt", b"modified locally");

    h.remote().log.clear();
    let r = h.sync().await;

    assert_eq!((r.deleted_local, r.downloaded, r.uploaded, r.conflicts), (1, 1, 1, 0));
    assert_eq!(h.remote().log, vec!["replace local_mod.txt"]);
    h.assert_same();
    assert!(h.trash_contents().contains(b"del".as_slice()));

    let keep_synced = h.engine.store.synced_by_remote(h.drive, &keep).unwrap().unwrap();
    let keep_local = h.engine.store.local_get(keep_synced.node_id).unwrap().unwrap();
    let expected_keep = Some(bd_hash::hash_bytes(b"keep"));
    assert_eq!(keep_synced.hash, expected_keep);
    assert_eq!(keep_local.hash, expected_keep);

    let tree = h.local_tree();
    assert_eq!(tree["edit.txt"].as_deref(), Some(&b"new"[..]));
    assert_eq!(tree["local_mod.txt"].as_deref(), Some(&b"modified locally"[..]));
}

#[tokio::test]
async fn fault_injection_push_new_rolls_back_deleted_parent_unlink() {
    let mut h = Harness::new_file_backed();
    h.write_local("Docs/a.txt", b"initial");
    h.sync().await;
    h.assert_same();

    let root_node = h.engine.store.local_root(h.drive).unwrap();
    let docs_node = h.engine.store.local_child(h.drive, root_node, "Docs").unwrap().unwrap();
    let docs_sync = h.engine.store.synced_by_node(docs_node.node_id).unwrap().unwrap();

    // Remote deletes Docs; local adds a new file inside Docs.
    h.remote().remove(&docs_sync.remote_id).unwrap();
    h.write_local("Docs/new.txt", b"fresh local content");

    // Inject a SQLite error on the 3rd statement of push_new's deleted-parent unlink
    // (`local_set_dirty(parent, true)`), after `synced_forget` and `remote_forget`.
    h.exec_sql(&format!(
        "CREATE TRIGGER fail_push_new_dirty
         BEFORE UPDATE OF dirty ON local_nodes
         WHEN NEW.node_id = {} AND NEW.dirty = 1
         BEGIN
             SELECT RAISE(ABORT, 'injected push_new fault');
         END;",
        docs_node.node_id
    ));

    let err = h.engine.sync_once().await.unwrap_err();
    assert!(
        matches!(err, bd_sync::SyncError::Store(_)),
        "expected injected SQLite error, got {err}"
    );

    // Full rollback: Docs must still be linked in `synced` and present in `items` (zero stranding).
    assert!(
        h.engine.store.synced_by_node(docs_node.node_id).unwrap().is_some(),
        "synced_forget must have rolled back"
    );
    assert!(
        h.engine
            .store
            .remote_get(h.drive, &docs_sync.remote_id)
            .unwrap()
            .is_some(),
        "remote_forget must have rolled back"
    );

    // Clear the fault and verify full convergence.
    h.exec_sql("DROP TRIGGER fail_push_new_dirty;");
    h.sync().await;
    h.assert_same();
    assert_eq!(
        h.local_tree().get("Docs/new.txt").and_then(|v| v.as_deref()),
        Some(b"fresh local content".as_slice())
    );
}

#[tokio::test]
async fn fault_injection_push_move_rolls_back_deleted_parent_unlink() {
    let mut h = Harness::new_file_backed();
    h.write_local("Dest/keep.txt", b"keep");
    h.write_local("Src/move_me.txt", b"payload");
    h.sync().await;
    h.assert_same();

    let root_node = h.engine.store.local_root(h.drive).unwrap();
    let dest_node = h.engine.store.local_child(h.drive, root_node, "Dest").unwrap().unwrap();
    let dest_sync = h.engine.store.synced_by_node(dest_node.node_id).unwrap().unwrap();

    // Remote deletes Dest; local moves Src/move_me.txt into Dest/move_me.txt.
    h.remote().remove(&dest_sync.remote_id).unwrap();
    std::fs::rename(h.root.join("Src/move_me.txt"), h.root.join("Dest/move_me.txt")).unwrap();

    // Inject a SQLite error on the 3rd statement of push_move's deleted-parent unlink
    // (`local_set_dirty(parent, true)`), after `synced_forget` and `remote_forget`.
    h.exec_sql(&format!(
        "CREATE TRIGGER fail_push_move_dirty
         BEFORE UPDATE OF dirty ON local_nodes
         WHEN NEW.node_id = {} AND NEW.dirty = 1
         BEGIN
             SELECT RAISE(ABORT, 'injected push_move fault');
         END;",
        dest_node.node_id
    ));

    let err = h.engine.sync_once().await.unwrap_err();
    assert!(
        matches!(err, bd_sync::SyncError::Store(_)),
        "expected injected SQLite error, got {err}"
    );

    // Full rollback: Dest must remain linked in `synced` and present in `items`.
    assert!(
        h.engine.store.synced_by_node(dest_node.node_id).unwrap().is_some(),
        "synced_forget must have rolled back"
    );
    assert!(
        h.engine
            .store
            .remote_get(h.drive, &dest_sync.remote_id)
            .unwrap()
            .is_some(),
        "remote_forget must have rolled back"
    );

    // Clear the fault and verify full convergence.
    h.exec_sql("DROP TRIGGER fail_push_move_dirty;");
    h.sync().await;
    h.assert_same();
    assert_eq!(
        h.local_tree().get("Dest/move_me.txt").and_then(|v| v.as_deref()),
        Some(b"payload".as_slice())
    );
}

#[tokio::test]
async fn fault_injection_after_upload_rolls_back_all_three_tables() {
    let mut h = Harness::new_file_backed();
    h.sync().await;

    h.write_local("upload.txt", b"hello atomic upload");

    // Inject a SQLite error on the final statement inside `after_upload` -> `link_item`
    // (`local_set_dirty(node_id, false)`), after `remote_put`, `local_set_hash`, and `synced_put`.
    h.exec_sql(
        "CREATE TRIGGER fail_after_upload_clean
         BEFORE UPDATE OF dirty ON local_nodes
         WHEN NEW.name = 'upload.txt' AND NEW.dirty = 0
         BEGIN
             SELECT RAISE(ABORT, 'injected after_upload fault');
         END;",
    );

    let err = h.engine.sync_once().await.unwrap_err();
    assert!(
        matches!(err, bd_sync::SyncError::Store(_)),
        "expected injected SQLite error, got {err}"
    );

    let root_node = h.engine.store.local_root(h.drive).unwrap();
    let local_row = h
        .engine
        .store
        .local_child(h.drive, root_node, "upload.txt")
        .unwrap()
        .unwrap();

    // Full rollback: no `synced` row, no `items` row for upload.txt, and local node stays dirty.
    assert!(
        h.engine.store.synced_by_node(local_row.node_id).unwrap().is_none(),
        "synced_put must have rolled back"
    );
    let remote_root = h.engine.store.remote_root(h.drive).unwrap().unwrap();
    assert!(
        h.engine
            .store
            .remote_child(h.drive, &remote_root, "upload.txt")
            .unwrap()
            .is_none(),
        "remote_put must have rolled back"
    );
    let dirty_ids: Vec<i64> = h
        .engine
        .store
        .dirty_local(h.drive, 0, 100)
        .unwrap()
        .into_iter()
        .map(|n| n.node_id)
        .collect();
    assert!(
        dirty_ids.contains(&local_row.node_id),
        "upload.txt must remain dirty after rollback"
    );

    // Clear the fault and verify convergence.
    h.exec_sql("DROP TRIGGER fail_after_upload_clean;");
    h.sync().await;
    h.assert_same();
    assert_eq!(
        h.local_tree().get("upload.txt").and_then(|v| v.as_deref()),
        Some(b"hello atomic upload".as_slice())
    );
}

#[tokio::test]
async fn fault_injection_materialize_rolls_back_local_insert_and_link() {
    let mut h = Harness::new_file_backed();
    h.sync().await;

    let remote_dir = h.remote().put_folder(ROOT, "RemoteDir").unwrap();

    // Inject a SQLite error during `materialize` -> `link` -> `synced_put`,
    // after `local_insert` has already inserted the clean local_nodes row.
    h.exec_sql(
        "CREATE TRIGGER fail_materialize_synced_put
         BEFORE INSERT ON synced
         WHEN NEW.name = 'RemoteDir'
         BEGIN
             SELECT RAISE(ABORT, 'injected materialize fault');
         END;",
    );

    let err = h.engine.sync_once().await.unwrap_err();
    assert!(
        matches!(err, bd_sync::SyncError::Store(_)),
        "expected injected SQLite error, got {err}"
    );

    let root_node = h.engine.store.local_root(h.drive).unwrap();
    // Full rollback: `local_insert` rolled back (no unlinked clean folder left in local_nodes),
    // no `synced` row, and remote item remains dirty.
    assert!(
        h.engine
            .store
            .local_child(h.drive, root_node, "RemoteDir")
            .unwrap()
            .is_none(),
        "local_insert must have rolled back"
    );
    assert!(
        h.engine.store.synced_by_remote(h.drive, &remote_dir).unwrap().is_none(),
        "synced_put must have rolled back"
    );
    assert!(
        h.engine.store.remote_is_dirty(h.drive, &remote_dir).unwrap(),
        "remote item must remain dirty after rollback"
    );

    // Clear the fault and verify convergence.
    h.exec_sql("DROP TRIGGER fail_materialize_synced_put;");
    h.sync().await;
    h.assert_same();
    assert!(h.root.join("RemoteDir").is_dir());
}

#[tokio::test]
async fn pre_stranded_folder_recovers_automatically_on_next_sync() {
    let mut h = Harness::new_file_backed();
    h.write_local("Stranded/child.txt", b"must not be stranded");
    h.sync().await;
    h.assert_same();

    let root_node = h.engine.store.local_root(h.drive).unwrap();
    let folder = h
        .engine
        .store
        .local_child(h.drive, root_node, "Stranded")
        .unwrap()
        .unwrap();
    let child = h
        .engine
        .store
        .local_child(h.drive, folder.node_id, "child.txt")
        .unwrap()
        .unwrap();
    let folder_sync = h.engine.store.synced_by_node(folder.node_id).unwrap().unwrap();
    let child_sync = h.engine.store.synced_by_node(child.node_id).unwrap().unwrap();

    // Simulate a pre-existing crash from an older version:
    // Remote folder is gone, and SQLite has Stranded as present = 1, dirty = 0, with no `synced` row.
    h.remote().remove(&folder_sync.remote_id).unwrap();
    h.engine.store.synced_forget(h.drive, &folder_sync.remote_id).unwrap();
    h.engine.store.synced_forget(h.drive, &child_sync.remote_id).unwrap();
    h.engine.store.remote_forget(h.drive, &folder_sync.remote_id).unwrap();
    h.engine.store.remote_forget(h.drive, &child_sync.remote_id).unwrap();
    h.engine.store.local_set_dirty(folder.node_id, false).unwrap();
    h.engine.store.local_set_dirty(child.node_id, false).unwrap();

    // Confirm pre-stranded state before sync.
    assert!(h.engine.store.synced_by_node(folder.node_id).unwrap().is_none());
    assert!(h.engine.store.dirty_local(h.drive, 0, 100).unwrap().is_empty());

    // Next sync must detect the stranded folder and its child during scan_local -> local_finish_scan
    // and upload both to OneDrive.
    h.sync().await;
    h.assert_same();
    assert!(
        h.engine.store.synced_by_node(folder.node_id).unwrap().is_some(),
        "Stranded folder should be re-synced"
    );
    assert!(
        h.engine.store.synced_by_node(child.node_id).unwrap().is_some(),
        "Stranded child should be re-synced"
    );
    assert_eq!(
        h.engine
            .remote
            .snapshot()
            .get("Stranded/child.txt")
            .and_then(|v| v.as_deref()),
        Some(b"must not be stranded".as_slice())
    );
}

type UploadHook = Box<dyn FnOnce(&Path) + Send>;

/// Wrapper around `MemoryDrive` that can inject concurrent local edits during
/// upload (while stripping `quick_xor_hash` from the upload response) or
/// simulate `GraphError::LocalFileChanged`.
struct FaultyUploadDrive {
    inner: MemoryDrive,
    strip_upload_hash: bool,
    on_first_upload: Option<UploadHook>,
    fail_upload_changed: bool,
}

#[async_trait::async_trait]
impl bd_graph::DeltaSource for FaultyUploadDrive {
    async fn delta_page(&mut self, link: Option<&str>) -> bd_graph::Result<bd_model::DeltaPage> {
        self.inner.delta_page(link).await
    }
}

#[async_trait::async_trait]
impl bd_graph::RemoteDrive for FaultyUploadDrive {
    async fn download(
        &mut self,
        id: &str,
        dest: &Path,
        expected: &bd_graph::DownloadExpectation,
    ) -> bd_graph::Result<bd_graph::DownloadReceipt> {
        self.inner.download(id, dest, expected).await
    }

    async fn upload_new(&mut self, parent_id: &str, name: &str, src: &Path) -> bd_graph::Result<bd_model::RemoteItem> {
        if self.fail_upload_changed {
            return Err(bd_graph::GraphError::LocalFileChanged);
        }
        let mut item = self.inner.upload_new(parent_id, name, src).await?;
        if let Some(hook) = self.on_first_upload.take() {
            hook(src);
        }
        if self.strip_upload_hash {
            item.quick_xor_hash = None;
        }
        Ok(item)
    }

    async fn upload_replace(&mut self, id: &str, if_match: &str, src: &Path) -> bd_graph::Result<bd_model::RemoteItem> {
        if self.fail_upload_changed {
            return Err(bd_graph::GraphError::LocalFileChanged);
        }
        let mut item = self.inner.upload_replace(id, if_match, src).await?;
        if let Some(hook) = self.on_first_upload.take() {
            hook(src);
        }
        if self.strip_upload_hash {
            item.quick_xor_hash = None;
        }
        Ok(item)
    }

    async fn create_folder(&mut self, parent_id: &str, name: &str) -> bd_graph::Result<bd_model::RemoteItem> {
        self.inner.create_folder(parent_id, name).await
    }

    async fn move_item(
        &mut self,
        id: &str,
        new_parent_id: &str,
        new_name: &str,
        if_match: Option<&str>,
    ) -> bd_graph::Result<bd_model::RemoteItem> {
        self.inner.move_item(id, new_parent_id, new_name, if_match).await
    }

    async fn delete(&mut self, id: &str, if_match: Option<&str>) -> bd_graph::Result<()> {
        self.inner.delete(id, if_match).await
    }

    async fn has_children(&mut self, id: &str) -> bd_graph::Result<bool> {
        self.inner.has_children(id).await
    }

    async fn get_item(&mut self, id: &str) -> bd_graph::Result<bd_model::RemoteItem> {
        self.inner.get_item(id).await
    }
}

#[tokio::test]
async fn concurrent_edit_during_upload_without_response_hash_preserves_v2_and_uploads_next_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("OneDrive");
    let trash = tmp.path().join("trash");
    std::fs::create_dir_all(&root).unwrap();

    let file_path = root.join("doc.txt");
    std::fs::write(&file_path, b"version 1").unwrap();
    let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_010);
    std::fs::File::options()
        .write(true)
        .open(&file_path)
        .unwrap()
        .set_modified(t1)
        .unwrap();

    let remote = FaultyUploadDrive {
        inner: MemoryDrive::new(),
        strip_upload_hash: true,
        on_first_upload: Some(Box::new(|src: &Path| {
            // Simulate user saving version 2 right as version 1 finishes uploading.
            std::fs::write(src, b"version 2 newer edit").unwrap();
            let t2 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_020);
            std::fs::File::options()
                .write(true)
                .open(src)
                .unwrap()
                .set_modified(t2)
                .unwrap();
        })),
        fail_upload_changed: false,
    };

    let store = Store::open_in_memory().unwrap();
    let acc = store
        .upsert_account(AccountKind::Personal, None, "test@example.invalid")
        .unwrap();
    let drive = store.upsert_drive(acc, "drive").unwrap();
    let mut engine = Engine::new(store, remote, drive, &root, &trash, "PC");

    // Pass 1: uploads v1, detects disk changed to v2, keeps local node dirty.
    let r1 = engine.sync_once().await.unwrap();
    assert_eq!(r1.uploaded, 1);
    assert_eq!(r1.deferred, 1);
    assert_eq!(std::fs::read(&file_path).unwrap(), b"version 2 newer edit");
    assert_eq!(
        engine.remote.inner.snapshot().get("doc.txt").and_then(|v| v.as_deref()),
        Some(&b"version 1"[..])
    );

    // Pass 2: delta brings v1 from server; engine must NOT overwrite v2 on disk,
    // and must upload v2 cleanly.
    let r2 = engine.sync_once().await.unwrap();
    assert_eq!(r2.downloaded, 0, "v2 on disk must never be overwritten by v1");
    assert_eq!(r2.uploaded, 1);
    assert_eq!(r2.deferred, 0);
    assert_eq!(std::fs::read(&file_path).unwrap(), b"version 2 newer edit");
    assert_eq!(
        engine.remote.inner.snapshot().get("doc.txt").and_then(|v| v.as_deref()),
        Some(&b"version 2 newer edit"[..])
    );
}

#[tokio::test]
async fn local_file_changed_during_upload_defers_and_uploads_next_pass() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("OneDrive");
    let trash = tmp.path().join("trash");
    std::fs::create_dir_all(&root).unwrap();

    let file_path = root.join("draft.txt");
    std::fs::write(&file_path, b"settled content").unwrap();

    let remote = FaultyUploadDrive {
        inner: MemoryDrive::new(),
        strip_upload_hash: false,
        on_first_upload: None,
        fail_upload_changed: true,
    };

    let store = Store::open_in_memory().unwrap();
    let acc = store
        .upsert_account(AccountKind::Personal, None, "test@example.invalid")
        .unwrap();
    let drive = store.upsert_drive(acc, "drive").unwrap();
    let mut engine = Engine::new(store, remote, drive, &root, &trash, "PC");

    // First pass sees LocalFileChanged -> defers without error or marking synced.
    let r1 = engine.sync_once().await.unwrap();
    assert_eq!(r1.uploaded, 0);
    assert_eq!(r1.deferred, 1);
    assert!(!engine.remote.inner.snapshot().contains_key("draft.txt"));

    // Once the local file settles, the second pass uploads cleanly.
    engine.remote.fail_upload_changed = false;
    let r2 = engine.sync_once().await.unwrap();
    assert_eq!(r2.uploaded, 1);
    assert_eq!(r2.deferred, 0);
    assert_eq!(
        engine
            .remote
            .inner
            .snapshot()
            .get("draft.txt")
            .and_then(|v| v.as_deref()),
        Some(&b"settled content"[..])
    );
}

enum DownloadFault {
    None,
    IntegrityMismatch,
    PreconditionFailed,
}

struct FaultyDrive {
    inner: MemoryDrive,
    fault: DownloadFault,
    strip_delta_hashes: bool,
    last_expectation: Option<bd_graph::DownloadExpectation>,
}

impl FaultyDrive {
    fn new() -> Self {
        Self {
            inner: MemoryDrive::new().page_size(7),
            fault: DownloadFault::None,
            strip_delta_hashes: false,
            last_expectation: None,
        }
    }
}

#[async_trait::async_trait]
impl bd_graph::DeltaSource for FaultyDrive {
    async fn delta_page(&mut self, link: Option<&str>) -> bd_graph::Result<bd_model::DeltaPage> {
        let mut page = self.inner.delta_page(link).await?;
        if self.strip_delta_hashes {
            for change in &mut page.changes {
                if let bd_model::RemoteChange::Upsert(item) = change {
                    item.quick_xor_hash = None;
                }
            }
        }
        Ok(page)
    }
}

#[async_trait::async_trait]
impl bd_graph::RemoteDrive for FaultyDrive {
    async fn download(
        &mut self,
        id: &str,
        dest: &Path,
        expected: &bd_graph::DownloadExpectation,
    ) -> bd_graph::Result<bd_graph::DownloadReceipt> {
        self.last_expectation = Some(expected.clone());
        match self.fault {
            DownloadFault::None => self.inner.download(id, dest, expected).await,
            DownloadFault::IntegrityMismatch => Err(bd_graph::GraphError::IntegrityMismatch(
                "simulated corrupted stream".into(),
            )),
            DownloadFault::PreconditionFailed => Err(bd_graph::GraphError::PreconditionFailed),
        }
    }

    async fn upload_new(&mut self, parent_id: &str, name: &str, src: &Path) -> bd_graph::Result<bd_model::RemoteItem> {
        self.inner.upload_new(parent_id, name, src).await
    }

    async fn upload_replace(&mut self, id: &str, if_match: &str, src: &Path) -> bd_graph::Result<bd_model::RemoteItem> {
        self.inner.upload_replace(id, if_match, src).await
    }

    async fn create_folder(&mut self, parent_id: &str, name: &str) -> bd_graph::Result<bd_model::RemoteItem> {
        self.inner.create_folder(parent_id, name).await
    }

    async fn move_item(
        &mut self,
        id: &str,
        new_parent_id: &str,
        new_name: &str,
        if_match: Option<&str>,
    ) -> bd_graph::Result<bd_model::RemoteItem> {
        self.inner.move_item(id, new_parent_id, new_name, if_match).await
    }

    async fn delete(&mut self, id: &str, if_match: Option<&str>) -> bd_graph::Result<()> {
        self.inner.delete(id, if_match).await
    }

    async fn has_children(&mut self, id: &str) -> bd_graph::Result<bool> {
        self.inner.has_children(id).await
    }

    async fn get_item(&mut self, id: &str) -> bd_graph::Result<bd_model::RemoteItem> {
        self.inner.get_item(id).await
    }
}

fn faulty_engine() -> (tempfile::TempDir, PathBuf, i64, Engine<FaultyDrive>) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("OneDrive");
    let trash = tmp.path().join("trash");
    std::fs::create_dir_all(&root).unwrap();
    let store = Store::open_in_memory().unwrap();
    let acc = store
        .upsert_account(AccountKind::Personal, None, "test@example.invalid")
        .unwrap();
    let drive = store.upsert_drive(acc, "drive").unwrap();
    let engine = Engine::new(store, FaultyDrive::new(), drive, &root, &trash, "PC");
    (tmp, root, drive, engine)
}

#[tokio::test]
async fn corrupted_download_never_commits_file_or_stamps_remote_hash() {
    let (_tmp, root, drive, mut engine) = faulty_engine();
    let id = engine
        .remote
        .inner
        .put_file(ROOT, "report.txt", b"v1 authentic")
        .unwrap();

    // 1. Materialize path: corrupted download fails without creating dest or synced row.
    engine.remote.fault = DownloadFault::IntegrityMismatch;
    let err = engine.sync_once().await.unwrap_err();
    assert!(
        matches!(
            err,
            bd_sync::SyncError::Graph(bd_graph::GraphError::IntegrityMismatch(_))
        ),
        "unexpected error: {err}"
    );
    assert!(
        !root.join("report.txt").exists(),
        "corrupted file must not be placed on disk"
    );
    assert!(
        engine.store.synced_by_remote(drive, &id).unwrap().is_none(),
        "corrupted download must not create a synced record"
    );
    let exp = engine.remote.last_expectation.clone().unwrap();
    assert_eq!(exp.size, Some(b"v1 authentic".len() as u64));
    assert_eq!(
        exp.quick_xor_hash.as_deref(),
        Some(bd_hash::hash_bytes(b"v1 authentic").as_str())
    );
    assert!(exp.if_match.is_some());

    // Recover and sync v1 cleanly.
    engine.remote.fault = DownloadFault::None;
    let rep = engine.sync_once().await.unwrap();
    assert_eq!(rep.downloaded, 1);
    assert_eq!(std::fs::read(root.join("report.txt")).unwrap(), b"v1 authentic");

    // 2. resolve_both_present path: remote updates to v2, download fails with IntegrityMismatch.
    engine.remote.inner.write(&id, b"v2 updated content").unwrap();
    engine.remote.fault = DownloadFault::IntegrityMismatch;
    let err = engine.sync_once().await.unwrap_err();
    assert!(
        matches!(
            err,
            bd_sync::SyncError::Graph(bd_graph::GraphError::IntegrityMismatch(_))
        ),
        "unexpected error: {err}"
    );
    assert_eq!(
        std::fs::read(root.join("report.txt")).unwrap(),
        b"v1 authentic",
        "existing local file must remain intact on integrity failure"
    );
    let synced = engine.store.synced_by_remote(drive, &id).unwrap().unwrap();
    assert_eq!(
        synced.hash.as_deref(),
        Some(bd_hash::hash_bytes(b"v1 authentic").as_str()),
        "synced hash must not advance to v2 on failed download"
    );
}

#[tokio::test]
async fn precondition_failed_during_download_defers_cleanly() {
    let (_tmp, root, _drive, mut engine) = faulty_engine();
    let id = engine.remote.inner.put_file(ROOT, "doc.txt", b"v1").unwrap();

    // 1. Materialize path: 412 Precondition Failed defers cleanly instead of erroring.
    engine.remote.fault = DownloadFault::PreconditionFailed;
    let rep = engine.sync_once().await.unwrap();
    assert_eq!(rep.downloaded, 0);
    assert!(rep.deferred > 0);
    assert!(!root.join("doc.txt").exists());

    // Once the server version stabilizes, sync downloads it cleanly.
    engine.remote.fault = DownloadFault::None;
    let rep = engine.sync_once().await.unwrap();
    assert_eq!(rep.downloaded, 1);
    assert_eq!(std::fs::read(root.join("doc.txt")).unwrap(), b"v1");

    // 2. resolve_both_present path: remote updates to v2, 412 defers cleanly and preserves v1.
    engine.remote.inner.write(&id, b"v2").unwrap();
    engine.remote.fault = DownloadFault::PreconditionFailed;
    let rep = engine.sync_once().await.unwrap();
    assert_eq!(rep.downloaded, 0);
    assert!(rep.deferred > 0);
    assert_eq!(std::fs::read(root.join("doc.txt")).unwrap(), b"v1");

    engine.remote.fault = DownloadFault::None;
    let rep = engine.sync_once().await.unwrap();
    assert_eq!(rep.downloaded, 1);
    assert_eq!(std::fs::read(root.join("doc.txt")).unwrap(), b"v2");
}

#[tokio::test]
async fn download_without_remote_hash_persists_computed_receipt_hash() {
    let (_tmp, root, drive, mut engine) = faulty_engine();
    engine.remote.strip_delta_hashes = true;
    let payload = b"omitted remote hash payload";
    let id = engine.remote.inner.put_file(ROOT, "nohash.bin", payload).unwrap();

    let rep = engine.sync_once().await.unwrap();
    assert_eq!(rep.downloaded, 1);
    assert_eq!(std::fs::read(root.join("nohash.bin")).unwrap(), payload);

    let synced = engine.store.synced_by_remote(drive, &id).unwrap().unwrap();
    let expected_hash = bd_hash::hash_bytes(payload);
    assert_eq!(synced.hash.as_deref(), Some(expected_hash.as_str()));

    let local = engine.store.local_get(synced.node_id).unwrap().unwrap();
    assert_eq!(local.hash.as_deref(), Some(expected_hash.as_str()));

    // Subsequent sync should be a no-op.
    let rep2 = engine.sync_once().await.unwrap();
    assert_eq!(rep2.downloaded, 0);
    assert_eq!(rep2.uploaded, 0);
}
