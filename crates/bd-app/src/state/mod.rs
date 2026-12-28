//! App state and its actions. The engine is called off the main thread: its
//! calls can wait on the network.

mod auth;
mod demo;
pub(crate) mod engine;
mod migration;
mod migration_match;
mod migration_ops;
mod migration_pipeline;
mod polling;
pub(crate) mod profiles;
mod storage;
mod sync;
mod transfers;
mod types;
mod updates;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_migration;
#[cfg(test)]
mod tests_takeover;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use bd_ffi::prefs::Prefs;
use bd_ffi::Bridge;
use gpui_kit::{AppContext as _, AsyncApp, ClipboardItem, Context, SharedString, WeakEntity};
use rust_i18n::t;
use serde_json::json;

use crate::host::{Host, MenuLabels, OneDriveFound, TaskProgressSnapshot};
use crate::i18n::{self, Language};
use crate::settings::{Appearance, Settings};

pub(crate) use engine::{call, call_detailed, EngineClient};
pub(crate) use migration::collect_hydrated_parent_dirs;
pub(crate) use migration::format_migration_outcome;
pub(crate) use migration_match::drive_matches_account;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use migration_match::select_matching_takeover_drive;
pub use migration_match::{
    onedrive_warning_count, show_macos_login_items_button, show_overview_onedrive_card, show_settings_onedrive_section,
};
pub(crate) use migration_pipeline::{
    run_migration_pipeline, MigrationRunConfig, MigrationRunOutcome, MigrationTargetSpec,
};
pub(crate) use types::{activity_changed, task_belongs_to_account, SharedGlobalSnapshot};
pub use types::{
    format_profile_folders, group_thousands, human_size, Account, DiskUsage, DownloadCheck, DownloadEstimate,
    FolderList, Refusal, SetupChoices, Status, SyncOverview, TopFolder,
};
pub(crate) use types::{group_thousands_in_locale, profile_folder_label};

use types::{refusal_sig, OneDriveRefreshGate};

/// Authentication, account identity, and device-code sign-in state.
pub struct AuthState {
    pub signed_in: bool,
    /// Incremented after a successful sign-in so sibling spaces sharing `token.json` can recover.
    pub(crate) sign_in_seq: u64,
    /// Code to type on the Microsoft page during sign-in.
    pub login_code: Option<SharedString>,
    /// Verification URL for the active device-code sign-in.
    pub login_uri: Option<SharedString>,
    /// Generation counter used to cancel or ignore obsolete sign-in attempts.
    pub(super) login_gen: u64,
    pub account: Option<Account>,
    /// A further account: the app-wide choices are made with the first one.
    pub secondary: bool,
    /// A SharePoint library rather than a OneDrive.
    pub library: bool,
    /// The account was just unlinked from this computer.
    pub unlinked: bool,
    /// Shared app data directory (used by secondary accounts to read notification toggles).
    pub(super) shared_dir: Option<std::path::PathBuf>,
    pub data_path: SharedString,
    /// Optional OAuth `login_hint` pre-filled from a detected OneDrive account email.
    pub login_hint: Option<String>,
}

/// Live sync status, activity/log feeds, refusals, and synced folder metadata.
pub struct SyncState {
    /// Time of the last automatic read of OneDrive.
    pub last_sync: Option<SharedString>,
    pub refusals: Vec<Refusal>,
    /// Signature of the newest refusal seen so notifications keep firing past 50 entries.
    pub(super) last_refusal_sig: Option<(String, String, String, String)>,
    /// What a file's menu just did ("Link copied"), shown for a few seconds.
    pub notice: Option<Status>,
    /// What is in progress and what happened lately (shared across accounts via `Arc`).
    pub activity: Arc<bd_activity::Snapshot>,
    /// Human-readable live log stream (newest first, shared across accounts via `Arc`).
    pub logs: Arc<Vec<bd_activity::LogEntry>>,
    pub(crate) log_seq: u64,
    /// Items received during the current file-list read (`watch_read`).
    pub reading_items: u64,
    /// Expected total items for the current file-list read (`ItemCount` / prior count); 0 when unknown.
    pub reading_total: u64,
    /// Cached visible total items (files + subfolders, excluding the root row) for this Space.
    pub total_items: Option<u64>,
    pub(super) total_items_in_flight: bool,
    pub folder_enabled: Option<bool>,
    /// The folder's name in the file manager; `None` where it cannot be chosen.
    pub folder_name: Option<SharedString>,
    /// The folder that holds it, where it can be chosen.
    pub folder_place: Option<SharedString>,
    /// The place was changed during this setup: the name is checked there.
    pub(super) place_changed: bool,
}

