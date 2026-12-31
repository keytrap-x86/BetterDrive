//! What the window asks of the system. Each platform provides its own; the
//! window itself knows neither Finder nor Explorer.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Immutable point-in-time snapshot of a bulk host operation's progress.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TaskProgressSnapshot {
    pub files_done: u64,
    pub bytes_done: u64,
    pub total_files: u64,
    pub total_bytes: u64,
    pub current_name: String,
}

impl TaskProgressSnapshot {
    /// Percentage complete in `0.0..=100.0`, or `None` when no total is known yet.
    pub fn percent(&self) -> Option<f32> {
        if self.total_bytes > 0 {
            Some(((self.bytes_done.min(self.total_bytes) as f64 / self.total_bytes as f64) * 100.0) as f32)
        } else if self.total_files > 0 {
            Some(((self.files_done.min(self.total_files) as f64 / self.total_files as f64) * 100.0) as f32)
        } else {
            None
        }
    }
}

/// Shared progress reporter updated off the UI thread by long-running Host tasks
/// (`download_all`, `free_space`) and sampled by the UI.
#[derive(Default)]
pub struct TaskProgress {
    files_done: AtomicU64,
    bytes_done: AtomicU64,
    total_files: AtomicU64,
    total_bytes: AtomicU64,
    current_name: Mutex<String>,
}

impl TaskProgress {
    pub fn with_totals(total_files: u64, total_bytes: u64) -> Self {
        Self {
            files_done: AtomicU64::new(0),
            bytes_done: AtomicU64::new(0),
            total_files: AtomicU64::new(total_files),
            total_bytes: AtomicU64::new(total_bytes),
            current_name: Mutex::new(String::new()),
        }
    }

    pub fn set_totals(&self, total_files: u64, total_bytes: u64) {
        self.total_files.store(total_files, Ordering::Relaxed);
        self.total_bytes.store(total_bytes, Ordering::Relaxed);
    }

    pub fn update(&self, files: u64, bytes: u64, name: &str) {
        self.files_done.store(files, Ordering::Relaxed);
        self.bytes_done.store(bytes, Ordering::Relaxed);
        if !name.is_empty() {
            if let Ok(mut slot) = self.current_name.lock() {
                if slot.as_str() != name {
                    slot.clear();
                    slot.push_str(name);
                }
            }
        }
    }

    pub fn snapshot(&self) -> TaskProgressSnapshot {
        TaskProgressSnapshot {
            files_done: self.files_done.load(Ordering::Relaxed),
            bytes_done: self.bytes_done.load(Ordering::Relaxed),
            total_files: self.total_files.load(Ordering::Relaxed),
            total_bytes: self.total_bytes.load(Ordering::Relaxed),
            current_name: self.current_name.lock().map(|s| s.clone()).unwrap_or_default(),
        }
    }
}

/// Titles of the menu bar (tray) menu, already translated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuLabels {
    pub show: String,
    pub folder: String,
    pub pause: String,
    pub resume: String,
    pub refresh: String,
    pub updates: String,
    pub quit: String,
}

/// A user profile folder (Desktop, Documents, …) kept inside a OneDrive folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileFolder {
    /// Stable identifier: `"Desktop"`, `"Documents"`, `"Pictures"`, `"Music"`, `"Videos"`, `"Downloads"`.
    pub id: String,
    /// Relative path inside the OneDrive / BetterDrive root (e.g. `"Bureau"`, `"Documents"`).
    pub relative: PathBuf,
    /// Current path on disk.
    pub current: PathBuf,
    /// OneDrive account email owning this folder, if known.
    pub account: Option<String>,
}

/// Outcome of migrating Windows profile folders from OneDrive into BetterDrive.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MigrationReport {
    /// Stable identifiers of folders migrated (e.g. `["Desktop", "Documents"]`).
    pub migrated: Vec<String>,
    /// Local-only unsynced files copied from the old OneDrive folder so nothing was lost.
    pub copied_files: u64,
    /// Folders that could not be migrated, with the reason.
    pub skipped: Vec<(String, String)>,
    /// Local files or directories that could not be read, hashed, or copied during migration.
    pub failed_files: Vec<(PathBuf, String)>,
}

/// Per-file failure reported while copying unsynced local OneDrive files.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct UnsyncedCopyFailure {
    pub path: String,
    pub reason: String,
}

