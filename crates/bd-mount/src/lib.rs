//! Windows and Linux: the signed-in OneDrive served as a folder.
//!
//! [`Engine`] ties the system's adapter (`bd-cloudfiles` on Windows, `bd-fuse`
//! on Linux) to the engine's database and to OneDrive: the tree comes from
//! the database, contents from OneDrive when a file is opened, and changes
//! made in the folder are sent to OneDrive only inside the write folder. It
//! runs on its own thread, for the app as for the command-line tool. Empty
//! on other systems.

#[cfg(any(windows, target_os = "linux"))]
mod engine;
#[cfg(target_os = "linux")]
pub use bd_fuse::ItemStatus;
#[cfg(windows)]
pub use engine::unregister_with_journal;
#[cfg(any(windows, target_os = "linux"))]
pub use engine::{is_registered, unregister, Config, Engine, Event, WriteFolder};

/// Use exactly the same identity, permissions and timestamps as a directory refresh.
#[cfg(windows)]
pub fn publish_profile_placeholder(parent: &std::path::Path, item: bd_provider::Item) -> Result<(), String> {
    bd_cloudfiles::publish_profile_placeholder(parent, &engine::entry_of(item, None))
}

/// Frees the disk space of the files of `folder` that are safely on OneDrive.
/// Returns files and bytes freed.
#[cfg(windows)]
pub fn free_space(folder: &std::path::Path) -> (u64, u64) {
    bd_cloudfiles::free_space(folder)
}

/// Like [`free_space`], invoking `on_progress(files_freed, bytes_freed)` as each file is freed.
#[cfg(windows)]
pub fn free_space_with_progress(folder: &std::path::Path, on_progress: impl FnMut(u64, u64)) -> (u64, u64) {
    bd_cloudfiles::free_space_with_progress(folder, on_progress)
}

/// Measures the actual on-disk bytes of hydrated/local files in `folder` without
/// triggering hydration. Returns `(files_on_disk, bytes_on_disk)`.
#[cfg(windows)]
pub fn disk_usage(folder: &std::path::Path) -> (u64, u64) {
    bd_cloudfiles::disk_usage(folder)
}

/// True when `path` is a BetterDrive Cloud Files placeholder marked in-sync
/// with zero locally modified bytes (`InSync && ModifiedDataSize == 0`).
#[cfg(windows)]
pub fn is_placeholder_in_sync(path: &std::path::Path) -> bool {
    bd_cloudfiles::is_placeholder_in_sync(path)
}

/// Hydrates a dehydrated Cloud Files file placeholder on demand so its full bytes
/// are cached locally and Explorer updates its icon from cloud to local in-sync.
#[cfg(windows)]
pub fn hydrate_placeholder(path: &std::path::Path) -> Result<bool, String> {
    bd_cloudfiles::hydrate_placeholder(path)
}

/// Reads every file of `folder`, which downloads those kept online only.
/// On Windows, for a helper process, never the one serving the folder.
#[cfg(any(windows, target_os = "linux"))]
pub fn read_everything(folder: &std::path::Path) -> (u64, u64) {
    bd_adapter_core::read_everything(folder)
}

/// Like [`read_everything`], stopping promptly when `cancel` becomes `true`.
#[cfg(any(windows, target_os = "linux"))]
pub fn read_everything_cancellable(folder: &std::path::Path, cancel: &std::sync::atomic::AtomicBool) -> (u64, u64) {
    bd_adapter_core::read_everything_cancellable(folder, cancel)
}

/// Like [`read_everything_cancellable`], reporting `(files_done, bytes_done, current_file_name)`.
#[cfg(any(windows, target_os = "linux"))]
pub fn read_everything_with_progress(
    folder: &std::path::Path,
    cancel: &std::sync::atomic::AtomicBool,
    on_progress: impl FnMut(u64, u64, &str),
) -> (u64, u64) {
    bd_adapter_core::read_everything_with_progress(folder, cancel, on_progress)
}

/// The folder's name when the person has not chosen one.
pub const DEFAULT_FOLDER_NAME: &str = "BetterDrive";

/// Holds the name the person gave to the folder.
const FOLDER_NAME_FILE: &str = "folder-name";

/// Why a folder name was not taken.
#[derive(Debug, PartialEq, Eq)]
pub enum NameError {
    /// Empty, too long, or with characters a folder name cannot have.
    Invalid,
    /// Something else already has this name in the person's folder.
    Taken,
}

