//! Non-destructive in-place takeover of an existing Windows Cloud Files sync root
//! (such as Microsoft OneDrive or a SharePoint Document Library).
//!
//! All data types and safety helpers compile cross-platform; Windows Cloud Filter
//! operations (`list_sync_roots`, `audit_folder`, `prepare_in_place_takeover`,
//! `restore_pin_states`) are enabled on Windows (`cfg(windows)`).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Well-known localized names for OneDrive's BitLocker-backed Personal Vault.
/// Never traverse, convert, revert, or upload these entries.
const PERSONAL_VAULT_NAMES: &[&str] = &[
    "personal vault",
    "coffre-fort personnel",
    "tresor",
    "almacén personal",
    "almacen personal",
    "archivio personale",
    "cofre pessoal",
    "persoonlijke kluis",
    "personligt valv",
    "personlig hvelv",
    "henkilökohtainen säilö",
    "osobní trezor",
    "magán széf",
    "sejf osobisty",
    "kişisel kasa",
    "kisisel kasa",
    "личное хранилище",
    "個人保管庫",
    "个人保管库",
    "개인 중요 보관소",
];

/// Returns `true` when `name` matches a known localized OneDrive Personal Vault name.
pub fn is_personal_vault_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    PERSONAL_VAULT_NAMES.iter().any(|known| lower == *known)
}

/// Returns `true` for OneDrive's internal hidden root marker files that should never
/// be uploaded or treated as user files.
pub fn is_onedrive_internal_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(".849C9593-D756-4E56-8D6E-42412F2A707B")
        || name.eq_ignore_ascii_case("desktop.ini")
        || name.eq_ignore_ascii_case("thumbs.db")
        || name.eq_ignore_ascii_case(".ds_store")
}

/// A registered Windows Cloud Files sync root discovered via WinRT
/// (`StorageProviderSyncRootManager::GetCurrentSyncRoots`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncRootRecord {
    /// Full WinRT ID (`Provider!SID!Account`).
    pub id: String,
    /// Leading provider segment before the first `!` (e.g. `"OneDrive"`, `"BetterDrive"`).
    pub provider: String,
    /// Trailing account segment after the second `!` (e.g. `"Personal"`, `"Business1"`).
    pub account: String,
    pub display_name: String,
    pub path: PathBuf,
    pub allow_pinning: bool,
}

impl SyncRootRecord {
    /// Splits a WinRT sync root ID (`provider!sid!account`) into `(provider, account)`.
    pub fn split_id(raw: &str) -> (String, String) {
        let mut parts = raw.splitn(3, '!');
        let provider = parts.next().unwrap_or_default().to_owned();
        let _sid = parts.next();
        let account = parts.next().unwrap_or_default().to_owned();
        (provider, account)
    }

    pub fn is_onedrive(&self) -> bool {
        self.provider.eq_ignore_ascii_case("OneDrive")
    }

    pub fn is_betterdrive(&self) -> bool {
        self.provider.eq_ignore_ascii_case("BetterDrive")
    }
}

/// Read-only, strictly non-hydrating inventory of an existing sync root folder.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderAudit {
    pub root: PathBuf,
    pub sync_root: Option<SyncRootRecord>,
    /// Files whose full bytes are already resident on disk (safe to hash & adopt with zero download).
    pub hydrated_files: u64,
    pub hydrated_bytes: u64,
    /// Cloud-only placeholder files (0 bytes on disk; never read during audit).
    pub dehydrated_files: u64,
    /// Partially hydrated files (`0 < on_disk < file_size`).
    pub partial_files: u64,
    /// Partially hydrated files that ALSO report locally modified bytes (hard blocker!).
    pub partial_modified_files: Vec<PathBuf>,
    /// Fully hydrated placeholders marked not-in-sync or with `modified_data_size > 0`.
    pub modified_placeholders: u64,
    /// Plain non-placeholder files currently inside the folder.
    pub plain_local_files: u64,
    /// Total folders traversed (already populated locally).
    pub listed_folders: u64,
    /// Cloud-only unpopulated directories (skipped without opening).
    pub unpopulated_folders: u64,
    /// Relative paths of items marked `Always keep on this device` (`FILE_ATTRIBUTE_PINNED`).
    pub pinned_relative_paths: Vec<PathBuf>,
    /// Active Office lock files (`~$*`) discovered inside the root.
    pub office_lock_files: Vec<PathBuf>,
    /// OneNote web shortcut `.url` files detected.
    pub onenote_shortcuts: u64,
    /// True when a Personal Vault folder/reparse entry was found at the root.
    pub personal_vault_present: bool,
    /// Directories that could not be read due to permissions or I/O errors.
    pub unreadable_dirs: Vec<PathBuf>,
}