/// Structured report returned after copying unsynced local files from OneDrive into BetterDrive.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct UnsyncedCopyReport {
    #[serde(default)]
    pub copied: u64,
    #[serde(default)]
    pub conflict_copies: u64,
    #[serde(default)]
    pub failed_files: Vec<UnsyncedCopyFailure>,
    #[serde(default)]
    pub fatal_error: Option<String>,
}

impl UnsyncedCopyReport {
    /// Returns `true` when any fatal error or per-file copy failure occurred.
    pub fn has_errors(&self) -> bool {
        self.fatal_error.as_deref().is_some_and(|e| !e.is_empty()) || !self.failed_files.is_empty()
    }
}

/// Kind of synced drive discovered in an existing OneDrive installation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetectedDriveKind {
    Personal,
    Business,
    SharePointLibrary,
}

/// One existing OneDrive or SharePoint folder detected on this computer during
/// migration pre-flight discovery.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DetectedDrive {
    pub kind: Option<DetectedDriveKind>,
    pub label: String,
    /// Organization/tenant suffix parsed from macOS `OneDrive-<Org>` or `OneDrive-SharedLibraries-<Org>` folders.
    pub organization: Option<String>,
    pub email: Option<String>,
    pub tenant_id: Option<String>,
    pub cid: Option<String>,
    pub drive_id: Option<String>,
    pub web_url: Option<String>,
    /// SharePoint SiteId GUID (when discovered from registry or OneDrive `libraryScope` `.ini`).
    pub site_id: Option<String>,
    /// SharePoint WebId GUID (when discovered from registry or OneDrive `libraryScope` `.ini`).
    pub web_id: Option<String>,
    /// SharePoint ListId GUID (when discovered from registry or OneDrive `libraryScope` `.ini`).
    pub list_id: Option<String>,
    /// SharePoint site display title (used for Graph URL/name fallback and UI grouping).
    pub site_title: Option<String>,
    /// SharePoint document library display title (used for Graph URL/name fallback).
    pub library_title: Option<String>,
    pub folder: PathBuf,
    pub sync_root_id: Option<String>,
    /// Local Microsoft OneDrive `SyncEngineDatabase.db` for fast read-only offline import during migration.
    pub onedrive_db: Option<PathBuf>,
    /// Files already completely resident on disk (adopted with zero re-download).
    pub hydrated_files: u64,
    pub hydrated_bytes: u64,
    /// Online-only placeholders (never hydrated during audit).
    pub dehydrated_files: u64,
    /// Items marked "Always keep on this device" (preserved across takeover).
    pub pinned_count: usize,
    /// Hydrated placeholders or local files that appear modified / unsynced.
    pub modified_local_count: u64,
    pub personal_vault: bool,
    pub office_locks: usize,
    /// True when this drive can be taken over in-place at its exact existing path.
    pub can_take_over_in_place: bool,
    /// True during Phase 1 quick discovery while the per-drive disk audit is still running.
    pub audit_pending: bool,
    pub warnings: Vec<String>,
    /// Per-profile migration settings (Linux `onedrive` client profiles).
    pub confdir: Option<PathBuf>,
    pub sync_list: Option<PathBuf>,
    pub skip_dir: Vec<String>,
    pub skip_file: Vec<String>,
    /// Bytes per second, for downloads and uploads alike. 0: no limit.
    pub rate_limit: u64,
}

/// Live sub-stage progress reported during Phase 4 in-place folder takeover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TakeoverStageProgress {
    Scanning { scanned: u64 },
    Preflight,
    Unregistering,
    Scrubbing { done: u64, total: u64 },
    Mounting,
}

/// Summary returned after an in-place takeover of an existing OneDrive folder.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TakeoverSummary {
    pub folder: PathBuf,
    pub hydrated_kept_files: u64,
    pub hydrated_kept_bytes: u64,
    pub pins_queued: usize,
    pub stubs_replaced: u64,
    pub unsynced_copied: u64,
}

/// Scope of an OneDrive discovery probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OneDriveDiscovery {
    /// Lightweight status probe: checks running processes/services, autostart,
    /// accounts/folders, and redirected profile folders without walking folder trees.
    StatusOnly,
    /// Full pre-flight discovery including per-drive folder audits, Office/GPO
    /// checks, and hydrated/dehydrated metrics for first-run onboarding.
    WithDriveAudit,
}

