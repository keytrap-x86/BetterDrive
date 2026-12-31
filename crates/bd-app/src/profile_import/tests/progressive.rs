//! Test a second file larger than the simulated disk, remote-only placeholders,
//! outages and restarts. Only temporary trees participate, never the real shell.
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use bd_ffi::known_folders::online::{ProviderItem, Remote, Transfer, UploadFailure};
use bd_model::RemoteItem;
use sha2::{Digest, Sha256};

use super::*;

#[cfg(windows)]
mod native;

struct Cloud {
    root: RemoteItem,
    items: RefCell<HashMap<String, RemoteItem>>,
    bytes: RefCell<HashMap<String, Vec<u8>>>,
    uploads: RefCell<Vec<String>>,
    reads: RefCell<Vec<String>>,
    fail: Cell<Option<&'static str>>,
    reject: Cell<Option<UploadFailure>>,
    corrupt: Cell<bool>,
    no_ack: Cell<bool>,
    lost_reply: Cell<bool>,
    edit_etag: Cell<bool>,
    during_read: Option<Box<dyn Fn()>>,
}

impl Cloud {
    fn new(record: &Record) -> Self {
        let root = completion::item(&record.original, "root", record.remote_id.clone());
        Self {
            root,
            items: RefCell::default(),
            bytes: RefCell::default(),
            uploads: RefCell::default(),
            reads: RefCell::default(),
            fail: Cell::new(None),
            reject: Cell::new(None),
            corrupt: Cell::new(false),
            no_ack: Cell::new(false),
            lost_reply: Cell::new(false),
            edit_etag: Cell::new(false),
            during_read: None,
        }
    }

    fn count(&self, name: &str) -> usize {
        self.uploads.borrow().iter().filter(|n| n.as_str() == name).count()
    }
}

impl Remote for Cloud {
    fn reserved(&self, record: &Record) -> Result<RemoteItem, String> {
        assert!(record.movement.progressive());
        Ok(self.root.clone())
    }
    fn children(&self, parent: &str, _: &AtomicBool) -> Result<Vec<RemoteItem>, String> {
        Ok(self
            .items
            .borrow()
            .values()
            .filter(|item| item.parent_id.as_deref() == Some(parent))
            .cloned()
            .collect())
    }
    fn read_digest(&self, item: &RemoteItem, _: &AtomicBool) -> Result<String, String> {
        self.reads.borrow_mut().push(item.name.clone());
        if let Some(callback) = &self.during_read {
            callback();
        }
        if self.edit_etag.get() {
            self.items.borrow_mut().get_mut(&item.id).unwrap().etag = Some("new etag".into());
        }
        let bytes = self.bytes.borrow();
        let data = bytes.get(&item.id).ok_or("missing")?;
        Ok(format!(
            "{:x}",
            Sha256::digest(if self.corrupt.get() {
                b"wrong".as_slice()
            } else {
                data.as_slice()
            })
        ))
    }
}