impl FolderAudit {
    /// True when any hard safety blocker prevents safe in-place takeover.
    pub fn has_hard_blockers(&self) -> bool {
        !self.partial_modified_files.is_empty()
    }
}

/// Options controlling [`prepare_in_place_takeover`].
#[derive(Clone, Debug, Default)]
pub struct TakeoverOptions {
    /// Allow taking over a folder even if no foreign WinRT sync root is currently registered
    /// (for example when resuming an interrupted migration after `Unregister` already succeeded).
    pub allow_unregistered: bool,
    /// If `false` (default, safest), fail if any foreign placeholder could not be reverted
    /// or removed (e.g. locked by an open app) so BetterDrive never mounts over foreign blobs.
    pub ignore_locked: bool,
}

/// Summary produced by [`prepare_in_place_takeover`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeoverReport {
    pub root: PathBuf,
    pub unregistered_sync_root_id: Option<String>,
    pub pre_audit: FolderAudit,
    /// Hydrated foreign placeholders explicitly reverted to ordinary NTFS files via `CfRevertPlaceholder`.
    pub reverted_placeholders: u64,
    /// Stale dehydrated/partial foreign stubs removed so BetterDrive can recreate clean placeholders.
    pub removed_dehydrated_stubs: u64,
    /// Empty unpopulated foreign placeholder folders removed so BetterDrive can repopulate cleanly.
    pub removed_empty_cloud_dirs: u64,
    /// Foreign placeholders that could not be reverted or removed (usually open in another app).
    pub locked_foreign_placeholders: Vec<PathBuf>,
}

/// Case-insensitive path comparison helper (Windows NTFS semantics).
pub fn same_path_ci(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect()
    };
    norm(a) == norm(b)
}

/// Read-only lock preflight check run before unregistering a foreign sync root.
///
/// Fails early if Office lock files (`~$*`) were discovered during the pre-audit or
/// if probing foreign placeholders for write-attribute access reports locked items.
#[cfg(any(windows, test))]
fn check_preflight_locks(
    pre_audit: &FolderAudit,
    opts: &TakeoverOptions,
    probe_locked: impl FnOnce() -> Vec<PathBuf>,
) -> Result<(), String> {
    if opts.ignore_locked {
        return Ok(());
    }
    if !pre_audit.office_lock_files.is_empty() {
        return Err(format!(
            "refusing in-place takeover: {} Office lock file(s) detected (close open Office apps and retry)",
            pre_audit.office_lock_files.len()
        ));
    }
    let locked = probe_locked();
    if !locked.is_empty() {
        return Err(format!(
            "refusing in-place takeover: {} file(s) are locked by another app; close them and retry",
            locked.len()
        ));
    }
    Ok(())
}

#[cfg(windows)]
mod win {
    use super::*;

    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::os::windows::io::AsRawHandle as _;

    use cloud_filter::placeholder::{PinState, Placeholder};
    use cloud_filter::root::{active_roots, SyncRootId};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::CloudFilters::{CfRevertPlaceholder, CF_REVERT_FLAG_NONE};

    use crate::acl_win::WritableFileGuard;
    use crate::windows::{
        open_attr_placeholder, placeholder_info, set_pin_state, Error, FILE_ATTRIBUTE_PINNED,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_FLAG_BACKUP_SEMANTICS,
    };

    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

