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
//! Platform-neutral adapter contracts live in [`bd_adapter_core`] and are
//! re-exported here; `mount` exists on Windows only.

pub use bd_adapter_core::{
    chunks, read_everything, read_everything_cancellable, read_everything_with_progress, Entry, Refreshed,
    ReplaceOutcome, Sent, Source, SourceError, Wakeup, CHUNK, SETTLE,
};

/// Joins `entry.name` onto `dir` only if `entry.name` is a single safe path component.
pub fn safe_entry_path(dir: &std::path::Path, entry: &Entry) -> Option<std::path::PathBuf> {
    bd_model::names::is_safe_filename(&entry.name).then(|| dir.join(&entry.name))
}

/// A redirected shell path and its remote folder ID must travel together.
/// Check both ends of a rename, including a different item moving *into*
/// the protected name. A new local directory may not have a placeholder yet.
#[cfg(any(windows, test))]
fn profile_conflict(
    bindings: &[(String, String)],
    local_name: &str,
    marked_id: Option<&str>,
    remote: Option<&Entry>,
) -> bool {
    bindings.iter().any(|(name, id)| {
        // All generated profile folder names are ASCII.
        let at_path = name.eq_ignore_ascii_case(local_name);
        let touches = at_path
            || marked_id == Some(id)
            || remote.is_some_and(|e| e.id == *id || name.eq_ignore_ascii_case(&e.name));
        touches
            && !(at_path
                && marked_id.is_none_or(|mark| mark == id)
                && remote.is_some_and(|e| e.is_folder && e.id == *id && e.name == *name))
    })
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

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod move_queue;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod swap_bases;
#[cfg(any(windows, test))]
mod unmarked;
pub use bd_adapter_core::pool;
pub mod takeover;

#[cfg(windows)]
mod acl_win;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use crate::acl_win::{clear_all_readonly_state, protect_profile_staging_dir};
#[cfg(windows)]
pub use crate::windows::{
    disk_usage, free_space, free_space_with_progress, hydrate_placeholder, is_placeholder_in_sync, is_registered,
    mount, publish_profile_placeholder, synced_identity, unregister, Error, Mount,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_bindings_cover_both_sides_of_remote_replacements_and_renames() {
        let bindings = vec![("Desktop".to_owned(), "ours".to_owned())];
        let mut entry = Entry {
            id: "ours".into(),
            name: "Desktop".into(),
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
        };
        assert!(!profile_conflict(&bindings, "Desktop", None, Some(&entry)));
        assert!(!profile_conflict(&bindings, "Desktop", Some("ours"), Some(&entry)));
        assert!(profile_conflict(&bindings, "Desktop", Some("ours"), None));
        assert!(profile_conflict(&bindings, "Desktop", Some("other"), Some(&entry)));
        assert!(profile_conflict(&bindings, "Elsewhere", Some("ours"), Some(&entry)));
        entry.is_folder = false;
        assert!(profile_conflict(&bindings, "Desktop", None, Some(&entry)));
        entry.is_folder = true;
        entry.name = "Renamed".into();
        assert!(profile_conflict(&bindings, "Desktop", Some("ours"), Some(&entry)));
        assert!(profile_conflict(&bindings, "Renamed", None, Some(&entry)));
        entry.id = "other".into();
        assert!(!profile_conflict(&bindings, "Renamed", None, Some(&entry)));
        assert!(!profile_conflict(&bindings, "Renamed", Some("other"), None));
        entry.name = "DESKTOP".into();
        assert!(profile_conflict(&bindings, "Renamed", Some("other"), Some(&entry)));
        assert!(profile_conflict(&bindings, "Desktop", None, Some(&entry)));
    }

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
