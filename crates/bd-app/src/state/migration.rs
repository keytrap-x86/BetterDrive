//! First-run setup, OneDrive detection/takeover, and profile folder migration.

use std::sync::Arc;

use gpui_kit::Context;
use rust_i18n::t;

use crate::host::MigrationReport;

use super::engine::engine;
use super::migration_match::{drive_matches_account, match_takeover_drive, HostTakeoverSnapshot, SetupOutcome};
use super::migration_pipeline::{run_migration_pipeline, MigrationRunConfig, MigrationRunOutcome, MigrationTargetSpec};
use super::types::{format_profile_folders, group_thousands, human_size, profile_folder_label};
use super::{now, place_of, AppState, SetupChoices, Status};

/// Walks `root` without triggering Cloud Files hydration and collects the deduplicated
/// relative parent directory chains of every file that is already 100% resident on disk.
///
/// Passed to `refresh` (`preload_dirs`) so lazy bootstrap pre-loads ONLY the folder chains
/// needed to hash-match existing local files before in-place takeover or unsynced-file audit,
/// skipping unpopulated cloud-only directories in milliseconds.
pub(crate) fn collect_hydrated_parent_dirs(root: &std::path::Path) -> Vec<Vec<String>> {
    const MAX_PRELOAD_DIRS: usize = 2_000;
    let mut dirs: Vec<Vec<String>> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut stack: Vec<(std::path::PathBuf, Vec<String>)> = vec![(root.to_path_buf(), Vec::new())];

    while let Some((dir, rel)) = stack.pop() {
        if dirs.len() >= MAX_PRELOAD_DIRS {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut has_hydrated_file = false;
        let mut subdirs: Vec<(std::path::PathBuf, Vec<String>)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if meta.is_dir() {
                #[cfg(windows)]
                if bd_cloudfiles::takeover::is_dir_unpopulated_path(&path) {
                    continue;
                }
                if name.starts_with('.') && name.eq_ignore_ascii_case(".849C9593-D756-4E56-8D6E-42412F2A707B") {
                    continue;
                }
                let mut child_rel = rel.clone();
                child_rel.push(name);
                subdirs.push((path, child_rel));
            } else if meta.is_file() && !rel.is_empty() && !has_hydrated_file {
                #[cfg(windows)]
                let hydrated = bd_cloudfiles::takeover::is_fully_hydrated_on_disk(&path);
                #[cfg(not(windows))]
                let hydrated = true;
                if hydrated {
                    has_hydrated_file = true;
                }
            }
        }
        if has_hydrated_file && !rel.is_empty() {
            let key = rel.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>().join("/");
            if seen.insert(key) {
                dirs.push(rel);
            }
        }
        for sub in subdirs {
            stack.push(sub);
        }
    }
    dirs
}

/// Whether `finish_setup` should stop OneDrive given the user's choice and any
/// requested profile-folder migration result.
///
/// Stopping OneDrive is skipped when migration was requested and either failed,
/// skipped any folder, failed to copy any file, or migrated zero folders so the
/// user's unmigrated profile folders do not silently stop syncing.
pub(super) fn should_stop_onedrive(stop_onedrive: bool, migration: Option<&Result<MigrationReport, String>>) -> bool {
    if !stop_onedrive {
        return false;
    }
    match migration {
        None => true,
        Some(Ok(report)) => !report.migrated.is_empty() && report.skipped.is_empty() && report.failed_files.is_empty(),
        Some(Err(_)) => false,
    }
}