    /// Calls `CfRevertPlaceholder` on an open handle, turning a hydrated cloud placeholder
    /// back into an ordinary NTFS file/directory while preserving 100% of its on-disk bytes.
    fn revert_placeholder_path(path: &Path, is_dir: bool) -> Result<(), String> {
        let _ro = (!is_dir).then(|| WritableFileGuard::acquire(path));
        let try_open = |access: u32, share: u32| -> std::io::Result<std::fs::File> {
            let mut opts = std::fs::OpenOptions::new();
            opts.access_mode(access).share_mode(share);
            if is_dir {
                opts.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
            }
            opts.open(path)
        };
        // `CfRevertPlaceholder` requires WRITE_DATA or WRITE_ATTRIBUTES; for directories
        // `FILE_FLAG_BACKUP_SEMANTICS` + attribute write avoids requiring exclusive data locks.
        let file = try_open(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES, 0x7)
            .or_else(|_| try_open(0xC000_0000 /* GENERIC_READ|WRITE */, 0x7))
            .map_err(|e| e.to_string())?;
        // SAFETY: `file` owns a valid open Win32 file/directory handle for the duration of the call.
        let hr = unsafe {
            CfRevertPlaceholder(
                file.as_raw_handle() as HANDLE,
                CF_REVERT_FLAG_NONE,
                std::ptr::null_mut(),
            )
        };
        if hr < 0 {
            return Err(format!("CfRevertPlaceholder failed (0x{:08X})", hr as u32));
        }
        Ok(())
    }

    /// Lists all Windows Cloud Filter sync roots registered for the current user.
    pub fn list_sync_roots() -> Result<Vec<SyncRootRecord>, Error> {
        let roots = active_roots().map_err(|e| Error::System(format!("listing sync roots: {e}")))?;
        Ok(roots
            .into_iter()
            .map(|info| {
                let raw_id = info.id().to_os_string().to_string_lossy().into_owned();
                let (provider, account) = SyncRootRecord::split_id(&raw_id);
                SyncRootRecord {
                    id: raw_id,
                    provider,
                    account,
                    display_name: info.display_name().to_string_lossy().into_owned(),
                    path: info.path(),
                    allow_pinning: info.allow_pinning(),
                }
            })
            .collect())
    }

    /// Looks up the registered Windows sync root matching `path` (case-insensitive).
    pub fn sync_root_at(path: &Path) -> Option<SyncRootRecord> {
        list_sync_roots()
            .ok()?
            .into_iter()
            .find(|r| same_path_ci(&r.path, path))
    }

    fn is_dir_unpopulated(path: &Path, attrs: u32) -> bool {
        if attrs & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0 {
            return true;
        }
        let Ok(ph) = open_attr_placeholder(path, false) else {
            return false;
        };
        matches!(ph.state(), Ok(Some(st)) if st.partial())
    }

