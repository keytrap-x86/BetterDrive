//! A real on-demand folder on Windows, served from memory.
//!
//! The folder is used from other processes (PowerShell), as a person would
//! from File Explorer.
#![cfg(windows)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use bd_cloudfiles::{mount, unregister, Entry, Presentation, Refreshed, ReplaceOutcome, Source, SourceError, CHUNK};

/// Serializes `StorageProviderSyncRootManager` registration/unregistration across
/// parallel Windows tests to avoid `0x80070490` races.
static REGISTER_LOCK: Mutex<()> = Mutex::new(());

struct Memory {
    children: Mutex<HashMap<&'static str, Vec<Entry>>>,
    contents: Mutex<HashMap<&'static str, Vec<u8>>>,
    reads: AtomicUsize,
    /// Folders whose children were asked for.
    listed: Mutex<Vec<String>>,
    /// Items the source accepts to delete, rename or move.
    writable: Mutex<Vec<&'static str>>,
    /// Changes received and refusals told, in order.
    log: Mutex<Vec<String>>,
}

fn file(id: &str, name: &str, size: usize, version: &str) -> Entry {
    Entry {
        id: id.into(),
        name: name.into(),
        is_folder: false,
        size: size as u64,
        modified: Some(1_700_000_000),
        version: version.into(),
        hash: None,
        shared: false,
        read_only: false,
        locked: false,
        can_add: true,
        can_edit: true,
        can_delete: true,
        writable: None,
    }
}

fn folder(id: &str, name: &str) -> Entry {
    Entry {
        id: id.into(),
        name: name.into(),
        is_folder: true,
        size: 0,
        modified: None,
        version: String::new(),
        hash: None,
        shared: false,
        read_only: false,
        locked: false,
        can_add: true,
        can_edit: true,
        can_delete: true,
        writable: None,
    }
}

impl Memory {
    fn new() -> Self {
        let hello = b"hello from the source".to_vec();
        // Larger than two transfers, and not a multiple of 4 KiB.
        let big: Vec<u8> = (0..CHUNK as usize * 2 + 4321).map(|i| (i * 31 % 251) as u8).collect();
        let note = "résumé — note".as_bytes().to_vec();
        Self {
            children: Mutex::new(HashMap::from([
                (
                    "root",
                    vec![
                        file("f-hello", "hello.txt", hello.len(), "v1"),
                        file("f-big", "big.bin", big.len(), "v1"),
                        folder("d-docs", "Docs"),
                    ],
                ),
                ("d-docs", vec![file("f-note", "note é.md", note.len(), "v1")]),
                ("d-later", vec![file("f-deep", "deep.txt", 4, "v1")]),
            ])),
            contents: Mutex::new(HashMap::from([
                ("f-hello", hello),
                ("f-big", big),
                ("f-note", note),
                ("f-deep", b"deep".to_vec()),
            ])),
            reads: AtomicUsize::new(0),
            listed: Mutex::new(Vec::new()),
            writable: Mutex::new(Vec::new()),
            log: Mutex::new(Vec::new()),
        }
    }

    fn content(&self, id: &str) -> Vec<u8> {
        self.contents.lock().unwrap()[id].clone()
    }

    fn allowed(&self, id: &str) -> Result<(), SourceError> {
        if self.writable.lock().unwrap().contains(&id) {
            Ok(())
        } else {
            Err(SourceError::new(
                "outside_write_folder",
                "outside the write folder",
                false,
            ))
        }
    }

    /// Takes an item out of whichever folder holds it.
    fn take(&self, id: &str) -> Option<Entry> {
        let mut children = self.children.lock().unwrap();
        children
            .values_mut()
            .find_map(|list| list.iter().position(|e| e.id == id).map(|at| list.remove(at)))
    }