/// Formats a concise user-facing error notice when a Windows profile folder
/// migration report contains failed file copies or skipped folders.
pub(super) fn migration_report_error(report: &MigrationReport) -> Option<String> {
    const MAX_FILES_SHOWN: usize = 3;

    if !report.failed_files.is_empty() {
        let total = report.failed_files.len();
        let shown: Vec<String> = report
            .failed_files
            .iter()
            .take(MAX_FILES_SHOWN)
            .map(|(path, _)| {
                path.file_name()
                    .unwrap_or_else(|| path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let files_joined = shown.join(", ");
        let files = if total > MAX_FILES_SHOWN {
            t!(
                "error.migration_files_more",
                files = files_joined,
                more = total - MAX_FILES_SHOWN
            )
            .into_owned()
        } else {
            files_joined
        };
        let msg = if total == 1 {
            t!("error.migration_files_failed_one", files = files).into_owned()
        } else {
            t!("error.migration_files_failed_many", count = total, files = files).into_owned()
        };
        return Some(msg);
    }

    if !report.skipped.is_empty() {
        let details: Vec<String> = report
            .skipped
            .iter()
            .map(|(folder, reason)| format!("{}: {reason}", profile_folder_label(folder)))
            .collect();
        return Some(details.join("; "));
    }

    None
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct MigrationOutcome {
    pub(crate) status: Option<String>,
    pub(crate) error: Option<String>,
}

/// Converts a profile-folder migration result and any OneDrive stop error into
/// a localized status line (when folders moved) and an optional combined error notice.
pub(crate) fn format_migration_outcome(
    migration: Option<&Result<MigrationReport, String>>,
    onedrive_err: Option<&str>,
    onedrive_kept_running: bool,
) -> MigrationOutcome {
    let mut status = None;
    let mut errors = Vec::new();

    match migration {
        None => {}
        Some(Err(err)) => errors.push(err.clone()),
        Some(Ok(report)) => {
            if !report.migrated.is_empty() {
                let names = format_profile_folders(&report.migrated);
                status = Some(if report.copied_files > 0 {
                    t!(
                        "status.folders_migrated_copied",
                        folders = names,
                        copied = report.copied_files
                    )
                    .into_owned()
                } else {
                    t!("status.folders_migrated", folders = names).into_owned()
                });
            }
            if !report.failed_files.is_empty() {
                if let Some(msg) = migration_report_error(report) {
                    errors.push(msg);
                }
            }
            for (folder, reason) in &report.skipped {
                errors.push(format!("{}: {reason}", profile_folder_label(folder)));
            }
            if report.migrated.is_empty() && report.skipped.is_empty() && report.failed_files.is_empty() {
                errors.push(t!("error.migration_no_folders").into_owned());
            }
        }
    }

    if onedrive_kept_running {
        errors.push(t!("error.onedrive_kept_running").into_owned());
    }
    if let Some(err) = onedrive_err {
        errors.push(err.to_owned());
    }

    let error = (!errors.is_empty()).then(|| errors.join(" · "));
    MigrationOutcome { status, error }
}

impl AppState {
    /// Returns the detected OneDrive profile currently selected for settings/sync_list
    /// migration (either explicitly chosen by the user, auto-matched for takeover, or
    /// the sole detected profile).
    pub fn selected_migration_drive(&self) -> Option<crate::host::DetectedDrive> {
        let found = self.migration.onedrive.as_ref()?;
        if let Some(idx) = self.migration.setup.selected_drive {
            if let Some(drive) = found.drives.get(idx) {
                return Some(drive.clone());
            }
        }
        if let Some(drive) = self.matching_takeover_drive() {
            return Some(drive);
        }
        if found.drives.len() == 1 {
            return Some(found.drives[0].clone());
        }
        None
    }

    /// Returns the detected OneDrive or SharePoint root folder that matches this
    /// account (primary, secondary, or SharePoint library) and is eligible for safe
    /// in-place takeover, if any.
    pub fn matching_takeover_drive(&self) -> Option<crate::host::DetectedDrive> {
        if !self.migration.supports_in_place_takeover {
            return None;
        }
        let found = self.migration.onedrive.as_ref()?;
        if let Some(idx) = self.migration.setup.selected_drive {
            if let Some(drive) = found.drives.get(idx).filter(|d| d.can_take_over_in_place) {
                if self
                    .auth
                    .account
                    .as_ref()
                    .is_some_and(|acc| drive_matches_account(drive, acc))
                {
                    return Some(drive.clone());
                }
            }
        }
        let library_meta = self
            .auth
            .library
            .then(|| self.host.data_dir().ok().and_then(|d| bd_ffi::library::load(&d)))
            .flatten();
        match_takeover_drive(
            &found.drives,
            self.auth.account.as_ref(),
            self.auth.library,
            library_meta.as_ref(),
        )
    }

    pub fn toggle_setup(&mut self, change: impl FnOnce(&mut SetupChoices), cx: &mut Context<Self>) {
        change(&mut self.migration.setup);
        cx.notify();
    }

    /// Leaves the onboarding / migration wizard without touching or migrating OneDrive.
    pub fn skip_setup(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.migration.setup.take_over_in_place = false;
        self.migration.setup.stop_onedrive = false;
        self.migration.setup.migrate_folders = false;
        self.migration.setup.import_settings = false;
        self.settings.onboarded = true;
        self.settings.save();
        cx.notify();
    }

    /// Applies what the person ticked in the first-run setup and transitions to
    /// the main window right away, so large drives (100k–1M+ items) read in the
    /// background instead of blocking the setup screen.
    pub fn finish_setup(&mut self, folder_name: Option<String>, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let mut choices = self.migration.setup;
        if self.auth.secondary {
            // App-wide settings stay scoped to the primary account; drive-level
            // migration and in-place takeover remain available for secondary accounts.
            choices.launch_at_login = false;
            choices.import_settings = false;
            choices.copy_unsynced_files = false;
        }
        let selected_drive = self.selected_migration_drive();
        let takeover_drive = if choices.folder && choices.take_over_in_place {
            self.matching_takeover_drive()
        } else {
            None
        };
        let current_name = self.sync.folder_name.clone();
        let place_changed = self.sync.place_changed;
        // Validate and persist the chosen folder name BEFORE leaving Setup (skipped when
        // taking over an existing OneDrive folder in-place, which adopts its exact path).
        if choices.folder && takeover_drive.is_none() {
            if let Some(name) = folder_name.as_deref().map(str::trim) {
                if place_changed || current_name.as_deref() != Some(name) {
                    if let Err(e) = self.host.set_folder_name(name) {
                        self.status = Status::error(e);
                        cx.notify();
                        return;
                    }
                    self.sync.folder_name = self.host.folder_name().map(Into::into);
                }
            }
        }
        self.sync.place_changed = false;
        let found = self.migration.onedrive.clone();
        // Only stop OneDrive separately when not already stopped by in-place takeover.
        let stop_onedrive = takeover_drive.is_none()
            && choices.stop_onedrive
            && found.as_ref().is_some_and(|f| f.running || f.autostart);
        let migrate_folders = takeover_drive.is_none()
            && choices.migrate_folders
            && choices.folder
            && !self.auth.library
            && self.migration.supports_profile_migration
            && found.as_ref().is_some_and(|f| !f.redirected.is_empty());
        let account_email = self
            .auth
            .account
            .as_ref()
            .map(|a| a.email.to_string())
            .filter(|e| !e.is_empty());
        let account_personal = self.auth.account.as_ref().map(|a| a.personal);
        let is_library = self.auth.library;
        let audit_and_copy_unsynced = takeover_drive.is_none()
            && choices.folder
            && !self.auth.secondary
            && !self.auth.library
            && found
                .as_ref()
                .is_some_and(|f| !f.drives.is_empty() && !f.needs_folder_access);
        let prefs = (*self.transfers.prefs).clone();
        if self.bridge.is_none() {
            // Demo mode: complete the wizard cleanly without touching the host OS.
            self.settings.onboarded = true;
            self.settings.save();
            if let Some(drive) = takeover_drive {
                self.migration.takeover_active = true;
                self.migration.onedrive_stopped = true;
                self.sync.folder_name = Some(drive.label.clone().into());
                self.tell(
                    Status::info(
                        t!(
                            "status.takeover_done",
                            folder = drive.label,
                            size = human_size(drive.hydrated_bytes),
                            pins = drive.pinned_count
                        )
                        .into_owned(),
                    ),
                    cx,
                );
            } else if stop_onedrive {
                self.migration.onedrive_stopped = true;
            }
            cx.notify();
            return;
        }
        self.watch_read(false, cx);
        self.run_status(
            t!("status.reading").into_owned(),
            cx,
            move |bridge, host| {
                let bridge = engine(bridge)?;
                let do_in_place = takeover_drive.is_some();
                let spec = MigrationTargetSpec {
                    bridge,
                    host: host.clone(),
                    initial_prefs: prefs,
                    selected_drive,
                    takeover_drive,
                    is_library,
                    account_email,
                    account_personal,
                    import_settings: choices.import_settings,
                    enable_folder: choices.folder,
                    audit_unsynced: audit_and_copy_unsynced,
                    copy_unsynced_files: choices.copy_unsynced_files,
                };
                let config = MigrationRunConfig {
                    primary_host: host,
                    found,
                    set_launch_at_login: choices.launch_at_login,
                    do_in_place,
                    allow_stop_onedrive: stop_onedrive,
                    migrate_folders,
                    coordinated_batch_takeover: false,
                    take_sync_links: false,
                    skip_perms_on_refresh: false,
                    parallel_phase2: false,
                    progress: None,
                    cancel_flag: None,
                };
                match run_migration_pipeline(config, vec![spec])? {
                    MigrationRunOutcome::Completed {
                        launch,
                        mut targets,
                        migrate_result,
                        onedrive_err,
                        onedrive_kept_running,
                        ..
                    } => {
                        let target = targets
                            .pop()
                            .ok_or_else(|| t!("error.engine_unavailable").into_owned())?;
                        Ok(SetupOutcome::Completed {
                            launch,
                            loaded_account: target.loaded_account,
                            prefs: target.prefs,
                            host_state: target.host_state,
                            migrated_folders: target.migrated_folders,
                            takeover_notice: target.takeover_notice,
                            migrate_result,
                            onedrive_err,
                            onedrive_kept_running,
                            synced_items: target.synced_items,
                        })
                    }
                    MigrationRunOutcome::TakeoverFailed { error, host_state } => {
                        Ok(SetupOutcome::TakeoverFailed { error, host_state })
                    }
                    MigrationRunOutcome::Cancelled => Err(t!("wizard.batch_cancelled").into_owned()),
                }
            },
            |this, outcome| this.apply_setup_outcome(outcome),
        );
    }

    pub(crate) fn sync_host_takeover_state(&mut self, snapshot: HostTakeoverSnapshot) {
        self.sync.folder_enabled = self.host.folder_enabled().or(self.sync.folder_enabled);
        self.sync.folder_name = self.host.folder_name().map(Into::into);
        self.sync.folder_place = place_of(self.host.as_ref());
        self.migration.onedrive_refresh.supersede();
        self.migration.onedrive = snapshot.onedrive;
        self.migration.onedrive_stopped = snapshot.onedrive_stopped;
        self.migration.takeover_active = snapshot.takeover_active;
    }

    pub(super) fn apply_setup_outcome(&mut self, outcome: SetupOutcome) -> Status {
        match outcome {
            SetupOutcome::Completed {
                launch,
                loaded_account,
                prefs,
                host_state,
                migrated_folders,
                takeover_notice,
                migrate_result,
                onedrive_err,
                onedrive_kept_running,
                synced_items,
            } => {
                self.settings.onboarded = true;
                self.settings.save();
                if let Some(account) = loaded_account {
                    self.auth.account = Some(account);
                }
                self.updates.launch_at_login = launch;
                self.transfers.prefs = Arc::new(prefs);
                self.sync_host_takeover_state(host_state);
                self.migration.migrated_folders = migrated_folders;
                self.sync.last_sync = Some(now());
                if !self.auth.secondary {
                    self.host.take_sync_links();
                }
                let outcome =
                    format_migration_outcome(migrate_result.as_ref(), onedrive_err.as_deref(), onedrive_kept_running);
                if let Some(err) = outcome.error {
                    self.sync.notice = Some(Status::error(err));
                } else if let Some(msg) = takeover_notice {
                    self.sync.notice = Some(Status::info(msg));
                }
                let notify_title = if self.auth.library {
                    let name = self
                        .sync
                        .folder_name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            self.auth
                                .account
                                .as_ref()
                                .map(|a| a.name.as_ref())
                                .filter(|s| !s.is_empty())
                        })
                        .unwrap_or("SharePoint");
                    t!("notify.first_sync_library_title", name = name).into_owned()
                } else {
                    t!("notify.first_sync_title").into_owned()
                };
                let notify_body = if synced_items > 0 {
                    t!(
                        "notify.first_sync_body",
                        items = group_thousands(synced_items),
                        app = self.file_manager()
                    )
                    .into_owned()
                } else {
                    t!("notify.first_sync_body_empty", app = self.file_manager()).into_owned()
                };
                self.host.notify(&notify_title, &notify_body);
                Status::info(outcome.status.unwrap_or_else(|| self.idle_status().text.to_string()))
            }
            SetupOutcome::TakeoverFailed { error, host_state } => {
                self.sync_host_takeover_state(host_state);
                Status::error(error)
            }
        }
    }
}