    /// Performs a read-only, strictly non-hydrating audit of `root`.
    pub fn audit_folder(root: &Path) -> FolderAudit {
        let mut audit = FolderAudit {
            root: root.to_owned(),
            sync_root: sync_root_at(root),
            ..FolderAudit::default()
        };
        if !root.is_dir() {
            return audit;
        }
        if let Ok(root_meta) = std::fs::symlink_metadata(root) {
            if is_dir_unpopulated(root, root_meta.file_attributes()) {
                audit.unpopulated_folders += 1;
                return audit;
            }
        }
        let mut stack = vec![(root.to_owned(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            if depth > 64 {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                audit.unreadable_dirs.push(dir);
                continue;
            };
            audit.listed_folders += 1;
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                let attrs = meta.file_attributes();

                // Detect Personal Vault at top level (whether junction, reparse point, or folder).
                if depth == 0 && is_personal_vault_name(&name) {
                    audit.personal_vault_present = true;
                    continue;
                }
                if meta.file_type().is_symlink() {
                    continue;
                }
                if is_onedrive_internal_name(&name) {
                    continue;
                }

                let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
                if attrs & FILE_ATTRIBUTE_PINNED != 0 {
                    audit.pinned_relative_paths.push(rel.clone());
                }

                if meta.is_dir() {
                    // Never descend into non-cloud reparse points (junctions / mount points).
                    let info = placeholder_info(&path);
                    if info.is_none() && (attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0) {
                        continue;
                    }
                    if is_dir_unpopulated(&path, attrs) {
                        audit.unpopulated_folders += 1;
                    } else {
                        stack.push((path, depth + 1));
                    }
                    continue;
                }
                if !meta.is_file() {
                    continue;
                }
                if name.starts_with("~$") {
                    audit.office_lock_files.push(rel);
                    continue;
                }
                if name.to_ascii_lowercase().ends_with(".url") && meta.len() < 4096 {
                    // OneDrive represents OneNote notebooks as tiny `.url` web shortcuts.
                    audit.onenote_shortcuts += 1;
                }

                let file_len = meta.len();
                match placeholder_info(&path) {
                    Some(info) => {
                        let on_disk = info.on_disk_data_size().max(0) as u64;
                        let modified = info.modified_data_size().max(0) as u64;
                        let dehydrated_flag = attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0;
                        if file_len == 0 || (!dehydrated_flag && on_disk >= file_len) {
                            audit.hydrated_files += 1;
                            audit.hydrated_bytes = audit.hydrated_bytes.saturating_add(file_len);
                            if !info.is_in_sync() || modified > 0 {
                                audit.modified_placeholders += 1;
                            }
                        } else if on_disk == 0 {
                            audit.dehydrated_files += 1;
                        } else {
                            audit.partial_files += 1;
                            if modified > 0 {
                                audit.partial_modified_files.push(rel);
                            }
                        }
                    }
                    None => {
                        audit.plain_local_files += 1;
                        audit.hydrated_files += 1;
                        audit.hydrated_bytes = audit.hydrated_bytes.saturating_add(file_len);
                    }
                }
            }
        }
        audit
    }

    /// Unregisters a foreign Cloud Files sync root at `root` (e.g. Microsoft OneDrive) and
    /// scrubs any surviving foreign placeholder reparse points so BetterDrive can safely
    /// register & mount the exact same directory in-place with zero data loss.
    ///
    /// **Caller MUST stop OneDrive (`onedrive_win::stop`) before calling this function.**
    pub fn prepare_in_place_takeover(
        root: &Path,
        expected_provider: &str,
        opts: &TakeoverOptions,
    ) -> Result<TakeoverReport, Error> {
        if !root.is_dir() {
            return Err(Error::System(format!("folder does not exist: {}", root.display())));
        }
        let pre_audit = audit_folder(root);
        if pre_audit.has_hard_blockers() {
            return Err(Error::System(format!(
                "refusing in-place takeover: {} partially hydrated file(s) have unsynced local edits",
                pre_audit.partial_modified_files.len()
            )));
        }

        let mut report = TakeoverReport {
            root: root.to_owned(),
            unregistered_sync_root_id: None,
            pre_audit: pre_audit.clone(),
            ..TakeoverReport::default()
        };

        // 1. Inspect the existing sync root before making any changes.
        let existing_foreign = match SyncRootId::from_path(root) {
            Ok(existing_id) => {
                let raw = existing_id.to_os_string().to_string_lossy().into_owned();
                let (provider, _) = SyncRootRecord::split_id(&raw);
                if provider.eq_ignore_ascii_case("BetterDrive") {
                    // Already owned by BetterDrive — nothing foreign to unregister.
                    return Ok(report);
                }
                if !expected_provider.is_empty() && !provider.eq_ignore_ascii_case(expected_provider) {
                    return Err(Error::System(format!(
                        "folder is owned by unexpected sync provider '{provider}' (expected '{expected_provider}')"
                    )));
                }
                Some((existing_id, raw))
            }
            Err(_) if opts.allow_unregistered => None,
            Err(e) => {
                return Err(Error::System(format!(
                    "no active sync root found at {} ({e})",
                    root.display()
                )));
            }
        };

        // 2. Read-only lock preflight check BEFORE unregistering OneDrive's sync root so
        //    open Office documents or locked placeholders abort cleanly without stranding OneDrive.
        check_preflight_locks(&pre_audit, opts, || probe_locked_foreign_placeholders(root))
            .map_err(Error::System)?;

        // 3. Unregister the existing foreign sync root (if still registered).
        if let Some((existing_id, raw)) = existing_foreign {
            existing_id
                .unregister()
                .map_err(|e| Error::System(format!("unregistering foreign sync root '{raw}': {e}")))?;
            report.unregistered_sync_root_id = Some(raw);
        }

        // 4. Scrub any surviving foreign placeholder reparse points bottom-up so
        //    BetterDrive's `reconcile()` never sees a foreign `FileIdentity` blob.
        scrub_foreign_placeholders(root, &mut report);

        if !report.locked_foreign_placeholders.is_empty() && !opts.ignore_locked {
            return Err(Error::System(format!(
                "{} file(s) still hold foreign cloud placeholders (likely open in another app); close them and retry",
                report.locked_foreign_placeholders.len()
            )));
        }
        Ok(report)
    }

    /// Non-hydrating, read-only probe checking whether `path` can be opened for
    /// write-attribute access (required by `CfRevertPlaceholder`).
    fn probe_write_attributes(path: &Path, is_dir: bool) -> bool {
        let mut opts = std::fs::OpenOptions::new();
        opts.access_mode(FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES)
            .share_mode(0x7);
        if is_dir {
            opts.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        }
        opts.open(path).is_ok()
    }

    /// Walks `root` without hydrating placeholders and returns any foreign placeholder
    /// files or directories whose write-attribute access probe fails.
    fn probe_locked_foreign_placeholders(root: &Path) -> Vec<PathBuf> {
        let mut locked = Vec::new();
        let mut dirs_to_visit = vec![(root.to_owned(), 0usize)];

        while let Some((dir, depth)) = dirs_to_visit.pop() {
            if depth > 64 {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if depth == 0 && is_personal_vault_name(&name) {
                    continue;
                }
                if meta.file_type().is_symlink() {
                    continue;
                }
                let attrs = meta.file_attributes();

                if meta.is_dir() {
                    let is_placeholder = placeholder_info(&path).is_some();
                    if !is_placeholder && (attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0) {
                        continue;
                    }
                    let unpopulated = is_placeholder && is_dir_unpopulated(&path, attrs);
                    if !unpopulated {
                        dirs_to_visit.push((path.clone(), depth + 1));
                    }
                    if is_placeholder && !probe_write_attributes(&path, true) {
                        locked.push(path);
                    }
                    continue;
                }

                if !meta.is_file() {
                    continue;
                }
                if placeholder_info(&path).is_some() && !probe_write_attributes(&path, false) {
                    locked.push(path);
                }
            }
        }

        if placeholder_info(root).is_some() && !probe_write_attributes(root, true) {
            locked.push(root.to_owned());
        }
        locked
    }

    fn scrub_foreign_placeholders(root: &Path, report: &mut TakeoverReport) {
        // Collect directories top-down, scrub files immediately, then revert/remove
        // directories bottom-up so children are always clean before their parent dir.
        let mut dirs_to_visit = vec![(root.to_owned(), 0usize)];
        let mut dirs_postorder: Vec<(PathBuf, bool)> = Vec::new();

        while let Some((dir, depth)) = dirs_to_visit.pop() {
            if depth > 64 {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if depth == 0 && is_personal_vault_name(&name) {
                    continue;
                }
                if meta.file_type().is_symlink() {
                    continue;
                }
                let attrs = meta.file_attributes();

                if meta.is_dir() {
                    let info = placeholder_info(&path);
                    let is_placeholder = info.is_some();
                    if !is_placeholder && (attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0) {
                        continue;
                    }
                    let unpopulated = is_placeholder && is_dir_unpopulated(&path, attrs);
                    if !unpopulated {
                        dirs_to_visit.push((path.clone(), depth + 1));
                    }
                    if is_placeholder {
                        dirs_postorder.push((path, unpopulated));
                    }
                    continue;
                }

                if !meta.is_file() {
                    continue;
                }
                let Some(info) = placeholder_info(&path) else {
                    // Already a plain NTFS file!
                    continue;
                };
                let file_len = meta.len();
                let on_disk = info.on_disk_data_size().max(0) as u64;
                let modified = info.modified_data_size().max(0) as u64;
                let dehydrated = (attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0) || on_disk < file_len;

                if dehydrated && modified == 0 && file_len > 0 {
                    // Purely cloud-only (or partial cache) stub with zero unsynced edits:
                    // delete the dead OneDrive stub so BetterDrive recreates a clean placeholder.
                    let mut ro = WritableFileGuard::acquire(&path);
                    match std::fs::remove_file(&path) {
                        Ok(()) => {
                            ro.disarm();
                            report.removed_dehydrated_stubs += 1;
                        }
                        Err(_) => report.locked_foreign_placeholders.push(path),
                    }
                } else {
                    // Hydrated (or modified) file: revert placeholder metadata in-place,
                    // keeping 100% of the file bytes untouched on disk.
                    match revert_placeholder_path(&path, false) {
                        Ok(()) => report.reverted_placeholders += 1,
                        Err(_) => report.locked_foreign_placeholders.push(path),
                    }
                }
            }
        }

        // Process placeholder directories bottom-up.
        for (dir, was_unpopulated) in dirs_postorder.into_iter().rev() {
            if was_unpopulated && std::fs::remove_dir(&dir).is_ok() {
                report.removed_empty_cloud_dirs += 1;
                continue;
            }
            if placeholder_info(&dir).is_some() {
                match revert_placeholder_path(&dir, true) {
                    Ok(()) => report.reverted_placeholders += 1,
                    Err(_) => report.locked_foreign_placeholders.push(dir),
                }
            }
        }

        // Finally, revert the root directory itself if it still carries placeholder metadata.
        if placeholder_info(root).is_some() && revert_placeholder_path(root, true).is_ok() {
            report.reverted_placeholders += 1;
        }
    }

    /// Scrubs any surviving placeholder reparse points under `root` (e.g. after unregistering
    /// BetterDrive during a rollback to OneDrive so OneDrive sees plain NTFS files).
    pub fn scrub_remaining_placeholders(root: &Path) -> TakeoverReport {
        let mut report = TakeoverReport {
            root: root.to_owned(),
            ..TakeoverReport::default()
        };
        if root.is_dir() {
            scrub_foreign_placeholders(root, &mut report);
        }
        report
    }

    /// Returns `true` if `path` is a regular file whose bytes are 100% resident on disk
    /// (never triggering Cloud Files hydration).
    pub fn is_fully_hydrated_on_disk(path: &Path) -> bool {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        let attrs = meta.file_attributes();
        if attrs & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_RECALL_ON_OPEN) != 0 {
            return false;
        }
        let file_len = meta.len();
        if file_len == 0 {
            return true;
        }
        match placeholder_info(path) {
            Some(info) => info.on_disk_data_size().max(0) as u64 >= file_len,
            None => true,
        }
    }