/// The name of the folder shown in the file manager.
pub fn folder_name(data_dir: &std::path::Path) -> String {
    std::fs::read_to_string(data_dir.join(FOLDER_NAME_FILE))
        .ok()
        .and_then(|name| clean_folder_name(&name).ok())
        .unwrap_or_else(|| match bd_ffi::profiles::number(data_dir) {
            1 => DEFAULT_FOLDER_NAME.to_owned(),
            // Each further account has its own folder: "BetterDrive 2"…
            n => format!("{DEFAULT_FOLDER_NAME} {n}"),
        })
}

/// In the data folder: where the person wants the folder, when not in
/// their home folder.
const FOLDER_PLACE_FILE: &str = "folder-location";

/// The folder that holds this account's folder: the one chosen, or `home`.
pub fn folder_place(data_dir: &std::path::Path, home: &std::path::Path) -> std::path::PathBuf {
    std::fs::read_to_string(data_dir.join(FOLDER_PLACE_FILE))
        .ok()
        .map(|place| std::path::PathBuf::from(place.trim()))
        .filter(|place| place.is_absolute())
        .unwrap_or_else(|| home.to_owned())
}

/// Where this account's folder is on the computer.
pub fn folder_path(data_dir: &std::path::Path, home: &std::path::Path) -> std::path::PathBuf {
    folder_place(data_dir, home).join(folder_name(data_dir))
}

/// Returns `true` if `a` and `b` are equal or one is nested inside the other
/// (case-insensitive so Windows/macOS collisions are caught everywhere).
fn paths_overlap(a: &std::path::Path, b: &std::path::Path) -> bool {
    let norm = |p: &std::path::Path| -> Vec<String> {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect()
    };
    let (ca, cb) = (norm(a), norm(b));
    if ca.is_empty() || cb.is_empty() {
        return false;
    }
    let min = ca.len().min(cb.len());
    ca[..min] == cb[..min]
}

/// Chooses the folder that holds this account's folder, while it is not
/// served. It must exist and not collide with an occupied folder. Returns the folder's new path.
pub fn set_folder_place(
    data_dir: &std::path::Path,
    home: &std::path::Path,
    place: &std::path::Path,
) -> Result<std::path::PathBuf, NameError> {
    if !place.is_absolute()
        || !place.is_dir()
        || std::fs::symlink_metadata(place).is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err(NameError::Invalid);
    }
    let name = folder_name(data_dir);
    let former = folder_path(data_dir, home);
    let wanted = place.join(&name);
    if wanted != former {
        let empty_folder = || std::fs::read_dir(&wanted).is_ok_and(|mut entries| entries.next().is_none());
        if wanted.symlink_metadata().is_ok() && !empty_folder() {
            return Err(NameError::Taken);
        }
        let taken = bd_ffi::profiles::all(&bd_ffi::profiles::shared_dir(data_dir))
            .iter()
            .any(|other| other != data_dir && paths_overlap(&folder_path(other, home), &wanted));
        if taken {
            return Err(NameError::Taken);
        }
    }
    bd_model::private_fs::write_private_atomic(&data_dir.join(FOLDER_PLACE_FILE), place.to_string_lossy().as_bytes())
        .map_err(|_| NameError::Invalid)?;
    clear_reconciled_anchor(data_dir);
    // Remove the former folder only AFTER validating and persisting the new place (and only if empty).
    if wanted != former {
        let _ = std::fs::remove_dir(&former);
    }
    Ok(wanted)
}

