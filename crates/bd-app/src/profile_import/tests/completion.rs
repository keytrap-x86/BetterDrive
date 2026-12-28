//! Native temporary trees, mock OneDrive responses and simulated Cloud Files
//! marks. The two sources of confirmation are deliberately independent.
use std::cell::Cell;
use std::collections::HashMap;

use bd_ffi::known_folders::online::Remote;
use bd_model::RemoteItem;

use super::*;

struct Server {
    root: RemoteItem,
    children: Vec<RemoteItem>,
    bytes: HashMap<String, Vec<u8>>,
    offline: bool,
    vanish_at_end: bool,
    new_revision_at_end: bool,
    before_confirmation: Option<Box<dyn Fn()>>,
    checks: Cell<usize>,
    reads: Cell<usize>,
}

pub(super) fn item(path: &Path, parent: &str, id: String) -> RemoteItem {
    let directory = path.is_dir();
    RemoteItem {
        id,
        parent_id: Some(parent.into()),
        name: path.file_name().unwrap().to_str().unwrap().into(),
        is_folder: directory,
        size: if directory {
            0
        } else {
            fs::metadata(path).unwrap().len()
        },
        etag: Some("etag".into()),
        ctag: None,
        quick_xor_hash: (!directory).then(|| bd_hash::hash_file(path).unwrap()),
        modified: None,
        package: false,
        shared: false,
        checked_out_by: None,
        remote_item_id: None,
        remote_drive_id: None,
    }
}

impl Server {
    fn new(f: &Fixture, record: &Record) -> Self {
        let root = item(&record.target, "drive-root", record.remote_id.clone());
        let mut children = Vec::new();
        let mut bytes = HashMap::new();
        let mut marks = f.marks.lock().unwrap();
        marks.insert(record.target.clone(), (root.id.clone(), "etag".into()));
        let mut dirs = vec![(record.target.clone(), root.id.clone())];
        while let Some((dir, parent)) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if bd_model::names::is_ignored(path.file_name().unwrap().to_str().unwrap()) {
                    continue;
                }
                let child = item(&path, &parent, format!("cloud-{}", children.len()));
                if child.is_folder {
                    dirs.push((path.clone(), child.id.clone()));
                } else {
                    bytes.insert(child.id.clone(), fs::read(&path).unwrap());
                }
                marks.insert(
                    path,
                    (
                        child.id.clone(),
                        child.quick_xor_hash.clone().unwrap_or_else(|| "etag".into()),
                    ),
                );
                children.push(child);
            }
        }
        Self {
            root,
            children,
            bytes,
            offline: false,
            vanish_at_end: false,
            new_revision_at_end: false,
            before_confirmation: None,
            checks: Cell::new(0),
            reads: Cell::new(0),
        }
    }
}