    /// Returns `true` if `dir` is an unpopulated Cloud Files directory placeholder.
    pub fn is_dir_unpopulated_path(dir: &Path) -> bool {
        let Ok(meta) = std::fs::symlink_metadata(dir) else {
            return false;
        };
        meta.is_dir() && is_dir_unpopulated(dir, meta.file_attributes())
    }

    /// Re-applies `PinState::Pinned` ("Always keep on this device") to paths snapshotted
    /// before an in-place takeover, returning `(restored_count, skipped_count)`.
    pub fn restore_pin_states(root: &Path, pinned_relative_paths: &[PathBuf]) -> (usize, usize) {
        let mut restored = 0usize;
        let mut skipped = 0usize;
        for rel in pinned_relative_paths {
            let full = root.join(rel);
            if !full.exists() {
                skipped += 1;
                continue;
            }
            if set_pin_state(&full, PinState::Pinned).is_ok() {
                restored += 1;
            } else {
                skipped += 1;
            }
        }
        (restored, skipped)
    }

    /// Re-export for sandbox verification: checks whether `path` currently carries
    /// any Cloud Filter placeholder metadata.
    pub fn is_placeholder(path: &Path) -> bool {
        placeholder_info(path).is_some()
    }

    /// Re-export for sandbox verification: returns the current `PinState` of `path`.
    pub fn pin_state_of(path: &Path) -> Option<PinState> {
        placeholder_info(path).map(|i| i.pin_state())
    }

