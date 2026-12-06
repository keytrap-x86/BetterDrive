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
}

fn file(id: &str, name: &str, size: usize, version: &str) -> Entry {
    Entry {
        id: id.into(),
        name: name.into(),
        is_folder: false,
        size: size as u64,
        modified: Some(1_700_000_000),
        version: version.into(),
    }
}

fn folder(id: &str, name: &str) -> Entry {
    Entry { id: id.into(), name: name.into(), is_folder: true, size: 0, modified: None, version: String::new() }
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
        }
    }

    fn content(&self, id: &str) -> Vec<u8> {
        self.contents.lock().unwrap()[id].clone()
    }
}

impl Source for Memory {
    fn children(&self, folder_id: &str) -> Result<Vec<Entry>, String> {
        self.listed.lock().unwrap().push(folder_id.to_owned());
        self.children.lock().unwrap().get(folder_id).cloned().ok_or_else(|| format!("unknown folder {folder_id}"))
    }

    fn read(&self, file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let contents = self.contents.lock().unwrap();
        let content = contents.get(file_id).ok_or_else(|| format!("unknown file {file_id}"))?;
        let end = content.len().min((offset + len) as usize);
        Ok(content[offset as usize..end].to_vec())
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
    let text = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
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
    text.lines().map(|l| l.trim().to_owned()).filter(|l| !l.is_empty()).collect()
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
        let _ = unregister(&self.0);
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

#[test]
fn a_folder_is_listed_downloaded_on_read_and_follows_the_source() {
    // Under target/: Windows refuses on-demand folders in the temporary folder.
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("bd-cloudfiles-{}", std::process::id()));
    let root = base.join("root");
    let out = base.join("out");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&out).unwrap();
    let presentation = Presentation {
        provider: "BetterDriveTest".into(),
        account: format!("test-{}", std::process::id()),
        display_name: "BetterDrive test".into(),
        icon: r"%SystemRoot%\system32\imageres.dll,-1043".into(),
        version: "0.0.1".into(),
    };
    let _cleanup = Cleanup(presentation.clone(), base.clone());
    let source = Arc::new(Memory::new());
    let mounted = mount(&root, &presentation, "root", source.clone()).expect("mount");
    assert_eq!(mounted.path(), root);

    // Listing creates the placeholders, without reading any content.
    assert_eq!(names(&root, &out, ""), ["big.bin", "Docs", "hello.txt"]);
    assert_eq!(source.reads.load(Ordering::SeqCst), 0, "a listing must not download anything");
    assert_eq!(std::fs::metadata(root.join("big.bin")).unwrap().len(), source.content("f-big").len() as u64);

    // Reading a file downloads it.
    assert_eq!(names(&root, &out, "Docs"), ["note é.md"]);
    copy_out(&root, &out, &[("hello.txt", "hello.txt"), ("big.bin", "big.bin"), ("Docs\\note é.md", "note.md")]);
    assert_eq!(std::fs::read(out.join("hello.txt")).unwrap(), source.content("f-hello"));
    assert!(std::fs::read(out.join("big.bin")).unwrap() == source.content("f-big"), "big.bin differs");
    assert_eq!(std::fs::read(out.join("note.md")).unwrap(), source.content("f-note"));

    // Read-only: a deletion and a rename by someone else are refused.
    let (ok, _) =
        powershell(&root, &out, "Remove-Item -LiteralPath (Join-Path $env:BD_ROOT 'hello.txt') -ErrorAction Stop");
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
    source.contents.lock().unwrap().extend([("f-big", new_big.clone()), ("f-new", b"new".to_vec())]);
    source.listed.lock().unwrap().clear();

    let done = mounted.refresh().expect("refresh");
    assert_eq!(done, Refreshed { created: 2, updated: 1, renamed: 1, removed: 1, skipped: 0 });
    // A folder nobody opened is not listed by a refresh.
    assert!(!source.listed.lock().unwrap().iter().any(|id| id == "d-later"));
    assert_eq!(names(&root, &out, ""), ["big.bin", "Later", "new.txt", "Papers"]);
    assert_eq!(names(&root, &out, "Papers"), ["note é.md"]);
    copy_out(&root, &out, &[("big.bin", "big2.bin"), ("new.txt", "new.txt")]);
    assert!(std::fs::read(out.join("big2.bin")).unwrap() == new_big, "big.bin was not downloaded again");
    assert_eq!(std::fs::read(out.join("new.txt")).unwrap(), b"new");
    // Windows lists the new folder itself when it is opened.
    assert_eq!(names(&root, &out, "Later"), ["deep.txt"]);
    // Nothing left to do.
    assert_eq!(mounted.refresh().expect("second refresh"), Refreshed::default());

    drop(mounted);
}
