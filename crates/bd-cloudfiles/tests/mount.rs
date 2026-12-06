//! A real on-demand folder on Windows, served from memory.
//!
//! The folder is used from other processes (PowerShell), as a person would
//! from File Explorer: Windows does not call a provider for its own accesses.
#![cfg(windows)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use bd_cloudfiles::{mount, unregister, Entry, Presentation, Source, CHUNK};

struct Memory {
    children: HashMap<&'static str, Vec<Entry>>,
    contents: HashMap<&'static str, Vec<u8>>,
    reads: AtomicUsize,
}

fn file(id: &str, name: &str, size: usize) -> Entry {
    Entry {
        id: id.into(),
        name: name.into(),
        is_folder: false,
        size: size as u64,
        modified: Some(1_700_000_000),
    }
}

fn folder(id: &str, name: &str) -> Entry {
    Entry {
        id: id.into(),
        name: name.into(),
        is_folder: true,
        size: 0,
        modified: None,
    }
}

impl Memory {
    fn new() -> Self {
        let hello = b"hello from the source".to_vec();
        // Larger than two transfers, and not a multiple of 4 KiB.
        let big: Vec<u8> = (0..CHUNK as usize * 2 + 4321)
            .map(|i| (i * 31 % 251) as u8)
            .collect();
        let note = "résumé — note".as_bytes().to_vec();
        Self {
            children: HashMap::from([
                (
                    "root",
                    vec![
                        file("f-hello", "hello.txt", hello.len()),
                        file("f-big", "big.bin", big.len()),
                        folder("d-docs", "Docs"),
                    ],
                ),
                ("d-docs", vec![file("f-note", "note é.md", note.len())]),
            ]),
            contents: HashMap::from([("f-hello", hello), ("f-big", big), ("f-note", note)]),
            reads: AtomicUsize::new(0),
        }
    }
}

impl Source for Memory {
    fn children(&self, folder_id: &str) -> Result<Vec<Entry>, String> {
        self.children
            .get(folder_id)
            .cloned()
            .ok_or_else(|| format!("unknown folder {folder_id}"))
    }

    fn read(&self, file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        let content = self
            .contents
            .get(file_id)
            .ok_or_else(|| format!("unknown file {file_id}"))?;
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
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    (output.status.success(), text)
}

struct Cleanup(Presentation, PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        let _ = unregister(&self.0);
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

#[test]
fn a_folder_is_listed_and_files_are_downloaded_when_read() {
    // Under target/: Windows refuses on-demand folders in the temporary folder.
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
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
        version: "0.0.1".into(),
    };
    let _cleanup = Cleanup(presentation.clone(), base.clone());
    let source = Arc::new(Memory::new());
    let mounted = mount(&root, &presentation, "root", source.clone()).expect("mount");
    assert_eq!(mounted.path(), root);

    // Listing creates the placeholders, without reading any content.
    let (ok, names) = powershell(
        &root,
        &out,
        "Get-ChildItem -Name -LiteralPath $env:BD_ROOT | Sort-Object",
    );
    assert!(ok, "listing failed: {names}");
    let names: Vec<&str> = names
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(names, ["big.bin", "Docs", "hello.txt"]);
    assert_eq!(
        source.reads.load(Ordering::SeqCst),
        0,
        "a listing must not download anything"
    );
    assert_eq!(
        std::fs::metadata(root.join("big.bin")).unwrap().len(),
        source.contents["f-big"].len() as u64
    );

    // Reading a file downloads it.
    let (ok, text) = powershell(
        &root,
        &out,
        "$ErrorActionPreference = 'Stop'; \
         Copy-Item -LiteralPath (Join-Path $env:BD_ROOT 'hello.txt') -Destination (Join-Path $env:BD_OUT 'hello.txt'); \
         Copy-Item -LiteralPath (Join-Path $env:BD_ROOT 'big.bin') -Destination (Join-Path $env:BD_OUT 'big.bin'); \
         Get-ChildItem -LiteralPath (Join-Path $env:BD_ROOT 'Docs') | ForEach-Object { Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $env:BD_OUT 'note.md') }",
    );
    assert!(ok, "reading failed: {text}");
    assert_eq!(
        std::fs::read(out.join("hello.txt")).unwrap(),
        source.contents["f-hello"]
    );
    assert!(
        std::fs::read(out.join("big.bin")).unwrap() == source.contents["f-big"],
        "big.bin differs"
    );
    assert_eq!(
        std::fs::read(out.join("note.md")).unwrap(),
        source.contents["f-note"]
    );
    assert!(root.join("Docs").join("note é.md").exists());

    // Read-only: a deletion and a rename are refused, the items stay.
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

    drop(mounted);
}