/// Transfer preferences, optimistic save tracking, and top-level folder visibility.
pub struct TransferState {
    /// Pause, exclusions, limits, folders left out: shared with the engine and across accounts.
    pub prefs: Arc<Prefs>,
    /// Generation counter and in-flight count to avoid racing poller overwrites.
    pub(super) prefs_generation: u64,
    pub(super) prefs_in_flight: usize,
    /// Loaded when the person opens the choice of folders.
    pub top_folders: FolderList,
    /// When the person was last told that syncing is paused.
    pub(super) paused_notice: Option<std::time::Instant>,
}

/// Local storage usage and bulk offline operations ("Download all" / "Free up space").
pub struct StorageState {
    /// Can the local copy of one file be removed from its menu?
    pub frees_files: bool,
    pub on_demand_actions: bool,
    /// Pre-flight size & available disk space check for "Download all".
    pub download_check: DownloadCheck,
    pub(super) download_check_gen: u64,
    /// True while a "Download all" task is running (enables Cancel button).
    pub downloading_all: bool,
    /// True after the user clicked Cancel on an active "Download all" task.
    pub cancelling_download_all: bool,
    pub(super) download_all_cancel: Option<Arc<AtomicBool>>,
    /// True while a "Free up disk space" task is running.
    pub freeing_space: bool,
    /// Live sampled progress for the active bulk task (`download_all` or `free_space`).
    pub op_progress: TaskProgressSnapshot,
    /// Actual local disk space used by downloaded files on this computer.
    pub disk_usage: DiskUsage,
    pub(super) disk_usage_gen: u64,
    pub(super) disk_usage_in_flight: bool,
    pub(super) last_disk_usage_at: Option<std::time::Instant>,
}

/// App version, startup launch toggle, and update check/install state.
pub struct UpdateState {
    pub launch_at_login: bool,
    pub updates_available: bool,
    pub version: SharedString,
    /// A newer version found on the releases page.
    pub new_version: Option<SharedString>,
    /// A manual update check is currently querying GitHub.
    pub(super) checking_updates: bool,
    /// An update is being downloaded or installed.
    pub(super) updating: bool,
    /// The person asked for the update now: it does not wait for a quiet moment.
    pub(super) update_asked: bool,
    /// What the update check is doing or found, shown next to the version.
    pub update_note: Option<Status>,
    pub manual_updates: bool,
    /// Unacknowledged crash report filename in `logs/` detected on startup.
    pub unseen_crash: Option<SharedString>,
}

/// OneDrive detection, in-place takeover, profile folder migration, and setup choices.
pub struct MigrationState {
    pub(crate) profiles: profiles::ProfileState,
    /// The official OneDrive app, as found at launch and after each change.
    pub onedrive: Option<OneDriveFound>,
    /// Single-flight gate and generation counter for background OneDrive status probes.
    onedrive_refresh: OneDriveRefreshGate,
    /// BetterDrive stopped OneDrive here and can bring it back.
    pub onedrive_stopped: bool,
    /// This platform can migrate redirected profile folders (Desktop, Documents, …).
    pub supports_profile_migration: bool,
    /// This platform supports taking over an existing OneDrive folder in-place.
    pub supports_in_place_takeover: bool,
    /// True when this account took over an OneDrive folder in-place (reversible).
    pub takeover_active: bool,
    /// Identifiers of profile folders currently migrated into BetterDrive.
    pub migrated_folders: Vec<String>,
    pub setup: SetupChoices,
}