/// A name every system accepts for a folder, without the spaces around it.
pub fn clean_folder_name(name: &str) -> Result<String, NameError> {
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1",
        "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let name = name.trim();
    let stem = name.split('.').next().unwrap_or("");
    let refused = name.is_empty()
        || name.chars().count() > 64
        || name.starts_with('.')
        || name.ends_with('.')
        || name.chars().any(|c| c.is_control() || r#"\/:*?"<>|"#.contains(c))
        || RESERVED.iter().any(|reserved| stem.eq_ignore_ascii_case(reserved));
    if refused {
        Err(NameError::Invalid)
    } else {
        Ok(name.to_owned())
    }
}

/// Gives the folder another name, while it is not served. `home` is where
/// the folder lives. The former folder is removed only if it is empty, and
/// a name already used by something that holds files is refused: the folder
/// never takes over an existing one. Returns the folder's new path.
pub fn rename_folder(
    data_dir: &std::path::Path,
    home: &std::path::Path,
    name: &str,
) -> Result<std::path::PathBuf, NameError> {
    let name = clean_folder_name(name)?;
    let place = folder_place(data_dir, home);
    let former = place.join(folder_name(data_dir));
    let wanted = place.join(&name);
    if wanted != former {
        let empty_folder = || std::fs::read_dir(&wanted).is_ok_and(|mut entries| entries.next().is_none());
        if wanted.symlink_metadata().is_ok() && !empty_folder() {
            return Err(NameError::Taken);
        }
    }
    // Another account's folder (by name or overlapping path), even while not shown.
    let taken = bd_ffi::profiles::all(&bd_ffi::profiles::shared_dir(data_dir))
        .iter()
        .any(|other| {
            other != data_dir
                && (folder_name(other).eq_ignore_ascii_case(&name) || paths_overlap(&folder_path(other, home), &wanted))
        });
    if taken {
        return Err(NameError::Taken);
    }
    bd_model::private_fs::write_private_atomic(&data_dir.join(FOLDER_NAME_FILE), name.as_bytes())
        .map_err(|_| NameError::Invalid)?;
    clear_reconciled_anchor(data_dir);
    // Remove the former empty folder only AFTER validation and write succeed.
    if wanted != former {
        let _ = std::fs::remove_dir(&former);
    }
    Ok(wanted)
}

/// Adopts an existing directory path (for example, a verified Microsoft OneDrive
/// folder during in-place migration) as this account's mounted folder.
///
/// Unlike [`rename_folder`] and [`set_folder_place`], this intentionally allows an
/// existing non-empty directory while still rejecting symlinks, invalid names, and
/// overlaps with any other BetterDrive account's folder.
pub fn adopt_existing_folder(
    data_dir: &std::path::Path,
    home: &std::path::Path,
    folder: &std::path::Path,
) -> Result<std::path::PathBuf, NameError> {
    if !folder.is_absolute()
        || folder
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || !folder.is_dir()
        || std::fs::symlink_metadata(folder).is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err(NameError::Invalid);
    }
    let parent = folder.parent().ok_or(NameError::Invalid)?;
    let raw_name = folder.file_name().and_then(|n| n.to_str()).ok_or(NameError::Invalid)?;
    if raw_name.is_empty()
        || raw_name.len() > 200
        || raw_name != raw_name.trim()
        || raw_name == "."
        || raw_name == ".."
        || raw_name.chars().any(|c| matches!(c, '/' | '\\' | '\0'))
    {
        return Err(NameError::Invalid);
    }
    let canon_folder = std::fs::canonicalize(folder).unwrap_or_else(|_| folder.to_path_buf());
    let taken = bd_ffi::profiles::all(&bd_ffi::profiles::shared_dir(data_dir))
        .iter()
        .any(|other| {
            if other == data_dir {
                return false;
            }
            let other_path = folder_path(other, home);
            let canon_other = std::fs::canonicalize(&other_path).unwrap_or(other_path);
            paths_overlap(&canon_other, &canon_folder)
        });
    if taken {
        return Err(NameError::Taken);
    }
    bd_model::private_fs::write_private_atomic(&data_dir.join(FOLDER_PLACE_FILE), parent.to_string_lossy().as_bytes())
        .map_err(|_| NameError::Invalid)?;
    bd_model::private_fs::write_private_atomic(&data_dir.join(FOLDER_NAME_FILE), raw_name.as_bytes())
        .map_err(|_| NameError::Invalid)?;
    clear_reconciled_anchor(data_dir);
    Ok(parent.join(raw_name))
}

fn is_generic_default_folder_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.eq_ignore_ascii_case(DEFAULT_FOLDER_NAME) {
        return true;
    }
    let prefix_len = DEFAULT_FOLDER_NAME.len();
    trimmed.len() > prefix_len + 1
        && trimmed[..prefix_len].eq_ignore_ascii_case(DEFAULT_FOLDER_NAME)
        && trimmed.as_bytes()[prefix_len] == b' '
        && trimmed[prefix_len + 1..].bytes().all(|b| b.is_ascii_digit())
}