impl Transfer for Cloud {
    fn fresh(&self, id: &str) -> Result<RemoteItem, String> {
        self.items.borrow().get(id).cloned().ok_or_else(|| "offline".into())
    }
    fn known(&self, _: &Record, item: &RemoteItem) -> Result<ProviderItem, String> {
        if self.no_ack.get() && !item.is_folder {
            return Err("not in provider".into());
        }
        Ok(ProviderItem {
            id: item.id.clone(),
            parent_id: item.parent_id.clone(),
            name: item.name.clone(),
            is_folder: item.is_folder,
            size: item.size,
            modified: None,
            version: item.etag.clone().unwrap_or_default(),
            content_version: item
                .quick_xor_hash
                .clone()
                .or_else(|| item.etag.clone())
                .unwrap_or_default(),
            hash: item.quick_xor_hash.clone(),
            read_only: false,
            perms: bd_model::ItemPermissions::FULL,
            shared: false,
            remote_drive_id: None,
            remote_item_id: None,
        })
    }
    fn create_new(
        &self,
        parent: &str,
        name: &str,
        src: Option<&Path>,
        _: &AtomicBool,
        progress: bd_ffi::TransferProgress<'_>,
    ) -> Result<String, UploadFailure> {
        if let Some(reason) = self.reject.take() {
            return Err(reason);
        }
        if self.fail.get() == Some(name) {
            return Err(UploadFailure::Unavailable);
        }
        assert!(!self
            .items
            .borrow()
            .values()
            .any(|item| item.parent_id.as_deref() == Some(parent) && item.name == name));
        let id = format!("remote-{}", self.uploads.borrow().len());
        let mut item = self.root.clone();
        item.id = id.clone();
        item.parent_id = Some(parent.into());
        use unicode_normalization::UnicodeNormalization;
        item.name = name.nfc().collect();
        if let Some(src) = src {
            assert_eq!(src.file_name().unwrap(), name);
            let bytes = fs::read(src).unwrap();
            item.size = bytes.len() as u64;
            item.quick_xor_hash = Some(bd_hash::hash_bytes(&bytes));
            item.is_folder = false;
            progress(item.size, item.size);
            self.bytes.borrow_mut().insert(id.clone(), bytes);
        }
        self.uploads.borrow_mut().push(name.into());
        self.items.borrow_mut().insert(id.clone(), item);
        if self.lost_reply.replace(false) {
            return Err(UploadFailure::Unavailable);
        }
        Ok(id)
    }
}

fn prepare(f: &Fixture) -> (Record, Cloud) {
    prepare_folder(f, Folder::Documents)
}

fn prepare_folder(f: &Fixture, folder: Folder) -> (Record, Cloud) {
    f.free.store(32768, Ordering::Relaxed);
    let plan = f.preview(&[folder]).unwrap();
    assert_eq!(plan.mode, ImportMode::Progressive);
    let result = f.import(&plan).remove(0);
    assert_eq!(result.mode, ImportMode::Progressive);
    result.result.unwrap();
    let record = f.records().remove(0);
    assert_eq!(f.live_path(folder), record.original);
    assert!(!record.target.exists());
    assert!(matches!(record.movement, MoveState::Progressive { .. }));
    assert!(record.movement.inventory_path(&f.data).unwrap().is_file());
    assert!(record.movement.receipts_path(&f.data).unwrap().is_file());
    assert!(!fs::read_dir(&f.data).unwrap().any(|p| p
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".betterdrive-import-")));
    let cloud = Cloud::new(&record);
    (record, cloud)
}

fn single() -> (Fixture, Record, Cloud) {
    let f = Fixture::new();
    fs::write(f.home.join("Documents/a.txt"), b"alpha").unwrap();
    let (record, cloud) = prepare(&f);
    (f, record, cloud)
}

#[test]
fn selects_low_space_automatically_rechecks_on_confirmation_and_keeps_quota_checks() {
    let f = Fixture::new();
    fs::write(f.home.join("Documents/a.txt"), vec![5; 2_000_000]).unwrap();
    fs::write(f.home.join("Pictures/photo"), vec![6; 2_000_000]).unwrap();
    let selected = &[Folder::Documents, Folder::Pictures];
    f.free.store(8_000_000, Ordering::Relaxed);
    let plan = f.preview(selected).unwrap();
    assert_eq!(plan.mode, ImportMode::Copy);
    f.free.store(3_500_000, Ordering::Relaxed);
    assert_eq!(f.preview(&[Folder::Documents]).unwrap().mode, ImportMode::Copy);
    let Response::Preview(updated) = f.job().run(Request::Import(plan)).unwrap() else {
        panic!("review changed mode")
    };
    assert_eq!(updated.mode, ImportMode::Progressive);
    f.assert_untouched();
    f.free.store(0, Ordering::Relaxed);
    assert!(f.preview(selected).is_err());
    f.free.store(32768, Ordering::Relaxed);
    f.replies.lock().unwrap()["account"]["quotaUsed"] = json!(9_999_999);
    assert!(f.preview(selected).is_err());
    f.assert_untouched();
}

