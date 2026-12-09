//! The folder on a real Linux kernel, in front of a drive held in memory.
//!
//! Needs FUSE (`/dev/fuse` and `fusermount3`). Where it is missing the test
//! is skipped, unless `BD_FUSE_REQUIRED=1` says the machine must have it.
#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bd_cloudfiles::{Entry, Sent, Source, CHUNK};
use bd_fuse::{mount, Mount, Options};

const TEST_SETTLE: Duration = Duration::from_millis(50);

struct Item {
    entry: Entry,
    parent: String,
    data: Vec<u8>,
}

type CreateHook = Box<dyn FnOnce(&str, &str) + Send>;

/// A drive where only the folder `d-test` and what it holds may change.
#[derive(Default)]
struct Drive {
    items: Mutex<HashMap<String, Item>>,
    log: Mutex<Vec<String>>,
    refused: Mutex<Vec<String>>,
    offline: AtomicBool,
    counter: Mutex<u32>,
    on_create_file: Mutex<Option<CreateHook>>,
}

impl Drive {
    fn add(&self, id: &str, parent: &str, name: &str, data: Option<&[u8]>) {
        let entry = Entry {
            id: id.into(),
            name: name.into(),
            is_folder: data.is_none(),
            size: data.map_or(0, |d| d.len() as u64),
            modified: Some(1_700_000_000),
            version: "v1".into(),
            hash: None,
            shared: false,
            read_only: false,
            locked: false,
            can_add: true,
            can_edit: true,
            can_delete: true,
            writable: None,
        };
        let item = Item {
            entry,
            parent: parent.into(),
            data: data.unwrap_or_default().to_vec(),
        };
        self.items.lock().unwrap().insert(id.into(), item);
    }

    fn next(&self, prefix: &str) -> String {
        let mut counter = self.counter.lock().unwrap();
        *counter += 1;
        format!("{prefix}{counter}")
    }

    fn inside(&self, id: &str) -> bool {
        let items = self.items.lock().unwrap();
        let mut at = id.to_owned();
        loop {
            if at == "d-test" {
                return true;
            }
            match items.get(&at) {
                Some(item) => at = item.parent.clone(),
                None => return false,
            }
        }
    }

    fn allowed(&self, ok: bool) -> Result<(), String> {
        if self.offline.load(Ordering::SeqCst) {
            return Err("no network".into());
        }
        ok.then_some(()).ok_or_else(|| "outside the test folder".into())
    }

    fn taken(&self, parent: &str, name: &str, except: Option<&str>) -> bool {
        let items = self.items.lock().unwrap();
        items
            .values()
            .any(|i| i.parent == parent && i.entry.name == name && Some(i.entry.id.as_str()) != except)
    }

    fn note(&self, line: String) {
        self.log.lock().unwrap().push(line);
    }

    fn take_log(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }

    fn data_of(&self, id: &str) -> Vec<u8> {
        self.items.lock().unwrap()[id].data.clone()
    }

    fn id_of(&self, parent: &str, name: &str) -> Option<String> {
        let items = self.items.lock().unwrap();
        items
            .values()
            .find(|i| i.parent == parent && i.entry.name == name)
            .map(|i| i.entry.id.clone())
    }

    /// Someone else changed the file.
    fn change_elsewhere(&self, id: &str, data: &[u8]) {
        let mut items = self.items.lock().unwrap();
        let item = items.get_mut(id).unwrap();
        item.data = data.to_vec();
        item.entry.size = data.len() as u64;
        item.entry.version = self.next("elsewhere");
    }
}

impl Source for Drive {
    fn children(&self, folder_id: &str) -> Result<Vec<Entry>, String> {
        let items = self.items.lock().unwrap();
        let mut list: Vec<Entry> = items
            .values()
            .filter(|i| i.parent == folder_id)
            .map(|i| i.entry.clone())
            .collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(list)
    }

    fn read(&self, file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
        self.note(format!("read {file_id} {offset}+{len}"));
        let items = self.items.lock().unwrap();
        let data = &items.get(file_id).ok_or("gone")?.data;
        let end = (offset + len).min(data.len() as u64);
        Ok(data[offset as usize..end as usize].to_vec())
    }

