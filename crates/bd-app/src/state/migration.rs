//! First-run setup, OneDrive detection/takeover, and profile folder migration.

use std::time::Duration;

use bd_ffi::prefs::Prefs;
use gpui_kit::{AppContext as _, AsyncApp, Context, WeakEntity};
use rust_i18n::t;
use serde_json::json;

use crate::host::{MigrationReport, OneDriveFound};

use super::engine::{call, engine};
use super::types::{format_profile_folders, group_thousands, human_size, profile_folder_label};
use super::{now, place_of, AppState, SetupChoices, Status};

/// Whether `finish_setup` should stop OneDrive given the user's choice and any
/// requested profile-folder migration result.
///
/// Stopping OneDrive is skipped when migration was requested and either failed,
/// skipped any folder, failed to copy any file, or migrated zero folders so the
/// user's unmigrated profile folders do not silently stop syncing.
pub(super) fn should_stop_onedrive(
    stop_onedrive: bool,
    migration: Option<&Result<MigrationReport, String>>,
) -> bool {
    if !stop_onedrive {
        return false;
    }
    match migration {
        None => true,
        Some(Ok(report)) => {
            !report.migrated.is_empty() && report.skipped.is_empty() && report.failed_files.is_empty()
        }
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
pub(super) struct MigrationOutcome {
    pub(super) status: Option<String>,
    pub(super) error: Option<String>,
}

/// Converts a profile-folder migration result and any OneDrive stop error into
/// a localized status line (when folders moved) and an optional combined error notice.
pub(super) fn format_migration_outcome(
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

struct FinishSetupResult {
    launch: bool,
    prefs: Prefs,
    onedrive: Option<OneDriveFound>,
    onedrive_stopped: bool,
    takeover_active: bool,
    migrated_folders: Vec<String>,
    takeover_notice: Option<String>,
    migrate_result: Option<Result<MigrationReport, String>>,
    onedrive_err: Option<String>,
    onedrive_kept_running: bool,
    synced_items: u64,
}

impl AppState {
    pub fn matching_takeover_drive(&self) -> Option<crate::host::DetectedDrive> {
        if self.auth.secondary || self.auth.library || !self.migration.supports_in_place_takeover {
            return None;
        }
        let found = self.migration.onedrive.as_ref()?;
        let candidates: Vec<&crate::host::DetectedDrive> = found
            .drives
            .iter()
            .filter(|d| {
                d.can_take_over_in_place && d.kind != Some(crate::host::DetectedDriveKind::SharePointLibrary)
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        if let Some(account) = &self.auth.account {
            let wanted_kind = if account.personal {
                crate::host::DetectedDriveKind::Personal
            } else {
                crate::host::DetectedDriveKind::Business
            };
            if !account.email.is_empty() {
                if let Some(exact) = candidates.iter().find(|d| {
                    d.email
                        .as_deref()
                        .is_some_and(|e| e.eq_ignore_ascii_case(account.email.as_ref()))
                        && d.kind.is_none_or(|k| k == wanted_kind)
                }) {
                    return Some((*exact).clone());
                }
            }
            let same_kind: Vec<_> = candidates
                .iter()
                .filter(|d| d.kind == Some(wanted_kind))
                .copied()
                .collect();
            if same_kind.len() == 1 {
                return Some(same_kind[0].clone());
            }
        }
        // Single detected root with no email metadata (e.g. Linux `onedrive` CLI).
        if candidates.len() == 1 && candidates[0].email.is_none() {
            return Some(candidates[0].clone());
        }
        None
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
            // The app itself was set up with the first account.
            choices.launch_at_login = false;
            choices.stop_onedrive = false;
            choices.take_over_in_place = false;
            choices.migrate_folders = false;
            choices.import_settings = false;
        }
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
        let mut prefs = self.transfers.prefs.clone();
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
        self.run(
            t!("status.reading").into_owned(),
            cx,
            move |bridge, host| {
                let bridge = engine(bridge)?;
                if let (true, Some(found)) = (choices.import_settings, &found) {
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
                    call(bridge.as_ref(), "set_prefs", json!({ "prefs": prefs }))?;
                }
                let launch = if choices.launch_at_login {
                    host.set_launch_at_login(true).unwrap_or(false)
                } else {
                    host.launch_at_login()
                };
                // Phase 2: enumerate the full remote tree into SQLite while OneDrive is still untouched.
                let first_read = call(bridge.as_ref(), "refresh", json!({}))?;
                let mut synced_items = first_read["upserted"].as_u64().unwrap_or(0);
                if synced_items == 0 {
                    if let Ok(stats) = call(bridge.as_ref(), "drive_stats", json!({})) {
                        synced_items =
                            stats["files"].as_u64().unwrap_or(0) + stats["folders"].as_u64().unwrap_or(0);
                    }
                }
                let mut takeover_notice: Option<String> = None;
                if let Some(drive) = takeover_drive {
                    // In-place takeover is explicit: if it fails, surface the error directly
                    // instead of silently creating a duplicate side-by-side folder.
                    let account_data_dir = host.data_dir()?;
                    let summary = host.take_over_onedrive_folder(&drive.folder, &account_data_dir)?;
                    takeover_notice = Some(
                        t!(
                            "status.takeover_done",
                            folder = drive.label,
                            size = human_size(summary.hydrated_kept_bytes),
                            pins = summary.pins_restored
                        )
                        .into_owned(),
                    );
                } else if choices.folder {
                    host.set_folder(true)?;
                }
                // Migrate Windows profile folders AFTER the BetterDrive folder is ready
                // and BEFORE stopping OneDrive so Explorer stops touching OneDrive's root.
                let migrate_result: Option<Result<MigrationReport, String>> = if migrate_folders {
                    match (host.data_dir(), host.folder_path()) {
                        (Ok(account_data_dir), Some(folder)) => Some(host.migrate_profile_folders(
                            &account_data_dir,
                            &folder,
                            account_email.as_deref(),
                        )),
                        _ => Some(Err(t!("error.folder_unavailable").into_owned())),
                    }
                } else {
                    None
                };
                // Stopping the official OneDrive app is best-effort: never abort initial
                // sync or folder registration if the OS prevents terminating it, and never
                // stop OneDrive if a requested profile-folder migration did not complete.
                let stop_allowed = should_stop_onedrive(stop_onedrive, migrate_result.as_ref());
                let onedrive_kept_running = stop_onedrive && !stop_allowed;
                let onedrive_err = if stop_allowed {
                    host.stop_onedrive().err()
                } else {
                    None
                };
                let saved = call(bridge.as_ref(), "prefs", json!({}))?;
                let onedrive = host.find_onedrive();
                let onedrive_stopped = host.onedrive_stopped();
                let takeover_active = host.takeover_active();
                let migrated_folders = host.migrated_folders();
                Ok(FinishSetupResult {
                    launch,
                    prefs: serde_json::from_value::<Prefs>(saved).unwrap_or_default(),
                    onedrive,
                    onedrive_stopped,
                    takeover_active,
                    migrated_folders,
                    takeover_notice,
                    migrate_result,
                    onedrive_err,
                    onedrive_kept_running,
                    synced_items,
                })
            },
            |this, res| {
                this.settings.onboarded = true;
                this.settings.save();
                this.updates.launch_at_login = res.launch;
                this.transfers.prefs = res.prefs;
                this.sync.folder_enabled = this.host.folder_enabled().or(this.sync.folder_enabled);
                this.sync.folder_name = this.host.folder_name().map(Into::into);
                this.sync.folder_place = place_of(this.host.as_ref());
                this.migration.onedrive = res.onedrive;
                this.migration.onedrive_stopped = res.onedrive_stopped;
                this.migration.takeover_active = res.takeover_active;
                this.migration.migrated_folders = res.migrated_folders;
                this.sync.last_sync = Some(now());
                if !this.auth.secondary {
                    this.host.take_sync_links();
                }
                let outcome = format_migration_outcome(
                    res.migrate_result.as_ref(),
                    res.onedrive_err.as_deref(),
                    res.onedrive_kept_running,
                );
                if let Some(err) = outcome.error {
                    this.sync.notice = Some(Status::error(err));
                } else if let Some(msg) = res.takeover_notice {
                    this.sync.notice = Some(Status::info(msg));
                }
                let notify_title = if this.auth.library {
                    let name = this
                        .sync
                        .folder_name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            this.auth.account
                                .as_ref()
                                .map(|a| a.name.as_ref())
                                .filter(|s| !s.is_empty())
                        })
                        .unwrap_or("SharePoint");
                    t!("notify.first_sync_library_title", name = name).into_owned()
                } else {
                    t!("notify.first_sync_title").into_owned()
                };
                let notify_body = if res.synced_items > 0 {
                    t!(
                        "notify.first_sync_body",
                        items = group_thousands(res.synced_items),
                        app = this.file_manager()
                    )
                    .into_owned()
                } else {
                    t!("notify.first_sync_body_empty", app = this.file_manager()).into_owned()
                };
                this.host.notify(&notify_title, &notify_body);
                outcome.status.unwrap_or_else(|| this.idle_status().text.to_string())
            },
        );
    }

    pub fn open_login_items(&self) {
        self.host.open_login_items();
    }

    pub fn choose_folder_place(&mut self, cx: &mut Context<Self>) {
        let asked = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("setup.choose_place").into_owned().into()),
        });
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let Ok(Ok(Some(paths))) = asked.await else { return };
            let Some(place) = paths.into_iter().next() else { return };
            let _ = this.update(cx, |this, cx| {
                match this.host.set_folder_place(&place) {
                    Ok(()) => {
                        this.sync.folder_place = place_of(this.host.as_ref());
                        this.sync.place_changed = true;
                        this.status = this.idle_status();
                    }
                    Err(e) => this.status = Status::error(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Re-reads the live OneDrive and migrated profile-folder state off the UI thread.
    pub fn refresh_onedrive(&mut self, cx: &mut Context<Self>) {
        if self.auth.secondary {
            return;
        }
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let (found, stopped, migrated) = cx
                .background_spawn(async move {
                    (
                        host.find_onedrive(),
                        host.onedrive_stopped(),
                        host.migrated_folders(),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.migration.onedrive != found || this.migration.onedrive_stopped != stopped || this.migration.migrated_folders != migrated {
                    this.migration.onedrive = found;
                    this.migration.onedrive_stopped = stopped;
                    this.migration.migrated_folders = migrated;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Quits OneDrive and keeps it from starting by itself. It stays installed.
    pub fn stop_onedrive(&mut self, cx: &mut Context<Self>) {
        self.run(
            t!("status.stopping_onedrive").into_owned(),
            cx,
            |_, host| {
                host.stop_onedrive()?;
                Ok((host.find_onedrive(), host.onedrive_stopped(), host.migrated_folders()))
            },
            |this, (onedrive, stopped, migrated)| {
                this.migration.onedrive = onedrive;
                this.migration.onedrive_stopped = stopped;
                this.migration.migrated_folders = migrated;
                t!("status.onedrive_stopped").into_owned()
            },
        );
        // Re-verify shortly afterwards so if Windows/Office relaunches OneDrive
        // behind our back, the UI reflects the live process state instead of lying.
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            cx.background_executor().timer(Duration::from_secs(3)).await;
            let _ = this.update(cx, |this, cx| this.refresh_onedrive(cx));
        })
        .detach();
    }

    /// Starts OneDrive again and lets it start at sign-in, as before the setup.
    /// When an in-place takeover is active, unregisters BetterDrive's sync root
    /// first so OneDrive cleanly re-adopts plain NTFS files without placeholder conflicts.
    pub fn restore_onedrive(&mut self, cx: &mut Context<Self>) {
        let active_takeover = self.migration.takeover_active;
        self.run(
            t!("status.restoring_onedrive").into_owned(),
            cx,
            move |_, host| {
                if active_takeover {
                    host.revert_onedrive_takeover()?;
                } else {
                    host.restore_onedrive()?;
                }
                Ok((
                    host.find_onedrive(),
                    host.onedrive_stopped(),
                    host.takeover_active(),
                    host.migrated_folders(),
                ))
            },
            |this, (onedrive, stopped, takeover, migrated)| {
                this.migration.onedrive = onedrive;
                this.migration.onedrive_stopped = stopped;
                this.migration.takeover_active = takeover;
                this.sync.folder_enabled = this.host.folder_enabled().or(this.sync.folder_enabled);
                this.migration.migrated_folders = migrated;
                t!("status.onedrive_restored").into_owned()
            },
        );
    }

    /// Cleanly reverts an active in-place OneDrive folder takeover and restarts OneDrive.
    pub fn revert_onedrive_takeover(&mut self, cx: &mut Context<Self>) {
        self.restore_onedrive(cx);
    }

    /// Migrates Windows profile folders (Desktop, Documents, …) from OneDrive into
    /// `target_folder`. Non-destructive and reversible via [`Self::restore_profile_folders`].
    pub fn migrate_profile_folders(
        &mut self,
        account_data_dir: std::path::PathBuf,
        target_folder: std::path::PathBuf,
        account_email: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.run(
            t!("status.migrating_folders").into_owned(),
            cx,
            move |_, host| {
                let report =
                    host.migrate_profile_folders(&account_data_dir, &target_folder, account_email.as_deref())?;
                Ok((
                    report,
                    host.find_onedrive(),
                    host.onedrive_stopped(),
                    host.migrated_folders(),
                ))
            },
            |this, (report, onedrive, stopped, migrated)| {
                this.migration.onedrive = onedrive;
                this.migration.onedrive_stopped = stopped;
                this.migration.migrated_folders = migrated;
                let outcome = format_migration_outcome(Some(&Ok(report)), None, false);
                if let Some(err) = outcome.error {
                    this.sync.notice = Some(Status::error(err));
                }
                outcome.status.unwrap_or_else(|| this.idle_status().text.to_string())
            },
        );
    }

    /// Restores profile folders previously migrated into BetterDrive back to their
    /// previous Windows locations.
    pub fn restore_profile_folders(&mut self, cx: &mut Context<Self>) {
        self.run(
            t!("status.restoring_folders").into_owned(),
            cx,
            |_, host| {
                let restored = host.restore_profile_folders()?;
                Ok((
                    restored,
                    host.find_onedrive(),
                    host.onedrive_stopped(),
                    host.migrated_folders(),
                ))
            },
            |this, (restored, onedrive, stopped, migrated)| {
                this.migration.onedrive = onedrive;
                this.migration.onedrive_stopped = stopped;
                this.migration.migrated_folders = migrated;
                if restored.is_empty() {
                    return this.idle_status().text.to_string();
                }
                t!("status.folders_restored", folders = format_profile_folders(&restored)).into_owned()
            },
        );
    }

}