#[test]
fn removes_one_verified_original_before_attempting_the_next_and_resumes_without_a_second_copy() {
    let f = Fixture::new();
    let docs = f.home.join("Documents");
    fs::write(docs.join("a.txt"), b"alpha").unwrap();
    fs::write(docs.join("b.large"), vec![87; 2_000_000]).unwrap();
    fs::create_dir_all(docs.join("photos/été/vide")).unwrap();
    fs::write(docs.join("photos/été/z"), []).unwrap();
    let (record, cloud) = prepare(&f);
    cloud.fail.set(Some("b.large"));
    assert!(f.job().progress_move(&record, &cloud).is_err());
    assert_eq!(f.live_path(Folder::Documents), docs);
    assert!(!docs.join("a.txt").exists());
    assert!(record.target.join("a.txt").is_file());
    assert_eq!(fs::read(docs.join("b.large")).unwrap(), vec![87; 2_000_000]);
    assert!(f.job().run(Request::UseOriginal(record.clone())).is_err());
    assert!(f.job().run(Request::Resume(record.clone())).is_err());
    assert!(disconnect_guard(&f.data).is_err());
    cloud.fail.set(None);
    let done = f.job().progress_move(&f.records()[0], &cloud).unwrap();
    assert_eq!(done.movement, MoveState::Complete { leftovers: false });
    assert_eq!(f.live_path(Folder::Documents), record.target);
    assert!(!docs.exists());
    assert!(record.target.join("photos/été/vide").is_dir());
    assert!(record.target.join("photos/été/z").is_file());
    assert_eq!(cloud.count("a.txt"), 1);
    assert_eq!(cloud.count("b.large"), 1);
    assert_eq!(cloud.reads.borrow().len(), 3);
    assert!(cloud.bytes.borrow().values().any(|v| v == &vec![87; 2_000_000]));
    assert!(!record.movement.inventory_path(&f.data).unwrap().exists());
    assert!(!record.movement.receipts_path(&f.data).unwrap().exists());
}