impl Remote for Server {
    fn reserved(&self, _: &Record) -> Result<RemoteItem, String> {
        self.checks.set(self.checks.get() + 1);
        if self.offline || self.vanish_at_end && self.checks.get().is_multiple_of(2) {
            return Err("offline".into());
        }
        let mut item = self.root.clone();
        if self.new_revision_at_end && self.checks.get().is_multiple_of(2) {
            item.ctag = Some("modified-by-another-device".into());
        }
        if self.checks.get() == 2 {
            if let Some(action) = &self.before_confirmation {
                action();
            }
        }
        Ok(item)
    }
    fn children(&self, folder: &str, _: &AtomicBool) -> Result<Vec<RemoteItem>, String> {
        Ok(self
            .children
            .iter()
            .filter(|i| i.parent_id.as_deref() == Some(folder))
            .cloned()
            .collect())
    }
    fn read_digest(&self, item: &RemoteItem, _: &AtomicBool) -> Result<String, String> {
        use sha2::{Digest, Sha256};
        self.reads.set(self.reads.get() + 1);
        let bytes = self.bytes.get(&item.id).ok_or("missing")?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
}

impl Fixture {
    fn move_documents(&self) -> Record {
        let import = self.preview(&[Folder::Documents]).unwrap();
        let outcome = self.import(&import).remove(0);
        outcome.result.unwrap();
        self.records().remove(0)
    }
}

fn pair() -> (Fixture, Record, Server) {
    let f = Fixture::new();
    fs::write(f.home.join("Documents/a.txt"), "alpha").unwrap();
    fs::write(f.home.join("Documents/b.txt"), "bravo").unwrap();
    let record = f.move_documents();
    let server = Server::new(&f, &record);
    (f, record, server)
}

fn intact(record: &Record) {
    for base in [&record.original, &record.target] {
        assert_eq!(fs::read(base.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(base.join("b.txt")).unwrap(), b"bravo");
    }
}

#[test]
fn moves_only_after_all_files_and_empty_folders_are_confirmed_then_restore_recreates_the_source() {
    let f = Fixture::new();
    let original = f.home.join("Documents");
    fs::create_dir_all(original.join("articles/été/vide")).unwrap();
    fs::write(original.join("articles/été/a.txt"), vec![67u8; 800_000]).unwrap();
    fs::write(original.join("blank"), []).unwrap();
    let record = f.move_documents();
    assert!(matches!(record.movement, MoveState::Pending(_)));
    let inventory = record.movement.inventory_path(&f.data).unwrap();
    assert!(inventory.is_file());
    let mut server = Server::new(&f, &record);
    let empty = server
        .children
        .remove(server.children.iter().position(|v| v.name == "vide").unwrap());
    assert!(f.job().finish_move(&record, &server).is_err());
    assert!(original.join("blank").is_file());
    assert!(original.join("articles/été/a.txt").is_file());
    server.children.push(empty);
    let finished = f.job().finish_move(&record, &server).unwrap();
    assert_eq!(finished.movement, MoveState::Complete { leftovers: false });
    assert!(!original.exists());
    assert!(!inventory.exists());
    assert_eq!(f.live_path(Folder::Documents), record.target);
    assert!(record.target.join("articles/été/vide").is_dir());
    assert_eq!(
        fs::read(record.target.join("articles/été/a.txt")).unwrap(),
        vec![67u8; 800_000]
    );
    assert!(disconnect_guard(&f.data).is_err());
    assert!(f.job().run(Request::UseOriginal(finished.clone())).is_err());
    fs::write(record.target.join("blank"), "edited").unwrap();
    assert!(matches!(
        f.job().run(Request::Restore(finished)),
        Ok(Response::Restored(None))
    ));
    assert_eq!(f.live_path(Folder::Documents), original);
    assert_eq!(fs::read(original.join("blank")).unwrap(), b"edited");
    assert!(f.records().is_empty());
}

#[test]
fn a_clean_provider_is_not_enough_if_confirmation_is_offline_missing_different_or_stale() {
    let (f, record, mut server) = pair();
    let pending = |server: &Server| {
        assert!(f.job().finish_move(&record, server).is_err());
        assert_eq!(f.records(), vec![record.clone()]);
        intact(&record);
    };
    server.offline = true;
    pending(&server);
    server.offline = false;
    server.checks.set(0);
    server.vanish_at_end = true;
    pending(&server);
    server.vanish_at_end = false;
    server.new_revision_at_end = true;
    pending(&server);
    server.new_revision_at_end = false;
    let original = server.root.clone();
    server.root.id = "replacement".into();
    pending(&server);
    server.root = original;
    let child = server.children.pop().unwrap();
    pending(&server);
    for change in 0..8 {
        let mut bad = child.clone();
        match change {
            0 => bad.name = "renamed".into(),
            1 => bad.parent_id = Some("elsewhere".into()),
            2 => bad.size += 1,
            3 => bad.quick_xor_hash = Some(bd_hash::hash_bytes(b"other")),
            4 => bad.shared = true,
            5 => bad.remote_drive_id = Some("other".into()),
            6 => bad.id = "new-id".into(),
            _ => bad.is_folder = true,
        }
        server.children.push(bad);
        pending(&server);
        server.children.pop();
    }
    server.children.push(child);
    assert!(f.job().finish_move(&record, &server).is_ok());
    assert!(!record.original.exists());
}

#[test]
fn provider_must_confirm_every_item_before_any_request_or_removal() {
    let (f, record, server) = pair();
    let last = record.target.join("b.txt");
    let mark = f.marks.lock().unwrap().remove(&last).unwrap();
    assert!(f.job().finish_move(&record, &server).is_err());
    assert_eq!(server.checks.get(), 0);
    intact(&record);
    f.marks
        .lock()
        .unwrap()
        .insert(last.clone(), (mark.0.clone(), "stale-version".into()));
    assert!(f.job().finish_move(&record, &server).is_err());
    intact(&record);
    f.marks.lock().unwrap().insert(last, mark);
    f.job().finish_move(&record, &server).unwrap();
    assert!(!record.original.exists());
}

#[test]
fn a_missing_remote_hash_requires_a_matching_version_and_actual_bytes() {
    let (f, record, mut server) = pair();
    let child = &mut server.children[0];
    child.quick_xor_hash = None;
    let id = child.id.clone();
    let path = record.target.join(&child.name);
    f.marks.lock().unwrap().get_mut(&path).unwrap().1 = "etag".into();
    let bytes = server.bytes.insert(id.clone(), b"other".to_vec()).unwrap();
    assert!(f.job().finish_move(&record, &server).is_err());
    intact(&record);
    assert_eq!(server.reads.get(), 1);
    server.bytes.insert(id, bytes);
    f.job().finish_move(&record, &server).unwrap();
    assert!(!record.original.exists());
    assert_eq!(server.reads.get(), 2);
}

#[test]
fn after_a_crash_do_not_remove_a_replacement_at_an_already_processed_path() {
    let (f, record, server) = pair();
    let first = record.original.join("a.txt");
    let last = record.original.join("b.txt");
    *f.interrupt_after.lock().unwrap() = Some(first.clone());
    assert!(f.job().finish_move(&record, &server).is_err());
    let partial = f.records().remove(0);
    assert!(matches!(partial.movement, MoveState::Removing(_)));
    assert!(!first.exists());
    assert!(last.exists());
    assert!(f.job().run(Request::UseOriginal(partial.clone())).is_err());
    assert!(f.job().run(Request::UseOriginal(record.clone())).is_err());
    fs::write(&first, b"alpha").unwrap();
    *f.interrupt_after.lock().unwrap() = None;
    let done = f.job().finish_move(&partial, &server).unwrap();
    assert_eq!(done.movement, MoveState::Complete { leftovers: true });
    assert_eq!(fs::read(&first).unwrap(), b"alpha");
    assert!(!last.exists());
    assert!(f.job().finish_move(&partial, &server).is_err());
    assert!(first.exists());
}

#[test]
fn unrelated_new_local_only_and_modified_originals_survive_even_at_the_same_length() {
    let f = Fixture::new();
    let source = f.home.join("Documents");
    fs::write(source.join("untouched"), "move me").unwrap();
    fs::write(source.join("edited"), "first").unwrap();
    fs::write(source.join("desktop.ini"), "hidden").unwrap();
    fs::write(source.join("work.tmp"), "local").unwrap();
    fs::create_dir(source.join("sub")).unwrap();
    fs::write(source.join("sub/keep"), "same").unwrap();
    let record = f.move_documents();
    let server = Server::new(&f, &record);
    let modified = fs::metadata(source.join("edited")).unwrap().modified().unwrap();
    fs::write(source.join("edited"), "later").unwrap();
    fs::File::options()
        .write(true)
        .open(source.join("edited"))
        .unwrap()
        .set_modified(modified)
        .unwrap();
    fs::write(source.join("extra"), "new").unwrap();
    fs::rename(source.join("sub"), source.join("new dir")).unwrap();
    fs::create_dir(source.join("sub")).unwrap();
    fs::write(source.join("sub/keep"), "same").unwrap();
    assert_eq!(
        f.job().finish_move(&record, &server).unwrap().movement,
        MoveState::Complete { leftovers: true }
    );
    assert!(!source.join("untouched").exists());
    for (name, data) in [
        ("edited", "later"),
        ("desktop.ini", "hidden"),
        ("work.tmp", "local"),
        ("extra", "new"),
        ("new dir/keep", "same"),
        ("sub/keep", "same"),
    ] {
        assert_eq!(fs::read_to_string(source.join(name)).unwrap(), data);
    }
    assert_eq!(fs::read(record.target.join("edited")).unwrap(), b"first");
    assert_eq!(fs::read(record.target.join("untouched")).unwrap(), b"move me");
}

#[test]
fn cancel_pause_changed_location_lost_account_and_malformed_inventory_leave_all_originals() {
    let (f, record, server) = pair();
    let blocked = || {
        assert!(f.job().finish_move(&record, &server).is_err());
        assert_eq!(f.records(), vec![record.clone()]);
        intact(&record);
    };
    f.cancel.store(true, Ordering::Relaxed);
    blocked();
    f.cancel.store(false, Ordering::Relaxed);
    Prefs {
        paused: true,
        ..Prefs::default()
    }
    .save(&f.data)
    .unwrap();
    blocked();
    Prefs {
        exclude_paths: vec!["Documents/a.txt".into()],
        ..Prefs::default()
    }
    .save(&f.data)
    .unwrap();
    blocked();
    Prefs::default().save(&f.data).unwrap();
    f.change_path(record.folder, record.original.clone());
    blocked();
    f.change_path(record.folder, record.target.clone());
    f.env.lock().unwrap().drive_id = "another".into();
    blocked();
    f.env.lock().unwrap().drive_id = record.drive_id.clone();
    let path = record.movement.inventory_path(&f.data).unwrap();
    let saved = fs::read(&path).unwrap();
    fs::write(&path, br#"{"rel":"../outside"}"#).unwrap();
    blocked();
    fs::remove_file(&path).unwrap();
    blocked();
    fs::write(path, saved).unwrap();
    f.job().finish_move(&record, &server).unwrap();
}

#[test]
fn late_mismatch_in_the_last_apparently_clean_target_blocks_the_entire_move() {
    let (f, record, server) = pair();
    fs::write(record.target.join("b.txt"), "wrong").unwrap();
    assert!(f.job().finish_move(&record, &server).is_err());
    assert_eq!(f.records(), vec![record.clone()]);
    assert_eq!(fs::read(record.original.join("a.txt")).unwrap(), b"alpha");
    assert_eq!(fs::read(record.original.join("b.txt")).unwrap(), b"bravo");
    fs::write(record.target.join("b.txt"), "bravo").unwrap();
    f.job().finish_move(&record, &server).unwrap();
    assert!(!record.original.exists());
}

#[test]
fn interrupted_before_the_shell_switch_requires_explicit_resume_before_cleanup() {
    let f = Fixture::new();
    fs::write(f.home.join("Documents/item"), "data").unwrap();
    f.fail_switch.store(true, Ordering::Relaxed);
    let plan = f.preview(&[Folder::Documents]).unwrap();
    assert!(f.import(&plan)[0].result.is_err());
    let record = f.records().remove(0);
    let server = Server::new(&f, &record);
    assert!(f.job().finish_move(&record, &server).is_err());
    assert!(f.job().check_moves().unwrap().is_empty());
    assert!(record.original.join("item").is_file());
    f.fail_switch.store(false, Ordering::Relaxed);
    f.replies.lock().unwrap()["child"] = json!({"folder":true,"parent":"root","id":record.remote_id,
        "name":"Documents","canAdd":true,"shared":false,"locked":false});
    f.job().run(Request::Resume(record.clone())).unwrap();
    f.job().finish_move(&record, &server).unwrap();
    assert!(!record.original.exists());
    assert!(record.target.join("item").is_file());
}

#[test]
fn pause_or_recovery_during_the_final_graph_request_revokes_the_removal() {
    for pause in [true, false] {
        let (f, record, mut server) = pair();
        let f = std::rc::Rc::new(f);
        let other = f.clone();
        let current = record.clone();
        server.before_confirmation = Some(Box::new(move || {
            if pause {
                Prefs {
                    paused: true,
                    ..Prefs::default()
                }
                .save(&other.data)
                .unwrap();
            } else {
                // The shared journal must be available even as Graph is queried.
                other.job().run(Request::UseOriginal(current.clone())).unwrap();
            }
        }));
        assert!(f.job().finish_move(&record, &server).is_err());
        assert_eq!(server.checks.get(), 2);
        intact(&record);
        if pause {
            assert_eq!(f.records(), vec![record.clone()]);
            Prefs::default().save(&f.data).unwrap();
            f.job().finish_move(&record, &server).unwrap();
            assert!(!record.original.exists());
        } else {
            assert!(f.records().is_empty());
            assert_eq!(f.live_path(Folder::Documents), record.original);
        }
    }
}

#[test]
fn a_restore_or_explicit_original_recovery_revokes_the_pending_cleanup() {
    for restore in [true, false] {
        let (f, record, server) = pair();
        let inventory = record.movement.inventory_path(&f.data).unwrap();
        let request = if restore {
            Request::Restore(record.clone())
        } else {
            Request::UseOriginal(record.clone())
        };
        f.job().run(request).unwrap();
        assert!(!inventory.exists());
        assert!(f.job().finish_move(&record, &server).is_err());
        assert_eq!(f.live_path(Folder::Documents), record.original);
        intact(&record);
    }
}

#[test]
fn old_imports_keep_their_backup_until_separately_approved_and_both_trees_are_verified() {
    let (f, record, server) = pair();
    let mut legacy = serde_json::to_value(&record).unwrap();
    legacy.as_object_mut().unwrap().remove("movement");
    fs::remove_file(record.movement.inventory_path(&f.data).unwrap()).unwrap();
    fs::write(f.data.join("profile-folders.json"), json!([legacy]).to_string()).unwrap();
    let record = f.records().remove(0);
    assert_eq!(record.movement, MoveState::Keep);
    assert!(f.job().check_moves().unwrap().is_empty());
    assert!(f.job().finish_move(&record, &server).is_err());
    intact(&record);
    f.replies.lock().unwrap()["child"] = json!({"folder":true,"parent":"root","id":record.remote_id,
        "name":"Documents","canAdd":true,"shared":false,"locked":false});
    let approve = || f.job().run(Request::FinishBackup(record.clone()));
    fs::write(record.original.join("b.txt"), "other").unwrap();
    assert!(approve().is_err());
    assert_eq!(f.records()[0].movement, MoveState::Keep);
    assert_eq!(fs::read(record.original.join("b.txt")).unwrap(), b"other");
    fs::write(record.original.join("b.txt"), "bravo").unwrap();
    approve().unwrap();
    let pending = f.records().remove(0);
    intact(&pending);
    assert!(pending.movement.pending());
    assert!(approve().is_err());
    f.job().finish_move(&pending, &server).unwrap();
    assert!(!pending.original.exists());
}

#[cfg(unix)]
#[test]
fn a_late_directory_link_cannot_remove_anything_outside_the_selected_folder() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    let sub = f.home.join("Documents/sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("private"), "value").unwrap();
    let record = f.move_documents();
    let server = Server::new(&f, &record);
    let outside = f.home.join("outside");
    fs::rename(&sub, &outside).unwrap();
    symlink(&outside, &sub).unwrap();
    let result = f.job().finish_move(&record, &server).unwrap();
    assert_eq!(result.movement, MoveState::Complete { leftovers: true });
    assert_eq!(fs::read(outside.join("private")).unwrap(), b"value");
    assert!(sub.is_symlink());
}

#[cfg(windows)]
#[test]
fn read_only_downloads_move_only_with_matching_zone_metadata() {
    let f = Fixture::new();
    let docs = f.home.join("Documents");
    let zone = b"[ZoneTransfer]\r\nZoneId=3\r\n";
    for name in ["download", "mismatch"] {
        let path = docs.join(name);
        fs::write(&path, name).unwrap();
        fs::write(docs.join(format!("{name}:Zone.Identifier")), zone).unwrap();
    }
    let download = docs.join("download");
    let mut permissions = download.metadata().unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&download, permissions).unwrap();
    let record = f.move_documents();
    let server = Server::new(&f, &record);
    fs::write(record.target.join("mismatch:Zone.Identifier"), b"different").unwrap();
    let result = f.job().finish_move(&record, &server).unwrap();
    assert_eq!(result.movement, MoveState::Complete { leftovers: true });
    assert!(!download.exists());
    assert_eq!(fs::read(record.target.join("download:Zone.Identifier")).unwrap(), zone);
    assert_eq!(fs::read(docs.join("mismatch")).unwrap(), b"mismatch");
    assert_eq!(fs::read(docs.join("mismatch:Zone.Identifier")).unwrap(), zone);
}

#[cfg(windows)]
#[test]
fn a_locked_original_is_retried_and_custom_streams_are_never_discarded() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let (f, record, server) = pair();
    let stream = record.original.join("b.txt:private");
    fs::write(&stream, "payload").unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(record.original.join("a.txt"))
        .unwrap();
    assert!(f.job().finish_move(&record, &server).is_err());
    drop(held);
    let current = f.records().remove(0);
    let result = f.job().finish_move(&current, &server).unwrap();
    assert_eq!(result.movement, MoveState::Complete { leftovers: true });
    assert!(!record.original.join("a.txt").exists());
    assert_eq!(fs::read(stream).unwrap(), b"payload");
}

#[test]
fn persisted_move_retries_with_a_fresh_bridge_and_requires_both_live_graph_pages() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::time::Duration;