fn can_use_name_under_home(
    data_dir: &std::path::Path,
    home: &std::path::Path,
    former: &std::path::Path,
    candidate: &str,
) -> bool {
    let wanted = home.join(candidate);
    if paths_overlap(&wanted, former) {
        return false;
    }
    let empty_folder = || std::fs::read_dir(&wanted).is_ok_and(|mut entries| entries.next().is_none());
    if wanted.symlink_metadata().is_ok() && !empty_folder() {
        return false;
    }
    !bd_ffi::profiles::all(&bd_ffi::profiles::shared_dir(data_dir))
        .iter()
        .any(|other| {
            other != data_dir
                && (folder_name(other).eq_ignore_ascii_case(candidate)
                    || paths_overlap(&folder_path(other, home), &wanted))
        })
}

fn push_unique_candidate(out: &mut Vec<String>, candidate: &str) {
    if let Ok(cleaned) = clean_folder_name(candidate) {
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(&cleaned)) {
            out.push(cleaned);
        }
    }
}

/// Resets the account's folder location back to BetterDrive's home directory
/// while preserving a meaningful non-colliding folder name (such as a SharePoint
/// library title or `BetterDrive - <Org>`) so re-enabling does not degrade into
/// a generic `BetterDrive N` slot name or collide with live OneDrive.
pub fn reset_folder_location(data_dir: &std::path::Path, home: &std::path::Path) -> std::path::PathBuf {
    let former = folder_path(data_dir, home);
    let prev_name = std::fs::read_to_string(data_dir.join(FOLDER_NAME_FILE))
        .ok()
        .and_then(|s| clean_folder_name(&s).ok())
        .filter(|name| !is_generic_default_folder_name(name));
    let library_title = bd_ffi::library::load(data_dir).and_then(|lib| clean_folder_name(&lib.title).ok());

    let _ = std::fs::remove_file(data_dir.join(FOLDER_PLACE_FILE));
    let _ = std::fs::remove_file(data_dir.join(FOLDER_NAME_FILE));
    clear_reconciled_anchor(data_dir);

    let mut candidates = Vec::new();
    if let Some(ref title) = library_title {
        push_unique_candidate(&mut candidates, title);
    }
    if let Some(ref prev) = prev_name {
        const OD_PREFIX: &str = "onedrive - ";
        if prev.len() > OD_PREFIX.len() && prev[..OD_PREFIX.len()].eq_ignore_ascii_case(OD_PREFIX) {
            let org = prev[OD_PREFIX.len()..].trim();
            if !org.is_empty() {
                push_unique_candidate(&mut candidates, &format!("{DEFAULT_FOLDER_NAME} - {org}"));
            }
        }
        push_unique_candidate(&mut candidates, prev);
    }
    for base in [library_title.as_deref(), prev_name.as_deref()].into_iter().flatten() {
        push_unique_candidate(&mut candidates, &format!("{base} ({DEFAULT_FOLDER_NAME})"));
    }

    if let Some(chosen) = candidates
        .into_iter()
        .find(|candidate| can_use_name_under_home(data_dir, home, &former, candidate))
    {
        let _ = bd_model::private_fs::write_private_atomic(&data_dir.join(FOLDER_NAME_FILE), chosen.as_bytes());
    }

    folder_path(data_dir, home)
}

const RECONCILED_ANCHOR_FILE: &str = "reconciled-anchor.json";

#[cfg(any(windows, all(test, target_os = "linux")))]
fn normalized_folder_key(folder: &std::path::Path) -> String {
    let raw = folder.to_string_lossy();
    if cfg!(windows) {
        raw.to_lowercase()
    } else {
        raw.into_owned()
    }
}

#[cfg(any(windows, all(test, target_os = "linux")))]
fn canonical_hidden_folders(hidden_folders: &[String]) -> Vec<String> {
    let mut out = hidden_folders.to_vec();
    out.sort_unstable();
    out.dedup();
    out
}

/// Removes any persisted Cloud Files reconcile watermark for this account so
/// the next engine startup performs a full reconcile.
pub(crate) fn clear_reconciled_anchor(data_dir: &std::path::Path) {
    let _ = std::fs::remove_file(data_dir.join(RECONCILED_ANCHOR_FILE));
}