pub struct AppState {
    pub(crate) host: Arc<dyn Host>,
    pub(super) bridge: Option<Arc<dyn EngineClient>>,
    pub(super) closed: bool,
    pub settings: Settings,
    pub status: Status,
    pub busy: bool,
    pub auth: AuthState,
    pub sync: SyncState,
    pub transfers: TransferState,
    pub storage: StorageState,
    pub updates: UpdateState,
    pub migration: MigrationState,
}

/// The folder that holds the account's folder, as text.
pub(crate) fn place_of(host: &dyn Host) -> Option<SharedString> {
    host.folder_name()?;
    let folder = host.folder_path()?;
    Some(folder.parent()?.display().to_string().into())
}

pub(crate) fn now() -> SharedString {
    chrono::Local::now().format("%H:%M:%S").to_string().into()
}

impl AppState {
    pub(crate) fn new(host: Arc<dyn Host>, shared: SharedGlobalSnapshot, cx: &mut Context<Self>) -> Self {
        let data_dir = host.data_dir();
        let secondary = !host.is_primary();
        let mut settings = data_dir
            .as_deref()
            .map(if secondary {
                Settings::load_for_account
            } else {
                Settings::load
            })
            .unwrap_or_default()
            .with_overrides();
        if !secondary {
            i18n::apply(settings.language);
            if std::env::var_os("BETTERDRIVE_LOG").is_none() {
                let now_unix = chrono::Utc::now().timestamp();
                let effective = settings.effective_log_level(now_unix);
                if effective != settings.log_level {
                    settings.log_level = effective;
                    settings.trace_expires_at = None;
                    settings.save();
                } else if effective != crate::settings::LogLevel::Info {
                    let _ = bd_log::reload_filter(effective.filter_spec());
                }
            }
        }
        let shared_dir = data_dir.as_deref().ok().map(bd_ffi::profiles::shared_dir);
        let profile_recovery =
            host.profile_import().is_some() && data_dir.as_deref().is_ok_and(bd_ffi::known_folders::needs_recovery);
        let unseen_crash = (!secondary)
            .then(|| {
                let logs_dir = bd_log::logs_dir().or_else(|| shared_dir.as_ref().map(|d| d.join("logs")))?;
                let latest = bd_log::latest_crash_report(&logs_dir)?;
                let file_name = latest.file_name().and_then(|n| n.to_str())?.to_owned();
                if settings.last_seen_crash.as_deref() == Some(file_name.as_str()) {
                    None
                } else {
                    Some(SharedString::from(file_name))
                }
            })
            .flatten();
        let (bridge, data_path, open_error): (Option<Arc<dyn EngineClient>>, String, Option<String>) = match data_dir {
            Ok(dir) => match Bridge::open_with_policy(&dir, host.policy()) {
                Ok(bridge) => (Some(Arc::new(Arc::new(bridge))), dir.display().to_string(), None),
                Err(e) => (None, dir.display().to_string(), Some(e)),
            },
            Err(e) => (None, String::new(), Some(e)),
        };
        let mut this = Self {
            bridge,
            closed: false,
            settings,
            status: Status::info(t!("status.ready")),
            busy: false,
            auth: AuthState {
                signed_in: false,
                sign_in_seq: 0,
                login_code: None,
                login_uri: None,
                login_gen: 0,
                account: None,
                secondary,
                library: host
                    .data_dir()
                    .ok()
                    .is_some_and(|dir| bd_ffi::library::load(&dir).is_some()),
                unlinked: false,
                shared_dir,
                data_path: data_path.into(),
                login_hint: None,
            },
            sync: SyncState {
                last_sync: None,
                refusals: Vec::new(),
                last_refusal_sig: None,
                notice: None,
                activity: shared.activity,
                logs: shared.logs,
                log_seq: shared.log_seq,
                reading_items: 0,
                reading_total: 0,
                total_items: None,
                total_items_in_flight: false,
                folder_enabled: host.folder_enabled(),
                folder_name: host.folder_name().map(Into::into),
                folder_place: place_of(host.as_ref()),
                place_changed: false,
            },
            transfers: TransferState {
                prefs: shared.prefs,
                prefs_generation: 0,
                prefs_in_flight: 0,
                top_folders: FolderList::Idle,
                paused_notice: None,
            },
            storage: StorageState {
                frees_files: host.frees_files(),
                on_demand_actions: host.on_demand_actions(),
                download_check: DownloadCheck::Idle,
                download_check_gen: 0,
                downloading_all: false,
                cancelling_download_all: false,
                download_all_cancel: None,
                freeing_space: false,
                op_progress: TaskProgressSnapshot::default(),
                disk_usage: DiskUsage::Idle,
                disk_usage_gen: 0,
                disk_usage_in_flight: false,
                last_disk_usage_at: None,
            },
            updates: UpdateState {
                launch_at_login: host.launch_at_login(),
                updates_available: host.updates_available(),
                version: host.version().into(),
                new_version: None,
                checking_updates: false,
                updating: false,
                update_asked: false,
                update_note: None,
                manual_updates: host.manual_updates(),
                unseen_crash,
            },
            migration: MigrationState {
                profiles: profiles::ProfileState {
                    recovery: profile_recovery,
                    ..Default::default()
                },
                onedrive: None,
                onedrive_refresh: OneDriveRefreshGate::default(),
                onedrive_stopped: host.onedrive_stopped(),
                supports_profile_migration: host.supports_profile_migration(),
                supports_in_place_takeover: host.supports_in_place_takeover(),
                takeover_active: host.takeover_active(),
                migrated_folders: Vec::new(),
                setup: SetupChoices::default(),
            },
            host,
        };
        if let Some(bridge) = &this.bridge {
            if !secondary {
                if let Ok(value) = call(bridge.as_ref(), "prefs", json!({})) {
                    this.transfers.prefs = Arc::new(serde_json::from_value(value).unwrap_or_default());
                }
            }
            this.auth.account = call(bridge.as_ref(), "account", json!({ "cached": true }))
                .ok()
                .as_ref()
                .and_then(Account::from_json);
        }
        // Restore missing folder-name for disabled SharePoint libraries from `library.json`.
        if this.auth.library && this.settings.onboarded && this.sync.folder_enabled == Some(false) {
            let dir = this.host.data_dir().ok();
            let unnamed = dir.as_ref().is_some_and(|dir| !dir.join("folder-name").exists());
            if let (true, Some(library)) = (unnamed, dir.and_then(|dir| bd_ffi::library::load(&dir))) {
                let _ = this.host.set_folder_name(&library.title);
                this.sync.folder_name = this.host.folder_name().map(Into::into);
                this.sync.folder_place = place_of(this.host.as_ref());
            }
        }
        // Someone who already uses the app is not asked to set it up again.
        if !this.settings.onboarded && (this.sync.folder_enabled == Some(true) || profile_recovery) {
            this.settings.onboarded = true;
            this.settings.save();
        }
        match open_error {
            Some(e) => this.status = Status::error(e),
            None => this.load_status(),
        }
        this.load_refusals();
        this.sync.last_refusal_sig = refusal_sig(&this.sync.refusals);
        this.update_menu_labels();
        this.update_menu();
        this.load_account(cx);
        if this.auth.signed_in {
            this.refresh_total_items(cx);
        }
        if crate::is_window_open() && this.auth.signed_in && this.sync.folder_enabled == Some(true) {
            this.refresh_disk_usage(cx);
        }
        polling::spawn_initial_loops(&mut this, cx);
        this
    }