    let (f, record, server) = pair();
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = socket.local_addr().unwrap();
    let base = format!("http://{addr}");
    let missing = Arc::new(AtomicBool::new(true));
    let incomplete = missing.clone();
    let checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reads = checks.clone();
    let docs = record.remote_id.clone();
    let mut items = server.children;
    items.sort_by(|a, b| a.name.cmp(&b.name));
    let first = items.remove(0);
    let last = items.remove(0);
    let last_id = last.id.replace('-', "%2D");
    f.marks.lock().unwrap().get_mut(&record.target.join("b.txt")).unwrap().1 = "etag".into();
    let handle = std::thread::spawn(move || {
        for sock in socket.incoming() {
            let mut s = sock.unwrap();
            s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(&s);
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let path = line.split_whitespace().nth(1).unwrap();
            assert!(line.starts_with("GET "));
            let mut headers = String::new();
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap() == 0 || header == "\r\n" {
                    break;
                }
                headers.push_str(&header.to_ascii_lowercase());
            }
            assert!(headers.contains("authorization: bearer fixture"));
            let second = json!({"id":last.id,"name":last.name,"size":last.size,"file":{},"eTag":"etag","parentReference":{"id":docs}});
            let (code, extra, body) = if path.starts_with("/me/drive?") {
                ("200 OK", "", json!({"id":"drive","driveType":"personal"}).to_string())
            } else if path.starts_with("/me/drive/root?") {
                (
                    "200 OK",
                    "",
                    json!({"id":"drive-root","name":"root","folder":{},"root":{}}).to_string(),
                )
            } else if path.contains("/children?") {
                ("200 OK","",json!({"value":[{"id":first.id,"name":first.name,"size":first.size,"file":{"hashes":{"quickXorHash":first.quick_xor_hash}},"eTag":"etag","parentReference":{"id":docs}}],"@odata.nextLink":format!("http://{addr}/next")}).to_string())
            } else if path == "/next" {
                let next = if incomplete.load(Ordering::Acquire) {
                    json!([])
                } else {
                    json!([second])
                };
                ("200 OK", "", json!({"value":next}).to_string())
            } else if path == format!("/me/drive/items/{last_id}/content") {
                assert!(headers.contains("if-match: etag"));
                assert!(headers.contains("range: bytes=0-4"));
                reads.fetch_add(1, Ordering::Relaxed);
                ("206 Partial Content", "Content-Range: bytes 0-4/5\r\n", "bravo".into())
            } else if path.starts_with(&format!("/me/drive/items/{last_id}?")) {
                ("200 OK", "", second.to_string())
            } else if path.starts_with("/me/drive/items/") {
                (
                    "200 OK",
                    "",
                    json!({"id":docs,"name":"Documents","folder":{},"parentReference":{"id":"drive-root"}}).to_string(),
                )
            } else {
                panic!("unexpected request {path}")
            };
            write!(
                s,
                "HTTP/1.1 {code}\r\nConnection: close\r\nContent-Length: {}\r\n{extra}\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    let token = json!({"client_id":"test","access_token":"fixture","refresh_token":"fixture",
        "scopes":bd_auth::DEFAULT_SCOPES,"access_expires_at":4_000_000_000u64});
    fs::write(f.data.join("token.json"), token.to_string()).unwrap();
    let run = || {
        let policy = bd_auth::policy::EnterprisePolicy {
            graph_base_url: base.clone(),
            ..Default::default()
        };
        let bridge = bd_ffi::Bridge::open_with_policy(&f.data, policy).unwrap();
        Job {
            engine: &bridge,
            ..f.job()
        }
        .check_moves()
        .unwrap()
    };
    let pending = run();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].waiting.is_some());
    intact(&record);
    missing.store(false, Ordering::Release);
    let done = run();
    assert_eq!(done.len(), 1);
    assert_eq!(done[0].waiting, None);
    assert_eq!(done[0].record.movement, MoveState::Complete { leftovers: false });
    assert!(!record.original.exists());
    assert!(run().is_empty());
    assert_eq!(checks.load(Ordering::Relaxed), 1);
    drop(TcpStream::connect(addr).unwrap());
    handle.join().unwrap();
}