/// One folder excluded via OneDrive's Selective Sync settings (e.g. from local `.ini` files).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SelectiveSyncExclusion {
    /// OneDrive account email owning this exclusion, if known.
    pub account_email: Option<String>,
    /// Account kind (Personal vs Business), if known.
    pub account_kind: Option<DetectedDriveKind>,
    /// OneDrive item identifier if present in OneDrive's local settings.
    pub item_id: Option<String>,
    /// Folder name or relative path from the OneDrive root (using `/` separators).
    pub relative_path: Option<String>,
}

/// The official OneDrive app as found on this computer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OneDriveFound {
    pub running: bool,
    /// It starts by itself when the person signs in.
    pub autostart: bool,
    /// Accounts it is signed in to (e-mail addresses).
    pub accounts: Vec<String>,
    /// Its folders on this computer.
    pub folders: Vec<PathBuf>,
    /// Detailed per-drive inventory (Personal, Business, SharePoint libraries).
    pub drives: Vec<DetectedDrive>,
    /// Desktop, Documents or Pictures kept inside its folder (names of the
    /// ones that are): they stay where they are and stop syncing with it.
    pub redirected: Vec<String>,
    /// Detailed profile folders currently kept inside OneDrive folders.
    pub redirected_folders: Vec<ProfileFolder>,
    /// Enterprise HKLM Group Policy / Intune keys that may fight OneDrive disablement.
    pub gpo_policies: Vec<String>,
    /// Running desktop Office applications that may hold file locks in OneDrive folders.
    pub open_office_apps: Vec<String>,
    /// Settings BetterDrive can take over. 0: no limit.
    pub download_limit_kbps: u64,
    pub upload_limit_kbps: u64,
    pub exclude: Vec<String>,
    /// Folders left unselected in OneDrive's Selective Sync settings.
    pub selective_sync_exclusions: Vec<SelectiveSyncExclusion>,
    /// True when the OS sandbox requires a one-click folder grant before OneDrive folders can be inspected.
    pub needs_folder_access: bool,
    /// True when private OneDrive settings (limits, exclusions) cannot be read under App Sandbox.
    pub settings_import_unavailable: bool,
}

/// Component-wise comparison for Windows Known Folder paths, including localized names.
pub(crate) fn path_components_lower(path: &std::path::Path) -> Vec<String> {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
        .collect()
}

impl OneDriveFound {
    /// Old OneDrive roots stay off limits for new redirects, even after an in-place takeover.
    pub(crate) fn blocks_profile_target(&self, target: &std::path::Path) -> bool {
        let target = path_components_lower(target);
        self.folders.iter().any(|root| {
            let root = path_components_lower(root);
            !root.is_empty() && target.starts_with(&root)
        })
    }

    /// Returns the selective sync folder exclusions that belong to the signed-in account.
    ///
    /// Matches by email (case-insensitive) and account kind so multi-account setups never
    /// apply one account's exclusions to another. Unattributed exclusions (no email recorded)
    /// are only included when they unambiguously match the signed-in account's kind.
    pub fn selective_sync_exclusions_for(
        &self,
        account_email: Option<&str>,
        is_personal: Option<bool>,
    ) -> Vec<&SelectiveSyncExclusion> {
        if self.selective_sync_exclusions.is_empty() {
            return Vec::new();
        }
        let wanted_kind = is_personal.map(|p| {
            if p {
                DetectedDriveKind::Personal
            } else {
                DetectedDriveKind::Business
            }
        });
        let kind_matches = |ex: &SelectiveSyncExclusion| match (ex.account_kind, wanted_kind) {
            (Some(k), Some(w)) => k == w,
            _ => true,
        };
        let email = account_email.map(str::trim).filter(|e| !e.is_empty());

        if let Some(email) = email {
            let exact: Vec<&SelectiveSyncExclusion> = self
                .selective_sync_exclusions
                .iter()
                .filter(|ex| {
                    kind_matches(ex)
                        && ex
                            .account_email
                            .as_deref()
                            .is_some_and(|owner| owner.eq_ignore_ascii_case(email))
                })
                .collect();
            if !exact.is_empty() {
                return exact;
            }
            // Fall back to unattributed (email-less) exclusions only if they match the
            // wanted kind and no other account of that kind has a different email.
            let has_other_owner = self.selective_sync_exclusions.iter().any(|ex| {
                kind_matches(ex)
                    && ex
                        .account_email
                        .as_deref()
                        .is_some_and(|owner| !owner.eq_ignore_ascii_case(email))
            }) || self.drives.iter().any(|d| {
                wanted_kind.is_none_or(|w| d.kind == Some(w))
                    && d.email
                        .as_deref()
                        .is_some_and(|owner| !owner.eq_ignore_ascii_case(email))
            });
            if has_other_owner {
                return Vec::new();
            }
            return self
                .selective_sync_exclusions
                .iter()
                .filter(|ex| ex.account_email.is_none() && kind_matches(ex))
                .collect();
        }

        // No signed-in email yet: only return exclusions when they unambiguously belong
        // to at most one account (filtered by kind if known).
        let candidates: Vec<&SelectiveSyncExclusion> = self
            .selective_sync_exclusions
            .iter()
            .filter(|ex| kind_matches(ex))
            .collect();
        let mut owners: Vec<&str> = candidates.iter().filter_map(|ex| ex.account_email.as_deref()).collect();
        owners.sort_by_key(|o| o.to_ascii_lowercase());
        owners.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        if owners.len() <= 1 {
            candidates
        } else {
            Vec::new()
        }
    }
}