    pub fn file_manager(&self) -> &'static str {
        self.host.file_manager()
    }

    /// True when the centralized poller may replace `self.transfers.prefs` without racing an
    /// in-flight optimistic write from `change_prefs` or an active busy operation.
    pub(crate) fn can_accept_polled_prefs(&self) -> bool {
        !self.busy && self.transfers.prefs_in_flight == 0
    }

    /// Drops per-account UI-only caches (cached folder list, download estimate)
    /// when the main window closes into the system tray / menu bar.
    pub(crate) fn trim_per_account_caches(&mut self) {
        if matches!(
            self.transfers.top_folders,
            FolderList::Loaded(_) | FolderList::Failed(_)
        ) {
            self.transfers.top_folders = FolderList::Idle;
        }
        if matches!(self.storage.download_check, DownloadCheck::Ready(_)) {
            self.storage.download_check = DownloadCheck::Idle;
        }
    }

    pub fn open_data_folder(&self, cx: &mut Context<Self>) {
        if let Ok(dir) = self.host.data_dir() {
            cx.open_with_system(&dir);
        }
    }

    pub fn open_logs_folder(&self, cx: &mut Context<Self>) {
        let dir = bd_log::logs_dir()
            .or_else(|| self.auth.shared_dir.as_ref().map(|d| d.join("logs")))
            .or_else(|| self.host.data_dir().ok().map(|d| d.join("logs")));
        if let Some(dir) = dir {
            let _ = bd_model::private_fs::create_private_dir_all(&dir);
            cx.open_with_system(&dir);
        }
    }

    pub fn set_log_level(&mut self, level: crate::settings::LogLevel, cx: &mut Context<Self>) {
        self.settings.log_level = level;
        self.settings.trace_expires_at =
            (level == crate::settings::LogLevel::Trace).then(|| chrono::Utc::now().timestamp() + 3600);
        self.settings.save();
        if std::env::var_os("BETTERDRIVE_LOG").is_none() {
            let _ = bd_log::reload_filter(level.filter_spec());
        }
        cx.notify();
    }

    pub fn set_diagnostics_redact(&mut self, redact: bool, cx: &mut Context<Self>) {
        self.settings.diagnostics_redact = redact;
        self.settings.save();
        cx.notify();
    }

    pub fn dismiss_crash_banner(&mut self, cx: &mut Context<Self>) {
        if let Some(name) = self.updates.unseen_crash.take() {
            self.settings.last_seen_crash = Some(name.to_string());
            self.settings.save();
            cx.notify();
        }
    }

    pub fn debug_snapshot(&self) -> crate::diagnostics::DebugAccountSnapshot {
        let account_kind = if self.auth.library {
            "sharepoint-library"
        } else if let Some(a) = &self.auth.account {
            if a.personal {
                "personal"
            } else {
                "work"
            }
        } else {
            "unknown"
        }
        .to_owned();
        let (email, display_name) = self
            .auth
            .account
            .as_ref()
            .map(|a| (a.email.to_string(), a.name.to_string()))
            .unwrap_or_default();
        crate::diagnostics::DebugAccountSnapshot {
            data_dir: self.auth.data_path.to_string(),
            account_kind,
            email,
            display_name,
            signed_in: self.auth.signed_in,
            folder_enabled: self.sync.folder_enabled,
            paused: self.transfers.prefs.paused,
            exclusions: self.transfers.prefs.exclude.len(),
            download_limit_kbps: self.transfers.prefs.download_limit_kbps,
            upload_limit_kbps: self.transfers.prefs.upload_limit_kbps,
            refusals: self.sync.refusals.len(),
            last_sync: self.sync.last_sync.as_ref().map(|s| s.to_string()),
            last_error: self.status.failed.then(|| self.status.text.to_string()),
        }
    }

    pub fn export_debug_bundle(
        &mut self,
        accounts: Vec<crate::diagnostics::DebugAccountSnapshot>,
        cx: &mut Context<Self>,
    ) {
        let Some(shared_dir) = self
            .auth
            .shared_dir
            .clone()
            .or_else(|| self.host.data_dir().ok().map(|d| bd_ffi::profiles::shared_dir(&d)))
        else {
            return;
        };
        let logs_dir = bd_log::logs_dir().unwrap_or_else(|| shared_dir.join("logs"));
        let req = crate::diagnostics::DebugBundleRequest {
            shared_dir,
            logs_dir,
            version: self.updates.version.to_string(),
            redact_pii: self.settings.diagnostics_redact,
            accounts,
            output_dir: None,
        };
        self.tell(Status::info(t!("about.exporting_bundle")), cx);
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = cx
                .background_spawn(async move { crate::diagnostics::export_debug_bundle(req) })
                .await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(zip_path) => {
                    let file_name = zip_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("betterdrive-debug.zip");
                    if let Some(parent) = zip_path.parent() {
                        cx.open_with_system(parent);
                    }
                    this.tell(Status::info(t!("about.bundle_exported", file = file_name)), cx);
                }
                Err(err) => {
                    this.tell(Status::error(t!("about.bundle_failed", error = err)), cx);
                }
            });
        })
        .detach();
    }

    pub fn copy_data_path(&mut self, cx: &mut Context<Self>) {
        if !self.auth.data_path.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.auth.data_path.to_string()));
            self.tell(Status::info(t!("item.path_copied")), cx);
        }
    }

    /// Copies a sanitized diagnostic summary (no tokens, emails, or filenames) for IT support tickets.
    pub fn copy_diagnostics(&mut self, cx: &mut Context<Self>) {
        let account_kind = if self.auth.library {
            "sharepoint-library"
        } else if let Some(a) = &self.auth.account {
            if a.personal {
                "personal"
            } else {
                "work"
            }
        } else {
            "unknown"
        };
        let folder_state = match self.sync.folder_enabled {
            Some(true) => "enabled",
            Some(false) => "disabled",
            None => "unknown",
        };
        let last_error = if self.status.failed {
            self.status.text.as_ref()
        } else {
            "none"
        };
        let summary = format!(
            "BetterDrive {}\nOS: {} ({})\nFile manager: {}\nAccount type: {}\nSigned in: {}\nFolder: {}\nPaused: {}\nExclusions: {}\nLimits (KB/s): down={}, up={}\nRefusals: {}\nLast sync: {}\nLast error: {}",
            self.updates.version,
            std::env::consts::OS,
            std::env::consts::ARCH,
            self.file_manager(),
            account_kind,
            self.auth.signed_in,
            folder_state,
            self.transfers.prefs.paused,
            self.transfers.prefs.exclude.len(),
            self.transfers.prefs.download_limit_kbps,
            self.transfers.prefs.upload_limit_kbps,
            self.sync.refusals.len(),
            self.sync.last_sync.as_deref().unwrap_or("none"),
            last_error,
        );
        cx.write_to_clipboard(ClipboardItem::new_string(summary));
        self.tell(Status::info(t!("about.diagnostics_copied")), cx);
    }

    fn notification_settings(&self) -> Settings {
        if !self.auth.secondary {
            return self.settings.clone();
        }
        self.auth
            .shared_dir
            .as_deref()
            .map(Settings::load)
            .unwrap_or_else(|| self.settings.clone())
    }

    fn update_menu(&self) {
        let (summary, alert) = self.tray_status();
        self.host.set_menu(&summary, alert, self.transfers.prefs.paused);
    }

    fn update_menu_labels(&self) {
        self.host.set_menu_labels(&MenuLabels {
            show: t!("menu.show").into_owned(),
            folder: t!("menu.folder").into_owned(),
            pause: t!("menu.pause").into_owned(),
            resume: t!("menu.resume").into_owned(),
            refresh: t!("menu.refresh").into_owned(),
            updates: t!("menu.updates").into_owned(),
            quit: t!("menu.quit").into_owned(),
        });
    }

    pub(super) fn run<T: Send + 'static>(
        &mut self,
        label: String,
        cx: &mut Context<Self>,
        work: impl FnOnce(Option<Arc<dyn EngineClient>>, Arc<dyn Host>) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&mut Self, T) -> String + 'static,
    ) {
        self.run_status(label, cx, work, move |this, value| Status::info(done(this, value)));
    }

    /// Runs work off the main thread, then applies its result with an explicit status level.
    pub(super) fn run_status<T: Send + 'static>(
        &mut self,
        label: String,
        cx: &mut Context<Self>,
        work: impl FnOnce(Option<Arc<dyn EngineClient>>, Arc<dyn Host>) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&mut Self, T) -> Status + 'static,
    ) {
        if self.busy {
            tracing::debug!(target: "bd_app::action", op = "run_status", action = %label, outcome = "dropped_busy", "dropped UI action because state is busy");
            return;
        }
        let started = std::time::Instant::now();
        let action_label = label.clone();
        self.busy = true;
        self.status = Status::info(label);
        self.update_menu();
        cx.notify();
        let bridge = self.bridge.clone();
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = cx.background_spawn(async move { work(bridge, host) }).await;
            let duration_ms = started.elapsed().as_millis() as u64;
            let _ = this.update(cx, |this, cx| {
                let prev_notice = this.sync.notice.as_ref().map(|n| n.text.clone());
                this.busy = false;
                this.status = match result {
                    Ok(value) => {
                        tracing::debug!(
                            target: "bd_app::action",
                            op = "run_status",
                            action = %action_label,
                            duration_ms,
                            outcome = "ok",
                            "UI background action completed"
                        );
                        done(this, value)
                    }
                    Err(e) => {
                        tracing::warn!(
                            target: "bd_app::action",
                            op = "run_status",
                            action = %action_label,
                            duration_ms,
                            outcome = "error",
                            err_msg = %e,
                            "UI background action failed"
                        );
                        Status::error(e)
                    }
                };
                if let Some(notice) = this.sync.notice.clone() {
                    if prev_notice.as_deref() != Some(notice.text.as_ref()) {
                        this.tell(notice, cx);
                    }
                }
                this.update_menu();
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn bridge(&self) -> Option<Arc<dyn EngineClient>> {
        self.bridge.clone()
    }

    /// Shows the outcome of something asked from outside the window.
    pub(crate) fn report(&mut self, outcome: Result<String, String>, cx: &mut Context<Self>) {
        self.status = match outcome {
            Ok(text) => Status::info(text),
            Err(e) => Status::error(e),
        };
        cx.notify();
    }

    pub fn show_notice(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.tell(Status::info(text), cx);
    }

    pub(crate) fn tell(&mut self, notice: Status, cx: &mut Context<Self>) {
        let text = notice.text.clone();
        self.sync.notice = Some(notice);
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            let _ = this.update(cx, |this, cx| {
                // A later notice stays its own five seconds.
                if this.sync.notice.as_ref().is_some_and(|shown| shown.text == text) {
                    this.sync.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn set_notifications(&mut self, change: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
        change(&mut self.settings);
        self.settings.save();
        cx.notify();
    }

    pub fn open_url(&self, url: &str, cx: &mut Context<Self>) {
        if is_safe_https_url(url) {
            cx.open_url(url);
        }
    }

    pub fn set_launch_at_login(&mut self, wanted: bool, cx: &mut Context<Self>) {
        match self.host.set_launch_at_login(wanted) {
            Ok(state) => self.updates.launch_at_login = state,
            Err(e) => self.status = Status::error(e),
        }
        cx.notify();
    }

    pub fn set_appearance(&mut self, appearance: Appearance, cx: &mut Context<Self>) {
        self.settings.appearance = appearance;
        self.settings.save();
        cx.notify();
    }

    pub fn set_ui_zoom(&mut self, ui_zoom: crate::settings::UiZoom, cx: &mut Context<Self>) {
        self.settings.ui_zoom = ui_zoom;
        self.settings.save();
        cx.notify();
    }

    pub fn set_language(&mut self, language: Language, cx: &mut Context<Self>) {
        self.settings.language = language;
        self.settings.save();
        i18n::apply(language);
        if !self.busy {
            self.status = self.idle_status();
        }
        crate::refresh_app_menus(cx);
        self.host.on_language_changed();
        self.update_menu_labels();
        self.update_menu();
        cx.refresh_windows();
        cx.notify();
    }
}

pub(super) fn is_safe_https_url(url: &str) -> bool {
    bd_ffi::is_valid_https_url(url)
}
