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

use bd_cloudfiles::{mount, unregister, Entry, Presentation, Refreshed, Source, CHUNK};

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
        shared: false,
        read_only: false,
        locked: false,
        can_add: true,
        can_edit: true,
        can_delete: true,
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
        shared: false,
        read_only: false,
        locked: false,
        can_add: true,
        can_edit: true,
        can_delete: true,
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

    fn allowed(&self, id: &str) -> Result<(), String> {
        if self.writable.lock().unwrap().contains(&id) {
            Ok(())
        } else {
            Err("outside the write folder".into())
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

    fn check_delete(&self, id: &str) -> Result<(), String> {
        self.allowed(id)
    }

    fn delete(&self, id: &str) -> Result<(), String> {
        self.allowed(id)?;
        self.take(id);
        self.log.lock().unwrap().push(format!("delete {id}"));
        Ok(())
    }

    fn check_move(&self, id: &str, _parent_id: &str, _name: &str) -> Result<(), String> {
        self.allowed(id)
    }

    fn move_item(&self, id: &str, parent_id: &str, name: &str) -> Result<(), String> {
        self.allowed(id)?;
        let mut entry = self.take(id).ok_or("unknown item")?;
        entry.name = name.to_owned();
        let mut children = self.children.lock().unwrap();
        let parent = children
            .iter_mut()
            .find(|(folder, _)| **folder == parent_id)
            .ok_or("unknown folder")?;
        parent.1.push(entry);
        self.log
            .lock()
            .unwrap()
            .push(format!("move {id} to {parent_id}/{name}"));
        Ok(())
    }

    fn create_folder(&self, parent_id: &str, name: &str) -> Result<Entry, String> {
        self.allowed(parent_id)?;
        let id: &'static str = Box::leak(format!("d-{name}").into_boxed_str());
        let entry = folder(id, name);
        let mut children = self.children.lock().unwrap();
        children
            .iter_mut()
            .find(|(f, _)| **f == parent_id)
            .ok_or("unknown folder")?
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

    fn create_file(&self, parent_id: &str, name: &str, content: &Path) -> Result<Entry, String> {
        self.allowed(parent_id)?;
        let bytes = std::fs::read(content).map_err(|e| e.to_string())?;
        let id: &'static str = Box::leak(format!("f-{name}").into_boxed_str());
        let entry = file(id, name, bytes.len(), "v1");
        let mut children = self.children.lock().unwrap();
        children
            .iter_mut()
            .find(|(f, _)| **f == parent_id)
            .ok_or("unknown folder")?
            .1
            .push(entry.clone());
        self.contents.lock().unwrap().insert(id, bytes);
        self.writable.lock().unwrap().push(id);
        self.log.lock().unwrap().push(format!("create_file {parent_id}/{name}"));
        Ok(entry)
    }

    fn replace(&self, id: &str, version: &str, content: &Path) -> Result<Entry, String> {
        self.allowed(id)?;
        let bytes = std::fs::read(content).map_err(|e| e.to_string())?;
        let mut children = self.children.lock().unwrap();
        let entry = children
            .values_mut()
            .flatten()
            .find(|e| e.id == id)
            .ok_or("unknown item")?;
        entry.size = bytes.len() as u64;
        entry.version = format!("{version}+");
        let entry = entry.clone();
        let mut contents = self.contents.lock().unwrap();
        let key = *contents.keys().find(|k| **k == id).ok_or("unknown content")?;
        contents.insert(key, bytes);
        self.log.lock().unwrap().push(format!("replace {id}"));
        Ok(entry)
    }

    fn refused(&self, action: &str, what: &str, _reason: &str) {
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

/// Serializes Windows Cloud Files sync root registration/unregistration across
/// tests in this binary: `StorageProviderSyncRootManager::Register` can fail
/// with `0x80070490` when two tests register concurrently in the same process.
static MOUNT_TEST_LOCK: Mutex<()> = Mutex::new(());

struct Cleanup(Presentation, PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = unregister(&self.0);
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

#[test]
fn a_folder_is_listed_downloaded_on_read_and_follows_the_source() {
    let _guard = MOUNT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
    let mounted = mount(&root, &presentation, "root", source.clone()).expect("mount");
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
    let (ok, text) = act(&format!(
        "{}; New-Item -ItemType Directory -Path {} | Out-Null; {}; {}",
        write("Papers\\local.txt", "made here"),
        at("Papers\\Sub"),
        write("Papers\\Sub\\inner.txt", "inside"),
        write("outside.txt", "stays here"),
    ));
    assert!(ok, "creating local items failed: {text}");
    wait_for("create_file d-docs/local.txt");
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
        let (ok, text) = act(
            r#"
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
"#,
        );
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
        assert!(ok && text.contains("made here"), "re-hydrating unpinned file failed: {text}");
        let (ok, text) = act(
            r#"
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
"#,
        );
        assert!(ok, "external CfDehydratePlaceholder failed: {text}");
        let attrs = std::fs::symlink_metadata(&local_path).unwrap().file_attributes();
        assert_ne!(
            attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            0,
            "file was not dehydrated after external CfDehydratePlaceholder"
        );
    }

    drop(mounted);
}

#[test]
fn refresh_folders_reconciles_only_affected_folders() {
    let _guard = MOUNT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = std::env::var_os("BD_TEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from)
        .join(format!("bd-cloudfiles-inc-{}", std::process::id()));
    let root = base.join("root");
    let out = base.join("out");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&out).unwrap();
    let presentation = Presentation {
        provider: "BetterDriveTestInc".into(),
        account: format!("test-inc-{}", std::process::id()),
        display_name: "BetterDrive inc test".into(),
        icon: r"%SystemRoot%\system32\imageres.dll,-1043".into(),
        shared_icon: String::new(),
        shared_label: "Shared".into(),
        readonly_icon: String::new(),
        readonly_label: "Read-only".into(),
        version: "0.0.1".into(),
    };
    let _cleanup = Cleanup(presentation.clone(), base.clone());

    let source = Arc::new(Memory {
        children: Mutex::new(HashMap::from([
            (
                "root",
                vec![
                    folder("d-a", "FolderA"),
                    folder("d-b", "FolderB"),
                    folder("d-sibling", "Sibling"),
                    folder("d-unopened", "Unopened"),
                ],
            ),
            (
                "d-a",
                vec![
                    file("f-a1", "a1.txt", 2, "v1"),
                    file("f-move", "move.txt", 4, "v1"),
                    file("f-del", "del.txt", 3, "v1"),
                ],
            ),
            ("d-b", vec![file("f-b1", "b1.txt", 2, "v1")]),
            ("d-sibling", vec![file("f-sib", "sib.txt", 3, "v1")]),
            ("d-unopened", vec![folder("d-nested", "Nested")]),
            ("d-nested", vec![file("f-nested", "nested.txt", 6, "v1")]),
        ])),
        contents: Mutex::new(HashMap::from([
            ("f-a1", b"a1".to_vec()),
            ("f-move", b"move".to_vec()),
            ("f-del", b"del".to_vec()),
            ("f-b1", b"b1".to_vec()),
            ("f-sib", b"sib".to_vec()),
            ("f-nested", b"nested".to_vec()),
        ])),
        reads: AtomicUsize::new(0),
        listed: Mutex::new(Vec::new()),
        writable: Mutex::new(Vec::new()),
        log: Mutex::new(Vec::new()),
    });

    let mounted = mount(&root, &presentation, "root", source.clone()).expect("mount");

    // List root, FolderA, FolderB, and Sibling — deliberately leave Unopened unexpanded.
    assert_eq!(names(&root, &out, ""), ["FolderA", "FolderB", "Sibling", "Unopened"]);
    assert_eq!(names(&root, &out, "FolderA"), ["a1.txt", "del.txt", "move.txt"]);
    assert_eq!(names(&root, &out, "FolderB"), ["b1.txt"]);
    assert_eq!(names(&root, &out, "Sibling"), ["sib.txt"]);

    // 1. File create, update, rename, delete in FolderA + cross-folder move from FolderA to FolderB.
    {
        let mut ch = source.children.lock().unwrap();
        ch.insert(
            "d-a",
            vec![
                file("f-a1", "a1-renamed.txt", 5, "v2"),
                file("f-new", "created.txt", 3, "v1"),
            ],
        );
        ch.insert(
            "d-b",
            vec![
                file("f-b1", "b1.txt", 2, "v1"),
                file("f-move", "move.txt", 4, "v1"),
            ],
        );
    }
    source
        .contents
        .lock()
        .unwrap()
        .extend([("f-a1", b"a1-v2".to_vec()), ("f-new", b"new".to_vec())]);
    source.listed.lock().unwrap().clear();

    // Include an unlisted descendant target (Unopened\Nested) to verify it is skipped
    // without materializing Unopened.
    let targets = vec![
        (root.join("FolderA"), "d-a".to_owned()),
        (root.join("FolderB"), "d-b".to_owned()),
        (root.join("Unopened").join("Nested"), "d-nested".to_owned()),
    ];
    let done = mounted.refresh_folders(&targets).expect("refresh_folders");
    assert_eq!(
        done,
        Refreshed {
            created: 2, // created.txt in FolderA, move.txt in FolderB
            updated: 1, // a1.txt -> v2
            renamed: 1, // a1.txt -> a1-renamed.txt
            removed: 2, // del.txt and move.txt removed from FolderA
            skipped: 0,
        }
    );

    // Regression assertion: Source::children must be called ONLY for FolderA and FolderB —
    // never for root, untouched Sibling, or unexpanded Unopened/Nested.
    let mut called = source.listed.lock().unwrap().clone();
    called.sort();
    assert_eq!(
        called,
        vec!["d-a".to_owned(), "d-b".to_owned()],
        "refresh_folders must only query Source::children for affected listed folders"
    );

    // Verify disk state after incremental refresh.
    assert_eq!(names(&root, &out, "FolderA"), ["a1-renamed.txt", "created.txt"]);
    assert_eq!(names(&root, &out, "FolderB"), ["b1.txt", "move.txt"]);
    assert_eq!(names(&root, &out, "Sibling"), ["sib.txt"]);
    copy_out(&root, &out, &[("FolderA\\a1-renamed.txt", "a1-renamed.txt")]);
    assert_eq!(std::fs::read(out.join("a1-renamed.txt")).unwrap(), b"a1-v2");

    drop(mounted);
}

#[test]
#[ignore = "benchmark: run manually on Windows with --ignored --nocapture"]
fn bench_refresh_vs_refresh_folders_200_folders() {
    use std::time::Instant;

    let _guard = MOUNT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let base = std::env::var_os("BD_TEST_DIR")
        .map_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")), PathBuf::from)
        .join(format!("bd-cloudfiles-bench-{}", std::process::id()));
    let root = base.join("root");
    let out = base.join("out");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&out).unwrap();
    let presentation = Presentation {
        provider: "BetterDriveBench".into(),
        account: format!("bench-{}", std::process::id()),
        display_name: "BetterDrive bench".into(),
        icon: r"%SystemRoot%\system32\imageres.dll,-1043".into(),
        shared_icon: String::new(),
        shared_label: "Shared".into(),
        readonly_icon: String::new(),
        readonly_label: "Read-only".into(),
        version: "0.0.1".into(),
    };
    let _cleanup = Cleanup(presentation.clone(), base.clone());

    let mut children: HashMap<&'static str, Vec<Entry>> = HashMap::new();
    let mut contents: HashMap<&'static str, Vec<u8>> = HashMap::new();
    let mut root_entries = Vec::with_capacity(200);
    for i in 0..200 {
        let dir_id: &'static str = Box::leak(format!("d-{i:03}").into_boxed_str());
        let dir_name = format!("Dir{i:03}");
        root_entries.push(folder(dir_id, &dir_name));
        let file_id: &'static str = Box::leak(format!("f-{i:03}").into_boxed_str());
        children.insert(dir_id, vec![file(file_id, "file.txt", 4, "v1")]);
        contents.insert(file_id, b"data".to_vec());
    }
    children.insert("root", root_entries);

    let source = Arc::new(Memory {
        children: Mutex::new(children),
        contents: Mutex::new(contents),
        reads: AtomicUsize::new(0),
        listed: Mutex::new(Vec::new()),
        writable: Mutex::new(Vec::new()),
        log: Mutex::new(Vec::new()),
    });

    let mounted = mount(&root, &presentation, "root", source.clone()).expect("mount");

    // Materialize all 200 folders via a single PowerShell loop.
    let (ok, text) = powershell(
        &root,
        &out,
        "Get-ChildItem -Directory -LiteralPath $env:BD_ROOT | ForEach-Object { Get-ChildItem -LiteralPath $_.FullName | Out-Null }",
    );
    assert!(ok, "listing 200 folders failed: {text}");

    // Mutate 1 file in Dir000 and time full Mount::refresh.
    source
        .children
        .lock()
        .unwrap()
        .insert("d-000", vec![file("f-000", "file.txt", 5, "v2")]);
    source.contents.lock().unwrap().insert("f-000", b"data2".to_vec());
    source.listed.lock().unwrap().clear();
    let t_full = Instant::now();
    let full_done = mounted.refresh().expect("full refresh");
    let full_elapsed = t_full.elapsed();
    let full_calls = source.listed.lock().unwrap().len();
    assert_eq!(full_done.updated, 1);

    // Mutate 1 file in Dir000 again and time incremental Mount::refresh_folders.
    source
        .children
        .lock()
        .unwrap()
        .insert("d-000", vec![file("f-000", "file.txt", 5, "v3")]);
    source.contents.lock().unwrap().insert("f-000", b"data3".to_vec());
    source.listed.lock().unwrap().clear();
    let t_inc = Instant::now();
    let inc_done = mounted
        .refresh_folders(&[(root.join("Dir000"), "d-000".to_owned())])
        .expect("incremental refresh");
    let inc_elapsed = t_inc.elapsed();
    let inc_calls = source.listed.lock().unwrap().len();
    assert_eq!(inc_done.updated, 1);
    assert_eq!(inc_calls, 1);
    assert!(full_calls >= 201);

    eprintln!(
        "200-folder benchmark: full refresh = {:?} ({full_calls} Source::children calls), \
         incremental refresh_folders = {:?} ({inc_calls} Source::children calls)",
        full_elapsed, inc_elapsed
    );

    drop(mounted);
}
