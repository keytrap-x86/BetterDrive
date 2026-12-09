//! Windows adapter: shows a drive in File Explorer as on-demand files.
//!
//! Windows (Cloud Files API) works like File Provider on macOS: the system
//! asks what a folder contains when someone opens it, and asks for a file's
//! bytes when someone reads it. A [`Source`] answers both questions; this
//! crate turns the answers into placeholders and downloads.
//!
//! Deletions, renames and moves made in the folder are put to the source
//! first: it accepts or refuses each one, and a refused change does not
//! happen locally either. A source that does not implement them is read-only.
//!
//! The types below build everywhere; `mount` exists on Windows only.

/// A child of a folder, as the source describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Identifier of the item in the source. Stored in the placeholder, and
    /// handed back to [`Source::children`] and [`Source::read`].
    pub id: String,
    pub name: String,
    pub is_folder: bool,
    pub size: u64,
    /// Last modification, in seconds since the Unix epoch.
    pub modified: Option<i64>,
    /// Changes when the content changes: a file whose version differs from
    /// the one seen before is downloaded again the next time it is read.
    pub version: String,
    /// Expected `quickXorHash` from OneDrive for full-file download verification.
    pub hash: Option<String>,
    /// True when the item is shared on OneDrive/SharePoint (renders the
    /// native Shared icon badge in Explorer / Finder).
    pub shared: bool,
    /// True when the signed-in user does not have write/add permission on this item.
    pub read_only: bool,
    /// True when blocked by a SharePoint checkout lock or library `ForceCheckout` policy.
    pub locked: bool,
    /// True when the user can create children inside this folder (`AddListItems`).
    pub can_add: bool,
    /// True when the user can edit, rename, or move this item (`EditListItems`).
    pub can_edit: bool,
    /// True when the user can delete this item (`DeleteListItems`).
    pub can_delete: bool,
    /// Precomputed effective writability (combining item permissions and active write scope).
    /// `None` means the source did not precompute it, so adapters fall back to probing.
    pub writable: Option<bool>,
}

/// Joins `entry.name` onto `dir` only if `entry.name` is a single safe path component.
pub fn safe_entry_path(dir: &std::path::Path, entry: &Entry) -> Option<std::path::PathBuf> {
    bd_model::names::is_safe_filename(&entry.name).then(|| dir.join(&entry.name))
}

/// What a placeholder remembers of its item: identifier, version, and compact
/// metadata flags (`s` = shared, `r` = read-only, `l` = locked).
pub fn mark(entry: &Entry) -> Vec<u8> {
    let mut flags = String::new();
    if entry.shared {
        flags.push('s');
    }
    if entry.read_only {
        flags.push('r');
    }
    if entry.locked {
        flags.push('l');
    }
    if flags.is_empty() {
        format!("{}\n{}", entry.id, entry.version).into_bytes()
    } else {
        format!("{}\n{}\n{flags}", entry.id, entry.version).into_bytes()
    }
}

/// The identifier and the version written by [`mark`].
pub fn read_mark(mark: &[u8]) -> Option<(&str, &str)> {
    let text = std::str::from_utf8(mark).ok()?;
    let (id, rest) = text.split_once('\n').unwrap_or((text, ""));
    let version = rest.split_once('\n').map_or(rest, |(v, _)| v);
    Some((id, version))
}

fn mark_flags(mark: &[u8]) -> &str {
    std::str::from_utf8(mark)
        .ok()
        .and_then(|t| t.split('\n').nth(2))
        .unwrap_or("")
}

/// Whether [`mark`] recorded this item as shared (supports legacy `"1"` and `"s"`).
pub fn read_mark_shared(mark: &[u8]) -> bool {
    let f = mark_flags(mark);
    f == "1" || f.contains('s')
}

/// Whether [`mark`] recorded this item as read-only.
pub fn read_mark_read_only(mark: &[u8]) -> bool {
    mark_flags(mark).contains('r')
}

/// Whether [`mark`] recorded this item as checkout-locked.
pub fn read_mark_locked(mark: &[u8]) -> bool {
    mark_flags(mark).contains('l')
}