#[test]
fn never_removes_on_a_bad_server_digest_changed_revision_or_missing_provider_confirmation() {
    let (f, record, cloud) = single();
    let attempt = || {
        assert!(f.job().progress_move(&record, &cloud).is_err());
        assert_eq!(f.live_path(Folder::Documents), record.original);
        assert_eq!(fs::read(record.original.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(cloud.count("a.txt"), 1);
    };
    cloud.no_ack.set(true);
    attempt();
    cloud.no_ack.set(false);
    cloud.corrupt.set(true);
    attempt();
    cloud.corrupt.set(false);
    f.no_placeholder.store(true, Ordering::Relaxed);
    attempt();
    f.no_placeholder.store(false, Ordering::Relaxed);
    cloud.edit_etag.set(true);
    attempt();
    cloud.edit_etag.set(false);
    let path = record.target.join("a.txt");
    let mark = f.marks.lock().unwrap().remove(&path).unwrap();
    attempt();
    f.marks
        .lock()
        .unwrap()
        .insert(path.clone(), ("different".into(), mark.1.clone()));
    attempt();
    f.marks.lock().unwrap().insert(path, mark);
    f.job().progress_move(&record, &cloud).unwrap();
    assert_eq!(cloud.count("a.txt"), 1);
    assert!(!record.original.exists());
}

#[test]
fn recovers_a_lost_upload_response_without_overwriting_or_uploading_twice() {
    let (f, record, cloud) = single();
    cloud.lost_reply.set(true);
    assert!(f.job().progress_move(&record, &cloud).is_err());
    assert_eq!(cloud.count("a.txt"), 1);
    assert_eq!(fs::read(record.original.join("a.txt")).unwrap(), b"alpha");
    assert!(!record.target.join("a.txt").exists());
    cloud.corrupt.set(true);
    assert!(f.job().progress_move(&f.records()[0], &cloud).is_err());
    assert!(record.original.join("a.txt").is_file());
    cloud.corrupt.set(false);
    f.job().progress_move(&f.records()[0], &cloud).unwrap();
    assert_eq!(cloud.count("a.txt"), 1);
    assert_eq!(cloud.reads.borrow().len(), 2);
    assert!(!record.original.exists());
}

#[test]
fn a_new_or_modified_source_is_never_retired_and_a_done_name_is_never_replayed() {
    let f = Fixture::new();
    let docs = f.home.join("Documents");
    for name in ["a.txt", "b.txt", "c.txt", "desktop.ini", "._file", "work.tmp"] {
        fs::write(docs.join(name), name).unwrap();
    }
    let (record, mut cloud) = prepare(&f);
    cloud.fail.set(Some("b.txt"));
    assert!(f.job().progress_move(&record, &cloud).is_err());
    assert!(!docs.join("a.txt").exists());
    fs::write(docs.join("a.txt"), "a.txt").unwrap();
    fs::write(docs.join("added"), "later").unwrap();
    let modified = docs.join("b.txt");
    let time = modified.metadata().unwrap().modified().unwrap();
    cloud.during_read = Some(Box::new(move || {
        fs::write(&modified, b"other").unwrap();
        fs::File::options()
            .write(true)
            .open(&modified)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }));
    cloud.fail.set(None);
    let done = f.job().progress_move(&record, &cloud).unwrap();
    assert_eq!(done.movement, MoveState::Complete { leftovers: true });
    assert_eq!(fs::read(docs.join("a.txt")).unwrap(), b"a.txt");
    assert_eq!(fs::read(docs.join("b.txt")).unwrap(), b"other");
    assert_eq!(fs::read(docs.join("added")).unwrap(), b"later");
    for name in ["desktop.ini", "._file", "work.tmp"] {
        assert_eq!(fs::read_to_string(docs.join(name)).unwrap(), name);
        assert_eq!(cloud.count(name), 0);
    }
    assert_eq!(cloud.count("a.txt"), 1);
    assert!(!docs.join("c.txt").exists());
}

#[test]
fn pause_wrong_drive_new_exclusion_and_external_shell_change_during_verification_block_removal() {
    for case in 0..5 {
        let (f, record, mut cloud) = single();
        let f = std::rc::Rc::new(f);
        let other = f.clone();
        let target = record.target.clone();
        cloud.during_read = Some(Box::new(move || match case {
            0 => Prefs {
                paused: true,
                ..Prefs::default()
            }
            .save(&other.data)
            .unwrap(),
            1 => other.env.lock().unwrap().drive_id = "another".into(),
            2 => Prefs {
                exclude_paths: vec!["Documents/a.txt".into()],
                ..Prefs::default()
            }
            .save(&other.data)
            .unwrap(),
            3 => other.change_path(Folder::Documents, target.clone()),
            _ => other.cancel.store(true, Ordering::Release),
        }));
        assert!(f.job().progress_move(&record, &cloud).is_err(), "case {case}");
        assert_eq!(fs::read(record.original.join("a.txt")).unwrap(), b"alpha");
        assert!(f.switches.lock().unwrap().is_empty());
    }
}

#[test]
fn stopped_move_leaves_confirmed_files_and_pending_originals_in_their_respective_locations() {
    let f = Fixture::new();
    let docs = f.home.join("Documents");
    fs::write(docs.join("a"), b"first").unwrap();
    fs::write(docs.join("b"), b"second").unwrap();
    let (record, cloud) = prepare(&f);
    cloud.fail.set(Some("b"));
    assert!(f.job().progress_move(&record, &cloud).is_err());
    let Response::List { rows, .. } = f.job().run(Request::List).unwrap() else {
        panic!("list")
    };
    assert!(rows
        .iter()
        .any(|r| matches!(&r.availability,Availability::Moving(active) if active == &record)));
    f.job().run(Request::Forget(record.clone())).unwrap();
    assert!(f.records().is_empty());
    assert!(f.job().progress_move(&record, &cloud).is_err());
    assert_eq!(f.live_path(Folder::Documents), docs);
    assert!(record.target.join("a").is_file());
    assert!(!docs.join("a").exists());
    assert_eq!(fs::read(docs.join("b")).unwrap(), b"second");
    assert_eq!(cloud.count("b"), 0);
    assert!(!record.movement.receipts_path(&f.data).unwrap().exists());
}

mod graph;

#[test]
fn desktop_positions_survive_progressive_removal_and_restore_just_once_across_retries() {
    for already_switched in [false, true] {
        let f = Fixture::new();
        let file = f.home.join("Desktop/résumé.txt");
        fs::write(&file, "hello").unwrap();
        let (record, cloud) = prepare_folder(&f, Folder::Desktop);
        assert_eq!(
            f.desktop_captures.lock().unwrap().as_slice(),
            std::slice::from_ref(&record.original)
        );
        f.fail_switch.store(true, Ordering::Release);
        assert!(f.job().progress_move(&record, &cloud).is_err());
        assert!(!file.exists());
        assert!(f.desktop_restores.lock().unwrap().is_empty());
        f.fail_switch.store(false, Ordering::Release);
        if already_switched {
            // Crash immediately after Windows switched, before restoring icons.
            f.change_path(Folder::Desktop, record.target.clone());
        } else {
            // A cleanup retry after replay must leave a newer arrangement alone.
            f.cancel_on_switch.store(true, Ordering::Release);
            assert!(f.job().progress_move(&f.records()[0], &cloud).is_err());
            assert_eq!(f.desktop_restores.lock().unwrap().len(), 1);
            f.cancel.store(false, Ordering::Release);
        }
        f.job().progress_move(&f.records()[0], &cloud).unwrap();
        assert_eq!(*f.desktop_captures.lock().unwrap(), [record.original]);
        assert_eq!(*f.desktop_restores.lock().unwrap(), [(record.target, desktop_layout())]);
    }
}

#[test]
fn old_or_damaged_icon_metadata_does_not_block_progressive_desktop_moves() {
    for sql in [
        "ALTER TABLE binding DROP COLUMN desktop",
        "UPDATE binding SET desktop = x'ff'",
    ] {
        let f = Fixture::new();
        fs::write(f.home.join("Desktop/résumé.txt"), "hello").unwrap();
        let (record, cloud) = prepare_folder(&f, Folder::Desktop);
        let path = record.movement.receipts_path(&f.data).unwrap();
        rusqlite::Connection::open(path).unwrap().execute_batch(sql).unwrap();
        f.job().progress_move(&record, &cloud).unwrap();
        assert_eq!(f.live_path(Folder::Desktop), record.target);
        assert!(f.desktop_restores.lock().unwrap().is_empty());
    }
}

#[test]
fn shell_switch_failure_does_not_repeat_transfers_or_delete_a_recreated_original() {
    let (f, record, cloud) = single();
    f.fail_switch.store(true, Ordering::Release);
    assert!(f.job().progress_move(&record, &cloud).is_err());
    let switching = f.records().remove(0);
    assert!(matches!(switching.movement, MoveState::Switching { .. }));
    assert_eq!(f.live_path(Folder::Documents), record.original);
    assert!(!record.original.join("a.txt").exists());
    fs::write(record.original.join("a.txt"), b"alpha").unwrap();
    f.fail_switch.store(false, Ordering::Release);
    let completed = f.job().progress_move(&switching, &cloud).unwrap();
    assert_eq!(completed.movement, MoveState::Complete { leftovers: true });
    assert_eq!(fs::read(record.original.join("a.txt")).unwrap(), b"alpha");
    assert_eq!(cloud.count("a.txt"), 1);
    assert_eq!(f.live_path(Folder::Documents), record.target);
}

#[test]
fn interruption_after_shell_switch_only_resumes_directory_cleanup() {
    let (f, record, cloud) = single();
    f.cancel_on_switch.store(true, Ordering::Release);
    assert!(f.job().progress_move(&record, &cloud).is_err());
    let switching = f.records().remove(0);
    assert!(matches!(switching.movement, MoveState::Switching { .. }));
    assert_eq!(f.live_path(Folder::Documents), record.target);
    assert!(record.original.is_dir());
    f.cancel.store(false, Ordering::Release);
    assert!(f.job().run(Request::Forget(switching.clone())).is_err());
    let finished = f.job().progress_move(&switching, &cloud).unwrap();
    assert_eq!(finished.movement, MoveState::Complete { leftovers: false });
    assert_eq!(cloud.count("a.txt"), 1);
    assert_eq!(f.switches.lock().unwrap().len(), 1);
    assert!(!record.original.exists());
}

#[test]
fn missing_corrupt_or_other_receipts_and_a_second_worker_never_authorize_an_upload() {
    let (f, record, cloud) = single();
    let receipts = record.movement.receipts_path(&f.data).unwrap();
    let bytes = fs::read(&receipts).unwrap();
    let blocked = || {
        assert!(f.job().progress_move(&record, &cloud).is_err());
        assert_eq!(fs::read(record.original.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(cloud.count("a.txt"), 0);
    };
    let reader = inventory::Reader::open(&f.data, &record).unwrap();
    blocked();
    assert!(f.job().run(Request::Forget(record.clone())).is_err());
    assert!(receipts.is_file());
    drop(reader);
    fs::remove_file(&receipts).unwrap();
    blocked();
    assert!(!receipts.exists());
    fs::write(&receipts, b"broken").unwrap();
    blocked();
    fs::write(&receipts, &bytes).unwrap();
    let db = rusqlite::Connection::open(&receipts).unwrap();
    db.execute("UPDATE binding SET seal='wrong'", []).unwrap();
    drop(db);
    blocked();
    fs::write(&receipts, bytes).unwrap();
    f.job().progress_move(&record, &cloud).unwrap();
    assert_eq!(cloud.count("a.txt"), 1);
}

#[test]
fn never_adopts_an_unrequested_remote_or_local_name_even_if_the_bytes_match() {
    for remote in [false, true] {
        let (f, record, cloud) = single();
        if remote {
            let item = completion::item(&record.original.join("a.txt"), &record.remote_id, "stranger".into());
            cloud.items.borrow_mut().insert(item.id.clone(), item);
        } else {
            f.publish_online(&f.root, cloud.known(&record, &cloud.root).unwrap())
                .unwrap();
            fs::write(record.target.join("a.txt"), "alpha").unwrap();
        }
        assert!(f.job().progress_move(&record, &cloud).is_err());
        assert_eq!(fs::read(record.original.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(cloud.count("a.txt"), 0);
        assert!(cloud.reads.borrow().is_empty());
    }
}

#[test]
fn zero_file_folder_and_ignored_files_preserve_only_the_local_items() {
    let f = Fixture::new();
    let docs = f.home.join("Documents");
    fs::write(docs.join("desktop.ini"), "hidden").unwrap();
    fs::create_dir_all(docs.join("pictures/empty")).unwrap();
    let (record, cloud) = prepare(&f);
    let result = f.job().progress_move(&record, &cloud).unwrap();
    assert!(record.target.join("pictures/empty").is_dir());
    assert_eq!(result.movement, MoveState::Complete { leftovers: true });
    assert_eq!(fs::read(docs.join("desktop.ini")).unwrap(), b"hidden");
    assert!(!docs.join("pictures").exists());
    assert!(cloud.reads.borrow().is_empty());
}

#[cfg(unix)]
#[test]
fn replaced_source_parent_never_reads_or_removes_files_through_a_link() {
    let f = Fixture::new();
    let docs = f.home.join("Documents");
    fs::create_dir(docs.join("sub")).unwrap();
    fs::write(docs.join("sub/secret"), "data").unwrap();
    let (record, cloud) = prepare(&f);
    let outside = f.home.join("elsewhere");
    fs::rename(docs.join("sub"), &outside).unwrap();
    std::os::unix::fs::symlink(&outside, docs.join("sub")).unwrap();
    assert!(f.job().progress_move(&record, &cloud).is_err());
    assert_eq!(fs::read(outside.join("secret")).unwrap(), b"data");
    assert!(cloud.uploads.borrow().is_empty());
}

#[test]
fn an_original_edited_before_upload_does_not_block_independent_files_or_switch_the_shell() {
    let f = Fixture::new();
    let docs = f.home.join("Documents");
    fs::write(docs.join("a"), b"first").unwrap();
    fs::write(docs.join("b"), b"second").unwrap();
    let (record, cloud) = prepare(&f);
    fs::write(docs.join("a"), b"other").unwrap();
    assert!(f.job().progress_move(&record, &cloud).is_err());
    assert_eq!(f.live_path(Folder::Documents), docs);
    assert_eq!(cloud.count("a"), 0);
    assert_eq!(fs::read(docs.join("a")).unwrap(), b"other");
    assert_eq!(cloud.count("b"), 1);
    assert!(!docs.join("b").exists());
    assert!(f.job().progress_move(&record, &cloud).is_err());
    assert_eq!(cloud.count("b"), 1);
}

#[cfg(windows)]
#[test]
fn locked_windows_file_is_deferred_and_resumed_while_other_files_move() {
    use std::os::windows::fs::OpenOptionsExt as _;
    let f = Fixture::new();
    let docs = f.home.join("Documents");
    fs::write(docs.join("a"), b"first").unwrap();
    fs::write(docs.join("b"), b"second").unwrap();
    let (record, cloud) = prepare(&f);
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(docs.join("a"))
        .unwrap();
    assert!(f.job().progress_move(&record, &cloud).is_err());
    assert_eq!(cloud.count("a"), 0);
    assert_eq!(cloud.count("b"), 1);
    assert!(!docs.join("b").exists());
    drop(lock);
    f.job().progress_move(&record, &cloud).unwrap();
    assert_eq!(cloud.count("a"), 1);
    assert_eq!(cloud.count("b"), 1);
    assert!(!docs.exists());
}

#[test]
fn checkpoint_failures_before_upload_after_upload_and_after_removal_are_recoverable() {
    // Fault the three individual transactions, without filling a real disk.
    for (phase, event, uploaded, removed) in [
        ("start", "INSERT", false, false),
        ("sent", "UPDATE OF remote", true, false),
        ("done", "UPDATE OF done", true, true),
    ] {
        let (f, record, cloud) = single();
        let db_path = record.movement.receipts_path(&f.data).unwrap();
        let source = record.original.join("a.txt");
        let fault = format!(
            "CREATE TRIGGER fault BEFORE {event} ON receipt WHEN NEW.path = 'a.txt'
             BEGIN SELECT RAISE(ABORT, 'simulated checkpoint failure'); END"
        );
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch(&fault)
            .unwrap();
        assert!(f.job().progress_move(&record, &cloud).is_err(), "{phase}");
        assert_eq!(f.live_path(Folder::Documents), record.original, "{phase}");
        assert_eq!(cloud.count("a.txt"), usize::from(uploaded), "{phase}");
        assert_eq!(source.exists(), !removed, "{phase}");
        if removed {
            assert!(record.target.join("a.txt").is_file());
            assert_eq!(cloud.reads.borrow().len(), 1);
            // The old filename is reused before the final receipt commits.
            fs::write(&source, b"a replacement").unwrap();
        } else {
            assert_eq!(fs::read(&source).unwrap(), b"alpha");
        }
        rusqlite::Connection::open(&db_path)
            .unwrap()
            .execute_batch("DROP TRIGGER fault")
            .unwrap();
        let done = f.job().progress_move(&record, &cloud).unwrap();
        assert_eq!(cloud.count("a.txt"), 1);
        assert_eq!(done.movement, MoveState::Complete { leftovers: removed });
        assert_eq!(f.live_path(Folder::Documents), record.target);
        if removed {
            assert_eq!(fs::read(&source).unwrap(), b"a replacement");
        }
    }
}

#[test]
fn failed_progressive_preparation_reclaims_its_new_inventory_and_never_touches_existing_receipts() {
    let (f, record, _) = single();
    let inventory = record.movement.inventory_path(&f.data).unwrap();
    let receipts = record.movement.receipts_path(&f.data).unwrap();
    f.job().run(Request::Forget(record.clone())).unwrap();
    // The test server reuses the same reservation ID. An existing receipt
    // file must not be overwritten even if the snapshot seal matches.
    fs::write(&receipts, b"existing").unwrap();
    let plan = f.preview(&[Folder::Documents]).unwrap();
    assert!(f.import(&plan).remove(0).result.is_err());
    assert_eq!(fs::read(&receipts).unwrap(), b"existing");
    assert!(!inventory.exists());
    assert!(f.records().is_empty());
    assert_eq!(fs::read(record.original.join("a.txt")).unwrap(), b"alpha");
}

#[test]
fn the_shell_waits_if_a_previously_verified_item_goes_missing_or_changes_before_switch() {
    for case in 0..4 {
        let f = Fixture::new();
        let docs = f.home.join("Documents");
        fs::write(docs.join("a"), b"first").unwrap();
        fs::write(docs.join("b"), b"second").unwrap();
        let (record, cloud) = prepare(&f);
        cloud.fail.set(Some("b"));
        assert!(f.job().progress_move(&record, &cloud).is_err());
        assert!(!docs.join("a").exists());
        let target = record.target.join("a");
        let (id, version) = f.marks.lock().unwrap()[&target].clone();
        let item = cloud.items.borrow()[&id].clone();
        let bytes = cloud.bytes.borrow()[&id].clone();
        match case {
            0 => {
                cloud.items.borrow_mut().remove(&id);
            }
            1 => {
                f.marks.lock().unwrap().remove(&target);
            }
            2 => {
                cloud.items.borrow_mut().get_mut(&id).unwrap().parent_id = Some("moved".into());
            }
            _ => {
                // Even if metadata still advertises the old QuickXor, the
                // new server version has to match the verified bytes.
                cloud.items.borrow_mut().get_mut(&id).unwrap().etag = Some("v2".into());
                cloud.bytes.borrow_mut().insert(id.clone(), b"other".to_vec());
            }
        }
        cloud.fail.set(None);
        assert!(f.job().progress_move(&record, &cloud).is_err(), "case {case}");
        assert_eq!(f.live_path(Folder::Documents), docs);
        assert!(f.switches.lock().unwrap().is_empty());
        cloud.items.borrow_mut().insert(id.clone(), item);
        cloud.bytes.borrow_mut().insert(id.clone(), bytes);
        f.marks.lock().unwrap().insert(target, (id, version));
        f.job().progress_move(&record, &cloud).unwrap();
        assert_eq!(cloud.count("a"), 1);
        assert_eq!(cloud.count("b"), 1);
        assert_eq!(f.live_path(Folder::Documents), record.target);
    }
}

#[test]
fn preserves_the_exact_source_spelling_when_onedrive_normalizes_unicode() {
    let f = Fixture::new();
    let docs = f.home.join("Documents");
    let source = docs.join("e\u{301}te\u{301}").join("me\u{301}mo.txt");
    fs::create_dir(source.parent().unwrap()).unwrap();
    fs::write(&source, b"notes").unwrap();
    let (record, cloud) = prepare(&f);
    let completed = f.job().progress_move(&record, &cloud).unwrap();
    assert_eq!(completed.movement, MoveState::Complete { leftovers: false });
    assert!(f
        .marks
        .lock()
        .unwrap()
        .contains_key(&record.target.join("été/mémo.txt")));
    assert!(!docs.exists());
}

#[test]
fn explicit_refusal_never_licenses_adoption_of_a_concurrent_item_with_the_same_bytes() {
    for refusal in [
        UploadFailure::Conflict,
        UploadFailure::Access,
        UploadFailure::Quota,
        UploadFailure::Changed,
    ] {
        let (f, record, cloud) = single();
        let source = record.original.join("a.txt");
        cloud.reject.set(Some(refusal));
        assert!(f.job().progress_move(&record, &cloud).is_err());
        let item = completion::item(&source, &record.remote_id, "late".into());
        cloud.bytes.borrow_mut().insert(item.id.clone(), b"alpha".to_vec());
        cloud.items.borrow_mut().insert(item.id.clone(), item);
        assert!(f.job().progress_move(&record, &cloud).is_err());
        assert_eq!(fs::read(&source).unwrap(), b"alpha");
        assert_eq!(cloud.count("a.txt"), 0);
        assert!(cloud.reads.borrow().is_empty());
        assert_eq!(f.live_path(Folder::Documents), record.original);
        cloud.items.borrow_mut().clear();
        f.job().progress_move(&record, &cloud).unwrap();
        assert_eq!(cloud.count("a.txt"), 1);
        assert_eq!(f.live_path(Folder::Documents), record.target);
    }
}