pub trait Host: Send + Sync + 'static {
    /// Data folder, shared with the file manager extension.
    fn data_dir(&self) -> Result<PathBuf, String>;
    /// Application ID at Microsoft (public).
    fn client_id(&self) -> String;
    /// Effective enterprise policy (OS managed policy -> env -> built-in defaults).
    fn policy(&self) -> bd_auth::policy::EnterprisePolicy {
        bd_auth::policy::EnterprisePolicy::load_or_default()
    }
    fn version(&self) -> String;
    /// Name of the system's file manager, as shown to the person.
    fn file_manager(&self) -> &'static str;

    /// Whether this host supports serving multiple accounts side by side.
    /// Cheap, pure query (called during UI rendering).
    fn supports_multiple_accounts(&self) -> bool {
        false
    }
    /// A host for one more account, kept in `data_dir`: its own folder,
    /// the same app. `None`: this system serves one account only.
    fn for_account(&self, _data_dir: &std::path::Path) -> Option<Arc<dyn Host>> {
        None
    }
    /// False for the host of a further account ([`Host::for_account`]).
    fn is_primary(&self) -> bool {
        true
    }

    /// Is the BetterDrive folder present in the file manager? `None`: unknown.
    fn folder_enabled(&self) -> Option<bool>;
    /// Adds or removes the folder. May wait: never call from the main thread.
    fn set_folder(&self, enabled: bool) -> Result<(), String>;
    /// Run before discarding an account, even if its mount isn't running.
    fn ensure_can_disconnect(&self) -> Result<(), String> {
        Ok(())
    }
    /// Tells the file manager that something changed.
    fn signal(&self);
    /// The folder's name in the file manager, when the person can choose it.
    fn folder_name(&self) -> Option<String> {
        None
    }
    /// Gives the folder another name. Only while the folder is not shown.
    fn set_folder_name(&self, _name: &str) -> Result<(), String> {
        Err(rust_i18n::t!("error.folder_unavailable").into_owned())
    }
    /// Chooses the folder that holds the folder. Only while it is not shown.
    fn set_folder_place(&self, _place: &std::path::Path) -> Result<(), String> {
        Err(rust_i18n::t!("error.folder_unavailable").into_owned())
    }
    /// Where the folder is on disk, when the host knows it.
    fn folder_path(&self) -> Option<PathBuf> {
        None
    }
    /// Shows the folder in the file manager. False: the host leaves it to the
    /// window, which opens [`Host::folder_path`].
    fn open_folder(&self) -> bool {
        false
    }
    /// Opens an item inside the synced folder (by its relative OneDrive path).
    /// False: the window falls back to opening `local_path(what)`.
    fn open_item(&self, _what: &str) -> bool {
        false
    }
    /// Opens an Office document with native AutoSave via an `ms-word:` / `ms-excel:` /
    /// `ms-powerpoint:` URI, falling back to `web_url` or the local file if needed.
    /// False: the window falls back to opening `office_uri` directly.
    fn open_office_item(&self, _what: &str, _office_uri: &str, _web_url: &str) -> bool {
        false
    }
    /// Reveals an item inside the synced folder in the file manager.
    /// False: the window falls back to revealing `local_path(what)`.
    fn reveal_item(&self, _what: &str) -> bool {
        false
    }
    /// Notifies the host when the main window is shown or all windows have closed
    /// (e.g. toggling the macOS Dock icon between `.regular` and `.accessory`).
    fn set_window_visible(&self, _visible: bool) {}
    /// A problem met while serving the folder, reported once.
    fn take_trouble(&self) -> Option<String> {
        None
    }

    /// Can this system free disk space and download everything on request?
    fn on_demand_actions(&self) -> bool {
        false
    }
    /// Removes the local copy of every file that is safely on OneDrive. May take long.
    fn free_space(&self, _progress: &TaskProgress) -> Result<u64, String> {
        Err(rust_i18n::t!("error.not_on_this_system").into_owned())
    }
    /// Can the local copy of one file be removed ([`Host::free_file`])?
    fn frees_files(&self) -> bool {
        false
    }
    /// Removes the local copy of one file that is safely on OneDrive.
    /// Returns the bytes freed (0: nothing to free, or the file is in use).
    fn free_file(&self, _path: &std::path::Path) -> Result<u64, String> {
        Err(rust_i18n::t!("error.not_on_this_system").into_owned())
    }
    /// Downloads every file of the folder. May take very long. Stops early when `cancel` becomes `true`.
    fn download_all(&self, _cancel: &std::sync::atomic::AtomicBool, _progress: &TaskProgress) -> Result<u64, String> {
        Err(rust_i18n::t!("error.not_on_this_system").into_owned())
    }
    /// Free bytes available to the user on the disk volume where downloaded files are stored.
    fn available_disk_space(&self) -> Option<u64> {
        self.folder_path()
            .and_then(|p| available_disk_space_at(&p))
            .or_else(|| self.data_dir().ok().and_then(|p| available_disk_space_at(&p)))
    }
    /// Actual local disk space used by synced/downloaded files for this drive:
    /// `Some((files_on_disk, bytes_on_disk))`, or `None` if unavailable.
    /// May walk the folder or cache; call off the main thread.
    fn local_disk_usage(&self) -> Option<(u64, u64)> {
        self.folder_path().filter(|p| p.is_dir()).map(|p| dir_disk_usage(&p))
    }

    /// Looks for the official OneDrive app (full pre-flight discovery including
    /// per-drive folder audits). `None`: not installed, or unknown here.
    fn find_onedrive(&self) -> Option<OneDriveFound> {
        None
    }
    /// Fast onboarding inventory (registry / sync roots only, zero recursive disk walk)
    /// used to populate the wizard immediately before [`Host::find_onedrive`] completes.
    /// Hosts without a separate fast path return `None`.
    fn find_onedrive_quick(&self) -> Option<OneDriveFound> {
        None
    }
    /// Lightweight probe of live OneDrive status (running, autostart, accounts/folders,
    /// and redirected profile folders) without walking OneDrive folder trees.
    fn find_onedrive_status(&self) -> Option<OneDriveFound> {
        self.find_onedrive()
    }
    /// Prompts the user for read-only access to the OneDrive CloudStorage folder (macOS App Sandbox)
    /// and re-scans the OneDrive inventory.
    fn request_onedrive_folder_access(&self) -> Result<Option<OneDriveFound>, String> {
        Ok(self.find_onedrive())
    }
    /// Audits 100% locally materialized files inside the explicitly specified `target_folders`
    /// against `state.db` using `QuickXorHash`, returning `(drive_folder, unsynced_relative_paths)` pairs.
    fn audit_onedrive_unsynced(
        &self,
        _account_data_dir: &std::path::Path,
        _target_folders: &[PathBuf],
    ) -> Result<Vec<(PathBuf, Vec<String>)>, String> {
        Ok(Vec::new())
    }
    /// Copies confirmed unsynced files from `source_root` into this account's BetterDrive folder
    /// without altering or deleting source files.
    fn copy_onedrive_unsynced(
        &self,
        _source_root: &std::path::Path,
        _rel_paths: &[String],
    ) -> Result<UnsyncedCopyReport, String> {
        Ok(UnsyncedCopyReport::default())
    }
    /// Makes BetterDrive the app that the "Sync" button of a SharePoint
    /// library opens, where the system lets an app say so itself.
    fn take_sync_links(&self) {}
    /// Quits OneDrive and keeps it from starting at sign-in. It stays
    /// installed, and what is needed to undo this is kept.
    fn stop_onedrive(&self) -> Result<(), String> {
        Err(rust_i18n::t!("error.not_on_this_system").into_owned())
    }
    /// Interactive version triggered by a user click (may request OS elevation on Windows
    /// to disable administrator-owned OneDrive startup scheduled tasks).
    fn stop_onedrive_interactive(&self) -> Result<(), String> {
        self.stop_onedrive()
    }
    /// Undoes [`Host::stop_onedrive`].
    fn restore_onedrive(&self) -> Result<(), String> {
        Err(rust_i18n::t!("error.not_on_this_system").into_owned())
    }
    /// Did BetterDrive stop OneDrive on this computer (and can bring it back)?
    fn onedrive_stopped(&self) -> bool {
        false
    }
    /// Can this system migrate redirected user profile folders (Desktop, Documents, …)
    /// from OneDrive into BetterDrive?
    fn supports_profile_migration(&self) -> bool {
        false
    }
    /// Direct import of local system folders is separate from OneDrive handoff.
    fn profile_import(&self) -> Option<&dyn crate::profile_import::System> {
        None
    }
    /// Identifiers of user profile folders currently migrated into BetterDrive by us.
    fn migrated_folders(&self) -> Vec<String> {
        Vec::new()
    }
    /// Redirects user profile folders currently inside OneDrive into `target_folder`,
    /// copying any local-only unsynced files first (checking `account_data_dir`'s
    /// database so already-synced cloud files are never re-copied).
    fn migrate_profile_folders(
        &self,
        _account_data_dir: &std::path::Path,
        _target_folder: &std::path::Path,
        _account_email: Option<&str>,
    ) -> Result<MigrationReport, String> {
        Err(rust_i18n::t!("error.not_on_this_system").into_owned())
    }
    /// Restores profile folders previously migrated by [`Host::migrate_profile_folders`]
    /// back to their previous locations.
    fn restore_profile_folders(&self) -> Result<Vec<String>, String> {
        Err(rust_i18n::t!("error.not_on_this_system").into_owned())
    }
    /// Can this system take over an existing OneDrive folder in-place (preserving
    /// its exact path without deleting or unlinking)?
    fn supports_in_place_takeover(&self) -> bool {
        false
    }
    /// True when this account is currently serving a folder taken over in-place
    /// from OneDrive (and can be cleanly reverted).
    fn takeover_active(&self) -> bool {
        false
    }
    /// Takes over `onedrive_folder` in-place: stops/disables OneDrive cleanly,
    /// prepares the folder (unregistering OneDrive's sync root on Windows or
    /// staging backup on Linux), adopts its exact path, and mounts BetterDrive there.
    fn take_over_onedrive_folder(
        &self,
        _onedrive_folder: &std::path::Path,
        _account_data_dir: &std::path::Path,
    ) -> Result<TakeoverSummary, String> {
        Err(rust_i18n::t!("error.not_on_this_system").into_owned())
    }
    /// Takes over `onedrive_folder` in-place as part of a coordinated multi-drive batch
    /// where the official OneDrive client has already been stopped once in Phase 3.
    fn take_over_onedrive_folder_without_stopping(
        &self,
        onedrive_folder: &std::path::Path,
        account_data_dir: &std::path::Path,
    ) -> Result<TakeoverSummary, String> {
        self.take_over_onedrive_folder(onedrive_folder, account_data_dir)
    }
    /// Like [`take_over_onedrive_folder_without_stopping`], reporting live sub-stage progress
    /// so the migration screen shows exact counts during scanning, unregistering, scrubbing, and mounting.
    fn take_over_onedrive_folder_with_progress(
        &self,
        onedrive_folder: &std::path::Path,
        account_data_dir: &std::path::Path,
        _on_progress: &(dyn Fn(TakeoverStageProgress) + Sync),
    ) -> Result<TakeoverSummary, String> {
        self.take_over_onedrive_folder_without_stopping(onedrive_folder, account_data_dir)
    }
    /// Cleanly reverts an in-place takeover so the official OneDrive client can
    /// resume managing the folder without placeholder conflicts.
    fn revert_onedrive_takeover(&self) -> Result<(), String> {
        Err(rust_i18n::t!("error.not_on_this_system").into_owned())
    }
    /// Reverts only this account's taken-over BetterDrive root (unregistering its sync root,
    /// scrubbing placeholders / restoring Linux backup, and clearing its per-account record)
    /// without relaunching OneDrive yet — used by atomic multi-root rollback.
    fn revert_takeover_root_only(&self) -> Result<(), String> {
        self.revert_onedrive_takeover()
    }
    /// Opens the OS Login Items settings screen when the user explicitly asks
    /// (macOS does not let an app disable another app's login item programmatically).
    fn open_login_items(&self) -> bool {
        false
    }

    /// Shows a system notification.
    fn notify(&self, _title: &str, _body: &str) {}

    /// Does the host update the app itself (and offer to check)?
    fn updates_available(&self) -> bool;
    /// Otherwise: should the window look for a newer version on the project's
    /// releases page and offer to open it?
    fn manual_updates(&self) -> bool {
        false
    }
    fn check_updates(&self);
    /// How the name of the release file this copy of the app can install by
    /// itself ends, in lower case; `None` where the person installs updates
    /// (a system package).
    fn update_file(&self) -> Option<&'static str> {
        None
    }
    /// Installs a downloaded update and starts the new version. The app
    /// quits right after this returns `Ok`.
    fn install_update(&self, _file: &std::path::Path) -> Result<(), String> {
        Err(rust_i18n::t!("error.not_on_this_system").into_owned())
    }

    fn launch_at_login(&self) -> bool;
    /// Returns the state actually in force after the request.
    fn set_launch_at_login(&self, wanted: bool) -> Result<bool, String>;

    /// Updates the menu bar icon: summary line, alert state, and whether syncing is paused.
    fn set_menu(&self, summary: &str, alert: bool, paused: bool);
    /// Sets the titles of the menu bar menu (at launch and when the language changes).
    fn set_menu_labels(&self, _labels: &MenuLabels) {}
    /// Called after the interface language changes, so platform integrations
    /// (e.g. Explorer context menu verbs) can refresh their localized labels.
    fn on_language_changed(&self) {}
    /// The app has launched: the system can install its menu bar icon.
    fn ready(self: std::sync::Arc<Self>) {}
    /// The app is quitting: stop serving what must not outlive it.
    fn stop(&self) {}
    /// Quit when the window closes? Not where the app lives in the menu bar.
    fn quit_on_close(&self) -> bool {
        false
    }
    /// Called on an explicit user Quit (`Cmd+Q` / Quit menu) so an on-demand UI
    /// child process can ask its resident menu-bar host to quit as well.
    fn request_quit_all(&self) {}
}