/// Callback invoked when local changes are detected so the mount engine
/// can wake up immediately without polling or triggering remote folder walks.
pub type Wakeup = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Explicit error classification returned by [`Source`] write and check operations
/// so concurrent upload workers never mix thread-local error codes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceError {
    /// Machine-readable classification code (e.g. `"network"`, `"read_only"`, `"access_denied"`).
    pub code: &'static str,
    /// Human-readable reason for logs and refusal notices.
    pub message: String,
    /// True when the error is transient (no network, expired sign-in, busy store)
    /// and worth retrying later rather than refusing permanently.
    pub passing: bool,
}

impl SourceError {
    pub fn new(code: &'static str, message: impl Into<String>, passing: bool) -> Self {
        Self {
            code,
            message: message.into(),
            passing,
        }
    }

    pub fn refused(message: impl Into<String>) -> Self {
        Self::new("rejected", message, false)
    }

    pub fn passing(message: impl Into<String>) -> Self {
        Self::new("network", message, true)
    }
}

impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SourceError {}

/// Result of replacing a file's content in the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplaceOutcome {
    /// The local bytes replaced the remote file cleanly.
    Replaced(Entry),
    /// A version conflict was resolved by keeping the server's version under
    /// the original name and uploading the local bytes as `conflict`.
    Conflicted { server: Entry, conflict: Entry },
}

/// What `Mount::send_local_changes` / `Mount::dispatch_local_changes` sent to the source.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Sent {
    pub created: usize,
    pub replaced: usize,
    /// Refused by the source; the items stay local.
    pub refused: usize,
    /// Still being written or in use: tried again at the next call.
    pub waiting: usize,
    /// Earliest remaining settle or retry delay among waiting items, so the
    /// mount engine can schedule an exact wake-up timer instead of waiting for
    /// the next periodic tick.
    pub next_ready_in: Option<std::time::Duration>,
}

impl Sent {
    /// Records a waiting item whose settle/retry window expires in `remaining`,
    /// tightening [`Sent::next_ready_in`] to the earliest pending deadline.
    pub fn wait_until(&mut self, remaining: std::time::Duration) {
        self.waiting += 1;
        self.next_ready_in = Some(match self.next_ready_in {
            Some(prev) => prev.min(remaining),
            None => remaining,
        });
    }

    /// Merges counts and earliest wake-up deadline from `other` into `self`.
    pub fn merge(&mut self, other: Sent) {
        self.created += other.created;
        self.replaced += other.replaced;
        self.refused += other.refused;
        self.waiting += other.waiting;
        if let Some(delay) = other.next_ready_in {
            self.next_ready_in = Some(match self.next_ready_in {
                Some(prev) => prev.min(delay),
                None => delay,
            });
        }
    }
}

/// What `Mount::refresh` changed in the folder.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Refreshed {
    pub created: usize,
    pub updated: usize,
    pub renamed: usize,
    pub removed: usize,
    /// Items left as they were because Windows refused the change (file in use…).
    pub skipped: usize,
}

