//! Live OneDrive lifecycle, folder-access, and profile-folder migration operations on `AppState`.

use std::time::Duration;

use gpui_kit::{AppContext as _, AsyncApp, Context, WeakEntity};
use rust_i18n::t;

use super::migration::format_migration_outcome;
use super::{format_profile_folders, onedrive_warning_count, place_of, AppState, Status};

impl AppState {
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

    /// Renames the account's disabled folder while keeping its existing profile & database intact.
    pub fn rename_folder(&mut self, name: String, cx: &mut Context<Self>) {
        let trimmed = name.trim();
        match self.host.set_folder_name(trimmed) {
            Ok(()) => {
                self.sync.folder_name = self.host.folder_name().map(Into::into);
                self.sync.folder_place = place_of(self.host.as_ref());
                self.status = self.idle_status();
                self.update_menu_labels();
                self.update_menu();
            }
            Err(e) => {
                self.status = Status::error(e);
            }
        }
        cx.notify();
    }

    /// Number of active OneDrive migration warnings (running/autostarting OneDrive
    /// and/or Windows profile folders still redirected into the old OneDrive folder).
    pub fn onedrive_warning_count(&self) -> usize {
        onedrive_warning_count(
            self.migration.onedrive.as_ref(),
            self.migration.supports_profile_migration,
        )
    }

    /// Prompts the user to grant read-only access to `~/Library/CloudStorage` (macOS App Sandbox)
    /// and updates the discovered OneDrive folder inventory.
    pub fn request_onedrive_folder_access(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = cx
                .background_spawn(async move { host.request_onedrive_folder_access() })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(found) => {
                        this.migration.onedrive = found;
                    }
                    Err(e) => {
                        this.status = Status::error(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Re-reads the live OneDrive and migrated profile-folder state off the UI thread.
    /// Concurrent calls are deduplicated so rapid Settings / Diagnostics clicks never
    /// launch overlapping probes.
    pub fn refresh_onedrive(&mut self, cx: &mut Context<Self>) {
        // Never overwrite pre-flight onboarding discovery (which populates `drives`) with a
        // lightweight `StatusOnly` probe while first-run setup is still active.
        if self.auth.secondary || !self.settings.onboarded {
            return;
        }
        let Some(token) = self.migration.onedrive_refresh.try_begin() else {
            return;
        };
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let (found, stopped, takeover, migrated) = cx
                .background_spawn(async move {
                    (
                        host.find_onedrive_status(),
                        host.onedrive_stopped(),
                        host.takeover_active(),
                        host.migrated_folders(),
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if !this.migration.onedrive_refresh.finish(token) || !this.settings.onboarded {
                    return;
                }
                if this.migration.onedrive != found
                    || this.migration.onedrive_stopped != stopped
                    || this.migration.takeover_active != takeover
                    || this.migration.migrated_folders != migrated
                {
                    this.migration.onedrive = found;
                    this.migration.onedrive_stopped = stopped;
                    this.migration.takeover_active = takeover;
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
                let started = std::time::Instant::now();
                host.stop_onedrive_interactive().map_err(|err| {
                    tracing::warn!(target: "bd::migration", op = "stop_onedrive", err = %err, "stop OneDrive failed");
                    err
                })?;
                tracing::info!(
                    target: "bd::migration",
                    op = "stop_onedrive",
                    duration_ms = started.elapsed().as_millis() as u64,
                    "stopped OneDrive"
                );
                Ok((
                    host.find_onedrive_status(),
                    host.onedrive_stopped(),
                    host.migrated_folders(),
                ))
            },
            |this, (onedrive, stopped, migrated)| {
                this.migration.onedrive_refresh.supersede();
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
                let started = std::time::Instant::now();
                let res = if active_takeover {
                    host.revert_onedrive_takeover()
                } else {
                    host.restore_onedrive()
                };
                if let Err(ref err) = res {
                    tracing::warn!(
                        target: "bd::migration",
                        op = "restore_onedrive",
                        active_takeover,
                        duration_ms = started.elapsed().as_millis() as u64,
                        err = %err,
                        "restore OneDrive failed"
                    );
                } else {
                    tracing::info!(
                        target: "bd::migration",
                        op = "restore_onedrive",
                        active_takeover,
                        duration_ms = started.elapsed().as_millis() as u64,
                        "restored OneDrive"
                    );
                }
                res?;
                Ok((
                    host.find_onedrive_status(),
                    host.onedrive_stopped(),
                    host.takeover_active(),
                    host.migrated_folders(),
                ))
            },
            |this, (onedrive, stopped, takeover, migrated)| {
                this.migration.onedrive_refresh.supersede();
                this.migration.onedrive = onedrive;
                this.migration.onedrive_stopped = stopped;
                this.migration.takeover_active = takeover;
                this.sync.folder_enabled = this.host.folder_enabled().or(this.sync.folder_enabled);
                this.sync.folder_name = this.host.folder_name().map(Into::into);
                this.sync.folder_place = place_of(this.host.as_ref());
                this.migration.migrated_folders = migrated;
                t!("status.onedrive_restored").into_owned()
            },
        );
    }

    /// Cleanly reverts an active in-place OneDrive folder takeover and restarts OneDrive.
    #[allow(dead_code)]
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
                let started = std::time::Instant::now();
                let report =
                    host.migrate_profile_folders(&account_data_dir, &target_folder, account_email.as_deref())
                        .map_err(|err| {
                            tracing::warn!(target: "bd::migration", op = "migrate_profile_folders", err = %err, "Known Folder migration failed");
                            err
                        })?;
                tracing::info!(
                    target: "bd::migration",
                    op = "migrate_profile_folders",
                    duration_ms = started.elapsed().as_millis() as u64,
                    "Known Folder migration complete"
                );
                Ok((
                    report,
                    host.find_onedrive_status(),
                    host.onedrive_stopped(),
                    host.migrated_folders(),
                ))
            },
            |this, (report, onedrive, stopped, migrated)| {
                this.migration.onedrive_refresh.supersede();
                this.migration.onedrive = onedrive;
                this.migration.onedrive_stopped = stopped;
                this.migration.migrated_folders = migrated;
                let outcome = format_migration_outcome(Some(&Ok(report)), None, None, false);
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
                let started = std::time::Instant::now();
                let restored = host.restore_profile_folders().map_err(|err| {
                    tracing::warn!(target: "bd::migration", op = "restore_profile_folders", err = %err, "restore profile folders failed");
                    err
                })?;
                tracing::info!(
                    target: "bd::migration",
                    op = "restore_profile_folders",
                    restored = restored.len(),
                    duration_ms = started.elapsed().as_millis() as u64,
                    "restored profile folders"
                );
                Ok((
                    restored,
                    host.find_onedrive_status(),
                    host.onedrive_stopped(),
                    host.migrated_folders(),
                ))
            },
            |this, (restored, onedrive, stopped, migrated)| {
                this.migration.onedrive_refresh.supersede();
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