/// Host with no system behind it: runs the window alone, for development.
pub struct StubHost {
    pub data_dir: PathBuf,
}

impl Host for StubHost {
    fn data_dir(&self) -> Result<PathBuf, String> {
        bd_model::private_fs::create_private_dir_all(&self.data_dir).map_err(|e| e.to_string())?;
        Ok(self.data_dir.clone())
    }
    fn client_id(&self) -> String {
        std::env::var("BD_CLIENT_ID").unwrap_or_default()
    }
    fn version(&self) -> String {
        format!("{} (dev)", env!("CARGO_PKG_VERSION"))
    }
    fn file_manager(&self) -> &'static str {
        if cfg!(target_os = "windows") {
            "Explorer"
        } else if cfg!(target_os = "macos") {
            "Finder"
        } else {
            "Files"
        }
    }
    fn folder_enabled(&self) -> Option<bool> {
        None
    }
    fn set_folder(&self, _: bool) -> Result<(), String> {
        Err(rust_i18n::t!("error.folder_unavailable").into_owned())
    }
    fn supports_multiple_accounts(&self) -> bool {
        true
    }
    fn for_account(&self, data_dir: &std::path::Path) -> Option<Arc<dyn Host>> {
        // For the demo window, and for working on the app without a system host.
        Some(Arc::new(StubHost {
            data_dir: data_dir.to_owned(),
        }))
    }
    fn is_primary(&self) -> bool {
        bd_ffi::profiles::number(&self.data_dir) == 1
    }
    fn frees_files(&self) -> bool {
        cfg!(any(target_os = "windows", target_os = "macos"))
    }
    fn folder_path(&self) -> Option<PathBuf> {
        // For the demo window: the menus of the activity page need a folder.
        Some(self.data_dir.join("folder"))
    }
    fn folder_name(&self) -> Option<String> {
        // Where the installed app lets the person choose it.
        cfg!(not(target_os = "macos")).then(|| "BetterDrive".to_owned())
    }
    fn signal(&self) {}
    fn updates_available(&self) -> bool {
        false
    }
    fn check_updates(&self) {}
    fn launch_at_login(&self) -> bool {
        false
    }
    fn set_launch_at_login(&self, _: bool) -> Result<bool, String> {
        Err(rust_i18n::t!("error.login_item").into_owned())
    }
    fn set_menu(&self, _: &str, _: bool, _: bool) {}
    fn quit_on_close(&self) -> bool {
        true
    }
}