/// Where the tree and the contents come from. Called from Windows' own
/// threads, several at a time.
pub trait Source: Send + Sync + 'static {
    /// Every child of a folder.
    fn children(&self, folder_id: &str) -> Result<Vec<Entry>, String>;
    /// A single child of a folder by name (case-insensitive).
    fn child(&self, folder_id: &str, name: &str) -> Result<Option<Entry>, String> {
        let wanted = name.to_lowercase();
        Ok(self
            .children(folder_id)?
            .into_iter()
            .find(|e| e.name.to_lowercase() == wanted))
    }
    /// Optional metadata & permissions for the drive root folder itself.
    fn root_entry(&self) -> Option<Entry> {
        None
    }
    /// `len` bytes of a file starting at `offset` (fewer only at its end).
    fn read(&self, file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String>;

    /// Reads `[start, end)` in `CHUNK`-sized slices, invoking `on_chunk(offset, bytes)`
    /// strictly in ascending offset order. Network-backed implementations can override
    /// this to pipeline chunk fetches concurrently while still delivering chunks in order.
    fn read_chunks(
        &self,
        file_id: &str,
        start: u64,
        end: u64,
        on_chunk: &mut dyn FnMut(u64, Vec<u8>) -> Result<(), String>,
    ) -> Result<(), String> {
        for (offset, len) in chunks(start, end) {
            let bytes = self.read(file_id, offset, len)?;
            on_chunk(offset, bytes)?;
        }
        Ok(())
    }

    /// May this item be deleted? Asked before Windows deletes it locally;
    /// an error is a refusal and nothing happens.
    fn check_delete(&self, _id: &str) -> Result<(), SourceError> {
        Err(SourceError::new("read_only", "read-only", false))
    }
    /// The item was deleted locally: delete it in the source.
    fn delete(&self, _id: &str) -> Result<(), SourceError> {
        Err(SourceError::new("read_only", "read-only", false))
    }
    /// May this item take this name in this folder? Asked before Windows
    /// renames or moves it locally.
    fn check_move(&self, _id: &str, _parent_id: &str, _name: &str) -> Result<(), SourceError> {
        Err(SourceError::new("read_only", "read-only", false))
    }
    /// The item was renamed or moved locally: do the same in the source.
    fn move_item(&self, _id: &str, _parent_id: &str, _name: &str) -> Result<(), SourceError> {
        Err(SourceError::new("read_only", "read-only", false))
    }
    /// A folder was created locally: create it in the source.
    fn create_folder(&self, _parent_id: &str, _name: &str) -> Result<Entry, SourceError> {
        Err(SourceError::new("read_only", "read-only", false))
    }
    /// A file was created locally: send it to the source. Never overwrites.
    fn create_file(&self, _parent_id: &str, _name: &str, _content: &std::path::Path) -> Result<Entry, SourceError> {
        Err(SourceError::new("read_only", "read-only", false))
    }
    /// A file was modified locally: send its new content, if the source
    /// still holds the version the change started from. On a version conflict,
    /// the source resolves it by preserving the server item and uploading a
    /// conflict copy, returning [`ReplaceOutcome::Conflicted`].
    fn replace(&self, _id: &str, _version: &str, _content: &std::path::Path) -> Result<ReplaceOutcome, SourceError> {
        Err(SourceError::new("read_only", "read-only", false))
    }
    /// May a file or folder with this name be created in this folder? For
    /// adapters that can refuse a creation before it happens.
    fn check_create(&self, _parent_id: &str, _name: &str) -> Result<(), SourceError> {
        Err(SourceError::new("read_only", "read-only", false))
    }
    /// May this file receive new content?
    fn check_replace(&self, _id: &str) -> Result<(), SourceError> {
        Err(SourceError::new("read_only", "read-only", false))
    }
    /// Is this the name of a file that stays on this computer and is never
    /// sent (system and temporary files, the person's exclusions)?
    fn stays_local(&self, _name: &str) -> bool {
        false
    }
    /// Is this item (identified by its parent folder ID and name) excluded from
    /// syncing by basename or relative-path exclusion rules?
    fn stays_local_in(&self, _parent_id: &str, name: &str) -> bool {
        self.stays_local(name)
    }
    /// Told when a change is refused, or fails after Windows applied it.
    fn refused(&self, _action: &str, _what: &str, _err: &SourceError) {}
}

/// How the folder is presented by Windows.
#[derive(Debug, Clone)]
pub struct Presentation {
    /// Provider name, part of the registration's identity (no `!`).
    pub provider: String,
    /// Account, part of the registration's identity (no `!`).
    pub account: String,
    /// Name shown in File Explorer's navigation pane.
    pub display_name: String,
    /// Icon resource, for example `C:\path\app.exe,0`.
    pub icon: String,
    /// Icon resource for the Shared badge in Explorer's Status column, e.g. `C:\path\app.exe,-2`.
    pub shared_icon: String,
    /// Localized label/tooltip for the Shared badge (e.g. `"Shared"` / `"Partagé"`).
    pub shared_label: String,
    /// Icon resource for the Read-only padlock badge in Explorer's Status column, e.g. `C:\path\app.exe,-9`.
    pub readonly_icon: String,
    /// Localized label/tooltip for the Read-only badge (e.g. `"Read-only"` / `"Lecture seule"`).
    pub readonly_label: String,
    pub version: String,
}

/// The size of one transfer to Windows. A multiple of 4 KiB, as required.
pub const CHUNK: u64 = 1024 * 1024;

