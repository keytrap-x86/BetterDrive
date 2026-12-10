//! First-run setup, OneDrive detection/takeover, and profile folder migration.

use std::sync::Arc;

use bd_ffi::prefs::Prefs;
use gpui_kit::Context;
use rust_i18n::t;
use serde_json::json;

use crate::host::{DetectedDrive, Host, MigrationReport, OneDriveFound, UnsyncedCopyReport};

use super::engine::{call, engine};
use super::migration_match::{
    apply_selective_sync_exclusions, apply_setup_folder, drive_matches_account, match_takeover_drive,
    resolve_unsynced_source_drive, HostTakeoverSnapshot, SetupOutcome, UnsyncedMigrationResult,
    UnsyncedSourceResolution,
};
use super::types::{format_profile_folders, group_thousands, human_size, profile_folder_label};
use super::{now, place_of, Account, AppState, SetupChoices, Status};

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

/// Whether `finish_setup` should stop OneDrive given the user's choice, any
/// requested profile-folder migration result, and any macOS unsynced-file
/// migration result.
///
/// Stopping OneDrive is skipped when migration was requested and either failed,
/// skipped any folder, failed to copy any file, migrated zero folders, or
/// encountered an ambiguous-tenant skip / audit error / copy failure so the
/// user's unmigrated local edits do not silently stop syncing.
pub(super) fn should_stop_onedrive(
    stop_onedrive: bool,
    migration: Option<&Result<MigrationReport, String>>,
    unsynced: Option<&UnsyncedMigrationResult>,
) -> bool {
    if !stop_onedrive {
        return false;
    }
    let profile_ok = match migration {
        None => true,
        Some(Ok(report)) => !report.migrated.is_empty() && report.skipped.is_empty() && report.failed_files.is_empty(),
        Some(Err(_)) => false,
    };
    let unsynced_ok = match unsynced {
        None | Some(UnsyncedMigrationResult::Completed { .. }) => true,
        Some(
            UnsyncedMigrationResult::SkippedAmbiguous(_)
            | UnsyncedMigrationResult::AuditFailed(_)
            | UnsyncedMigrationResult::CopyFailed(_),
        ) => false,
    };
    profile_ok && unsynced_ok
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
pub(super) struct MigrationOutcome {
    pub(super) status: Option<String>,
    pub(super) error: Option<String>,
}

/// Formats per-file copy failures and any fatal error from an [`UnsyncedCopyReport`].
fn unsynced_copy_errors(report: &UnsyncedCopyReport) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(fatal) = report.fatal_error.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        errors.push(fatal.to_owned());
    }
    if !report.failed_files.is_empty() {
        let total = report.failed_files.len();
        let files = report
            .failed_files
            .iter()
            .map(|f| {
                let reason = f.reason.trim();
                if reason.is_empty() {
                    f.path.clone()
                } else {
                    format!("{} ({reason})", f.path)
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        let msg = if total == 1 {
            t!("error.unsynced_copy_failed_one", files = files).into_owned()
        } else {
            t!("error.unsynced_copy_failed_many", count = total, files = files).into_owned()
        };
        errors.push(msg);
    }
    errors
}

/// Converts a profile-folder migration result, any macOS unsynced-file migration
/// result, and any OneDrive stop error into a localized status line (when folders
/// moved) and an optional combined error notice.
pub(super) fn format_migration_outcome(
    migration: Option<&Result<MigrationReport, String>>,
    unsynced: Option<&UnsyncedMigrationResult>,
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

    match unsynced {
        None | Some(UnsyncedMigrationResult::Completed { .. }) => {}
        Some(UnsyncedMigrationResult::SkippedAmbiguous(reason)) => errors.push(reason.clone()),
        Some(UnsyncedMigrationResult::AuditFailed(err)) => {
            errors.push(t!("error.unsynced_audit_failed", detail = err).into_owned());
        }
        Some(UnsyncedMigrationResult::CopyFailed(report)) => {
            errors.extend(unsynced_copy_errors(report));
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

/// Runs the fail-closed macOS unsynced-file audit and optional copy against at most
/// one resolved source folder for the active account.
pub(super) fn run_unsynced_migration(
    host: &dyn Host,
    found: Option<&OneDriveFound>,
    explicit_selected: Option<&DetectedDrive>,
    account: Option<&Account>,
    copy_unsynced_files: bool,
    is_library: bool,
) -> (Vec<(std::path::PathBuf, u64)>, Option<UnsyncedMigrationResult>) {
    let Some(found) = found else {
        return (Vec::new(), None);
    };
    let target_drive = match resolve_unsynced_source_drive(&found.drives, explicit_selected, account, is_library) {
        UnsyncedSourceResolution::None => return (Vec::new(), None),
        UnsyncedSourceResolution::Ambiguous(reason) => {
            let result = copy_unsynced_files.then_some(UnsyncedMigrationResult::SkippedAmbiguous(reason));
            return (Vec::new(), result);
        }
        UnsyncedSourceResolution::Matched(drive) => drive,
    };

    let account_data_dir = match host.data_dir() {
        Ok(dir) => dir,
        Err(err) => {
            let result = copy_unsynced_files.then_some(UnsyncedMigrationResult::AuditFailed(err));
            return (Vec::new(), result);
        }
    };

    let target_folders = [target_drive.folder.clone()];
    let audit_results = match host.audit_onedrive_unsynced(&account_data_dir, &target_folders) {
        Ok(results) => results,
        Err(err) => {
            return (Vec::new(), Some(UnsyncedMigrationResult::AuditFailed(err)));
        }
    };

    let mut audited_counts = Vec::new();
    let mut unsynced_paths = Vec::new();
    for (folder, paths) in audit_results {
        if folder != target_drive.folder {
            continue;
        }
        audited_counts.push((folder, paths.len() as u64));
        unsynced_paths = paths;
    }

    if !copy_unsynced_files || unsynced_paths.is_empty() {
        return (
            audited_counts,
            Some(UnsyncedMigrationResult::Completed {
                copied: 0,
                conflict_copies: 0,
            }),
        );
    }

    match host.copy_onedrive_unsynced(&target_drive.folder, &unsynced_paths) {
        Ok(report) if !report.has_errors() => (
            audited_counts,
            Some(UnsyncedMigrationResult::Completed {
                copied: report.copied,
                conflict_copies: report.conflict_copies,
            }),
        ),
        Ok(report) => (audited_counts, Some(UnsyncedMigrationResult::CopyFailed(report))),
        Err(err) => (
            audited_counts,
            Some(UnsyncedMigrationResult::CopyFailed(UnsyncedCopyReport {
                fatal_error: Some(err),
                ..UnsyncedCopyReport::default()
            })),
        ),
    }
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
        let library_meta = self
            .auth
            .library
            .then(|| self.host.data_dir().ok().and_then(|d| bd_ffi::library::load(&d)))
            .flatten();
        if let Some(idx) = self.migration.setup.selected_drive {
            if let Some(drive) = found.drives.get(idx).filter(|d| d.can_take_over_in_place) {
                if match_takeover_drive(
                    std::slice::from_ref(drive),
                    self.auth.account.as_ref(),
                    self.auth.library,
                    library_meta.as_ref(),
                )
                .is_some()
                {
                    return Some(drive.clone());
                }
            }
        }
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
        self.finish_setup_with_guardrail(folder_name, None, cx);
    }

    /// Computes the effective `(takeover_drive, stop_onedrive)` decisions for `finish_setup`
    /// given the user's `choices` and any explicit partial-selection guardrail.
    pub(crate) fn resolve_single_drive_setup_decisions(
        &self,
        choices: SetupChoices,
        guardrail: Option<&crate::migration_tx::SingleDriveGuardrail>,
    ) -> (Option<crate::host::DetectedDrive>, bool) {
        let allow_stop = guardrail.is_none_or(|g| g.allow_stop_onedrive);
        let allow_in_place = guardrail.is_none_or(|g| g.allow_in_place_takeover);
        let takeover_drive = if choices.folder && choices.take_over_in_place && allow_in_place {
            match guardrail.and_then(|g| g.selected_drive.as_ref()) {
                Some(explicit) if self.migration.supports_in_place_takeover && explicit.can_take_over_in_place => self
                    .auth
                    .account
                    .as_ref()
                    .is_some_and(|acc| drive_matches_account(explicit, acc))
                    .then(|| explicit.clone()),
                Some(_) => None,
                None => self.matching_takeover_drive(),
            }
        } else {
            None
        };
        let stop_onedrive = allow_stop
            && takeover_drive.is_none()
            && choices.stop_onedrive
            && self
                .migration
                .onedrive
                .as_ref()
                .is_some_and(|f| f.running || f.autostart);
        (takeover_drive, stop_onedrive)
    }

    /// Applies first-run setup with optional explicit partial-selection guardrail flags
    /// computed by the batch migration coordinator (`Accounts::finish_batch_migration`).
    pub(crate) fn finish_setup_with_guardrail(
        &mut self,
        folder_name: Option<String>,
        guardrail: Option<crate::migration_tx::SingleDriveGuardrail>,
        cx: &mut Context<Self>,
    ) {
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
        let selected_drive = guardrail
            .as_ref()
            .and_then(|g| g.selected_drive.clone())
            .or_else(|| self.selected_migration_drive());
        let explicit_selected_drive = guardrail
            .as_ref()
            .and_then(|g| g.selected_drive.clone())
            .or_else(|| {
                self.migration
                    .setup
                    .selected_drive
                    .and_then(|idx| self.migration.onedrive.as_ref()?.drives.get(idx).cloned())
            });
        let (takeover_drive, stop_onedrive) = self.resolve_single_drive_setup_decisions(choices, guardrail.as_ref());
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
        let migrate_folders = takeover_drive.is_none()
            && choices.migrate_folders
            && choices.folder
            && !self.auth.library
            && self.migration.supports_profile_migration
            && found.as_ref().is_some_and(|f| !f.redirected.is_empty());
        let initial_account = self.auth.account.clone();
        let account_email = initial_account
            .as_ref()
            .map(|a| a.email.to_string())
            .filter(|e| !e.is_empty());
        let account_personal = initial_account.as_ref().map(|a| a.personal);
        let is_library = self.auth.library;
        let audit_and_copy_unsynced = takeover_drive.is_none()
            && choices.folder
            && !self.auth.secondary
            && !self.auth.library
            && found
                .as_ref()
                .is_some_and(|f| !f.drives.is_empty() && !f.needs_folder_access);
        let mut prefs = (*self.transfers.prefs).clone();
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
                if let (true, Some(found)) = (choices.import_settings, &found) {
                    if let Some(profile) = selected_drive.as_ref().filter(|d| d.confdir.is_some()) {
                        let kbps = profile.rate_limit.saturating_add(1023) / 1024;
                        if kbps > 0 {
                            prefs.download_limit_kbps = kbps;
                            prefs.upload_limit_kbps = kbps;
                        }
                        for raw in &profile.skip_file {
                            if let Some(pattern) = bd_ffi::prefs::normalize_pattern(raw) {
                                if !prefs.exclude.iter().any(|p| p.eq_ignore_ascii_case(&pattern)) {
                                    prefs.exclude.push(pattern);
                                }
                            } else if raw.contains(['/', '\\']) {
                                if let Some(path_pat) = bd_ffi::prefs::normalize_path_pattern(raw) {
                                    if !prefs.exclude_paths.iter().any(|p| p.eq_ignore_ascii_case(&path_pat)) {
                                        prefs.exclude_paths.push(path_pat);
                                    }
                                }
                            }
                        }
                        for raw in &profile.skip_dir {
                            if let Some(path_pat) = bd_ffi::prefs::normalize_path_pattern(raw) {
                                if !prefs.exclude_paths.iter().any(|p| p.eq_ignore_ascii_case(&path_pat)) {
                                    prefs.exclude_paths.push(path_pat);
                                }
                            }
                        }
                    } else {
                        if found.download_limit_kbps > 0 {
                            prefs.download_limit_kbps = found.download_limit_kbps;
                        }
                        if found.upload_limit_kbps > 0 {
                            prefs.upload_limit_kbps = found.upload_limit_kbps;
                        }
                        for pattern in found.exclude.iter().filter_map(|p| bd_ffi::prefs::normalize_pattern(p)) {
                            if !prefs.exclude.contains(&pattern) {
                                prefs.exclude.push(pattern);
                            }
                        }
                    }
                    call(bridge.as_ref(), "set_prefs", json!({ "prefs": prefs }))?;
                }
                let launch = if choices.launch_at_login {
                    host.set_launch_at_login(true).unwrap_or(false)
                } else {
                    host.launch_at_login()
                };
                // Phase 2: enumerate the remote tree into SQLite while OneDrive is still untouched.
                // SharePoint libraries and large drives (>= 10k items) use instant lazy bootstrap
                // (capturing `delta?token=latest` + root + hydrated parent chains) while bd-mount
                // finishes indexing remaining folders in parallel right after mount.
                let preload_dirs = takeover_drive
                    .as_ref()
                    .filter(|d| d.folder.is_dir())
                    .map(|d| collect_hydrated_parent_dirs(&d.folder))
                    .unwrap_or_default();
                let prefer_lazy = is_library
                    || takeover_drive
                        .as_ref()
                        .is_some_and(|d| d.kind == Some(crate::host::DetectedDriveKind::Business));
                let od_source = takeover_drive.as_ref().or(selected_drive.as_ref());
                let first_read = call(
                    bridge.as_ref(),
                    "refresh",
                    json!({
                        "lazy": prefer_lazy,
                        "preload_dirs": preload_dirs,
                        "onedrive_db": od_source.and_then(|d| d.onedrive_db.as_ref()),
                        "onedrive_folder": od_source.map(|d| &d.folder),
                        "onedrive_list_id": od_source.and_then(|d| d.list_id.as_deref()),
                        "onedrive_web_url": od_source.and_then(|d| d.web_url.as_deref()),
                    }),
                )?;
                // Import Linux `sync_list` selective sync exclusions into `Prefs.hidden_folders`
                // now that `state.db` holds the remote folder tree.
                #[cfg(target_os = "linux")]
                if choices.import_settings {
                    if let (Some(sync_list_path), Some(raw_bridge)) = (
                        selected_drive.as_ref().and_then(|d| d.sync_list.as_ref()),
                        bridge.as_bridge(),
                    ) {
                        let account_label = account_email.as_deref().unwrap_or("linux");
                        let hidden_ids = crate::onedrive_linux::resolve_sync_list_from_file(
                            raw_bridge,
                            sync_list_path,
                            account_label,
                        );
                        let mut changed = false;
                        for id in hidden_ids {
                            if !prefs.hidden_folders.contains(&id) {
                                prefs.hidden_folders.push(id);
                                changed = true;
                            }
                        }
                        if changed {
                            call(bridge.as_ref(), "set_prefs", json!({ "prefs": prefs }))?;
                        }
                    }
                }
                let mut synced_items = first_read["upserted"].as_u64().unwrap_or(0);
                if synced_items == 0 {
                    if let Ok(stats) = call(bridge.as_ref(), "drive_stats", json!({})) {
                        synced_items = stats["files"].as_u64().unwrap_or(0) + stats["folders"].as_u64().unwrap_or(0);
                    }
                }
                // Re-fetch account metadata from Graph and re-verify identity before any in-place takeover.
                let loaded_account = call(bridge.as_ref(), "account", json!({}))
                    .ok()
                    .and_then(|v| Account::from_json(&v));
                let effective_email = loaded_account
                    .as_ref()
                    .map(|a| a.email.to_string())
                    .filter(|e| !e.is_empty())
                    .or(account_email);
                let effective_personal = loaded_account.as_ref().map(|a| a.personal).or(account_personal);
                // Apply account-scoped selective sync folder exclusions after the remote tree is
                // populated and before registering the sync folder in the file manager.
                if let (true, Some(found)) = (choices.import_settings, &found) {
                    apply_selective_sync_exclusions(
                        bridge.as_ref(),
                        &mut prefs,
                        found,
                        effective_email.as_deref(),
                        effective_personal,
                    );
                }
                let library_meta = is_library
                    .then(|| host.data_dir().ok().and_then(|d| bd_ffi::library::load(&d)))
                    .flatten();
                let takeover_verified = takeover_drive.as_ref().is_some_and(|drive| {
                    match_takeover_drive(
                        std::slice::from_ref(drive),
                        loaded_account.as_ref(),
                        is_library,
                        library_meta.as_ref(),
                    )
                    .is_some()
                });
                let mut takeover_notice = match apply_setup_folder(
                    host.as_ref(),
                    choices.folder,
                    takeover_drive.as_ref(),
                    loaded_account.as_ref(),
                    is_library,
                    library_meta.as_ref(),
                ) {
                    Ok(notice) => notice,
                    Err(error) if takeover_verified => {
                        return Ok(SetupOutcome::TakeoverFailed {
                            error,
                            host_state: HostTakeoverSnapshot::capture(host.as_ref()),
                        });
                    }
                    Err(error) => return Err(error),
                };
                // On parallel-domain hosts (macOS), audit 100% materialized OneDrive files
                // by QuickXorHash against state.db for at most one resolved source folder
                // and copy confirmed unsynced files into BetterDrive without altering sources.
                let effective_account = loaded_account.as_ref().or(initial_account.as_ref());
                let (audited_counts, unsynced_result) = if audit_and_copy_unsynced {
                    run_unsynced_migration(
                        host.as_ref(),
                        found.as_ref(),
                        explicit_selected_drive.as_ref(),
                        effective_account,
                        choices.copy_unsynced_files,
                        is_library,
                    )
                } else {
                    (Vec::new(), None)
                };
                if let Some(UnsyncedMigrationResult::Completed {
                    copied,
                    conflict_copies,
                }) = &unsynced_result
                {
                    if *copied > 0 && takeover_notice.is_none() {
                        takeover_notice = Some(if *conflict_copies > 0 {
                            t!(
                                "status.unsynced_copied_conflicts",
                                count = *copied,
                                conflicts = *conflict_copies
                            )
                            .into_owned()
                        } else {
                            t!("status.unsynced_copied", count = *copied).into_owned()
                        });
                    }
                }
                // Migrate Windows profile folders AFTER the BetterDrive folder is ready
                // and BEFORE stopping OneDrive so Explorer stops touching OneDrive's root.
                let migrate_result: Option<Result<MigrationReport, String>> = if migrate_folders {
                    match (host.data_dir(), host.folder_path()) {
                        (Ok(account_data_dir), Some(folder)) => {
                            Some(host.migrate_profile_folders(&account_data_dir, &folder, effective_email.as_deref()))
                        }
                        _ => Some(Err(t!("error.folder_unavailable").into_owned())),
                    }
                } else {
                    None
                };
                // Stopping the official OneDrive app is best-effort: never abort initial
                // sync or folder registration if the OS prevents terminating it, and never
                // stop OneDrive if a requested profile-folder or unsynced-file migration did not complete.
                let stop_allowed =
                    should_stop_onedrive(stop_onedrive, migrate_result.as_ref(), unsynced_result.as_ref());
                let onedrive_kept_running = stop_onedrive && !stop_allowed;
                let onedrive_err = if stop_allowed { host.stop_onedrive().err() } else { None };
                let saved = call(bridge.as_ref(), "prefs", json!({}))?;
                let mut host_state = HostTakeoverSnapshot::capture(host.as_ref());
                if !audited_counts.is_empty() {
                    if let Some(ref mut od) = host_state.onedrive {
                        for (folder, count) in audited_counts {
                            if let Some(drive) = od.drives.iter_mut().find(|d| d.folder == folder) {
                                drive.modified_local_count = count;
                            }
                        }
                    }
                }
                let migrated_folders = host.migrated_folders();
                Ok(SetupOutcome::Completed {
                    launch,
                    loaded_account,
                    prefs: serde_json::from_value::<Prefs>(saved).unwrap_or_default(),
                    host_state,
                    migrated_folders,
                    takeover_notice,
                    migrate_result,
                    unsynced_result,
                    onedrive_err,
                    onedrive_kept_running,
                    synced_items,
                })
            },
            |this, outcome| this.apply_setup_outcome(outcome),
        );
    }

    fn sync_host_takeover_state(&mut self, snapshot: HostTakeoverSnapshot) {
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
                unsynced_result,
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
                let outcome = format_migration_outcome(
                    migrate_result.as_ref(),
                    unsynced_result.as_ref(),
                    onedrive_err.as_deref(),
                    onedrive_kept_running,
                );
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