/// Free bytes available to the caller on the filesystem holding `path`
/// (walking up to the nearest existing ancestor if `path` does not exist yet).
#[cfg(unix)]
pub(crate) fn available_disk_space_at(path: &std::path::Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;
    let mut current = Some(path);
    while let Some(p) = current {
        if p.exists() {
            let c_path = CString::new(p.as_os_str().as_bytes()).ok()?;
            // SAFETY: `libc::statvfs` is a plain C struct where all-zero is a valid initial state.
            let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
            // SAFETY: `c_path` is a valid NUL-terminated path and `stat` is a writable out-param.
            if unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } == 0 {
                let unit = if stat.f_frsize > 0 { stat.f_frsize } else { stat.f_bsize };
                return Some((stat.f_bavail as u64).saturating_mul(unit as u64));
            }
            return None;
        }
        current = p.parent();
    }
    None
}

/// Free bytes available to the caller on the volume holding `path`.
#[cfg(windows)]
pub(crate) fn available_disk_space_at(path: &std::path::Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt as _;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut current = Some(path);
    while let Some(p) = current {
        if p.exists() {
            let wide: Vec<u16> = p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let mut free_bytes: u64 = 0;
            // SAFETY: `wide` is NUL-terminated and `free_bytes` is a valid out-pointer.
            let ok = unsafe {
                GetDiskFreeSpaceExW(
                    wide.as_ptr(),
                    &mut free_bytes,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            return (ok != 0).then_some(free_bytes);
        }
        current = p.parent();
    }
    None
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn available_disk_space_at(_path: &std::path::Path) -> Option<u64> {
    None
}

/// Recursively sums regular file count and logical byte size under `root` (skipping symlinks).
pub(crate) fn dir_disk_usage(root: &std::path::Path) -> (u64, u64) {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut dirs = vec![root.to_owned()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                dirs.push(entry.path());
            } else if ft.is_file() {
                if let Ok(meta) = entry.metadata() {
                    let len = meta.len();
                    if len > 0 {
                        files += 1;
                        bytes = bytes.saturating_add(len);
                    }
                }
            }
        }
    }
    (files, bytes)
}

/// Snapshot of an account's `folder-place`, `folder-name`, and in-memory folder path
/// captured before an in-place takeover so mid-way failures restore the prior config.
#[cfg(any(windows, test))]
pub(crate) struct FolderConfigSnapshot {
    place: Option<Vec<u8>>,
    name: Option<Vec<u8>>,
    folder: PathBuf,
}

#[cfg(any(windows, test))]
impl FolderConfigSnapshot {
    pub(crate) fn capture(data_dir: &std::path::Path, folder: PathBuf) -> Self {
        Self {
            place: std::fs::read(data_dir.join("folder-place")).ok(),
            name: std::fs::read(data_dir.join("folder-name")).ok(),
            folder,
        }
    }

    pub(crate) fn restore(&self, data_dir: &std::path::Path, slot: &Mutex<PathBuf>) {
        match &self.place {
            Some(bytes) => {
                let _ = std::fs::write(data_dir.join("folder-place"), bytes);
            }
            None => {
                let _ = std::fs::remove_file(data_dir.join("folder-place"));
            }
        }
        match &self.name {
            Some(bytes) => {
                let _ = std::fs::write(data_dir.join("folder-name"), bytes);
            }
            None => {
                let _ = std::fs::remove_file(data_dir.join("folder-name"));
            }
        }
        if let Ok(mut current) = slot.lock() {
            *current = self.folder.clone();
        }
    }
}