/// Loads the last cleanly reconciled database `change_seq` when `drive_id`,
/// `folder`, and `hidden_folders` still match the mounted root.
#[cfg(any(windows, all(test, target_os = "linux")))]
pub(crate) fn load_reconciled_anchor(
    data_dir: &std::path::Path,
    drive_id: i64,
    folder: &std::path::Path,
    hidden_folders: &[String],
) -> Option<i64> {
    let bytes = match std::fs::read(data_dir.join(RECONCILED_ANCHOR_FILE)) {
        Ok(b) => b,
        Err(err) => {
            tracing::debug!(
                target: "bd::mount",
                drive_id,
                reason = "anchor_file_unreadable",
                err = %err,
                "reconciled anchor miss"
            );
            return None;
        }
    };
    let val: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(err) => {
            tracing::warn!(
                target: "bd::mount",
                drive_id,
                reason = "anchor_json_invalid",
                err = %err,
                "reconciled anchor miss"
            );
            return None;
        }
    };
    let Some(saved_drive_id) = val.get("drive_id").and_then(|v| v.as_i64()) else {
        tracing::warn!(target: "bd::mount", drive_id, reason = "missing_drive_id", "reconciled anchor miss");
        return None;
    };
    let Some(saved_anchor) = val.get("anchor").and_then(|v| v.as_i64()) else {
        tracing::warn!(target: "bd::mount", drive_id, reason = "missing_anchor", "reconciled anchor miss");
        return None;
    };
    let Some(saved_folder) = val.get("folder").and_then(|v| v.as_str()) else {
        tracing::warn!(target: "bd::mount", drive_id, reason = "missing_folder", "reconciled anchor miss");
        return None;
    };
    let saved_hidden: Vec<String> = val
        .get("hidden_folders")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default();
    if saved_drive_id != drive_id
        || saved_anchor <= 0
        || saved_folder != normalized_folder_key(folder)
        || saved_hidden != canonical_hidden_folders(hidden_folders)
    {
        tracing::info!(
            target: "bd::mount",
            drive_id,
            saved_drive_id,
            saved_anchor,
            folder_changed = saved_folder != normalized_folder_key(folder),
            hidden_changed = saved_hidden != canonical_hidden_folders(hidden_folders),
            "reconciled anchor invalidated"
        );
        return None;
    }
    tracing::debug!(target: "bd::mount", drive_id, anchor = saved_anchor, "reconciled anchor loaded");
    Some(saved_anchor)
}

/// Persists the latest cleanly reconciled database `change_seq` for `drive_id`.
#[cfg(any(windows, all(test, target_os = "linux")))]
pub(crate) fn save_reconciled_anchor(
    data_dir: &std::path::Path,
    drive_id: i64,
    anchor: i64,
    folder: &std::path::Path,
    hidden_folders: &[String],
) {
    if anchor <= 0 {
        return;
    }
    let payload = serde_json::json!({
        "drive_id": drive_id,
        "anchor": anchor,
        "folder": normalized_folder_key(folder),
        "hidden_folders": canonical_hidden_folders(hidden_folders),
    });
    if let Ok(bytes) = serde_json::to_vec(&payload) {
        let _ = bd_model::private_fs::write_private_atomic(&data_dir.join(RECONCILED_ANCHOR_FILE), &bytes);
    }
}

/// Persists relative paths whose Windows `PinState::Pinned` should be restored
/// immediately after the first Cloud Files `reconcile()` creates placeholders.
#[cfg(any(windows, all(test, target_os = "linux")))]
pub fn save_pending_pins(data_dir: &std::path::Path, pins: &[std::path::PathBuf]) {
    let path = data_dir.join("pending-pins.json");
    if pins.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    clear_reconciled_anchor(data_dir);
    if let Ok(bytes) = serde_json::to_vec(pins) {
        let _ = std::fs::write(&path, bytes);
    }
}