    fn check_delete(&self, id: &str) -> Result<(), String> {
        self.allowed(id != "d-test" && self.inside(id))
    }

    fn delete(&self, id: &str) -> Result<(), String> {
        self.check_delete(id)?;
        self.items.lock().unwrap().remove(id);
        self.note(format!("delete {id}"));
        Ok(())
    }

    fn check_move(&self, id: &str, parent_id: &str, name: &str) -> Result<(), String> {
        self.allowed(id != "d-test" && self.inside(id) && self.inside(parent_id))?;
        (!self.taken(parent_id, name, Some(id))).then_some(()).ok_or("name taken".into())
    }

    fn move_item(&self, id: &str, parent_id: &str, name: &str) -> Result<(), String> {
        self.check_move(id, parent_id, name)?;
        let mut items = self.items.lock().unwrap();
        let item = items.get_mut(id).unwrap();
        item.parent = parent_id.into();
        item.entry.name = name.into();
        drop(items);
        self.note(format!("move {id} to {parent_id}/{name}"));
        Ok(())
    }

    fn check_create(&self, parent_id: &str, name: &str) -> Result<(), String> {
        self.allowed(self.inside(parent_id))?;
        (!self.taken(parent_id, name, None)).then_some(()).ok_or("name taken".into())
    }

    fn create_folder(&self, parent_id: &str, name: &str) -> Result<Entry, String> {
        self.check_create(parent_id, name)?;
        let id = self.next("d-new");
        self.add(&id, parent_id, name, None);
        self.note(format!("create_folder {parent_id}/{name}"));
        Ok(self.items.lock().unwrap()[&id].entry.clone())
    }

    fn create_file(&self, parent_id: &str, name: &str, content: &Path) -> Result<Entry, String> {
        self.check_create(parent_id, name)?;
        let hook = self.on_create_file.lock().unwrap().take();
        if let Some(hook) = hook {
            hook(parent_id, name);
        }
        let data = std::fs::read(content).map_err(|e| e.to_string())?;
        let id = self.next("f-new");
        self.add(&id, parent_id, name, Some(&data));
        self.note(format!("create_file {parent_id}/{name}"));
        Ok(self.items.lock().unwrap()[&id].entry.clone())
    }

    fn check_replace(&self, id: &str) -> Result<(), String> {
        self.allowed(self.inside(id))
    }

    fn replace(&self, id: &str, version: &str, content: &Path) -> Result<Entry, String> {
        self.check_replace(id)?;
        let data = std::fs::read(content).map_err(|e| e.to_string())?;
        let next = self.next("v");
        let mut items = self.items.lock().unwrap();
        let item = items.get_mut(id).ok_or("gone")?;
        if item.entry.version != version {
            return Err("changed".into());
        }
        item.entry.size = data.len() as u64;
        item.entry.version = next;
        item.data = data;
        let entry = item.entry.clone();
        drop(items);
        self.note(format!("replace {id}"));
        Ok(entry)
    }

    fn stays_local(&self, name: &str) -> bool {
        name.ends_with(".tmp")
    }

    fn stays_local_in(&self, parent_id: &str, name: &str) -> bool {
        if self.stays_local(name) {
            return true;
        }
        // Build relative path from root to test path-based exclusions in FUSE.
        let items = self.items.lock().unwrap();
        let mut segs = vec![name.to_owned()];
        let mut cur = parent_id.to_owned();
        while cur != "root" {
            let Some(item) = items.get(&cur) else { break };
            segs.push(item.entry.name.clone());
            cur = item.parent.clone();
        }
        segs.reverse();
        let rel = segs.join("/");
        rel == "Test/IgnoredDir" || rel.starts_with("Test/IgnoredDir/")
    }

    fn passing(&self) -> bool {
        self.offline.load(Ordering::SeqCst)
    }

    fn refused(&self, action: &str, what: &str, _reason: &str) {
        self.refused.lock().unwrap().push(format!("{action} {what}"));
    }
}