/// Splits a byte range into the pieces handed to Windows one at a time.
pub fn chunks(start: u64, end: u64) -> impl Iterator<Item = (u64, u64)> {
    let mut at = start;
    std::iter::from_fn(move || {
        (at < end).then(|| {
            let len = CHUNK.min(end - at);
            at += len;
            (at - len, len)
        })
    })
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod move_queue;
pub mod pool;
pub mod takeover;

#[cfg(windows)]
mod acl_win;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use crate::acl_win::clear_all_readonly_state;
#[cfg(windows)]
pub use crate::windows::{
    disk_usage, free_space, free_space_with_progress, is_placeholder_in_sync, is_registered, mount, unregister, Error,
    Mount,
};

/// A file is left alone until it has not been written for this long.
pub const SETTLE: std::time::Duration = std::time::Duration::from_millis(400);

/// Reads every file under `root` to its end, which downloads the ones kept
/// online only. Must run in another process than the one serving the folder:
/// Windows does not call a provider for its own reads. Returns files and bytes read.
pub fn read_everything(root: &std::path::Path) -> (u64, u64) {
    let never = std::sync::atomic::AtomicBool::new(false);
    read_everything_with_progress(root, &never, |_, _, _| {})
}

/// Like [`read_everything`], stopping promptly between chunks/files when `cancel` becomes `true`.
pub fn read_everything_cancellable(root: &std::path::Path, cancel: &std::sync::atomic::AtomicBool) -> (u64, u64) {
    read_everything_with_progress(root, cancel, |_, _, _| {})
}

/// Like [`read_everything_cancellable`], reporting `(files_done, bytes_done, current_file_name)`
/// as files and chunks are read.
pub fn read_everything_with_progress(
    root: &std::path::Path,
    cancel: &std::sync::atomic::AtomicBool,
    mut on_progress: impl FnMut(u64, u64, &str),
) -> (u64, u64) {
    use std::io::Read as _;
    use std::sync::atomic::Ordering;
    let mut done = (0u64, 0u64);
    let mut folders = vec![root.to_owned()];
    let mut buffer = vec![0u8; 1 << 20];
    while let Some(dir) = folders.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(children) = std::fs::read_dir(&dir) else {
            continue;
        };
        for child in children.flatten() {
            if cancel.load(Ordering::Relaxed) {
                return done;
            }
            let Ok(ft) = child.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = child.path();
            if ft.is_dir() {
                folders.push(path);
                continue;
            }
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            on_progress(done.0, done.1, &name);
            let Ok(mut file) = std::fs::File::open(&path) else {
                continue;
            };
            let mut read = 0u64;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    done.1 += read;
                    return done;
                }
                match file.read(&mut buffer) {
                    Ok(0) => {
                        done.0 += 1;
                        done.1 += read;
                        on_progress(done.0, done.1, &name);
                        break;
                    }
                    Ok(n) => {
                        read += n as u64;
                        on_progress(done.0, done.1 + read, &name);
                    }
                    Err(_) => break,
                }
            }
        }
    }
    done
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_carries_the_identifier_and_the_version() {
        let entry = Entry {
            id: "A!1".into(),
            name: "n".into(),
            is_folder: false,
            size: 1,
            modified: None,
            version: "v2".into(),
            hash: None,
            shared: false,
            read_only: false,
            locked: false,
            can_add: true,
            can_edit: true,
            can_delete: true,
            writable: None,
        };
        assert_eq!(read_mark(&mark(&entry)), Some(("A!1", "v2")));
        assert!(!read_mark_shared(&mark(&entry)));
        assert!(!read_mark_read_only(&mark(&entry)));
        assert!(!read_mark_locked(&mark(&entry)));
        let shared_ro = Entry {
            shared: true,
            read_only: true,
            locked: true,
            ..entry
        };
        let blob = mark(&shared_ro);
        assert_eq!(read_mark(&blob), Some(("A!1", "v2")));
        assert!(read_mark_shared(&blob));
        assert!(read_mark_read_only(&blob));
        assert!(read_mark_locked(&blob));
        assert!(read_mark_shared(b"A!1\nv2\n1"));
        assert_eq!(read_mark(b"old-style"), Some(("old-style", "")));
        assert_eq!(read_mark(&[0xff]), None);
    }

    #[test]
    fn a_range_is_cut_into_aligned_pieces() {
        assert_eq!(chunks(0, 0).count(), 0);
        assert_eq!(chunks(0, 10).collect::<Vec<_>>(), [(0, 10)]);
        assert_eq!(
            chunks(4096, CHUNK * 2 + 4096 + 5).collect::<Vec<_>>(),
            [(4096, CHUNK), (4096 + CHUNK, CHUNK), (4096 + 2 * CHUNK, 5)]
        );
    }

    #[test]
    fn read_everything_cancellable_stops_when_cancelled() {
        let dir = std::env::temp_dir().join(format!("bd-cloudfiles-cancel-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.bin"), vec![1u8; 64]).unwrap();

        let cancel = std::sync::atomic::AtomicBool::new(true);
        assert_eq!(read_everything_cancellable(&dir, &cancel), (0, 0));

        let active = std::sync::atomic::AtomicBool::new(false);
        assert_eq!(read_everything_cancellable(&dir, &active), (1, 64));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn drop_guard_runs_on_normal_exit_and_panic_in_reverse_order() {
        use std::sync::{Arc, Mutex};

        struct OrderGuard {
            label: &'static str,
            log: Arc<Mutex<Vec<&'static str>>>,
        }
        impl Drop for OrderGuard {
            fn drop(&mut self) {
                self.log.lock().unwrap().push(self.label);
            }
        }

        let log = Arc::new(Mutex::new(Vec::new()));
        {
            let _buffer = OrderGuard {
                label: "buffer",
                log: Arc::clone(&log),
            };
            let _overlapped = OrderGuard {
                label: "overlapped",
                log: Arc::clone(&log),
            };
            let _cancel = OrderGuard {
                label: "cancel",
                log: Arc::clone(&log),
            };
        }
        assert_eq!(*log.lock().unwrap(), vec!["cancel", "overlapped", "buffer"]);

        log.lock().unwrap().clear();
        let panic_log = Arc::clone(&log);
        let res = std::panic::catch_unwind(move || {
            let _buffer = OrderGuard {
                label: "buffer",
                log: Arc::clone(&panic_log),
            };
            let _overlapped = OrderGuard {
                label: "overlapped",
                log: Arc::clone(&panic_log),
            };
            let _cancel = OrderGuard {
                label: "cancel",
                log: Arc::clone(&panic_log),
            };
            panic!("simulated panic");
        });
        assert!(res.is_err());
        assert_eq!(*log.lock().unwrap(), vec!["cancel", "overlapped", "buffer"]);
    }

    #[test]
    fn settle_window_is_within_sub_second_target_and_sent_tracks_earliest_deadline() {
        use std::time::Duration;
        assert!(SETTLE >= Duration::from_millis(300) && SETTLE <= Duration::from_millis(500));
        let mut sent = Sent::default();
        assert_eq!(sent.next_ready_in, None);
        sent.wait_until(Duration::from_millis(350));
        sent.wait_until(Duration::from_millis(120));
        sent.wait_until(Duration::from_millis(280));
        assert_eq!(sent.waiting, 3);
        assert_eq!(sent.next_ready_in, Some(Duration::from_millis(120)));

        let mut other = Sent {
            created: 2,
            replaced: 1,
            refused: 1,
            waiting: 0,
            next_ready_in: None,
        };
        other.wait_until(Duration::from_millis(80));
        sent.merge(other);
        assert_eq!(sent.created, 2);
        assert_eq!(sent.replaced, 1);
        assert_eq!(sent.refused, 1);
        assert_eq!(sent.waiting, 4);
        assert_eq!(sent.next_ready_in, Some(Duration::from_millis(80)));
    }

    #[test]
    fn replace_outcome_distinguishes_clean_and_conflicted() {
        let server = Entry {
            id: "srv".into(),
            name: "report.docx".into(),
            is_folder: false,
            size: 10,
            modified: None,
            version: "v2".into(),
            hash: None,
            shared: false,
            read_only: false,
            locked: false,
            writable: Some(true),
            can_add: false,
            can_edit: true,
            can_delete: true,
        };
        let conflict = Entry {
            id: "cnf".into(),
            name: "report (conflict PC).docx".into(),
            ..server.clone()
        };
        let clean = ReplaceOutcome::Replaced(server.clone());
        let conflicted = ReplaceOutcome::Conflicted {
            server: server.clone(),
            conflict: conflict.clone(),
        };
        assert_ne!(clean, conflicted);
        assert!(matches!(
            conflicted,
            ReplaceOutcome::Conflicted { server: s, conflict: c } if s.id == "srv" && c.name == "report (conflict PC).docx"
        ));
    }

    fn test_entry(id: &str, name: &str, is_folder: bool) -> Entry {
        Entry {
            id: id.into(),
            name: name.into(),
            is_folder,
            size: if is_folder { 0 } else { 12 },
            modified: None,
            version: "v1".into(),
            hash: None,
            shared: false,
            read_only: false,
            locked: false,
            writable: Some(true),
            can_add: true,
            can_edit: true,
            can_delete: true,
        }
    }

    #[test]
    fn source_child_default_falls_back_to_children_case_insensitively() {
        struct DefaultOnly(Vec<Entry>);
        impl Source for DefaultOnly {
            fn children(&self, folder_id: &str) -> Result<Vec<Entry>, String> {
                if folder_id == "root" {
                    Ok(self.0.clone())
                } else {
                    Err("unknown".into())
                }
            }
            fn read(&self, _file_id: &str, _offset: u64, _len: u64) -> Result<Vec<u8>, String> {
                Ok(Vec::new())
            }
        }

        let src = DefaultOnly(vec![
            test_entry("1", "Report.docx", false),
            test_entry("2", "résumé.txt", false),
            test_entry("3", "Docs", true),
        ]);
        assert_eq!(src.child("root", "report.DOCX").unwrap().unwrap().id, "1");
        assert_eq!(src.child("root", "RÉSUMÉ.TXT").unwrap().unwrap().id, "2");
        assert_eq!(src.child("root", "docs").unwrap().unwrap().id, "3");
        assert!(src.child("root", "missing.txt").unwrap().is_none());
    }

    #[test]
    fn source_child_override_avoids_scanning_children() {
        struct IndexedOnly {
            children_calls: std::sync::atomic::AtomicUsize,
            entry: Entry,
        }
        impl Source for IndexedOnly {
            fn children(&self, _folder_id: &str) -> Result<Vec<Entry>, String> {
                self.children_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                panic!("Source::children must not be called when Source::child is overridden");
            }
            fn child(&self, folder_id: &str, name: &str) -> Result<Option<Entry>, String> {
                if folder_id == "root" && self.entry.name.eq_ignore_ascii_case(name) {
                    Ok(Some(self.entry.clone()))
                } else {
                    Ok(None)
                }
            }
            fn read(&self, _file_id: &str, _offset: u64, _len: u64) -> Result<Vec<u8>, String> {
                Ok(Vec::new())
            }
        }

        let src = IndexedOnly {
            children_calls: std::sync::atomic::AtomicUsize::new(0),
            entry: test_entry("1", "Report.docx", false),
        };
        assert_eq!(src.child("root", "REPORT.DOCX").unwrap().unwrap().id, "1");
        assert!(src.child("root", "missing.txt").unwrap().is_none());
        assert_eq!(src.children_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn safe_entry_path_rejects_traversal_and_accepts_safe_names() {
        let dir = std::path::Path::new("/sync/root");
        let make_entry = |name: &str| Entry {
            id: "id-1".into(),
            name: name.into(),
            is_folder: false,
            size: 10,
            modified: None,
            version: "v1".into(),
            hash: None,
            shared: false,
            read_only: false,
            locked: false,
            writable: Some(true),
            can_add: true,
            can_edit: true,
            can_delete: true,
        };

        for bad in [
            "",
            ".",
            "..",
            "../../canary.txt",
            "..\\canary.txt",
            "C:canary.txt",
            "a/b",
            "a\\b",
            "x\0y",
        ] {
            assert_eq!(
                safe_entry_path(dir, &make_entry(bad)),
                None,
                "expected None for {bad:?}"
            );
        }
        assert_eq!(
            safe_entry_path(dir, &make_entry("report.docx")),
            Some(dir.join("report.docx"))
        );
    }
}
