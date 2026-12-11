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

/// Live sub-stage progress emitted during [`prepare_in_place_takeover_with_progress`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TakeoverProgress {
    /// Walking the local folder before unregistering the foreign sync root.
    Scanning { scanned: u64 },
    /// Verifying hydrated files are not locked before unregistering.
    Preflight,
    /// Calling Windows `StorageProviderSyncRootManager::Unregister`.
    Unregistering,
    /// Scrubbing surviving foreign placeholders / stubs after unregistering.
    Scrubbing { done: u64, total: u64 },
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

#[cfg(any(windows, test))]
mod planner {
    use super::*;

    /// Action to apply to a foreign placeholder file during in-place takeover scrub.
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) enum FileScrubAction {
        /// Delete a purely cloud-only (or unmodified partial) stub so BetterDrive recreates it.
        RemoveDehydratedStub(PathBuf),
        /// Revert a hydrated (or modified/zero-byte) foreign placeholder to a plain NTFS file.
        RevertPlaceholder(PathBuf),
    }

    /// Scrub actions collected during a single directory traversal, applied only after
    /// hard-blocker checks pass and the foreign sync root has been unregistered.
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub(crate) struct ScrubPlan {
        pub file_actions: Vec<FileScrubAction>,
        /// Placeholder directories in top-down discovery order `(path, was_unpopulated)`;
        /// iterate in reverse to process bottom-up.
        pub dirs_postorder: Vec<(PathBuf, bool)>,
        pub root_is_placeholder: bool,
    }

    /// Platform-independent file placeholder metadata needed for audit & scrub classification.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct FilePlaceholderMeta {
        pub on_disk: u64,
        pub modified: u64,
        pub is_in_sync: bool,
        pub dehydrated_flag: bool,
    }

    /// Platform-independent directory entry attributes.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub(crate) struct EntryAttrs {
        pub is_dir: bool,
        pub is_file: bool,
        pub is_symlink: bool,
        pub is_pinned: bool,
        pub is_reparse_point: bool,
        pub file_len: u64,
        pub raw_attrs: u32,
    }

    pub(crate) trait TreeInspector {
        fn entry_attrs(&mut self, path: &Path) -> Option<EntryAttrs>;
        /// Returns `(name, path, inline_attrs)`. Implementations that already obtain
        /// metadata from `read_dir` (e.g. Windows `WIN32_FIND_DATAW`) return `Some(attrs)`
        /// to avoid a redundant per-entry `symlink_metadata` syscall.
        fn read_dir(&mut self, dir: &Path) -> std::io::Result<Vec<(String, PathBuf, Option<EntryAttrs>)>>;
        /// Returns `(is_placeholder, is_unpopulated)` using a single handle open.
        fn inspect_dir(&mut self, path: &Path, raw_attrs: u32) -> (bool, bool);
        fn inspect_file(&mut self, path: &Path, raw_attrs: u32) -> Option<FilePlaceholderMeta>;
        /// Returns `true` when `path` currently has an active open data handle held by another process.
        /// Only called on already-hydrated or plain local files (never dehydrated placeholders).
        fn is_file_in_use(&mut self, _path: &Path) -> bool {
            false
        }
    }

    const OFFICE_EXTENSIONS: &[&str] = &[
        "doc", "docx", "docm", "dotx", "dotm", "rtf", "xls", "xlsx", "xlsm", "xlsb", "ppt", "pptx", "pptm",
    ];

    fn split_office_name(name: &str) -> Option<(String, String)> {
        let (stem, ext) = name.rsplit_once('.')?;
        let ext_lower = ext.to_ascii_lowercase();
        OFFICE_EXTENSIONS
            .contains(&ext_lower.as_str())
            .then(|| (stem.to_lowercase(), ext_lower))
    }

    /// Returns `true` when `sibling_name` is a plausible Office companion document for the
    /// `~$*` lock file `lock_name` (covering exact `~$<name>` locks used by Excel/PowerPoint
    /// and 1- or 2-character prefix replacement used by Word for longer filenames).
    pub(super) fn office_lock_matches_companion(lock_name: &str, sibling_name: &str) -> bool {
        let Some(rest) = lock_name.strip_prefix("~$") else {
            return false;
        };
        if rest.is_empty() || sibling_name.is_empty() || sibling_name.starts_with("~$") {
            return false;
        }
        if sibling_name.to_lowercase() == rest.to_lowercase() {
            return true;
        }
        let (Some((lock_stem, lock_ext)), Some((sib_stem, sib_ext))) =
            (split_office_name(rest), split_office_name(sibling_name))
        else {
            return false;
        };
        if lock_ext != sib_ext || lock_stem.is_empty() {
            return false;
        }
        let lock_chars = lock_stem.chars().count();
        let sib_chars = sib_stem.chars().count();
        sib_chars >= lock_chars && sib_chars <= lock_chars + 2 && sib_stem.ends_with(&lock_stem)
    }

    pub(crate) trait ScrubApplier {
        fn remove_stub(&mut self, path: &Path) -> Result<(), ()>;
        fn revert_file(&mut self, path: &Path) -> Result<(), ()>;
        fn remove_empty_dir(&mut self, path: &Path) -> Result<(), ()>;
        fn is_dir_placeholder(&mut self, path: &Path) -> bool;
        fn revert_dir(&mut self, path: &Path) -> Result<(), ()>;
    }

    fn classify_file_scrub(path: PathBuf, file_len: u64, info: FilePlaceholderMeta) -> FileScrubAction {
        let dehydrated = info.dehydrated_flag || info.on_disk < file_len;
        if (info.dehydrated_flag || (dehydrated && file_len > 0)) && info.modified == 0 {
            FileScrubAction::RemoveDehydratedStub(path)
        } else {
            FileScrubAction::RevertPlaceholder(path)
        }
    }

    /// Walks `root` at most once, populating `FolderAudit` and (when `collect_scrub` is true)
    /// collecting all file/directory scrub actions in memory without mutating any files.
    pub(crate) fn walk_and_plan(
        root: &Path,
        sync_root: Option<SyncRootRecord>,
        collect_scrub: bool,
        inspector: &mut impl TreeInspector,
    ) -> (FolderAudit, ScrubPlan) {
        walk_and_plan_with_progress(root, sync_root, collect_scrub, inspector, |_| {})
    }

    pub(crate) fn walk_and_plan_with_progress(
        root: &Path,
        sync_root: Option<SyncRootRecord>,
        collect_scrub: bool,
        inspector: &mut impl TreeInspector,
        mut on_scanned: impl FnMut(u64),
    ) -> (FolderAudit, ScrubPlan) {
        let mut audit = FolderAudit {
            root: root.to_owned(),
            sync_root,
            ..FolderAudit::default()
        };
        let mut plan = ScrubPlan::default();
        let Some(root_attrs) = inspector.entry_attrs(root) else {
            return (audit, plan);
        };
        if !root_attrs.is_dir {
            return (audit, plan);
        }
        let (root_is_ph, root_unpopulated) = inspector.inspect_dir(root, root_attrs.raw_attrs);
        if collect_scrub {
            plan.root_is_placeholder = root_is_ph;
        }
        if root_unpopulated {
            audit.unpopulated_folders += 1;
            return (audit, plan);
        }

        let mut scanned = 0u64;
        let mut stack = vec![(root.to_owned(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            if depth > 64 {
                continue;
            }
            let Ok(entries) = inspector.read_dir(&dir) else {
                audit.unreadable_dirs.push(dir);
                continue;
            };
            audit.listed_folders += 1;
            let dir_has_office_lock = entries.iter().any(|(n, _, _)| n.starts_with("~$"));
            let mut dir_office_locks: Vec<(String, PathBuf, PathBuf)> = Vec::new();
            let mut dir_hydrated_companions: Vec<(String, PathBuf)> = Vec::new();
            for (name, path, inline_attrs) in entries {
                scanned += 1;
                if scanned.is_multiple_of(256) {
                    on_scanned(scanned);
                }
                let Some(attrs) = inline_attrs.or_else(|| inspector.entry_attrs(&path)) else {
                    continue;
                };

                // Detect Personal Vault at top level (whether junction, reparse point, or folder).
                if depth == 0 && is_personal_vault_name(&name) {
                    audit.personal_vault_present = true;
                    continue;
                }
                if attrs.is_symlink {
                    continue;
                }

                let internal = is_onedrive_internal_name(&name);
                let rel = path.strip_prefix(root).unwrap_or(&path).to_path_buf();
                if !internal && attrs.is_pinned {
                    audit.pinned_relative_paths.push(rel.clone());
                }

                if attrs.is_dir {
                    if internal && !collect_scrub {
                        continue;
                    }
                    // Never descend into non-cloud reparse points (junctions / mount points).
                    let (is_placeholder, is_unpopulated) = inspector.inspect_dir(&path, attrs.raw_attrs);
                    if !is_placeholder && attrs.is_reparse_point {
                        continue;
                    }
                    if is_unpopulated {
                        if !internal {
                            audit.unpopulated_folders += 1;
                        }
                    } else {
                        stack.push((path.clone(), depth + 1));
                    }
                    if collect_scrub && is_placeholder {
                        plan.dirs_postorder.push((path, is_unpopulated));
                    }
                    continue;
                }
                if !attrs.is_file {
                    continue;
                }

                let is_office_lock = !internal && name.starts_with("~$");
                if internal || is_office_lock {
                    let ph_info = if is_office_lock || collect_scrub {
                        inspector.inspect_file(&path, attrs.raw_attrs)
                    } else {
                        None
                    };
                    if is_office_lock {
                        // A dehydrated cloud-only `~$*` stub synced from SharePoint cannot be
                        // open in local Office; only inspect hydrated/plain lock files below.
                        let is_dehydrated = ph_info
                            .is_some_and(|info| info.dehydrated_flag || (attrs.file_len > 0 && info.on_disk == 0));
                        if !is_dehydrated {
                            dir_office_locks.push((name, path.clone(), rel));
                        }
                    }
                    if collect_scrub {
                        if let Some(info) = ph_info {
                            plan.file_actions.push(classify_file_scrub(path, attrs.file_len, info));
                        }
                    }
                    continue;
                }

                if name.to_ascii_lowercase().ends_with(".url") && attrs.file_len < 4096 {
                    // OneDrive represents OneNote notebooks as tiny `.url` web shortcuts.
                    audit.onenote_shortcuts += 1;
                }

                let file_len = attrs.file_len;
                match inspector.inspect_file(&path, attrs.raw_attrs) {
                    Some(info) => {
                        if file_len == 0 || (!info.dehydrated_flag && info.on_disk >= file_len) {
                            audit.hydrated_files += 1;
                            audit.hydrated_bytes = audit.hydrated_bytes.saturating_add(file_len);
                            if !info.is_in_sync || info.modified > 0 {
                                audit.modified_placeholders += 1;
                            }
                            if dir_has_office_lock {
                                dir_hydrated_companions.push((name, path.clone()));
                            }
                        } else if info.on_disk == 0 {
                            audit.dehydrated_files += 1;
                        } else {
                            audit.partial_files += 1;
                            if info.modified > 0 {
                                audit.partial_modified_files.push(rel);
                            }
                        }
                        if collect_scrub {
                            plan.file_actions.push(classify_file_scrub(path, file_len, info));
                        }
                    }
                    None => {
                        audit.plain_local_files += 1;
                        audit.hydrated_files += 1;
                        audit.hydrated_bytes = audit.hydrated_bytes.saturating_add(file_len);
                        if dir_has_office_lock {
                            dir_hydrated_companions.push((name, path));
                        }
                    }
                }
            }
            // Only flag `~$*` lock files as active when the lock file itself OR a matching
            // hydrated companion document currently has an open OS handle. Stale/orphaned `~$`
            // files left behind by past crashes or colleagues in SharePoint are ignored.
            for (lock_name, lock_path, lock_rel) in dir_office_locks {
                let active = inspector.is_file_in_use(&lock_path)
                    || dir_hydrated_companions.iter().any(|(sib_name, sib_path)| {
                        office_lock_matches_companion(&lock_name, sib_name) && inspector.is_file_in_use(sib_path)
                    });
                if active {
                    audit.office_lock_files.push(lock_rel);
                }
            }
        }
        if scanned > 0 {
            on_scanned(scanned);
        }
        (audit, plan)
    }

    #[cfg(test)]
    pub(crate) fn apply_scrub_plan(
        root: &Path,
        plan: ScrubPlan,
        report: &mut TakeoverReport,
        applier: &mut impl ScrubApplier,
    ) {
        apply_scrub_plan_with_progress(root, plan, report, applier, |_, _| {});
    }

    #[cfg(test)]
    pub(crate) fn apply_scrub_plan_with_progress(
        root: &Path,
        plan: ScrubPlan,
        report: &mut TakeoverReport,
        applier: &mut impl ScrubApplier,
        mut on_progress: impl FnMut(u64, u64),
    ) {
        let total = (plan.file_actions.len() + plan.dirs_postorder.len()) as u64;
        let mut done = 0u64;
        if total > 0 {
            on_progress(0, total);
        }
        for action in plan.file_actions {
            match action {
                FileScrubAction::RemoveDehydratedStub(path) => match applier.remove_stub(&path) {
                    Ok(()) => report.removed_dehydrated_stubs += 1,
                    Err(()) => report.locked_foreign_placeholders.push(path),
                },
                FileScrubAction::RevertPlaceholder(path) => match applier.revert_file(&path) {
                    Ok(()) => report.reverted_placeholders += 1,
                    Err(()) => report.locked_foreign_placeholders.push(path),
                },
            }
            done += 1;
            if done.is_multiple_of(256) {
                on_progress(done, total);
            }
        }

        // Process placeholder directories bottom-up so children are always clean before their parent.
        for (dir, was_unpopulated) in plan.dirs_postorder.into_iter().rev() {
            if was_unpopulated && applier.remove_empty_dir(&dir).is_ok() {
                report.removed_empty_cloud_dirs += 1;
                done += 1;
                if done.is_multiple_of(256) {
                    on_progress(done, total);
                }
                continue;
            }
            if applier.is_dir_placeholder(&dir) {
                match applier.revert_dir(&dir) {
                    Ok(()) => report.reverted_placeholders += 1,
                    Err(()) => report.locked_foreign_placeholders.push(dir),
                }
            }
            done += 1;
            if done.is_multiple_of(256) {
                on_progress(done, total);
            }
        }

        // Finally, revert the root directory itself if it still carries placeholder metadata.
        if plan.root_is_placeholder && applier.is_dir_placeholder(root) {
            match applier.revert_dir(root) {
                Ok(()) => report.reverted_placeholders += 1,
                Err(()) => report.locked_foreign_placeholders.push(root.to_owned()),
            }
        }
        if total > 0 {
            on_progress(total, total);
        }
    }
}

#[cfg(windows)]
mod win {
    use super::planner::{
        walk_and_plan, walk_and_plan_with_progress, EntryAttrs, FilePlaceholderMeta, FileScrubAction, ScrubApplier,
        ScrubPlan, TreeInspector,
    };
    use super::*;

    use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
    use std::os::windows::io::AsRawHandle as _;
    use std::os::windows::process::CommandExt as _;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    use cloud_filter::placeholder::{PinState, Placeholder};
    use cloud_filter::root::{active_roots, SyncRootId};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::CloudFilters::{CfRevertPlaceholder, CF_REVERT_FLAG_NONE};

    use crate::acl_win::WritableFileGuard;
    use crate::windows::{
        inspect_dir_placeholder, open_attr_placeholder, placeholder_info, set_pin_state, Error, FILE_ATTRIBUTE_PINNED,
        FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_FLAG_BACKUP_SEMANTICS,
    };

    const FILE_WRITE_DATA: u32 = 0x0000_0002;
    const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;
    const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;
    const DELETE_ACCESS: u32 = 0x0001_0000;
    const WRITE_DAC: u32 = 0x0004_0000;
    const GENERIC_READ_WRITE: u32 = 0xC000_0000;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    const ERROR_LOCK_VIOLATION: i32 = 33;
    const HRESULT_NOT_A_CLOUD_FILE: u32 = 0x8007_0178;
    const HRESULT_FILE_NOT_FOUND: u32 = 0x8007_0002;
    const HRESULT_PATH_NOT_FOUND: u32 = 0x8007_0003;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// Navigates any open Windows File Explorer window/tab currently viewing any path
    /// inside `paths` away to `shell:MyComputerFolder` before Cloud Files sync root
    /// or Shell namespace unregistration, preventing Explorer's
    /// `ERROR_NO_ASSOCIATION` ("Ce fichier ne contient pas d'application associee...")
    /// dialog on orphaned virtual PIDLs.
    pub fn redirect_explorer_away_from_paths(paths: &[&Path]) -> usize {
        let mut norm_roots: Vec<String> = Vec::new();
        for p in paths {
            let trimmed = p
                .to_string_lossy()
                .trim()
                .trim_end_matches(['\\', '/'])
                .to_ascii_lowercase();
            if !trimmed.is_empty() && !norm_roots.contains(&trimmed) {
                norm_roots.push(trimmed);
            }
        }
        if norm_roots.is_empty() {
            return 0;
        }
        let started = std::time::Instant::now();
        let joined = norm_roots.join("|");
        let script = concat!(
            "$roots = @($env:BD_REDIRECT_ROOTS -split '\\|' | Where-Object { $_ }); ",
            "if (-not $roots) { Write-Output 0; exit 0 }; ",
            "$shell = New-Object -ComObject Shell.Application; ",
            "$n = 0; ",
            "foreach ($w in @($shell.Windows())) { ",
            "try { ",
            "$p = $null; ",
            "try { $p = $w.Document.Folder.Self.Path } catch {}; ",
            "if (-not $p -and $w.LocationURL -and $w.LocationURL.StartsWith('file:', [System.StringComparison]::OrdinalIgnoreCase)) { ",
            "try { $p = ([System.Uri]$w.LocationURL).LocalPath } catch {} ",
            "}; ",
            "if ($p) { ",
            "$norm = $p.TrimEnd('\\','/').ToLowerInvariant(); ",
            "foreach ($r in $roots) { ",
            "if ($norm -eq $r -or $norm.StartsWith($r + '\\')) { ",
            "$w.Navigate2('shell:MyComputerFolder'); ",
            "$n++; ",
            "break ",
            "} ",
            "} ",
            "} ",
            "} catch {} ",
            "}; ",
            "Write-Output $n"
        );
        let Ok(mut child) = std::process::Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-WindowStyle",
                "Hidden",
                "-Command",
                script,
            ])
            .env("BD_REDIRECT_ROOTS", &joined)
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return 0;
        };

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::warn!(
                        target: "bd_cloudfiles::takeover",
                        duration_ms = started.elapsed().as_millis() as u64,
                        "Explorer redirect timed out"
                    );
                    return 0;
                }
            }
        }
        let redirected = child
            .wait_with_output()
            .ok()
            .and_then(|out| String::from_utf8_lossy(&out.stdout).trim().parse::<usize>().ok())
            .unwrap_or(0);
        if redirected > 0 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            tracing::info!(
                target: "bd_cloudfiles::takeover",
                redirected,
                duration_ms = started.elapsed().as_millis() as u64,
                "redirected Explorer tabs away from sync root"
            );
        }
        redirected
    }

    struct WinInspector;

    fn entry_attrs_from_meta(meta: &std::fs::Metadata) -> EntryAttrs {
        let raw_attrs = meta.file_attributes();
        EntryAttrs {
            is_dir: meta.is_dir(),
            is_file: meta.is_file(),
            is_symlink: meta.file_type().is_symlink(),
            is_pinned: raw_attrs & FILE_ATTRIBUTE_PINNED != 0,
            is_reparse_point: raw_attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0,
            file_len: meta.len(),
            raw_attrs,
        }
    }

    impl TreeInspector for WinInspector {
        fn entry_attrs(&mut self, path: &Path) -> Option<EntryAttrs> {
            let meta = std::fs::symlink_metadata(path).ok()?;
            Some(entry_attrs_from_meta(&meta))
        }

        fn read_dir(&mut self, dir: &Path) -> std::io::Result<Vec<(String, PathBuf, Option<EntryAttrs>)>> {
            let entries = std::fs::read_dir(dir)?;
            Ok(entries
                .flatten()
                .map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    // On Windows, `DirEntry::metadata()` reads the already-fetched `WIN32_FIND_DATAW`
                    // without issuing an extra `GetFileAttributesExW` syscall per entry.
                    let attrs = entry.metadata().ok().map(|m| entry_attrs_from_meta(&m));
                    (name, entry.path(), attrs)
                })
                .collect())
        }

        fn inspect_dir(&mut self, path: &Path, raw_attrs: u32) -> (bool, bool) {
            if raw_attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                return (false, false);
            }
            if raw_attrs & FILE_ATTRIBUTE_RECALL_ON_OPEN != 0 {
                return (true, true);
            }
            inspect_dir_placeholder(path, raw_attrs)
        }

        fn inspect_file(&mut self, path: &Path, raw_attrs: u32) -> Option<FilePlaceholderMeta> {
            // Non-reparse files cannot carry Cloud Files placeholder metadata.
            if raw_attrs & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
                return None;
            }
            // Pure dehydrated cloud-only stubs (`RECALL_ON_DATA_ACCESS | OFFLINE`) hold 0 bytes
            // on disk and cannot carry local modifications — avoid a kernel handle open + ioctl
            // on hundreds of thousands of stubs.
            if raw_attrs & (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_OFFLINE)
                == (FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_OFFLINE)
            {
                return Some(FilePlaceholderMeta {
                    on_disk: 0,
                    modified: 0,
                    is_in_sync: true,
                    dehydrated_flag: true,
                });
            }
            let info = placeholder_info(path)?;
            Some(FilePlaceholderMeta {
                on_disk: info.on_disk_data_size().max(0) as u64,
                modified: info.modified_data_size().max(0) as u64,
                is_in_sync: info.is_in_sync(),
                dehydrated_flag: raw_attrs & FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS != 0,
            })
        }

        fn is_file_in_use(&mut self, path: &Path) -> bool {
            // Requesting `DELETE` access with `share_mode(0)` participates in NT share-access
            // checks without reading/writing data (never hydrating) and without deleting the file.
            // Fails with `ERROR_SHARING_VIOLATION` iff another process currently holds an open
            // data or delete handle to `path`.
            let mut opts = std::fs::OpenOptions::new();
            opts.access_mode(DELETE_ACCESS).share_mode(0);
            match opts.open(path) {
                Ok(_) => false,
                Err(err) => matches!(err.raw_os_error(), Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)),
            }
        }
    }

    struct WinApplier {
        logged_errors: usize,
    }

    impl WinApplier {
        fn new() -> Self {
            Self { logged_errors: 0 }
        }

        fn log_failure(&mut self, op: &str, path: &Path, err: &str) {
            if self.logged_errors < 5 {
                self.logged_errors += 1;
                bd_activity::log_warn(
                    "folder",
                    "takeover",
                    format!("{op} failed for {}: {err}", path.display()),
                );
            }
        }
    }

    fn has_reparse_point(path: &Path) -> bool {
        std::fs::symlink_metadata(path)
            .ok()
            .is_some_and(|m| m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0)
    }

    fn remove_stub_fast(path: &Path) -> Result<(), String> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            // `SyncRootId::unregister()` automatically deletes most dehydrated stubs;
            // a missing file here means Windows already scrubbed it cleanly.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                let mut ro = WritableFileGuard::acquire(path);
                match std::fs::remove_file(path) {
                    Ok(()) => {
                        ro.disarm();
                        Ok(())
                    }
                    Err(e2) if e2.kind() == std::io::ErrorKind::NotFound => {
                        ro.disarm();
                        Ok(())
                    }
                    Err(e2) => Err(e2.to_string()),
                }
            }
            Err(e) => Err(e.to_string()),
        }
    }

    impl ScrubApplier for WinApplier {
        fn remove_stub(&mut self, path: &Path) -> Result<(), ()> {
            match remove_stub_fast(path) {
                Ok(()) => Ok(()),
                Err(e) => {
                    self.log_failure("remove_stub", path, &e);
                    Err(())
                }
            }
        }

        fn revert_file(&mut self, path: &Path) -> Result<(), ()> {
            // `SyncRootId::unregister()` automatically reverts most hydrated placeholders
            // back to plain NTFS files; skip anything already plain or removed without
            // opening a Cloud Files handle.
            if !has_reparse_point(path) || placeholder_info(path).is_none() {
                return Ok(());
            }
            match revert_placeholder_path(path, false) {
                Ok(()) => Ok(()),
                Err(e) => {
                    self.log_failure("revert_file", path, &e);
                    Err(())
                }
            }
        }

        fn remove_empty_dir(&mut self, path: &Path) -> Result<(), ()> {
            match std::fs::remove_dir(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err(()),
            }
        }

        fn is_dir_placeholder(&mut self, path: &Path) -> bool {
            has_reparse_point(path) && placeholder_info(path).is_some()
        }

        fn revert_dir(&mut self, path: &Path) -> Result<(), ()> {
            if !has_reparse_point(path) || placeholder_info(path).is_none() {
                return Ok(());
            }
            match revert_placeholder_path(path, true) {
                Ok(()) => Ok(()),
                Err(e) => {
                    self.log_failure("revert_dir", path, &e);
                    Err(())
                }
            }
        }
    }

    /// Calls `CfRevertPlaceholder` on an open handle, turning a hydrated cloud placeholder
    /// back into an ordinary NTFS file/directory while preserving 100% of its on-disk bytes.
    ///
    /// Per Microsoft Learn (`cfapi.h`), `CfRevertPlaceholder` requires `FILE_WRITE_DATA`
    /// (`FILE_ADD_FILE` on directories) or `WRITE_DAC` — `FILE_WRITE_ATTRIBUTES` alone fails
    /// with `STATUS_CLOUD_FILE_ACCESS_DENIED` (`0x8007017A`).
    fn revert_placeholder_path(path: &Path, is_dir: bool) -> Result<(), String> {
        let _ro = (!is_dir).then(|| WritableFileGuard::acquire(path));
        let access_masks = [
            FILE_WRITE_DATA | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
            WRITE_DAC | FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
            GENERIC_READ_WRITE,
        ];
        let mut last_err = String::new();
        for access in access_masks {
            let mut opts = std::fs::OpenOptions::new();
            opts.access_mode(access).share_mode(0x7);
            if is_dir {
                opts.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
            }
            let file = match opts.open(path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => {
                    last_err = e.to_string();
                    continue;
                }
            };
            // SAFETY: `file` owns a valid open Win32 file/directory handle for the duration of the call.
            let hr = unsafe {
                CfRevertPlaceholder(
                    file.as_raw_handle() as HANDLE,
                    CF_REVERT_FLAG_NONE,
                    std::ptr::null_mut(),
                )
            };
            if hr >= 0 {
                return Ok(());
            }
            let code = hr as u32;
            if matches!(
                code,
                HRESULT_NOT_A_CLOUD_FILE | HRESULT_FILE_NOT_FOUND | HRESULT_PATH_NOT_FOUND
            ) {
                return Ok(());
            }
            last_err = format!("CfRevertPlaceholder failed (0x{code:08X})");
        }
        Err(last_err)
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

    /// Performs a read-only, strictly non-hydrating audit of `root`, matching its sync root
    /// against a pre-fetched `sync_roots` slice (avoiding repeated WinRT enumeration).
    pub fn audit_folder_with_sync_roots(root: &Path, sync_roots: &[SyncRootRecord]) -> FolderAudit {
        let sync_root = sync_roots.iter().find(|r| same_path_ci(&r.path, root)).cloned();
        let (audit, _) = walk_and_plan(root, sync_root, false, &mut WinInspector);
        audit
    }

    /// Performs a read-only, strictly non-hydrating audit of `root`.
    pub fn audit_folder(root: &Path) -> FolderAudit {
        let sync_roots = list_sync_roots().unwrap_or_default();
        audit_folder_with_sync_roots(root, &sync_roots)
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
        prepare_in_place_takeover_with_progress(root, expected_provider, opts, |_| {})
    }

    /// Like [`prepare_in_place_takeover`], reporting live sub-stage progress (`Scanning`,
    /// `Preflight`, `Unregistering`, `Scrubbing`) and parallelizing dehydrated stub removal
    /// across worker threads on large folders.
    pub fn prepare_in_place_takeover_with_progress(
        root: &Path,
        expected_provider: &str,
        opts: &TakeoverOptions,
        on_progress: impl Fn(TakeoverProgress) + Sync,
    ) -> Result<TakeoverReport, Error> {
        let started = std::time::Instant::now();
        if !root.is_dir() {
            tracing::warn!(
                target: "bd_cloudfiles::takeover",
                reason = "missing_root_dir",
                "in-place takeover aborted"
            );
            return Err(Error::System(format!("folder does not exist: {}", root.display())));
        }
        on_progress(TakeoverProgress::Scanning { scanned: 0 });
        let sync_root = sync_root_at(root);
        let scan_started = std::time::Instant::now();
        let (pre_audit, plan) = walk_and_plan_with_progress(root, sync_root, true, &mut WinInspector, |scanned| {
            on_progress(TakeoverProgress::Scanning { scanned });
        });
        let scan_ms = scan_started.elapsed().as_millis() as u64;
        if pre_audit.has_hard_blockers() {
            tracing::warn!(
                target: "bd_cloudfiles::takeover",
                partial_modified = pre_audit.partial_modified_files.len(),
                scan_ms,
                "in-place takeover refused: partially hydrated files have unsynced edits"
            );
            return Err(Error::System(format!(
                "refusing in-place takeover: {} partially hydrated file(s) have unsynced local edits",
                pre_audit.partial_modified_files.len()
            )));
        }

        let mut report = TakeoverReport {
            root: root.to_owned(),
            unregistered_sync_root_id: None,
            pre_audit,
            ..TakeoverReport::default()
        };

        // 1. Inspect the existing sync root before making any changes.
        let existing_foreign = match SyncRootId::from_path(root) {
            Ok(existing_id) => {
                let raw = existing_id.to_os_string().to_string_lossy().into_owned();
                let (provider, _) = SyncRootRecord::split_id(&raw);
                if provider.eq_ignore_ascii_case("BetterDrive") {
                    tracing::info!(
                        target: "bd_cloudfiles::takeover",
                        scan_ms,
                        duration_ms = started.elapsed().as_millis() as u64,
                        "sync root already owned by BetterDrive"
                    );
                    // Already owned by BetterDrive — nothing foreign to unregister.
                    return Ok(report);
                }
                if !expected_provider.is_empty() && !provider.eq_ignore_ascii_case(expected_provider) {
                    tracing::warn!(
                        target: "bd_cloudfiles::takeover",
                        provider = %provider,
                        expected_provider,
                        "in-place takeover refused: unexpected sync provider"
                    );
                    return Err(Error::System(format!(
                        "folder is owned by unexpected sync provider '{provider}' (expected '{expected_provider}')"
                    )));
                }
                Some((existing_id, raw))
            }
            Err(_) if opts.allow_unregistered => None,
            Err(e) => {
                tracing::warn!(
                    target: "bd_cloudfiles::takeover",
                    err = %e,
                    "in-place takeover refused: no active sync root"
                );
                return Err(Error::System(format!(
                    "no active sync root found at {} ({e})",
                    root.display()
                )));
            }
        };

        // 2. Read-only lock preflight check BEFORE unregistering OneDrive's sync root so
        //    open Office documents or locked hydrated placeholders abort cleanly without stranding OneDrive.
        on_progress(TakeoverProgress::Preflight);
        let preflight_started = std::time::Instant::now();
        check_preflight_locks(&report.pre_audit, opts, || probe_locked_in_plan(root, &plan)).map_err(|msg| {
            tracing::warn!(target: "bd_cloudfiles::takeover", err = %msg, "in-place takeover preflight failed");
            Error::System(msg)
        })?;
        let preflight_ms = preflight_started.elapsed().as_millis() as u64;

        // 3. Navigate any open Explorer tabs out of the sync root, then unregister.
        on_progress(TakeoverProgress::Unregistering);
        let unreg_started = std::time::Instant::now();
        if let Some((existing_id, raw)) = existing_foreign {
            redirect_explorer_away_from_paths(&[root]);
            existing_id.unregister().map_err(|e| {
                tracing::warn!(target: "bd_cloudfiles::takeover", sync_root_id = %raw, err = %e, "unregister foreign sync root failed");
                Error::System(format!("unregistering foreign sync root '{raw}': {e}"))
            })?;
            report.unregistered_sync_root_id = Some(raw);
        }
        let unregister_ms = unreg_started.elapsed().as_millis() as u64;

        // 4. Scrub any surviving foreign placeholder reparse points bottom-up using the
        //    actions collected during the single walk above, parallelizing stub removal.
        let scrub_started = std::time::Instant::now();
        apply_win_scrub_plan_parallel(root, plan, &mut report, &on_progress);
        let scrub_ms = scrub_started.elapsed().as_millis() as u64;

        tracing::info!(
            target: "bd_cloudfiles::takeover",
            op = "prepare_in_place_takeover",
            scan_ms,
            preflight_ms,
            unregister_ms,
            scrub_ms,
            duration_ms = started.elapsed().as_millis() as u64,
            removed_stubs = report.removed_dehydrated_stubs,
            reverted = report.reverted_placeholders,
            removed_dirs = report.removed_empty_cloud_dirs,
            locked = report.locked_foreign_placeholders.len(),
            "in-place takeover complete"
        );

        if !report.locked_foreign_placeholders.is_empty() && !opts.ignore_locked {
            tracing::warn!(
                target: "bd_cloudfiles::takeover",
                locked = report.locked_foreign_placeholders.len(),
                "in-place takeover finished with locked foreign placeholders"
            );
            return Err(Error::System(format!(
                "{} file(s) still hold foreign cloud placeholders (likely open in another app); close them and retry",
                report.locked_foreign_placeholders.len()
            )));
        }
        Ok(report)
    }

    fn apply_win_scrub_plan_parallel(
        root: &Path,
        plan: ScrubPlan,
        report: &mut TakeoverReport,
        on_progress: &(impl Fn(TakeoverProgress) + Sync),
    ) {
        let total = (plan.file_actions.len() + plan.dirs_postorder.len()) as u64;
        if total > 0 {
            on_progress(TakeoverProgress::Scrubbing { done: 0, total });
        }

        let mut stubs: Vec<PathBuf> = Vec::new();
        let mut reverts: Vec<PathBuf> = Vec::new();
        for action in plan.file_actions {
            match action {
                FileScrubAction::RemoveDehydratedStub(p) => stubs.push(p),
                FileScrubAction::RevertPlaceholder(p) => reverts.push(p),
            }
        }

        let done_counter = AtomicU64::new(0);
        if stubs.len() > 256 {
            let workers = std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 8))
                .unwrap_or(4);
            let chunk_size = stubs.len().div_ceil(workers);
            let removed = AtomicU64::new(0);
            let locked_stubs: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
            let logged = AtomicU64::new(0);
            std::thread::scope(|scope| {
                for chunk in stubs.chunks(chunk_size) {
                    let removed = &removed;
                    let locked_stubs = &locked_stubs;
                    let logged = &logged;
                    let done_counter = &done_counter;
                    scope.spawn(move || {
                        for path in chunk {
                            match remove_stub_fast(path) {
                                Ok(()) => {
                                    removed.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(e) => {
                                    if logged.fetch_add(1, Ordering::Relaxed) < 5 {
                                        bd_activity::log_warn(
                                            "folder",
                                            "takeover",
                                            format!("remove_stub failed for {}: {e}", path.display()),
                                        );
                                    }
                                    if let Ok(mut guard) = locked_stubs.lock() {
                                        guard.push(path.clone());
                                    }
                                }
                            }
                            let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                            if done.is_multiple_of(256) {
                                on_progress(TakeoverProgress::Scrubbing { done, total });
                            }
                        }
                    });
                }
            });
            report.removed_dehydrated_stubs += removed.load(Ordering::Relaxed);
            if let Ok(mut locked) = locked_stubs.into_inner() {
                report.locked_foreign_placeholders.append(&mut locked);
            }
        } else {
            let mut applier = WinApplier::new();
            for path in stubs {
                match applier.remove_stub(&path) {
                    Ok(()) => report.removed_dehydrated_stubs += 1,
                    Err(()) => report.locked_foreign_placeholders.push(path),
                }
                let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                if done.is_multiple_of(256) {
                    on_progress(TakeoverProgress::Scrubbing { done, total });
                }
            }
        }

        let mut applier = WinApplier::new();
        for path in reverts {
            match applier.revert_file(&path) {
                Ok(()) => report.reverted_placeholders += 1,
                Err(()) => report.locked_foreign_placeholders.push(path),
            }
            let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
            if done.is_multiple_of(256) {
                on_progress(TakeoverProgress::Scrubbing { done, total });
            }
        }

        // Process placeholder directories bottom-up so children are always clean before their parent.
        for (dir, was_unpopulated) in plan.dirs_postorder.into_iter().rev() {
            if was_unpopulated && applier.remove_empty_dir(&dir).is_ok() {
                report.removed_empty_cloud_dirs += 1;
                let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
                if done.is_multiple_of(256) {
                    on_progress(TakeoverProgress::Scrubbing { done, total });
                }
                continue;
            }
            if applier.is_dir_placeholder(&dir) {
                match applier.revert_dir(&dir) {
                    Ok(()) => report.reverted_placeholders += 1,
                    Err(()) => report.locked_foreign_placeholders.push(dir),
                }
            }
            let done = done_counter.fetch_add(1, Ordering::Relaxed) + 1;
            if done.is_multiple_of(256) {
                on_progress(TakeoverProgress::Scrubbing { done, total });
            }
        }

        // Finally, revert the root directory itself if it still carries placeholder metadata.
        if plan.root_is_placeholder && applier.is_dir_placeholder(root) {
            match applier.revert_dir(root) {
                Ok(()) => report.reverted_placeholders += 1,
                Err(()) => report.locked_foreign_placeholders.push(root.to_owned()),
            }
        }
        if total > 0 {
            on_progress(TakeoverProgress::Scrubbing { done: total, total });
        }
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

    /// Probes only hydrated files (`RevertPlaceholder`) and populated placeholder directories
    /// for write-attribute access before `unregister()`.
    ///
    /// Dehydrated stubs and unpopulated cloud directories cannot hold open application handles
    /// and are scrubbed by `SyncRootId::unregister()`, so skipping them cuts preflight from
    /// hundreds of thousands of syscalls down to milliseconds.
    fn probe_locked_in_plan(root: &Path, plan: &super::planner::ScrubPlan) -> Vec<PathBuf> {
        let mut locked = Vec::new();
        for action in &plan.file_actions {
            if let super::planner::FileScrubAction::RevertPlaceholder(path) = action {
                if !probe_write_attributes(path, false) {
                    locked.push(path.clone());
                }
            }
        }
        for (dir, was_unpopulated) in &plan.dirs_postorder {
            if !was_unpopulated && !probe_write_attributes(dir, true) {
                locked.push(dir.clone());
            }
        }
        if plan.root_is_placeholder && !probe_write_attributes(root, true) {
            locked.push(root.to_owned());
        }
        locked
    }
    /// Scrubs any surviving placeholder reparse points under `root` (e.g. after unregistering
    /// BetterDrive during a rollback to OneDrive so OneDrive sees plain NTFS files).
    pub fn scrub_remaining_placeholders(root: &Path) -> TakeoverReport {
        let started = std::time::Instant::now();
        let mut report = TakeoverReport {
            root: root.to_owned(),
            ..TakeoverReport::default()
        };
        let mut scan_ms = 0u64;
        if root.is_dir() {
            let scan_started = std::time::Instant::now();
            let (_, plan) = walk_and_plan(root, None, true, &mut WinInspector);
            scan_ms = scan_started.elapsed().as_millis() as u64;
            apply_win_scrub_plan_parallel(root, plan, &mut report, &|_| {});
        }
        tracing::info!(
            target: "bd_cloudfiles::takeover",
            op = "scrub_remaining_placeholders",
            scan_ms,
            duration_ms = started.elapsed().as_millis() as u64,
            removed_stubs = report.removed_dehydrated_stubs,
            reverted = report.reverted_placeholders,
            removed_dirs = report.removed_empty_cloud_dirs,
            locked = report.locked_foreign_placeholders.len(),
            "scrubbed remaining placeholders"
        );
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
    /// before an in-place takeover, returning `(restored_count, remaining_relative_paths)`.
    pub fn restore_pin_states(root: &Path, pinned_relative_paths: &[PathBuf]) -> (usize, Vec<PathBuf>) {
        super::restore_pin_states_with(root, pinned_relative_paths, |full| {
            full.exists() && set_pin_state(full, PinState::Pinned).is_ok()
        })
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
    audit_folder, audit_folder_with_sync_roots, convert_for_test, is_dir_unpopulated_path, is_fully_hydrated_on_disk,
    is_placeholder, list_sync_roots, pin_state_of, prepare_in_place_takeover, prepare_in_place_takeover_with_progress,
    redirect_explorer_away_from_paths, restore_pin_states, scrub_remaining_placeholders, sync_root_at,
};

#[cfg(any(windows, test))]
fn restore_pin_states_with<F>(root: &Path, pinned_relative_paths: &[PathBuf], mut apply_pin: F) -> (usize, Vec<PathBuf>)
where
    F: FnMut(&Path) -> bool,
{
    let mut restored = 0usize;
    let mut remaining = Vec::new();
    for rel in pinned_relative_paths {
        let full = root.join(rel);
        if apply_pin(&full) {
            restored += 1;
        } else {
            remaining.push(rel.clone());
        }
    }
    (restored, remaining)
}

#[cfg(test)]
mod tests {
    use super::planner::{
        apply_scrub_plan, walk_and_plan, EntryAttrs, FilePlaceholderMeta, ScrubApplier, TreeInspector,
    };
    use super::*;
    use std::collections::{HashMap, HashSet};

    struct MockNode {
        attrs: EntryAttrs,
        children: Vec<(String, PathBuf)>,
        dir_placeholder: Option<(bool, bool)>,
        file_placeholder: Option<FilePlaceholderMeta>,
    }

    struct MockTree {
        nodes: HashMap<PathBuf, MockNode>,
        attr_visits: HashMap<PathBuf, usize>,
        dir_inspect_visits: HashMap<PathBuf, usize>,
        file_inspect_visits: HashMap<PathBuf, usize>,
        in_use: HashSet<PathBuf>,
    }

    impl MockTree {
        fn new() -> Self {
            Self {
                nodes: HashMap::new(),
                attr_visits: HashMap::new(),
                dir_inspect_visits: HashMap::new(),
                file_inspect_visits: HashMap::new(),
                in_use: HashSet::new(),
            }
        }

        fn add_dir(&mut self, path: &Path, is_placeholder: bool, is_unpopulated: bool, children: Vec<(&str, PathBuf)>) {
            self.nodes.insert(
                path.to_path_buf(),
                MockNode {
                    attrs: EntryAttrs {
                        is_dir: true,
                        ..EntryAttrs::default()
                    },
                    children: children.into_iter().map(|(n, p)| (n.to_owned(), p)).collect(),
                    dir_placeholder: Some((is_placeholder, is_unpopulated)),
                    file_placeholder: None,
                },
            );
        }

        fn add_file(&mut self, path: &Path, len: u64, is_pinned: bool, placeholder: Option<FilePlaceholderMeta>) {
            self.nodes.insert(
                path.to_path_buf(),
                MockNode {
                    attrs: EntryAttrs {
                        is_file: true,
                        is_pinned,
                        file_len: len,
                        ..EntryAttrs::default()
                    },
                    children: Vec::new(),
                    dir_placeholder: None,
                    file_placeholder: placeholder,
                },
            );
        }
    }

    impl TreeInspector for MockTree {
        fn entry_attrs(&mut self, path: &Path) -> Option<EntryAttrs> {
            *self.attr_visits.entry(path.to_path_buf()).or_default() += 1;
            self.nodes.get(path).map(|n| n.attrs)
        }

        fn read_dir(&mut self, dir: &Path) -> std::io::Result<Vec<(String, PathBuf, Option<EntryAttrs>)>> {
            self.nodes
                .get(dir)
                .map(|n| {
                    n.children
                        .iter()
                        .map(|(name, p)| (name.clone(), p.clone(), None))
                        .collect()
                })
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "missing dir"))
        }

        fn inspect_dir(&mut self, path: &Path, _raw_attrs: u32) -> (bool, bool) {
            *self.dir_inspect_visits.entry(path.to_path_buf()).or_default() += 1;
            self.nodes
                .get(path)
                .and_then(|n| n.dir_placeholder)
                .unwrap_or((false, false))
        }

        fn inspect_file(&mut self, path: &Path, _raw_attrs: u32) -> Option<FilePlaceholderMeta> {
            *self.file_inspect_visits.entry(path.to_path_buf()).or_default() += 1;
            self.nodes.get(path).and_then(|n| n.file_placeholder)
        }

        fn is_file_in_use(&mut self, path: &Path) -> bool {
            self.in_use.contains(path)
        }
    }

    struct MockApplier {
        placeholder_dirs: HashSet<PathBuf>,
        locked: HashSet<PathBuf>,
        ops: Vec<(String, PathBuf)>,
    }

    impl ScrubApplier for MockApplier {
        fn remove_stub(&mut self, path: &Path) -> Result<(), ()> {
            if self.locked.contains(path) {
                return Err(());
            }
            self.ops.push(("remove_stub".into(), path.to_path_buf()));
            Ok(())
        }

        fn revert_file(&mut self, path: &Path) -> Result<(), ()> {
            if self.locked.contains(path) {
                return Err(());
            }
            self.ops.push(("revert_file".into(), path.to_path_buf()));
            Ok(())
        }

        fn remove_empty_dir(&mut self, path: &Path) -> Result<(), ()> {
            if self.locked.contains(path) {
                return Err(());
            }
            self.placeholder_dirs.remove(path);
            self.ops.push(("remove_empty_dir".into(), path.to_path_buf()));
            Ok(())
        }

        fn is_dir_placeholder(&mut self, path: &Path) -> bool {
            self.placeholder_dirs.contains(path)
        }

        fn revert_dir(&mut self, path: &Path) -> Result<(), ()> {
            if self.locked.contains(path) {
                return Err(());
            }
            self.placeholder_dirs.remove(path);
            self.ops.push(("revert_dir".into(), path.to_path_buf()));
            Ok(())
        }
    }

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

    #[test]
    fn single_pass_takeover_visits_each_entry_once_and_scrubs_bottom_up() {
        let root = PathBuf::from("/od");
        let docs = root.join("Docs");
        let nested = docs.join("Nested");
        let cloud_dir = root.join("CloudOnlyDir");
        let hydrated = docs.join("report.docx");
        let dehydrated = nested.join("archive.zip");
        let plain = root.join("local.txt");
        let vault = root.join("Personal Vault");

        let mut tree = MockTree::new();
        tree.add_dir(
            &root,
            true,
            false,
            vec![
                ("Docs", docs.clone()),
                ("CloudOnlyDir", cloud_dir.clone()),
                ("local.txt", plain.clone()),
                ("Personal Vault", vault.clone()),
            ],
        );
        tree.add_dir(
            &docs,
            true,
            false,
            vec![("report.docx", hydrated.clone()), ("Nested", nested.clone())],
        );
        tree.add_dir(&nested, true, false, vec![("archive.zip", dehydrated.clone())]);
        tree.add_dir(&cloud_dir, true, true, vec![]);
        tree.add_dir(&vault, true, false, vec![]);

        tree.add_file(
            &hydrated,
            1_024,
            true,
            Some(FilePlaceholderMeta {
                on_disk: 1_024,
                modified: 0,
                is_in_sync: true,
                dehydrated_flag: false,
            }),
        );
        tree.add_file(
            &dehydrated,
            8_192,
            false,
            Some(FilePlaceholderMeta {
                on_disk: 0,
                modified: 0,
                is_in_sync: true,
                dehydrated_flag: true,
            }),
        );
        tree.add_file(&plain, 512, false, None);

        let (audit, plan) = walk_and_plan(&root, None, true, &mut tree);

        // Every visited path must be stat'd and inspected at most once.
        for (path, visits) in &tree.attr_visits {
            assert_eq!(*visits, 1, "entry_attrs visited {} more than once", path.display());
        }
        for (path, visits) in &tree.dir_inspect_visits {
            assert_eq!(*visits, 1, "inspect_dir opened {} more than once", path.display());
        }
        for (path, visits) in &tree.file_inspect_visits {
            assert_eq!(*visits, 1, "inspect_file opened {} more than once", path.display());
        }

        assert!(!audit.has_hard_blockers());
        assert!(audit.personal_vault_present);
        assert_eq!(audit.hydrated_files, 2);
        assert_eq!(audit.hydrated_bytes, 1_536);
        assert_eq!(audit.plain_local_files, 1);
        assert_eq!(audit.dehydrated_files, 1);
        assert_eq!(audit.listed_folders, 3); // root, Docs, Nested
        assert_eq!(audit.unpopulated_folders, 1); // CloudOnlyDir
        assert_eq!(audit.pinned_relative_paths, vec![PathBuf::from("Docs/report.docx")]);

        let mut applier = MockApplier {
            placeholder_dirs: HashSet::from([root.clone(), docs.clone(), nested.clone(), cloud_dir.clone()]),
            locked: HashSet::new(),
            ops: Vec::new(),
        };
        let mut report = TakeoverReport {
            root: root.clone(),
            pre_audit: audit,
            ..TakeoverReport::default()
        };
        apply_scrub_plan(&root, plan, &mut report, &mut applier);

        assert_eq!(report.removed_dehydrated_stubs, 1);
        assert_eq!(report.removed_empty_cloud_dirs, 1);
        // Reverted: report.docx + Nested + Docs + root = 4
        assert_eq!(report.reverted_placeholders, 4);
        assert!(report.locked_foreign_placeholders.is_empty());

        // Bottom-up guarantee: Nested is reverted before Docs, and Docs before root.
        let pos = |op: &str, p: &Path| {
            applier
                .ops
                .iter()
                .position(|(k, path)| k == op && path == p)
                .unwrap_or_else(|| panic!("missing op {op} for {}", p.display()))
        };
        assert!(pos("revert_dir", &nested) < pos("revert_dir", &docs));
        assert!(pos("revert_dir", &docs) < pos("revert_dir", &root));
    }

    #[test]
    fn single_pass_takeover_detects_hard_blocker_before_any_mutation() {
        let root = PathBuf::from("/od");
        let partial_dirty = root.join("draft.docx");
        let stub = root.join("cloud.pdf");

        let mut tree = MockTree::new();
        tree.add_dir(
            &root,
            true,
            false,
            vec![("draft.docx", partial_dirty.clone()), ("cloud.pdf", stub.clone())],
        );
        tree.add_file(
            &partial_dirty,
            4_096,
            false,
            Some(FilePlaceholderMeta {
                on_disk: 1_024,
                modified: 512,
                is_in_sync: false,
                dehydrated_flag: false,
            }),
        );
        tree.add_file(
            &stub,
            2_048,
            false,
            Some(FilePlaceholderMeta {
                on_disk: 0,
                modified: 0,
                is_in_sync: true,
                dehydrated_flag: true,
            }),
        );

        let (audit, _plan) = walk_and_plan(&root, None, true, &mut tree);
        assert!(audit.has_hard_blockers());
        assert_eq!(audit.partial_files, 1);
        assert_eq!(audit.partial_modified_files, vec![PathBuf::from("draft.docx")]);
        // Because `walk_and_plan` is strictly read-only, no applier runs when `has_hard_blockers()` is true.
    }

    #[test]
    fn restore_pin_states_returns_restored_count_and_remaining_paths() {
        let root = Path::new("/od");
        let queued = vec![
            PathBuf::from("Docs/present.docx"),
            PathBuf::from("Archive/unpopulated.pdf"),
            PathBuf::from("Docs/locked.xlsx"),
            PathBuf::from("Notes.txt"),
        ];
        let mut applied = Vec::new();
        let (restored, remaining) = restore_pin_states_with(root, &queued, |full| {
            applied.push(full.to_path_buf());
            full == root.join("Docs/present.docx") || full == root.join("Notes.txt")
        });

        assert_eq!(restored, 2);
        assert_eq!(
            remaining,
            vec![
                PathBuf::from("Archive/unpopulated.pdf"),
                PathBuf::from("Docs/locked.xlsx")
            ]
        );
        assert_eq!(applied.len(), 4);
    }

    #[test]
    fn office_lock_ignores_dehydrated_and_orphaned_stubs_but_flags_active_locks() {
        let root = PathBuf::from("/sp");
        let cloud_stub = root.join("~$CloudOrphan.docx");
        let stale_local = root.join("~$StaleBudget.xlsx");
        let stale_doc = root.join("StaleBudget.xlsx");
        let active_lock_open = root.join("~$ActiveExcel.xlsx");
        let active_word_lock = root.join("~$dget2026.docx");
        let active_word_doc = root.join("Budget2026.docx");

        let mut tree = MockTree::new();
        tree.add_dir(
            &root,
            true,
            false,
            vec![
                ("~$CloudOrphan.docx", cloud_stub.clone()),
                ("~$StaleBudget.xlsx", stale_local.clone()),
                ("StaleBudget.xlsx", stale_doc.clone()),
                ("~$ActiveExcel.xlsx", active_lock_open.clone()),
                ("~$dget2026.docx", active_word_lock.clone()),
                ("Budget2026.docx", active_word_doc.clone()),
            ],
        );
        // 1. Dehydrated cloud-only `~$` placeholder synced from SharePoint -> ignored.
        tree.add_file(
            &cloud_stub,
            162,
            false,
            Some(FilePlaceholderMeta {
                on_disk: 0,
                modified: 0,
                is_in_sync: true,
                dehydrated_flag: true,
            }),
        );
        // 2. Hydrated/plain stale `~$` file whose companion is not open -> ignored.
        tree.add_file(&stale_local, 165, false, None);
        tree.add_file(&stale_doc, 12_000, false, None);
        // 3. Active Excel lock where the `~$` file itself has an open handle -> flagged.
        tree.add_file(&active_lock_open, 165, false, None);
        tree.in_use.insert(active_lock_open.clone());
        // 4. Active Word lock where Word truncated 2 chars and holds the companion open -> flagged.
        tree.add_file(&active_word_lock, 162, false, None);
        tree.add_file(
            &active_word_doc,
            24_000,
            false,
            Some(FilePlaceholderMeta {
                on_disk: 24_000,
                modified: 0,
                is_in_sync: true,
                dehydrated_flag: false,
            }),
        );
        tree.in_use.insert(active_word_doc.clone());

        let (audit, plan) = walk_and_plan(&root, None, true, &mut tree);
        assert_eq!(
            audit.office_lock_files,
            vec![PathBuf::from("~$ActiveExcel.xlsx"), PathBuf::from("~$dget2026.docx")]
        );
        // Dehydrated cloud `~$` stub is still scheduled for clean scrub removal.
        assert!(plan
            .file_actions
            .contains(&planner::FileScrubAction::RemoveDehydratedStub(cloud_stub)));
        // Single-pass invariant still holds.
        for (path, visits) in &tree.attr_visits {
            assert_eq!(*visits, 1, "entry_attrs visited {} more than once", path.display());
        }
        for (path, visits) in &tree.file_inspect_visits {
            assert_eq!(*visits, 1, "inspect_file opened {} more than once", path.display());
        }
    }

    #[test]
    fn office_lock_companion_matching_handles_excel_and_word_truncation() {
        assert!(planner::office_lock_matches_companion("~$Budget.xlsx", "Budget.xlsx"));
        assert!(planner::office_lock_matches_companion(
            "~$dget2026.docx",
            "Budget2026.docx"
        ));
        assert!(planner::office_lock_matches_companion("~$eport.docx", "Report.docx"));
        assert!(!planner::office_lock_matches_companion(
            "~$eport.docx",
            "AnnualReport.docx"
        ));
        assert!(!planner::office_lock_matches_companion(
            "~$Budget.xlsx",
            "~$Budget.xlsx"
        ));
    }
}