    /// Re-export for sandbox verification: converts a plain file into a placeholder
    /// with the supplied blob (without needing to expose internal `Placeholder` plumbing).
    pub fn convert_for_test(path: &Path, blob: Vec<u8>, dehydrate: bool, pin: PinState) -> Result<(), String> {
        let mut ph = Placeholder::options()
            .exclusive()
            .write_access()
            .open(path)
            .map_err(|e| e.to_string())?;
        let mut opts = cloud_filter::placeholder::ConvertOptions::default()
            .blob(blob)
            .mark_in_sync();
        if dehydrate {
            opts = opts.dehydrate();
        }
        ph.convert_to_placeholder(opts, None).map_err(|e| e.to_string())?;
        if pin != PinState::Unspecified {
            ph.mark_pin(pin, cloud_filter::placeholder::PinOptions::default())
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

#[cfg(windows)]
pub use win::{
    audit_folder, convert_for_test, is_dir_unpopulated_path, is_fully_hydrated_on_disk, is_placeholder,
    list_sync_roots, pin_state_of, prepare_in_place_takeover, restore_pin_states, scrub_remaining_placeholders,
    sync_root_at,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_winrt_sync_root_id_cleanly() {
        assert_eq!(
            SyncRootRecord::split_id("OneDrive!S-1-5-21-123456!Business1"),
            ("OneDrive".into(), "Business1".into())
        );
        assert_eq!(
            SyncRootRecord::split_id("BetterDrive!S-1-5-21-123456!alice@acme.com"),
            ("BetterDrive".into(), "alice@acme.com".into())
        );
        assert_eq!(SyncRootRecord::split_id("Weird"), ("Weird".into(), "".into()));
    }

    #[test]
    fn recognizes_localized_personal_vault_and_internal_names() {
        assert!(is_personal_vault_name("Personal Vault"));
        assert!(is_personal_vault_name("Coffre-fort personnel"));
        assert!(is_personal_vault_name("  TRESOR "));
        assert!(is_personal_vault_name("Личное хранилище"));
        assert!(is_personal_vault_name("ALMACÉN PERSONAL"));
        assert!(!is_personal_vault_name("Projects"));

        assert!(is_onedrive_internal_name(".849C9593-D756-4E56-8D6E-42412F2A707B"));
        assert!(is_onedrive_internal_name("desktop.ini"));
        assert!(!is_onedrive_internal_name("notes.txt"));
    }

    #[test]
    fn case_insensitive_path_equality_works() {
        assert!(same_path_ci(
            Path::new("C:/Users/Alice/OneDrive - Acme"),
            Path::new("c:/users/alice/onedrive - acme")
        ));
        assert!(!same_path_ci(
            Path::new("C:/Users/Alice/OneDrive"),
            Path::new("C:/Users/Alice/BetterDrive")
        ));
    }

    #[test]
    fn preflight_rejects_office_lock_files_before_probing() {
        let audit = FolderAudit {
            office_lock_files: vec![PathBuf::from("Docs/~$Budget.xlsx")],
            ..FolderAudit::default()
        };
        let opts = TakeoverOptions::default();
        let mut probed = false;
        let err = check_preflight_locks(&audit, &opts, || {
            probed = true;
            Vec::new()
        })
        .unwrap_err();
        assert!(!probed, "should fail on Office lock files before probing placeholders");
        assert!(err.contains("Office lock"), "unexpected error: {err}");
    }

    #[test]
    fn preflight_rejects_locked_foreign_placeholders() {
        let audit = FolderAudit::default();
        let opts = TakeoverOptions::default();
        let err = check_preflight_locks(&audit, &opts, || vec![PathBuf::from("C:/OneDrive/Report.docx")]).unwrap_err();
        assert!(err.contains("locked"), "unexpected error: {err}");
    }

    #[test]
    fn preflight_allows_clean_folder_or_ignore_locked() {
        let clean = FolderAudit::default();
        assert!(check_preflight_locks(&clean, &TakeoverOptions::default(), Vec::new).is_ok());

        let with_locks = FolderAudit {
            office_lock_files: vec![PathBuf::from("~$Report.docx")],
            ..FolderAudit::default()
        };
        let ignore = TakeoverOptions {
            ignore_locked: true,
            ..TakeoverOptions::default()
        };
        let mut probed = false;
        assert!(check_preflight_locks(&with_locks, &ignore, || {
            probed = true;
            vec![PathBuf::from("locked.docx")]
        })
        .is_ok());
        assert!(!probed);
    }
}