    /// Waits for the log to hold `count` lines: completions arrive after the change.
    fn log_of(&self, count: usize) -> Vec<String> {
        for _ in 0..100 {
            if self.log.lock().unwrap().len() >= count {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        self.log.lock().unwrap().clone()
    }
}

impl Source for Memory {
    fn children(&self, folder_id: &str) -> Result<Vec<Entry>, String> {
        self.listed.lock().unwrap().push(folder_id.to_owned());
        self.children
            .lock()
            .unwrap()
            .get(folder_id)
            .cloned()
            .ok_or_else(|| format!("unknown folder {folder_id}"))
    }

    fn read(&self, file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let contents = self.contents.lock().unwrap();
        let content = contents.get(file_id).ok_or_else(|| format!("unknown file {file_id}"))?;
        let end = content.len().min((offset + len) as usize);
        Ok(content[offset as usize..end].to_vec())
    }

    fn check_delete(&self, id: &str) -> Result<(), SourceError> {
        self.allowed(id)
    }

    fn delete(&self, id: &str) -> Result<(), SourceError> {
        self.allowed(id)?;
        self.take(id);
        self.log.lock().unwrap().push(format!("delete {id}"));
        Ok(())
    }

    fn check_move(&self, id: &str, _parent_id: &str, _name: &str) -> Result<(), SourceError> {
        self.allowed(id)
    }

    fn move_item(&self, id: &str, parent_id: &str, name: &str) -> Result<(), SourceError> {
        self.allowed(id)?;
        let mut entry = self
            .take(id)
            .ok_or_else(|| SourceError::new("not_found", "unknown item", false))?;
        entry.name = name.to_owned();
        let mut children = self.children.lock().unwrap();
        let parent = children
            .iter_mut()
            .find(|(folder, _)| **folder == parent_id)
            .ok_or_else(|| SourceError::new("not_found", "unknown folder", false))?;
        parent.1.push(entry);
        self.log
            .lock()
            .unwrap()
            .push(format!("move {id} to {parent_id}/{name}"));
        Ok(())
    }

    fn create_folder(&self, parent_id: &str, name: &str) -> Result<Entry, SourceError> {
        self.allowed(parent_id)?;
        let id: &'static str = Box::leak(format!("d-{name}").into_boxed_str());
        let entry = folder(id, name);
        let mut children = self.children.lock().unwrap();
        children
            .iter_mut()
            .find(|(f, _)| **f == parent_id)
            .ok_or_else(|| SourceError::new("not_found", "unknown folder", false))?
            .1
            .push(entry.clone());
        children.insert(id, Vec::new());
        // What is created in the write folder is writable too.
        self.writable.lock().unwrap().push(id);
        self.log
            .lock()
            .unwrap()
            .push(format!("create_folder {parent_id}/{name}"));
        Ok(entry)
    }

    fn check_replace(&self, id: &str) -> Result<(), SourceError> {
        self.allowed(id)
    }

    fn check_create(&self, parent_id: &str, name: &str) -> Result<(), SourceError> {
        self.allowed(parent_id)?;
        if self.child(parent_id, name).unwrap().is_some() {
            return Err(SourceError::new("name_taken", "already exists", false));
        }
        Ok(())
    }

    fn create_file(&self, parent_id: &str, name: &str, content: &Path) -> Result<Entry, SourceError> {
        self.check_create(parent_id, name)?;
        let bytes = std::fs::read(content).map_err(|e| SourceError::new("internal", e.to_string(), true))?;
        let id: &'static str = Box::leak(format!("f-{name}").into_boxed_str());
        let entry = file(id, name, bytes.len(), "v1");
        let mut children = self.children.lock().unwrap();
        children
            .iter_mut()
            .find(|(f, _)| **f == parent_id)
            .ok_or_else(|| SourceError::new("not_found", "unknown folder", false))?
            .1
            .push(entry.clone());
        self.contents.lock().unwrap().insert(id, bytes);
        self.writable.lock().unwrap().push(id);
        self.log.lock().unwrap().push(format!("create_file {parent_id}/{name}"));
        Ok(entry)
    }

    fn replace(&self, id: &str, version: &str, content: &Path) -> Result<ReplaceOutcome, SourceError> {
        self.allowed(id)?;
        let bytes = std::fs::read(content).map_err(|e| SourceError::new("internal", e.to_string(), true))?;
        let mut children = self.children.lock().unwrap();
        let (parent_id, idx) = children
            .iter()
            .find_map(|(&folder, list)| list.iter().position(|e| e.id == id).map(|idx| (folder, idx)))
            .ok_or_else(|| SourceError::new("not_found", "unknown item", false))?;
        if !version.is_empty() && children[parent_id][idx].version != version {
            let server = children[parent_id][idx].clone();
            let conflict_name = bd_model::names::conflict_name(&server.name, "PC", 1);
            let conflict_id: &'static str = Box::leak(format!("conflict-{conflict_name}").into_boxed_str());
            let conflict = file(conflict_id, &conflict_name, bytes.len(), "c1");
            children.get_mut(parent_id).unwrap().push(conflict.clone());
            self.contents.lock().unwrap().insert(conflict_id, bytes);
            self.writable.lock().unwrap().push(conflict_id);
            self.log
                .lock()
                .unwrap()
                .push(format!("conflict {id} -> {conflict_name}"));
            return Ok(ReplaceOutcome::Conflicted { server, conflict });
        }
        let entry = &mut children.get_mut(parent_id).unwrap()[idx];
        entry.size = bytes.len() as u64;
        entry.version = format!("{version}+");
        let entry = entry.clone();
        let mut contents = self.contents.lock().unwrap();
        let key = *contents
            .keys()
            .find(|k| **k == id)
            .ok_or_else(|| SourceError::new("not_found", "unknown content", false))?;
        contents.insert(key, bytes);
        self.log.lock().unwrap().push(format!("replace {id}"));
        Ok(ReplaceOutcome::Replaced(entry))
    }

    fn refused(&self, action: &str, what: &str, _err: &SourceError) {
        self.log.lock().unwrap().push(format!("refused {action} {what}"));
    }
}

/// Runs a PowerShell script with `$env:BD_ROOT` and `$env:BD_OUT` set.
fn powershell(root: &Path, out: &Path, script: &str) -> (bool, String) {
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("BD_ROOT", root)
        .env("BD_OUT", out)
        .output()
        .expect("powershell");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text)
}

/// The names in a folder of the root, sorted, as another process sees them.
fn names(root: &Path, out: &Path, sub: &str) -> Vec<String> {
    let script = format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         Get-ChildItem -Name -LiteralPath (Join-Path $env:BD_ROOT '{sub}') | Sort-Object"
    );
    let (ok, text) = powershell(root, out, &script);
    assert!(ok, "listing {sub:?} failed: {text}");
    text.lines()
        .map(|l| l.trim().to_owned())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Copies files of the root to the output folder, from another process.
fn copy_out(root: &Path, out: &Path, pairs: &[(&str, &str)]) {
    let mut script = String::from("$ErrorActionPreference = 'Stop'; ");
    for (from, to) in pairs {
        script.push_str(&format!(
            "Copy-Item -LiteralPath (Join-Path $env:BD_ROOT '{from}') -Destination (Join-Path $env:BD_OUT '{to}'); "
        ));
    }
    let (ok, text) = powershell(root, out, &script);
    assert!(ok, "reading failed: {text}");
}

struct Cleanup(Presentation, PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _guard = REGISTER_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let _ = unregister(&self.0);
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

#[test]
fn a_folder_is_listed_downloaded_on_read_and_follows_the_source() {
    // Under target/: Windows refuses on-demand folders in the temporary folder.
    // `BD_TEST_DIR` moves it, to run the built test on another computer.
    let base = std::env::var_os("BD_TEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from)
        .join(format!("bd-cloudfiles-{}", std::process::id()));
    let root = base.join("root");
    let out = base.join("out");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&out).unwrap();
    let presentation = Presentation {
        provider: "BetterDriveTest".into(),
        account: format!("test-{}", std::process::id()),
        display_name: "BetterDrive test".into(),
        icon: r"%SystemRoot%\system32\imageres.dll,-1043".into(),
        shared_icon: String::new(),
        shared_label: "Shared".into(),
        readonly_icon: String::new(),
        readonly_label: "Read-only".into(),
        version: "0.0.1".into(),
    };
    let _cleanup = Cleanup(presentation.clone(), base.clone());
    let source = Arc::new(Memory::new());
    let wakeups = Arc::new(AtomicUsize::new(0));
    let wakeups_cb = wakeups.clone();
    let mounted = {
        let _guard = REGISTER_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        mount(
            &root,
            &presentation,
            "root",
            source.clone(),
            Some(Arc::new(move || {
                wakeups_cb.fetch_add(1, Ordering::SeqCst);
            })),
        )
        .expect("mount")
    };
    assert_eq!(mounted.path(), root);

    // Listing creates the placeholders, without reading any content.
    assert_eq!(names(&root, &out, ""), ["big.bin", "Docs", "hello.txt"]);
    assert_eq!(
        source.reads.load(Ordering::SeqCst),
        0,
        "a listing must not download anything"
    );
    assert_eq!(
        std::fs::metadata(root.join("big.bin")).unwrap().len(),
        source.content("f-big").len() as u64
    );

    // Reading a file downloads it.
    assert_eq!(names(&root, &out, "Docs"), ["note é.md"]);
    copy_out(
        &root,
        &out,
        &[
            ("hello.txt", "hello.txt"),
            ("big.bin", "big.bin"),
            ("Docs\\note é.md", "note.md"),
        ],
    );
    assert_eq!(std::fs::read(out.join("hello.txt")).unwrap(), source.content("f-hello"));
    assert!(
        std::fs::read(out.join("big.bin")).unwrap() == source.content("f-big"),
        "big.bin differs"
    );
    assert_eq!(std::fs::read(out.join("note.md")).unwrap(), source.content("f-note"));

    // Read-only: a deletion and a rename by someone else are refused.
    let (ok, _) = powershell(
        &root,
        &out,
        "Remove-Item -LiteralPath (Join-Path $env:BD_ROOT 'hello.txt') -ErrorAction Stop",
    );
    assert!(!ok, "the deletion should have been refused");
    let (ok, _) = powershell(
        &root,
        &out,
        "Rename-Item -LiteralPath (Join-Path $env:BD_ROOT 'hello.txt') -NewName 'other.txt' -ErrorAction Stop",
    );
    assert!(!ok, "the rename should have been refused");
    assert!(root.join("hello.txt").exists());

    // The source changes: hello.txt goes, big.bin gets a new content, Docs
    // is renamed, a file and a folder appear.
    let new_big: Vec<u8> = (0..70_000).map(|i| (i % 7) as u8).collect();
    source.children.lock().unwrap().insert(
        "root",
        vec![
            file("f-big", "big.bin", new_big.len(), "v2"),
            folder("d-docs", "Papers"),
            file("f-new", "new.txt", 3, "v1"),
            folder("d-later", "Later"),
        ],
    );
    source
        .contents
        .lock()
        .unwrap()
        .extend([("f-big", new_big.clone()), ("f-new", b"new".to_vec())]);
    source.listed.lock().unwrap().clear();

    let done = mounted.refresh().expect("refresh");
    assert_eq!(
        done,
        Refreshed {
            created: 2,
            updated: 1,
            renamed: 1,
            removed: 1,
            skipped: 0
        }
    );
    // A folder nobody opened is not listed by a refresh.
    assert!(!source.listed.lock().unwrap().iter().any(|id| id == "d-later"));
    assert_eq!(names(&root, &out, ""), ["big.bin", "Later", "new.txt", "Papers"]);
    assert_eq!(names(&root, &out, "Papers"), ["note é.md"]);
    copy_out(&root, &out, &[("big.bin", "big2.bin"), ("new.txt", "new.txt")]);
    assert!(
        std::fs::read(out.join("big2.bin")).unwrap() == new_big,
        "big.bin was not downloaded again"
    );
    assert_eq!(std::fs::read(out.join("new.txt")).unwrap(), b"new");
    // Windows lists the new folder itself when it is opened.
    assert_eq!(names(&root, &out, "Later"), ["deep.txt"]);
    // Nothing left to do.
    assert_eq!(mounted.refresh().expect("second refresh"), Refreshed::default());

    // Changes made in the folder: the source decides, and what it accepts
    // is sent to it. Here it accepts two files only.
    source.log.lock().unwrap().clear();
    source.writable.lock().unwrap().extend(["f-note", "f-deep"]);
    let act = |script: &str| powershell(&root, &out, &format!("$ErrorActionPreference = 'Stop'; {script}"));
    let at = |sub: &str| format!("(Join-Path $env:BD_ROOT '{sub}')");

    let (ok, text) = act(&format!("Remove-Item -LiteralPath {}", at("Papers\\note é.md")));
    assert!(ok, "an allowed deletion failed: {text}");
    assert_eq!(source.log_of(1), ["delete f-note"]);
    assert!(!root.join("Papers").join("note é.md").exists());

    let (ok, _) = act(&format!("Remove-Item -LiteralPath {}", at("new.txt")));
    assert!(!ok, "a deletion the source refuses went through");
    assert!(root.join("new.txt").exists());
    assert_eq!(source.log_of(2)[1], "refused delete new.txt");

    let (ok, text) = act(&format!(
        "Rename-Item -LiteralPath {} -NewName 'deep2.txt'",
        at("Later\\deep.txt")
    ));
    assert!(ok, "an allowed rename failed: {text}");
    assert_eq!(source.log_of(3)[2], "move f-deep to d-later/deep2.txt");

    let (ok, text) = act(&format!(
        "Move-Item -LiteralPath {} -Destination {}",
        at("Later\\deep2.txt"),
        at("Papers")
    ));
    assert!(ok, "an allowed move failed: {text}");
    assert_eq!(source.log_of(4)[3], "move f-deep to d-docs/deep2.txt");
    assert_eq!(names(&root, &out, "Papers"), ["deep2.txt"]);

    let (ok, _) = act(&format!(
        "Move-Item -LiteralPath {} -Destination {}",
        at("big.bin"),
        at("Papers")
    ));
    assert!(!ok, "a move the source refuses went through");
    assert!(root.join("big.bin").exists());
    assert_eq!(source.log_of(5)[4], "refused move big.bin");

    // The folder already matches the source: nothing to refresh.
    assert_eq!(
        mounted.refresh().expect("refresh after local changes"),
        Refreshed::default()
    );

    // What is created or modified in the folder is sent once it is settled.
    // The write folder of this source is Papers.
    source.writable.lock().unwrap().push("d-docs");
    source.log.lock().unwrap().clear();
    let wait_for = |line: &str| {
        for _ in 0..80 {
            mounted.send_local_changes();
            if source.log.lock().unwrap().iter().any(|l| l == line) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        panic!("never saw {line:?}; log: {:?}", source.log.lock().unwrap());
    };
    let write = |sub: &str, text: &str| format!("[IO.File]::WriteAllText({}, '{text}')", at(sub));
    let wakeups_before = wakeups.load(Ordering::SeqCst);
    let (ok, text) = act(&format!(
        "{}; New-Item -ItemType Directory -Path {} | Out-Null; {}; {}",
        write("Papers\\local.txt", "made here"),
        at("Papers\\Sub"),
        write("Papers\\Sub\\inner.txt", "inside"),
        write("outside.txt", "stays here"),
    ));
    assert!(ok, "creating local items failed: {text}");
    wait_for("create_file d-docs/local.txt");
    assert!(
        wakeups.load(Ordering::SeqCst) > wakeups_before,
        "watcher should trigger local wakeup on local edits"
    );
    wait_for("create_folder d-docs/Sub");
    wait_for("create_file d-Sub/inner.txt");
    wait_for("refused create_file outside.txt");
    assert_eq!(source.content("f-local.txt"), b"made here");
    assert_eq!(source.content("f-inner.txt"), b"inside");
    assert_eq!(std::fs::read(root.join("outside.txt")).unwrap(), b"stays here");

    let (ok, text) = act(&write("Papers\\deep2.txt", "changed here"));
    assert!(ok, "modifying a file failed: {text}");
    wait_for("replace f-deep");
    assert_eq!(source.content("f-deep"), b"changed here");
    // The renames and moves above sent no content.
    assert_eq!(
        source
            .log
            .lock()
            .unwrap()
            .iter()
            .filter(|l| l.starts_with("replace"))
            .count(),
        1
    );

    // A change made in place (no new file written over the old one) is sent too.
    let (ok, text) = act(&format!(
        "[IO.File]::AppendAllText({}, ' and more')",
        at("Papers\\deep2.txt")
    ));
    assert!(ok, "appending to a file failed: {text}");
    for round in 0.. {
        mounted.send_local_changes();
        if source.content("f-deep") == b"changed here and more" {
            break;
        }
        assert!(
            round < 80,
            "the appended text never arrived; log: {:?}",
            source.log.lock().unwrap()
        );
        std::thread::sleep(std::time::Duration::from_millis(500));
    }

    // Everything sent is known as in sync: a refresh has nothing to do, and
    // keeps the file the source refused.
    let done = mounted.refresh().expect("refresh after local changes");
    assert_eq!(done, Refreshed::default(), "notes: {:?}", mounted.take_notes());
    assert!(root.join("outside.txt").exists());

    // A deletion that comes from the source is applied here and never sent back.
    let before = source.log.lock().unwrap().len();
    source.take("f-deep");
    let done = mounted.refresh().expect("refresh after a deletion in the source");
    assert_eq!(
        done,
        Refreshed {
            removed: 1,
            ..Refreshed::default()
        }
    );
    std::thread::sleep(std::time::Duration::from_millis(500));
    mounted.send_local_changes();
    assert_eq!(
        source.log.lock().unwrap().len(),
        before,
        "a refresh was sent back to the source"
    );

    // Freeing disk space removes the local content of what is at the source,
    // and the files open again afterwards.
    let (ok, text) = act(&format!("[IO.File]::ReadAllText({})", at("Papers\\local.txt")));
    assert!(ok && text.contains("made here"), "reading a sent file failed: {text}");
    let (files, bytes) = bd_cloudfiles::free_space(&root);
    assert!(
        files >= 1 && bytes >= 9,
        "nothing was freed: {files} files, {bytes} bytes"
    );
    assert!(
        root.join("outside.txt").exists(),
        "a file that was never sent was touched"
    );
    let (ok, text) = act(&format!("[IO.File]::ReadAllText({})", at("Papers\\local.txt")));
    assert!(
        ok && text.contains("made here"),
        "a freed file did not come back: {text}"
    );

    // Explorer-style "Free up space": setting CF_PIN_STATE_UNPINNED from an
    // external process dehydrates the file and clears the unpinned flag.
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_UNPINNED: u32 = 0x0010_0000;
        const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

        let local_path = root.join("Papers").join("local.txt");
        let (ok, text) = act(r#"
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class CfPinTest {
    [DllImport("cldapi.dll")]
    public static extern int CfSetPinState(IntPtr file, int state, uint flags, IntPtr overlapped);
    [DllImport("cldapi.dll")]
    public static extern int CfDehydratePlaceholder(IntPtr file, long offset, long length, uint flags, IntPtr overlapped);
}
'@
$p = Join-Path $env:BD_ROOT 'Papers\local.txt'
$f = [IO.File]::Open($p, [IO.FileMode]::Open, [IO.FileAccess]::ReadWrite, [IO.FileShare]::ReadWrite)
try { [Runtime.InteropServices.Marshal]::ThrowExceptionForHR([CfPinTest]::CfSetPinState($f.SafeFileHandle.DangerousGetHandle(), 2, 0, [IntPtr]::Zero)) }
finally { $f.Dispose() }
"#);
        assert!(ok, "setting unpinned state failed: {text}");
        let mut dehydrated = false;
        for _ in 0..40 {
            mounted.send_local_changes();
            let attrs = std::fs::symlink_metadata(&local_path).unwrap().file_attributes();
            if attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0 && attrs & FILE_ATTRIBUTE_UNPINNED == 0 {
                dehydrated = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        assert!(
            dehydrated,
            "unpinned file stayed hydrated or unpinned; notes: {:?}",
            mounted.take_notes()
        );

        // Re-hydrate and verify direct external CfDehydratePlaceholder succeeds
        // through SyncFilter::dehydrate without deadlocking or rejecting.
        let (ok, text) = act(&format!("[IO.File]::ReadAllText({})", at("Papers\\local.txt")));
        assert!(
            ok && text.contains("made here"),
            "re-hydrating unpinned file failed: {text}"
        );
        let (ok, text) = act(r#"
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class CfDehydrateTest {
    [DllImport("cldapi.dll")]
    public static extern int CfDehydratePlaceholder(IntPtr file, long offset, long length, uint flags, IntPtr overlapped);
}
'@
$p = Join-Path $env:BD_ROOT 'Papers\local.txt'
$f = [IO.File]::Open($p, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::None)
try { [Runtime.InteropServices.Marshal]::ThrowExceptionForHR([CfDehydrateTest]::CfDehydratePlaceholder($f.SafeFileHandle.DangerousGetHandle(), 0, -1, 0, [IntPtr]::Zero)) }
finally { $f.Dispose() }
"#);
        assert!(ok, "external CfDehydratePlaceholder failed: {text}");
        let attrs = std::fs::symlink_metadata(&local_path).unwrap().file_attributes();
        assert_ne!(
            attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            0,
            "file was not dehydrated after external CfDehydratePlaceholder"
        );

        // Concurrent remote + local edit resolves via conflict copy:
        // original placeholder aligns back to server (in-sync), conflict copy
        // appears alongside it, and `refresh()` reports `skipped == 0`.
        // Edit in-place with FileMode::Open (not CREATE_ALWAYS / WriteAllText)
        // so Windows preserves the Cloud Files placeholder mark holding "v1".
        let (ok, text) = act(r#"
$p = Join-Path $env:BD_ROOT 'Papers\local.txt'
$bytes = [Text.Encoding]::UTF8.GetBytes('local conflict edit')
$f = [IO.File]::Open($p, [IO.FileMode]::Open, [IO.FileAccess]::Write)
try {
    $f.Write($bytes, 0, $bytes.Length)
    $f.SetLength($bytes.Length)
    $f.Flush()
} finally {
    $f.Dispose()
}
"#);
        assert!(ok, "writing conflicting local edit failed: {text}");
        {
            let mut children = source.children.lock().unwrap();
            let entry = children
                .get_mut("d-docs")
                .unwrap()
                .iter_mut()
                .find(|e| e.name == "local.txt")
                .unwrap();
            entry.version = "remote-v99".into();
            entry.size = b"server winning bytes".len() as u64;
            let id = entry.id.clone();
            let mut contents = source.contents.lock().unwrap();
            let key = *contents.keys().find(|k| **k == id).unwrap();
            contents.insert(key, b"server winning bytes".to_vec());
        }
        std::thread::sleep(bd_cloudfiles::SETTLE + std::time::Duration::from_millis(400));
        let sent = mounted.send_local_changes();
        assert_eq!(
            sent.replaced,
            1,
            "expected resolved conflict to count as replaced: {sent:?}; notes: {:?}",
            mounted.take_notes()
        );
        assert_eq!(sent.refused, 0, "resolved conflict must not be refused: {sent:?}");
        assert!(
            source
                .log
                .lock()
                .unwrap()
                .iter()
                .any(|l| l == "conflict f-local.txt -> local (conflict PC).txt"),
            "expected ReplaceOutcome::Conflicted path to run; log: {:?}",
            source.log.lock().unwrap()
        );
        assert!(
            bd_cloudfiles::is_placeholder_in_sync(&local_path),
            "conflicted placeholder must be marked in-sync after conflict copy upload"
        );
        let attrs = std::fs::symlink_metadata(&local_path).unwrap().file_attributes();
        assert_ne!(
            attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            0,
            "conflicted unpinned placeholder should be dehydrated back to server version"
        );
        let conflict_path = root.join("Papers").join("local (conflict PC).txt");
        assert!(
            conflict_path.exists(),
            "conflict copy placeholder should appear alongside original; notes: {:?}",
            mounted.take_notes()
        );
        let refreshed = mounted.refresh().expect("refresh after conflict");
        assert_eq!(
            refreshed.skipped, 0,
            "reconcile must not skip resolved conflict placeholder: {refreshed:?}"
        );
        let (ok, text) = act(&format!("[IO.File]::ReadAllText({})", at("Papers\\local.txt")));
        assert!(
            ok && text.trim() == "server winning bytes",
            "original file should hydrate to server winning bytes: {text:?}"
        );
        let (ok, text) = act(&format!(
            "[IO.File]::ReadAllText({})",
            at("Papers\\local (conflict PC).txt")
        ));
        assert!(
            ok && text.trim() == "local conflict edit",
            "conflict copy should hydrate to local conflict edit: {text:?}"
        );
    }

    // A restart or folder import can expose a plain local file and a
    // same-name OneDrive item before the first reconciliation.
    let (ok, text) = act(&write(r"Papers\TBSettings.db", "local"));
    assert!(ok, "writing unmarked database failed: {text}");
    source.children.lock().unwrap().get_mut("d-docs").unwrap().push(file(
        "f-settings",
        "TBSettings.db",
        5,
        "remote-settings",
    ));
    source.contents.lock().unwrap().insert("f-settings", b"cloud".to_vec());
    source.writable.lock().unwrap().push("f-settings");
    let copy = bd_model::names::conflict_name("TBSettings.db", &bd_model::names::computer_name(), 1);
    wait_for(&format!("create_file d-docs/{copy}"));
    assert_eq!(source.content("f-settings"), b"cloud");
    assert_eq!(source.content(&format!("f-{copy}")), b"local");
    let papers = root.join("Papers");
    assert!(bd_cloudfiles::is_placeholder_in_sync(&papers.join("TBSettings.db")));
    assert!(bd_cloudfiles::is_placeholder_in_sync(&papers.join(&copy)));
    let before = source.log.lock().unwrap().len();
    assert_eq!(mounted.refresh().unwrap().skipped, 0);
    mounted.send_local_changes();
    assert_eq!(source.log.lock().unwrap().len(), before, "duplicate conflict upload");
    copy_out(
        &root,
        &out,
        &[
            (r"Papers\TBSettings.db", "server.db"),
            (&format!(r"Papers\{copy}"), "local.db"),
        ],
    );
    assert_eq!(std::fs::read(out.join("server.db")).unwrap(), b"cloud");
    assert_eq!(std::fs::read(out.join("local.db")).unwrap(), b"local");

    drop(mounted);
}