/// Loads any pending post-takeover pin paths for this account without deleting
/// `pending-pins.json`, so unapplied paths can be retried on later refreshes.
#[cfg(any(windows, all(test, target_os = "linux")))]
pub(crate) fn load_pending_pins(data_dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let path = data_dir.join("pending-pins.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names_are_checked() {
        assert_eq!(clean_folder_name("  Work files "), Ok("Work files".to_owned()));
        assert_eq!(
            clean_folder_name("Contoso - Marketing"),
            Ok("Contoso - Marketing".to_owned())
        );
        for refused in [
            "", "  ", "a/b", r"a\b", "a:b", "what?", "CON", "nul.txt", ".hidden", "dot.", "..",
        ] {
            assert_eq!(clean_folder_name(refused), Err(NameError::Invalid), "{refused:?}");
        }
    }

    #[test]
    fn a_folder_takes_a_free_name_only() {
        let dir = tempfile::tempdir().unwrap();
        let (data, home) = (dir.path().join("data"), dir.path().join("home"));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(home.join("BetterDrive")).unwrap();
        std::fs::create_dir_all(home.join("Documents")).unwrap();
        std::fs::write(home.join("Documents/note.txt"), b"x").unwrap();
        assert_eq!(folder_name(&data), "BetterDrive");

        let second = bd_ffi::profiles::add(&data).unwrap();
        assert_eq!(folder_name(&second), "BetterDrive 2");
        // Two accounts never share a folder.
        assert_eq!(rename_folder(&second, &home, "BetterDrive"), Err(NameError::Taken));
        std::fs::remove_dir_all(data.join("accounts")).unwrap();

        assert_eq!(rename_folder(&data, &home, "Documents"), Err(NameError::Taken));
        assert_eq!(folder_name(&data), "BetterDrive");

        assert_eq!(rename_folder(&data, &home, "Personal"), Ok(home.join("Personal")));
        assert_eq!(folder_name(&data), "Personal");
        // The former folder was empty: it does not stay behind.
        assert!(!home.join("BetterDrive").exists());

        // A former folder that holds files is left as it is.
        std::fs::create_dir_all(home.join("Personal")).unwrap();
        std::fs::write(home.join("Personal/kept.txt"), b"x").unwrap();
        assert_eq!(rename_folder(&data, &home, "Work"), Ok(home.join("Work")));
        assert!(home.join("Personal/kept.txt").exists());
    }

    #[test]
    fn nested_and_case_insensitive_folder_paths_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (data, home) = (dir.path().join("data"), dir.path().join("home"));
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(home.join("BetterDrive")).unwrap();
        std::fs::create_dir_all(home.join("BetterDrive/Nested")).unwrap();

        let second = bd_ffi::profiles::add(&data).unwrap();
        // Case-insensitive collision on the same parent.
        assert_eq!(rename_folder(&second, &home, "betterdrive"), Err(NameError::Taken));
        // Nesting second account inside first account's folder must be rejected.
        assert_eq!(
            set_folder_place(&second, &home, &home.join("BetterDrive")),
            Err(NameError::Taken)
        );
    }

    #[test]
    fn adopt_existing_folder_accepts_non_empty_dir_and_rejects_overlaps() {
        let dir = tempfile::tempdir().unwrap();
        let (data, home) = (dir.path().join("data"), dir.path().join("home"));
        std::fs::create_dir_all(&data).unwrap();
        let od = home.join("OneDrive - Acme");
        std::fs::create_dir_all(&od).unwrap();
        std::fs::write(od.join("existing.docx"), b"hello").unwrap();

        assert_eq!(adopt_existing_folder(&data, &home, &od), Ok(od.clone()));
        assert_eq!(folder_path(&data, &home), od);

        // Another BetterDrive account must not overlap the adopted root.
        let second = bd_ffi::profiles::add(&data).unwrap();
        assert_eq!(adopt_existing_folder(&second, &home, &od), Err(NameError::Taken));
    }

    #[test]
    fn reset_folder_location_preserves_sharepoint_library_name_without_colliding() {
        let dir = tempfile::tempdir().unwrap();
        let (data, home) = (dir.path().join("data"), dir.path().join("home"));
        std::fs::create_dir_all(&data).unwrap();
        let lib_dir = bd_ffi::profiles::add(&data).unwrap();
        let third_dir = bd_ffi::profiles::add(&data).unwrap();
        std::fs::write(
            third_dir.join(bd_ffi::library::FILE),
            br#"{"driveId":"b!drive","listId":"list-1","title":"Codex Cloud - Documents","webUrl":"https://contoso.sharepoint.com/sites/Codex","email":"user@example.com","accountProfile":1}"#,
        )
        .unwrap();

        let sp_root = home.join("CODEXTIME").join("Codex Cloud - Documents");
        std::fs::create_dir_all(&sp_root).unwrap();
        assert_eq!(adopt_existing_folder(&third_dir, &home, &sp_root), Ok(sp_root));

        let reset = reset_folder_location(&third_dir, &home);
        assert_eq!(reset, home.join("Codex Cloud - Documents"));
        assert_eq!(folder_name(&third_dir), "Codex Cloud - Documents");
        let _ = lib_dir;
    }

    #[test]
    fn reset_folder_location_derives_org_name_when_onedrive_lives_in_home() {
        let dir = tempfile::tempdir().unwrap();
        let (data, home) = (dir.path().join("data"), dir.path().join("home"));
        std::fs::create_dir_all(&data).unwrap();
        let od = home.join("OneDrive - CODEXTIME");
        std::fs::create_dir_all(&od).unwrap();
        std::fs::write(od.join("kept.txt"), b"x").unwrap();

        assert_eq!(adopt_existing_folder(&data, &home, &od), Ok(od));
        let reset = reset_folder_location(&data, &home);
        assert_eq!(reset, home.join("BetterDrive - CODEXTIME"));
        assert_eq!(folder_name(&data), "BetterDrive - CODEXTIME");
    }

    #[test]
    fn reset_folder_location_avoids_existing_nonempty_folder_in_home() {
        let dir = tempfile::tempdir().unwrap();
        let (data, home) = (dir.path().join("data"), dir.path().join("home"));
        std::fs::create_dir_all(&data).unwrap();
        let lib_dir = bd_ffi::profiles::add(&data).unwrap();
        std::fs::write(
            lib_dir.join(bd_ffi::library::FILE),
            br#"{"driveId":"b!drive","listId":"list-1","title":"Codex Cloud - Documents","webUrl":"https://contoso.sharepoint.com/sites/Codex","email":"user@example.com","accountProfile":1}"#,
        )
        .unwrap();

        let sp_root = home.join("CODEXTIME").join("Codex Cloud - Documents");
        std::fs::create_dir_all(&sp_root).unwrap();
        let occupied = home.join("Codex Cloud - Documents");
        std::fs::create_dir_all(&occupied).unwrap();
        std::fs::write(occupied.join("user-file.txt"), b"keep").unwrap();

        assert_eq!(adopt_existing_folder(&lib_dir, &home, &sp_root), Ok(sp_root));
        let reset = reset_folder_location(&lib_dir, &home);
        assert_eq!(reset, home.join("Codex Cloud - Documents (BetterDrive)"));
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn pending_pins_persist_across_loads_and_clear_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_pending_pins(dir.path()).is_empty());

        let initial = vec![
            std::path::PathBuf::from("Docs/report.docx"),
            std::path::PathBuf::from("Archive/nested/spec.pdf"),
        ];
        save_pending_pins(dir.path(), &initial);

        // Non-destructive load keeps pending-pins.json on disk for retries.
        assert_eq!(load_pending_pins(dir.path()), initial);
        assert_eq!(load_pending_pins(dir.path()), initial);
        assert!(dir.path().join("pending-pins.json").is_file());

        // Saving only remaining paths shrinks the queue.
        let remaining = vec![std::path::PathBuf::from("Archive/nested/spec.pdf")];
        save_pending_pins(dir.path(), &remaining);
        assert_eq!(load_pending_pins(dir.path()), remaining);

        // Saving an empty slice removes pending-pins.json cleanly.
        save_pending_pins(dir.path(), &[]);
        assert!(!dir.path().join("pending-pins.json").exists());
        assert!(load_pending_pins(dir.path()).is_empty());
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn reconciled_anchor_round_trips_and_invalidates_on_folder_or_hidden_change() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("SharePoint");
        let hidden = vec!["b".to_owned(), "a".to_owned()];

        assert_eq!(load_reconciled_anchor(dir.path(), 7, &folder, &hidden), None);
        save_reconciled_anchor(dir.path(), 7, 42, &folder, &hidden);

        // Matches regardless of hidden-folder ordering.
        assert_eq!(
            load_reconciled_anchor(dir.path(), 7, &folder, &["a".to_owned(), "b".to_owned()]),
            Some(42)
        );
        // Rejects mismatched drive ID, folder, or hidden folders.
        assert_eq!(load_reconciled_anchor(dir.path(), 8, &folder, &hidden), None);
        assert_eq!(
            load_reconciled_anchor(dir.path(), 7, &dir.path().join("Other"), &hidden),
            None
        );
        assert_eq!(load_reconciled_anchor(dir.path(), 7, &folder, &["a".to_owned()]), None);

        clear_reconciled_anchor(dir.path());
        assert_eq!(load_reconciled_anchor(dir.path(), 7, &folder, &hidden), None);
    }
}