fn names(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn denied<T: std::fmt::Debug>(result: std::io::Result<T>) -> bool {
    matches!(&result, Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
}

/// Lets what was written settle, then sends it.
fn settle_and_send(mount: &Mount) -> Sent {
    std::thread::sleep(TEST_SETTLE + Duration::from_millis(30));
    mount.send_local_changes()
}

fn available() -> bool {
    let fuse = Path::new("/dev/fuse").exists()
        && std::process::Command::new("fusermount3")
            .arg("-V")
            .output()
            .is_ok_and(|o| o.status.success());
    if !fuse && std::env::var_os("BD_FUSE_REQUIRED").is_some() {
        panic!("FUSE is required here and is missing");
    }
    fuse
}

fn start(base: &Path, drive: &Arc<Drive>) -> Result<Mount, String> {
    let options = Options {
        folder: base.join("root"),
        data: base.join("data"),
        root_id: "root".into(),
        settle: Some(TEST_SETTLE),
    };
    mount(&options, drive.clone())
}

#[test]
fn a_folder_is_listed_read_on_demand_and_follows_the_source() {
    if !available() {
        eprintln!("skipped: FUSE is not available on this machine");
        return;
    }
    let base: PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("bd-fuse-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    let big: Vec<u8> = (0..3 * CHUNK as usize + 1000).map(|i| (i % 251) as u8).collect();
    let drive = Arc::new(Drive::default());
    drive.add("d-docs", "root", "Docs", None);
    drive.add("d-test", "root", "Test", None);
    drive.add("f-hello", "root", "hello.txt", Some(b"hello"));
    drive.add("f-big", "d-docs", "big.bin", Some(&big));
    drive.add("f-a", "d-test", "a.txt", Some(b"first"));
    drive.add("f-c", "d-test", "c.txt", Some(b"theirs v1"));

    let mounted = match start(&base, &drive) {
        Ok(mounted) => mounted,
        Err(e) if std::env::var_os("BD_FUSE_REQUIRED").is_none() => {
            eprintln!("skipped: {e}");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    let root = base.join("root");

    // Listing and reading: only what is read is downloaded.
    assert_eq!(names(&root), ["Docs", "Test", "hello.txt"]);
    assert_eq!(std::fs::read(root.join("hello.txt")).unwrap(), b"hello");
    assert_eq!(std::fs::metadata(root.join("Docs/big.bin")).unwrap().len(), big.len() as u64);
    drive.take_log();
    let mut file = std::fs::File::open(root.join("Docs/big.bin")).unwrap();
    file.seek(SeekFrom::Start(2 * CHUNK + 10)).unwrap();
    let mut piece = [0u8; 100];
    file.read_exact(&mut piece).unwrap();
    assert_eq!(piece[..], big[2 * CHUNK as usize + 10..][..100]);
    let reads = drive.take_log();
    assert!(!reads.is_empty() && reads.iter().all(|r| !r.starts_with("read f-big 0+")), "{reads:?}");
    drop(file);
    assert_eq!(std::fs::read(root.join("Docs/big.bin")).unwrap(), big);

    // Outside the write folder everything is refused at once, nothing is sent.
    assert!(std::fs::metadata(root.join("hello.txt")).unwrap().permissions().readonly());
    assert!(!std::fs::metadata(root.join("Test/a.txt")).unwrap().permissions().readonly());
    assert!(denied(std::fs::write(root.join("hello.txt"), "mine")));
    assert!(denied(std::fs::remove_file(root.join("hello.txt"))));
    assert!(denied(std::fs::write(root.join("Docs/new.txt"), "mine")));
    assert!(denied(std::fs::create_dir(root.join("Docs/Sub"))));
    assert!(denied(std::fs::rename(root.join("hello.txt"), root.join("Test/hello.txt"))));
    assert!(denied(std::fs::rename(root.join("Test"), root.join("Test2"))));
    assert_eq!(drive.data_of("f-hello"), b"hello");
    assert!(drive.take_log().iter().all(|l| l.starts_with("read ")));
    assert!(!drive.refused.lock().unwrap().is_empty());

    // A new file is sent once it has settled, and stays readable.
    std::fs::write(root.join("Test/new.txt"), "brand new").unwrap();
    assert_eq!(names(&root.join("Test")), ["a.txt", "c.txt", "new.txt"]);
    assert_eq!(mounted.send_local_changes().waiting, 1);
    let sent = settle_and_send(&mounted);
    assert_eq!((sent.created, sent.waiting, sent.refused), (1, 0, 0));
    let new_id = drive.id_of("d-test", "new.txt").unwrap();
    assert_eq!(drive.data_of(&new_id), b"brand new");
    assert_eq!(std::fs::read(root.join("Test/new.txt")).unwrap(), b"brand new");
    assert_eq!(names(&root.join("Test")), ["a.txt", "c.txt", "new.txt"]);

    // A modification in place keeps the item and sends the whole content.
    let mut file = std::fs::OpenOptions::new().append(true).open(root.join("Test/a.txt")).unwrap();
    file.write_all(b" second").unwrap();
    drop(file);
    assert_eq!(std::fs::read(root.join("Test/a.txt")).unwrap(), b"first second");
    assert_eq!(std::fs::metadata(root.join("Test/a.txt")).unwrap().len(), 12);
    drive.take_log();
    assert_eq!(settle_and_send(&mounted).replaced, 1);
    assert_eq!(drive.take_log(), ["replace f-a"]);
    assert_eq!(drive.data_of("f-a"), b"first second");

    // A program that saves through a temporary file and a rename: same item.
    std::fs::write(root.join("Test/.goutputstream-X1"), "saved safely").unwrap();
    std::fs::rename(root.join("Test/.goutputstream-X1"), root.join("Test/a.txt")).unwrap();
    assert_eq!(std::fs::read(root.join("Test/a.txt")).unwrap(), b"saved safely");
    assert_eq!(names(&root.join("Test")), ["a.txt", "c.txt", "new.txt"]);
    assert_eq!(settle_and_send(&mounted).replaced, 1);
    assert_eq!(drive.take_log(), ["replace f-a"]);
    assert_eq!(drive.data_of("f-a"), b"saved safely");

    // Truncating and rewriting (what most editors and `cp` do).
    std::fs::write(root.join("Test/a.txt"), "rewritten").unwrap();
    assert_eq!(settle_and_send(&mounted).replaced, 1);
    assert_eq!(drive.data_of("f-a"), b"rewritten");
    drive.take_log();

    // Folders, renames, moves and deletions go to the source at once.
    std::fs::create_dir(root.join("Test/Sub")).unwrap();
    std::fs::rename(root.join("Test/a.txt"), root.join("Test/b.txt")).unwrap();
    let sub = drive.id_of("d-test", "Sub").unwrap();
    std::fs::rename(root.join("Test/b.txt"), root.join("Test/Sub/b.txt")).unwrap();
    assert_eq!(std::fs::read(root.join("Test/Sub/b.txt")).unwrap(), b"rewritten");
    assert!(std::fs::remove_dir(root.join("Test/Sub")).is_err());
    std::fs::remove_file(root.join("Test/Sub/b.txt")).unwrap();
    std::fs::remove_dir(root.join("Test/Sub")).unwrap();
    let log: Vec<String> = drive.take_log().into_iter().filter(|l| !l.starts_with("read ")).collect();
    assert_eq!(
        log,
        [
            "create_folder d-test/Sub".to_owned(),
            "move f-a to d-test/b.txt".to_owned(),
            format!("move f-a to {sub}/b.txt"),
            "delete f-a".to_owned(),
            format!("delete {sub}"),
        ]
    );
    assert_eq!(names(&root.join("Test")), ["c.txt", "new.txt"]);

    // Files that are never sent stay in the folder, on this computer only.
    std::fs::write(root.join("Test/work.tmp"), "scratch").unwrap();
    std::fs::write(root.join("Docs/work.tmp"), "scratch").unwrap();
    assert_eq!(settle_and_send(&mounted), Sent::default());
    assert_eq!(names(&root.join("Test")), ["c.txt", "new.txt", "work.tmp"]);
    assert_eq!(std::fs::read(root.join("Test/work.tmp")).unwrap(), b"scratch");
    assert!(drive.id_of("d-test", "work.tmp").is_none());
    std::fs::remove_file(root.join("Docs/work.tmp")).unwrap();

    // Path-excluded directories and files inside them never upload to OneDrive.
    assert!(std::fs::create_dir(root.join("Test/IgnoredDir")).is_err());
    drive.add("d-ignored", "d-test", "IgnoredDir", None);
    mounted.refresh();
    std::fs::write(root.join("Test/IgnoredDir/local-only.txt"), "skip me").unwrap();
    assert_eq!(settle_and_send(&mounted), Sent::default());
    assert!(drive.id_of("d-ignored", "local-only.txt").is_none());
    std::fs::remove_file(root.join("Test/IgnoredDir/local-only.txt")).unwrap();
    drive.delete("d-ignored").unwrap();
    mounted.refresh();

    // Without network a new file waits; it leaves when the network is back.
    drive.offline.store(true, Ordering::SeqCst);
    std::fs::write(root.join("Test/work.tmp"), "kept while offline").unwrap();
    assert!(std::fs::rename(root.join("Test/work.tmp"), root.join("Test/later.txt")).is_err());
    drive.offline.store(false, Ordering::SeqCst);
    std::fs::rename(root.join("Test/work.tmp"), root.join("Test/later.txt")).unwrap();
    drive.offline.store(true, Ordering::SeqCst);
    let sent = settle_and_send(&mounted);
    assert_eq!(sent.waiting, 1, "{sent:?} {:?}", names(&root.join("Test")));
    drive.offline.store(false, Ordering::SeqCst);
    assert_eq!(mounted.send_local_changes().created, 1);
    let later = drive.id_of("d-test", "later.txt").unwrap();
    assert_eq!(drive.data_of(&later), b"kept while offline");

    // Modified here and elsewhere: both are kept, the source's under the name.
    std::fs::write(root.join("Test/c.txt"), "mine").unwrap();
    drive.change_elsewhere("f-c", b"theirs v2");
    let sent = settle_and_send(&mounted);
    // The copy is a new file of the folder: it is sent in the same pass.
    assert_eq!((sent.replaced, sent.refused, sent.created), (0, 1, 1));
    assert_eq!(drive.data_of("f-c"), b"theirs v2");
    assert_eq!(std::fs::read(root.join("Test/c.txt")).unwrap(), b"theirs v2");
    assert_eq!(std::fs::read(root.join("Test/c (conflict).txt")).unwrap(), b"mine");
    let copy = drive.id_of("d-test", "c (conflict).txt").unwrap();
    assert_eq!(drive.data_of(&copy), b"mine");

    // A change made elsewhere shows up, with its content.
    drive.change_elsewhere("f-hello", b"hello again");
    drive.add("f-more", "root", "more.txt", Some(b"more"));
    mounted.refresh();
    assert_eq!(names(&root), ["Docs", "Test", "hello.txt", "more.txt"]);
    assert_eq!(std::fs::read(root.join("hello.txt")).unwrap(), b"hello again");

    // Freeing a single file evicts only that file without touching other cached files,
    // and checking item_status never triggers remote downloads.
    let _ = drive.take_log();
    assert_eq!(mounted.item_status(Path::new("more.txt")), bd_fuse::ItemStatus::Cloud);
    assert!(drive.take_log().is_empty(), "item_status must never hydrate cloud-only files");
    assert_eq!(mounted.item_status(Path::new("Docs")), bd_fuse::ItemStatus::Folder);
    assert_eq!(mounted.item_status(Path::new("Docs/big.bin")), bd_fuse::ItemStatus::Cached);
    assert_eq!(mounted.item_status(Path::new("hello.txt")), bd_fuse::ItemStatus::Cached);

    // Evict only Docs/big.bin; hello.txt must remain cached.
    let freed_one = mounted.free_file(Path::new("Docs/big.bin"));
    assert!(freed_one >= big.len() as u64, "expected big.bin bytes freed, got {freed_one}");
    assert_eq!(mounted.item_status(Path::new("Docs/big.bin")), bd_fuse::ItemStatus::Cloud);
    assert_eq!(mounted.item_status(Path::new("hello.txt")), bd_fuse::ItemStatus::Cached);
    assert_eq!(mounted.free_file(Path::new("Docs/big.bin")), 0);
    assert_eq!(mounted.free_file(Path::new("Docs")), 0);
    assert_eq!(mounted.free_file(Path::new("../escape")), 0);

    // Re-read Docs/big.bin and wait briefly for the kernel's async FUSE release
    // so bulk free_space below sees it idle and cached.
    assert_eq!(std::fs::read(root.join("Docs/big.bin")).unwrap(), big);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(mounted.item_status(Path::new("Docs/big.bin")), bd_fuse::ItemStatus::Cached);

    // Freeing space keeps every file readable.
    let (files, bytes) = mounted.free_space();
    assert!(files >= 2 && bytes >= big.len() as u64, "{files} files, {bytes} bytes");
    assert_eq!(std::fs::read(root.join("Docs/big.bin")).unwrap(), big);

    // A modification that was not sent survives a restart.
    std::fs::write(root.join("Test/new.txt"), "edited before stopping").unwrap();
    std::fs::write(root.join("Test/unsent.txt"), "created before stopping").unwrap();
    drop(mounted);
    assert!(names(&root).is_empty());
    let mounted = start(&base, &drive).unwrap();
    assert_eq!(std::fs::read(root.join("Test/new.txt")).unwrap(), b"edited before stopping");
    assert_eq!(std::fs::read(root.join("Test/unsent.txt")).unwrap(), b"created before stopping");
    let sent = settle_and_send(&mounted);
    assert_eq!((sent.created, sent.replaced), (1, 1));
    assert_eq!(drive.data_of(&new_id), b"edited before stopping");

    drop(mounted);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn created_file_reopened_read_only_during_upload_promotes_immediately() {
    if !available() {
        eprintln!("skipped: FUSE is not available on this machine");
        return;
    }
    let base: PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("bd-fuse-ro-reopen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    let drive = Arc::new(Drive::default());
    drive.add("d-test", "root", "Test", None);

    let mounted = match start(&base, &drive) {
        Ok(mounted) => mounted,
        Err(e) if std::env::var_os("BD_FUSE_REQUIRED").is_none() => {
            eprintln!("skipped: {e}");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    let root = base.join("root");

    std::fs::write(root.join("Test/ro.txt"), b"initial content").unwrap();
    std::thread::sleep(TEST_SETTLE + Duration::from_millis(30));

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *drive.on_create_file.lock().unwrap() = Some(Box::new(move |_, _| {
        entered_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    }));

    let uploader = std::thread::spawn(move || {
        let sent = mounted.send_local_changes();
        (mounted, sent)
    });

    entered_rx.recv().unwrap();
    let mut reader = std::fs::File::open(root.join("Test/ro.txt")).unwrap();
    let mut buf = Vec::new();
    reader.read_to_end(&mut buf).unwrap();
    assert_eq!(buf, b"initial content");

    release_tx.send(()).unwrap();
    let (mounted, sent) = uploader.join().unwrap();
    assert_eq!((sent.created, sent.waiting, sent.replaced, sent.refused), (1, 0, 0, 0));
    assert!(drive.refused.lock().unwrap().is_empty());

    let id = drive.id_of("d-test", "ro.txt").unwrap();
    assert_eq!(drive.data_of(&id), b"initial content");

    // Existing read-only descriptor remains usable after promotion.
    reader.seek(SeekFrom::Start(0)).unwrap();
    buf.clear();
    reader.read_to_end(&mut buf).unwrap();
    assert_eq!(buf, b"initial content");
    drop(reader);

    // Subsequent sync does not repeat create_file or record refusals.
    assert_eq!(mounted.send_local_changes(), Sent::default());
    assert!(drive.refused.lock().unwrap().is_empty());
    assert_eq!(drive.take_log(), ["create_file d-test/ro.txt"]);

    // Follow-up edit syncs cleanly via replace, confirming inode was rebound to Remote.
    std::fs::write(root.join("Test/ro.txt"), b"follow-up edit").unwrap();
    let sent = settle_and_send(&mounted);
    assert_eq!((sent.created, sent.waiting, sent.replaced, sent.refused), (0, 0, 1, 0));
    assert!(drive.refused.lock().unwrap().is_empty());
    assert_eq!(drive.data_of(&id), b"follow-up edit");
    assert_eq!(std::fs::read(root.join("Test/ro.txt")).unwrap(), b"follow-up edit");
    assert_eq!(drive.take_log(), [format!("replace {id}")]);

    drop(mounted);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn created_file_reopened_for_write_during_upload_defers_promotion_and_replaces() {
    if !available() {
        eprintln!("skipped: FUSE is not available on this machine");
        return;
    }
    let base: PathBuf = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("bd-fuse-rw-reopen-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    let drive = Arc::new(Drive::default());
    drive.add("d-test", "root", "Test", None);

    let mounted = match start(&base, &drive) {
        Ok(mounted) => mounted,
        Err(e) if std::env::var_os("BD_FUSE_REQUIRED").is_none() => {
            eprintln!("skipped: {e}");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    let root = base.join("root");

    std::fs::write(root.join("Test/rw.txt"), b"v1 content").unwrap();
    std::thread::sleep(TEST_SETTLE + Duration::from_millis(30));

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *drive.on_create_file.lock().unwrap() = Some(Box::new(move |_, _| {
        entered_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    }));

    let uploader = std::thread::spawn(move || {
        let sent = mounted.send_local_changes();
        (mounted, sent)
    });

    entered_rx.recv().unwrap();
    let mut writer = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(root.join("Test/rw.txt"))
        .unwrap();
    writer.write_all(b"v2 edited while uploading").unwrap();
    writer.flush().unwrap();

    release_tx.send(()).unwrap();
    let (mounted, sent) = uploader.join().unwrap();
    assert_eq!((sent.created, sent.waiting, sent.replaced, sent.refused), (1, 1, 0, 0));
    assert!(drive.refused.lock().unwrap().is_empty());

    // Staged upload sent the v1 snapshot, not the live v2 edits.
    let id = drive.id_of("d-test", "rw.txt").unwrap();
    assert_eq!(drive.data_of(&id), b"v1 content");

    // While the writer stays open, another tick waits without repeating create_file.
    let sent = mounted.send_local_changes();
    assert_eq!((sent.created, sent.waiting, sent.replaced, sent.refused), (0, 1, 0, 0));
    assert!(drive.refused.lock().unwrap().is_empty());

    // Closing the writer lets the next tick promote the stored entry without repeating create_file.
    // Give the kernel's asynchronous FUSE release a moment to reach Shared::close.
    drop(writer);
    std::thread::sleep(Duration::from_millis(100));
    let sent = mounted.send_local_changes();
    assert_eq!((sent.created, sent.waiting, sent.replaced, sent.refused), (0, 1, 0, 0));
    assert!(drive.refused.lock().unwrap().is_empty());

    // After settling, the newer edits sync cleanly through send_modified / replace.
    let sent = settle_and_send(&mounted);
    assert_eq!((sent.created, sent.waiting, sent.replaced, sent.refused), (0, 0, 1, 0));
    assert!(drive.refused.lock().unwrap().is_empty());
    assert_eq!(drive.data_of(&id), b"v2 edited while uploading");
    assert_eq!(
        std::fs::read(root.join("Test/rw.txt")).unwrap(),
        b"v2 edited while uploading"
    );
    assert_eq!(
        drive.take_log(),
        ["create_file d-test/rw.txt".to_owned(), format!("replace {id}")]
    );

    drop(mounted);
    let _ = std::fs::remove_dir_all(&base);
}
