//! App state and its actions. The engine is called off the main thread: its
//! calls can wait on the network.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bd_ffi::Bridge;
use gpui_kit::{AppContext as _, AsyncApp, ClipboardItem, Context, SharedString, WeakEntity};
use rust_i18n::t;
use serde_json::{json, Value};

use bd_ffi::prefs::Prefs;

use crate::host::{Host, MenuLabels, MigrationReport, OneDriveDiscovery, OneDriveFound, TaskProgress, TaskProgressSnapshot};
use crate::i18n::{self, Language};
use crate::settings::{Appearance, Settings};

/// A write the engine refused. Kept as codes so it follows the language.
#[derive(Clone)]
pub struct Refusal {
    pub key: SharedString,
    pub time: SharedString,
    action: String,
    what: String,
    code: String,
    reason: String,
}

impl Refusal {
    pub fn what(&self) -> &str {
        &self.what
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    /// The line shown to the person, in the current language.
    pub fn text(&self) -> SharedString {
        let action = translated("action", &self.action).unwrap_or_else(|| self.action.clone());
        let base = translated("reason", &self.code).unwrap_or_else(|| self.reason.clone());
        let reason = if matches!(self.code.as_str(), "rejected" | "internal") {
            match clean_reason_detail(&self.reason) {
                Some(detail) if !detail.eq_ignore_ascii_case(&base) => format!("{base} ({detail})"),
                _ => base,
            }
        } else {
            base
        };
        t!("refusals.line", action = action, what = self.what, reason = reason)
            .into_owned()
            .into()
    }
}

/// Turns a raw backend/Graph error string (which may wrap JSON or an IIS HTML
/// error page) into a concise single-line detail suitable for the UI.
fn clean_reason_detail(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (prefix, body) = if let Some(rest) = trimmed.strip_prefix("Graph response ") {
        match rest.split_once(':') {
            Some((status, tail)) if status.trim().chars().all(|c| c.is_ascii_digit()) => {
                (Some(format!("HTTP {}", status.trim())), tail.trim())
            }
            _ => (None, rest.trim()),
        }
    } else {
        (None, trimmed)
    };
    let extracted = if let Ok(v) = serde_json::from_str::<Value>(body) {
        v.get("error")
            .and_then(|e| e.get("message").or_else(|| e.get("code")))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| body.to_owned())
    } else if let Some(title) = extract_html_title(body) {
        title
    } else {
        body.to_owned()
    };
    let collapsed = extracted.split_whitespace().collect::<Vec<_>>().join(" ");
    let combined = match (prefix, collapsed.is_empty()) {
        (Some(p), false) => format!("{p}: {collapsed}"),
        (Some(p), true) => p,
        (None, false) => collapsed,
        (None, true) => return None,
    };
    let mut chars = combined.chars();
    let short: String = chars.by_ref().take(160).collect();
    if chars.next().is_some() {
        Some(format!("{short}…"))
    } else {
        Some(short)
    }
}

fn extract_html_title(body: &str) -> Option<String> {
    let lower = body.to_ascii_lowercase();
    let start = lower.find("<title>")? + "<title>".len();
    let end = lower[start..].find("</title>")? + start;
    let title = body[start..end].split_whitespace().collect::<Vec<_>>().join(" ");
    (!title.is_empty()).then_some(title)
}

/// Translation of `group.code`, or `None` when the code is not a known key.
fn translated(group: &str, code: &str) -> Option<String> {
    if code.is_empty() {
        return None;
    }
    let key = format!("{group}.{code}");
    let text = t!(key.as_str()).into_owned();
    (text != key).then_some(text)
}

/// The status line: what the app is doing, or the last error.
#[derive(Clone)]
pub struct Status {
    pub text: SharedString,
    pub failed: bool,
}

impl Status {
    pub(crate) fn info(text: impl Into<String>) -> Self {
        Self {
            text: text.into().into(),
            failed: false,
        }
    }
    fn error(message: impl std::fmt::Display) -> Self {
        Self {
            text: t!("error.prefix", message = message.to_string()).into_owned().into(),
            failed: true,
        }
    }
}

/// Who the drive belongs to and how full it is.
#[derive(Clone, Default)]
pub struct Account {
    pub name: SharedString,
    pub email: SharedString,
    pub personal: bool,
    pub drive_id: Option<String>,
    pub web_url: Option<String>,
    pub tenant_id: Option<String>,
    pub quota_total: u64,
    pub quota_used: u64,
}

impl Account {
    fn from_json(value: &Value) -> Option<Self> {
        let text = |name: &str| SharedString::from(value[name].as_str().unwrap_or_default().to_string());
        let opt_text = |name: &str| {
            value[name]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        value.is_object().then(|| Self {
            name: text("name"),
            email: text("email"),
            personal: value["driveType"].as_str() == Some("personal"),
            drive_id: opt_text("driveId"),
            web_url: opt_text("webUrl"),
            tenant_id: opt_text("tenantId"),
            quota_total: value["quotaTotal"].as_u64().unwrap_or(0),
            quota_used: value["quotaUsed"].as_u64().unwrap_or(0),
        })
    }

    /// Share of the storage in use, from 0 to 1.
    pub fn used_fraction(&self) -> f32 {
        if self.quota_total == 0 {
            return 0.0;
        }
        (self.quota_used as f64 / self.quota_total as f64).clamp(0.0, 1.0) as f32
    }
}

/// A folder at the top of OneDrive, shown on this computer or left out.
#[derive(Clone)]
pub struct TopFolder {
    pub id: SharedString,
    pub name: SharedString,
    pub shown: bool,
}

/// Loading state of the top-level OneDrive folder list.
#[derive(Clone, Default)]
pub enum FolderList {
    #[default]
    Idle,
    Loading,
    Loaded(Vec<TopFolder>),
    Failed(SharedString),
}

/// Pre-flight size & disk-space check before downloading all files locally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadEstimate {
    /// Total size of synced files in this drive (bytes). `0` if empty or unknown.
    pub total_bytes: u64,
    /// Number of files counted in the local database (`0` when using quota fallback).
    pub file_count: u64,
    /// Available free space on the target disk volume (bytes), if readable.
    pub disk_free: Option<u64>,
}

impl DownloadEstimate {
    /// Warn about tight margin when fewer than 5 GiB would remain free after download.
    const LOW_MARGIN_BYTES: u64 = 5 * 1024 * 1024 * 1024;

    /// Whether the total download fits in available disk space (`None` if disk space is unknown).
    pub fn fits(&self) -> Option<bool> {
        if self.total_bytes == 0 {
            return Some(true);
        }
        self.disk_free.map(|free| free >= self.total_bytes)
    }

    /// Bytes remaining free on disk if the entire drive is downloaded.
    pub fn remaining_after(&self) -> Option<u64> {
        self.disk_free?.checked_sub(self.total_bytes)
    }

    /// Additional bytes needed when the total exceeds available disk space.
    pub fn shortage(&self) -> Option<u64> {
        let free = self.disk_free?;
        self.total_bytes.checked_sub(free).filter(|&missing| missing > 0)
    }

    /// True when the download fits on disk but leaves very little breathing room.
    pub fn low_margin(&self) -> bool {
        self.total_bytes > 0
            && self
                .remaining_after()
                .is_some_and(|rem| rem < Self::LOW_MARGIN_BYTES)
    }
}

/// State of the pre-download disk-space check.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum DownloadCheck {
    #[default]
    Idle,
    Loading,
    Ready(DownloadEstimate),
}

/// Actual local disk space used by BetterDrive's synced/downloaded files on this computer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DiskUsage {
    #[default]
    Idle,
    Loading,
    Ready { files: u64, bytes: u64 },
    Unavailable,
}

/// Unified live progress view-model for the Hero card, Sidebar account cards, and task rows.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncOverview {
    /// Primary label (e.g. "Synchronizing 2 files · Budget 2027.xlsx +1").
    pub title: SharedString,
    /// Compact label for the sidebar account card (e.g. "2 files · 26%").
    pub sidebar_label: SharedString,
    /// Optional right-aligned monospace readout (e.g. "4.5 MB / 17.4 MB · 26%").
    pub detail: Option<SharedString>,
    /// `Some(0..=100)` for a determinate progress bar; `None` for an animated indeterminate bar.
    pub percent: Option<f32>,
    /// Show a link to the Activity page (when file transfers are running).
    pub show_activity_link: bool,
    /// Show a Cancel button (when "Download all" is running).
    pub cancellable: bool,
}

/// What the first-run setup will do, as ticked by the person.
#[derive(Clone, Copy)]
pub struct SetupChoices {
    pub folder: bool,
    pub launch_at_login: bool,
    pub stop_onedrive: bool,
    pub take_over_in_place: bool,
    pub migrate_folders: bool,
    pub import_settings: bool,
    pub copy_unsynced_files: bool,
    /// Index into `OneDriveFound.drives` explicitly confirmed by the user when
    /// multiple profiles are detected.
    pub selected_drive: Option<usize>,
}

impl Default for SetupChoices {
    fn default() -> Self {
        Self {
            folder: true,
            launch_at_login: true,
            stop_onedrive: true,
            take_over_in_place: true,
            migrate_folders: true,
            import_settings: true,
            copy_unsynced_files: true,
            selected_drive: None,
        }
    }
}

/// Localized display label for a Windows profile folder identifier.
pub fn profile_folder_label(id: &str) -> String {
    match id.to_ascii_lowercase().as_str() {
        "desktop" => t!("profile_folder.desktop").into_owned(),
        "documents" => t!("profile_folder.documents").into_owned(),
        "pictures" => t!("profile_folder.pictures").into_owned(),
        "music" => t!("profile_folder.music").into_owned(),
        "videos" => t!("profile_folder.videos").into_owned(),
        "downloads" => t!("profile_folder.downloads").into_owned(),
        _ => id.to_owned(),
    }
}

/// Formats a list of Windows profile folder identifiers in the current language.
pub fn format_profile_folders(ids: &[String]) -> String {
    ids.iter().map(|id| profile_folder_label(id)).collect::<Vec<_>>().join(", ")
}

/// Whether `finish_setup` should stop OneDrive given the user's choice and any
/// requested profile-folder migration result.
///
/// Stopping OneDrive is skipped when migration was requested and either failed,
/// skipped any folder, failed to copy any file, or migrated zero folders so the
/// user's unmigrated profile folders do not silently stop syncing.
fn should_stop_onedrive(stop_onedrive: bool, migration: Option<&Result<MigrationReport, String>>) -> bool {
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
fn migration_report_error(report: &crate::host::MigrationReport) -> Option<String> {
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
struct MigrationOutcome {
    status: Option<String>,
    error: Option<String>,
}

/// Converts a profile-folder migration result and any OneDrive stop error into
/// a localized status line (when folders moved) and an optional combined error notice.
fn format_migration_outcome(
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

/// A size for people, in the units of the current language: 1.5 GB, 320 MB.
pub fn human_size(bytes: u64) -> String {
    let units = [t!("unit.b"), t!("unit.kb"), t!("unit.mb"), t!("unit.gb"), t!("unit.tb")];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < units.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let number = if unit == 0 || value >= 100.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    };
    let trimmed = number.trim_end_matches(".0");
    let decimal = t!("number.decimal");
    let formatted = if decimal.as_ref() == "." {
        trimmed.to_owned()
    } else {
        trimmed.replace('.', decimal.as_ref())
    };
    format!("{formatted} {}", units[unit])
}

/// Tracks single-flight OneDrive status refreshes and invalidates stale background
/// probes when an explicit mutation (stop/restore/migrate/setup) supersedes them.
#[derive(Default)]
struct OneDriveRefreshGate {
    in_flight: bool,
    generation: u64,
}

impl OneDriveRefreshGate {
    /// Begins a refresh if none is currently in flight, returning its generation token.
    fn try_begin(&mut self) -> Option<u64> {
        if self.in_flight {
            return None;
        }
        self.in_flight = true;
        self.generation = self.generation.wrapping_add(1);
        Some(self.generation)
    }

    /// Completes a refresh, returning `true` only if no newer mutation invalidated it.
    fn finish(&mut self, token: u64) -> bool {
        if self.generation == token {
            self.in_flight = false;
            true
        } else {
            false
        }
    }

    /// Advances the generation after an explicit state mutation so any older
    /// in-flight probe cannot overwrite newer state, and clears `in_flight`.
    fn supersede(&mut self) {
        self.in_flight = false;
        self.generation = self.generation.wrapping_add(1);
    }
}

/// Decides which OneDrive discovery probe to run at startup:
/// - secondary accounts skip discovery entirely (`None`),
/// - first-run primary onboarding runs the full drive audit (`WithDriveAudit`),
/// - onboarded accounts and SharePoint libraries run the lightweight probe (`StatusOnly`).
fn startup_discovery_scope(secondary: bool, library: bool, onboarded: bool) -> Option<OneDriveDiscovery> {
    if secondary {
        None
    } else if !library && !onboarded {
        Some(OneDriveDiscovery::WithDriveAudit)
    } else {
        Some(OneDriveDiscovery::StatusOnly)
    }
}

/// Shared process-global snapshots owned by [`crate::accounts::Accounts`] and
/// distributed to every [`AppState`] via O(1) `Arc::clone`.
#[derive(Clone)]
pub(crate) struct SharedGlobalSnapshot {
    pub activity: Arc<bd_activity::Snapshot>,
    pub logs: Arc<Vec<bd_activity::LogEntry>>,
    pub log_seq: u64,
    pub prefs: Arc<Prefs>,
}

pub struct AppState {
    pub(crate) host: Arc<dyn Host>,
    bridge: Option<Arc<Bridge>>,
    pub settings: Settings,
    pub status: Status,
    pub busy: bool,
    pub signed_in: bool,
    /// Incremented after a successful sign-in so sibling spaces sharing `token.json` can recover.
    pub(crate) sign_in_seq: u64,
    /// Code to type on the Microsoft page during sign-in.
    pub login_code: Option<SharedString>,
    /// Verification URL for the active device-code sign-in.
    pub login_uri: Option<SharedString>,
    /// Generation counter used to cancel or ignore obsolete sign-in attempts.
    login_gen: u64,
    /// Time of the last automatic read of OneDrive.
    pub last_sync: Option<SharedString>,
    pub refusals: Vec<Refusal>,
    /// Signature of the newest refusal seen so notifications keep firing past 50 entries.
    last_refusal_sig: Option<(String, String, String, String)>,
    /// What a file's menu just did ("Link copied"), shown for a few seconds.
    pub notice: Option<Status>,
    /// Can the local copy of one file be removed from its menu?
    pub frees_files: bool,
    /// What is in progress and what happened lately (shared across accounts via `Arc`).
    pub activity: Arc<bd_activity::Snapshot>,
    /// Human-readable live log stream (newest first, shared across accounts via `Arc`).
    pub logs: Arc<Vec<bd_activity::LogEntry>>,
    pub(crate) log_seq: u64,
    pub folder_enabled: Option<bool>,
    /// The folder's name in the file manager; `None` where it cannot be chosen.
    pub folder_name: Option<SharedString>,
    /// The folder that holds it, where it can be chosen.
    pub folder_place: Option<SharedString>,
    /// The place was changed during this setup: the name is checked there.
    place_changed: bool,
    pub launch_at_login: bool,
    pub updates_available: bool,
    pub version: SharedString,
    pub data_path: SharedString,
    /// A further account: the app-wide choices are made with the first one.
    pub secondary: bool,
    /// A SharePoint library rather than a OneDrive.
    pub library: bool,
    /// The account was just unlinked from this computer.
    pub unlinked: bool,
    pub account: Option<Account>,
    /// Pause, exclusions, limits, folders left out: shared with the engine and across accounts.
    pub prefs: Arc<Prefs>,
    /// Generation counter and in-flight count to avoid racing poller overwrites.
    prefs_generation: u64,
    prefs_in_flight: usize,
    /// Loaded when the person opens the choice of folders.
    pub top_folders: FolderList,
    /// Pre-flight size & available disk space check for "Download all".
    pub download_check: DownloadCheck,
    download_check_gen: u64,
    /// True while a "Download all" task is running (enables Cancel button).
    pub downloading_all: bool,
    /// True after the user clicked Cancel on an active "Download all" task.
    pub cancelling_download_all: bool,
    download_all_cancel: Option<Arc<AtomicBool>>,
    /// True while a "Free up disk space" task is running.
    pub freeing_space: bool,
    /// Live sampled progress for the active bulk task (`download_all` or `free_space`).
    pub op_progress: TaskProgressSnapshot,
    /// Items received during the current file-list read (`watch_read`).
    pub reading_items: u64,
    /// Expected total items for the current file-list read (from SharePoint `ItemCount`
    /// or prior count during a full resync); 0 when unknown.
    pub reading_total: u64,
    /// Actual local disk space used by downloaded files on this computer.
    pub disk_usage: DiskUsage,
    disk_usage_gen: u64,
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
    pub on_demand_actions: bool,
    /// A newer version found on the releases page.
    pub new_version: Option<SharedString>,
    /// A manual update check is currently querying GitHub.
    checking_updates: bool,
    /// An update is being downloaded or installed.
    updating: bool,
    /// The person asked for the update now: it does not wait for a quiet moment.
    update_asked: bool,
    /// What the update check is doing or found, shown next to the version.
    pub update_note: Option<Status>,
    pub manual_updates: bool,
    /// When the person was last told that syncing is paused.
    paused_notice: Option<std::time::Instant>,
    /// Shared app data directory (used by secondary accounts to read notification toggles).
    shared_dir: Option<std::path::PathBuf>,
    /// Optional OAuth `login_hint` pre-filled from a detected OneDrive account email.
    pub login_hint: Option<String>,
}

/// Calls the engine and returns the value of `ok`, or `(code, message)` on failure.
pub(crate) fn call_detailed(bridge: &Bridge, op: &str, mut params: Value) -> Result<Value, (String, String)> {
    params["op"] = json!(op);
    let reply: Value = serde_json::from_str(&bridge.call(&params.to_string()))
        .map_err(|e| ("internal".to_owned(), e.to_string()))?;
    match reply.get("error").and_then(Value::as_str) {
        Some(message) => {
            let code = reply
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("internal")
                .to_owned();
            Err((code, message.to_string()))
        }
        None => Ok(reply.get("ok").cloned().unwrap_or(Value::Null)),
    }
}

/// Calls the engine and returns the value of `ok`.
pub(crate) fn call(bridge: &Bridge, op: &str, params: Value) -> Result<Value, String> {
    call_detailed(bridge, op, params).map_err(|(_, message)| message)
}

fn engine(bridge: Option<Arc<Bridge>>) -> Result<Arc<Bridge>, String> {
    bridge.ok_or_else(|| t!("error.engine_unavailable").into_owned())
}

/// The folder that holds the account's folder, as text.
fn place_of(host: &dyn Host) -> Option<SharedString> {
    host.folder_name()?;
    let folder = host.folder_path()?;
    Some(folder.parent()?.display().to_string().into())
}

fn now() -> SharedString {
    chrono::Local::now().format("%H:%M:%S").to_string().into()
}

/// After a sign-in: if another account of this computer is the same one,
/// signs out again and says so.
fn refuse_duplicate(bridge: &Bridge) -> Result<(), String> {
    let own = bridge.data_dir().to_owned();
    // A SharePoint library intentionally shares its Microsoft account with its owning OneDrive profile.
    if bd_ffi::library::load(&own).is_some() {
        return Ok(());
    }
    let Ok(account) = call(bridge, "account", json!({})) else {
        return Ok(());
    };
    let email = account["email"].as_str().unwrap_or_default().to_lowercase();
    let known = |dir: &std::path::PathBuf| {
        std::fs::read(dir.join("account.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|other| other["email"].as_str().unwrap_or_default().to_lowercase() == email)
            && dir.join("token.json").exists()
            && bd_ffi::library::load(dir).is_none()
    };
    let twice = !email.is_empty()
        && bd_ffi::profiles::all(&bd_ffi::profiles::shared_dir(&own))
            .iter()
            .any(|dir| *dir != own && known(dir));
    if twice {
        let _ = call(bridge, "sign_out", json!({}));
        return Err(t!("error.account_twice", account = email).into_owned());
    }
    Ok(())
}

/// What the activity page shows in the demo window.
fn demo_activity() -> bd_activity::Snapshot {
    use bd_activity::{Kind, Outcome, Past, Running, Snapshot, Wait};
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let past = |ago: u64, kind, what: &str, outcome, amount, reason: &str| Past {
        time: now - ago,
        account: String::new(),
        kind,
        what: what.into(),
        outcome,
        amount,
        reason: reason.into(),
    };
    Snapshot {
        running: vec![
            Running {
                id: 1,
                account: String::new(),
                kind: Kind::Upload,
                what: "Projects/Budget 2027.xlsx".into(),
                done: 3_400_000,
                total: 12_600_000,
                seconds: 4,
            },
            Running {
                id: 2,
                account: String::new(),
                kind: Kind::Download,
                what: "Photos/Lisbon/IMG_2041.jpg".into(),
                done: 1_100_000,
                total: 4_800_000,
                seconds: 1,
            },
        ],
        waiting: Some((Wait::Throttled, 28)),
        recent: vec![
            past(40, Kind::Upload, "Projects/Notes.md", Outcome::Done, 18_400, ""),
            past(95, Kind::Remote, "Shared/Planning.docx", Outcome::Done, 0, ""),
            past(130, Kind::Throttled, "", Outcome::Done, 30, ""),
            past(
                300,
                Kind::Upload,
                "Projects/report?.txt",
                Outcome::Refused,
                0,
                &t!("reason.bad_name"),
            ),
            past(
                900,
                Kind::Move,
                "Projects/Archive/Budget 2026.xlsx",
                Outcome::Done,
                0,
                "",
            ),
            past(
                4000,
                Kind::Download,
                "Photos/Lisbon/IMG_2040.jpg",
                Outcome::Done,
                5_200_000,
                "",
            ),
            past(4100, Kind::RemoteDeleted, "Shared/Old draft.docx", Outcome::Done, 0, ""),
            past(90_000, Kind::Read, "", Outcome::Done, 66_923, ""),
        ],
    }
}

/// 12345 → "12,345" in English, "12 345" in French.
pub fn group_thousands(n: u64) -> String {
    let separator = t!("number.thousands");
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push_str(&separator);
        }
        out.push(c);
    }
    out
}

/// Reads OneDrive again and returns (items, deletions).
fn read_remote(bridge: &Bridge, host: &dyn Host) -> Result<(u64, u64), String> {
    let reply = call(bridge, "refresh", json!({}))?;
    host.signal();
    Ok((
        reply["upserted"].as_u64().unwrap_or(0),
        reply["deleted"].as_u64().unwrap_or(0),
    ))
}

/// Compares two activity snapshots while ignoring per-second elapsed counters
/// that the UI does not display, avoiding needless redraws every second.
pub(crate) fn activity_changed(a: &bd_activity::Snapshot, b: &bd_activity::Snapshot) -> bool {
    if a.waiting != b.waiting || a.recent != b.recent || a.running.len() != b.running.len() {
        return true;
    }
    a.running.iter().zip(&b.running).any(|(x, y)| {
        x.id != y.id
            || x.account != y.account
            || x.kind != y.kind
            || x.what != y.what
            || x.done != y.done
            || x.total != y.total
    })
}

/// Returns true if a running activity task belongs to the account identified by `data_path`
/// (including untagged tasks whose `account` is empty).
pub(crate) fn task_belongs_to_account(task: &bd_activity::Running, data_path: &str) -> bool {
    task.account.is_empty() || task.account == data_path
}

fn parse_refusals(list: &[Value]) -> Vec<Refusal> {
    let count = list.len();
    let field = |entry: &Value, name: &str| entry[name].as_str().unwrap_or_default().to_string();
    list.iter()
        .enumerate()
        .map(|(index, entry)| {
            let time = chrono::DateTime::from_timestamp(entry["when"].as_f64().unwrap_or(0.0) as i64, 0)
                .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
                .unwrap_or_default();
            Refusal {
                key: format!("{}-{}", count - index, time).into(),
                time: time.into(),
                action: field(entry, "action"),
                what: field(entry, "what"),
                code: field(entry, "code"),
                reason: field(entry, "reason"),
            }
        })
        .collect()
}

fn refusal_sig(refusals: &[Refusal]) -> Option<(String, String, String, String)> {
    refusals
        .first()
        .map(|r| (r.time.to_string(), r.action.clone(), r.what.clone(), r.code.clone()))
}

fn read_summary((items, deleted): (u64, u64)) -> String {
    if deleted == 0 {
        t!("status.read_only_items", items = group_thousands(items)).into_owned()
    } else {
        t!(
            "status.read",
            items = group_thousands(items),
            deleted = group_thousands(deleted)
        )
        .into_owned()
    }
}

impl AppState {
    pub(crate) fn new(host: Arc<dyn Host>, shared: SharedGlobalSnapshot, cx: &mut Context<Self>) -> Self {
        let data_dir = host.data_dir();
        let secondary = !host.is_primary();
        let settings = data_dir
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
        }
        let shared_dir = data_dir.as_deref().ok().map(bd_ffi::profiles::shared_dir);
        let (bridge, data_path, open_error) = match data_dir {
            Ok(dir) => match Bridge::open_with_policy(&dir, host.policy()) {
                Ok(bridge) => (Some(Arc::new(bridge)), dir.display().to_string(), None),
                Err(e) => (None, dir.display().to_string(), Some(e)),
            },
            Err(e) => (None, String::new(), Some(e)),
        };
        let mut this = Self {
            bridge,
            settings,
            status: Status::info(t!("status.ready")),
            busy: false,
            signed_in: false,
            sign_in_seq: 0,
            login_code: None,
            login_uri: None,
            login_gen: 0,
            last_sync: None,
            refusals: Vec::new(),
            last_refusal_sig: None,
            notice: None,
            frees_files: host.frees_files(),
            activity: shared.activity,
            logs: shared.logs,
            log_seq: shared.log_seq,
            folder_enabled: host.folder_enabled(),
            folder_name: host.folder_name().map(Into::into),
            folder_place: place_of(host.as_ref()),
            place_changed: false,
            launch_at_login: host.launch_at_login(),
            updates_available: host.updates_available(),
            version: host.version().into(),
            data_path: data_path.into(),
            secondary,
            library: host
                .data_dir()
                .ok()
                .is_some_and(|dir| bd_ffi::library::load(&dir).is_some()),
            unlinked: false,
            account: None,
            prefs: shared.prefs,
            prefs_generation: 0,
            prefs_in_flight: 0,
            top_folders: FolderList::Idle,
            download_check: DownloadCheck::Idle,
            download_check_gen: 0,
            downloading_all: false,
            cancelling_download_all: false,
            download_all_cancel: None,
            freeing_space: false,
            op_progress: TaskProgressSnapshot::default(),
            reading_items: 0,
            reading_total: 0,
            disk_usage: DiskUsage::Idle,
            disk_usage_gen: 0,
            onedrive: None,
            onedrive_refresh: OneDriveRefreshGate::default(),
            onedrive_stopped: host.onedrive_stopped(),
            supports_profile_migration: host.supports_profile_migration(),
            supports_in_place_takeover: host.supports_in_place_takeover(),
            takeover_active: host.takeover_active(),
            migrated_folders: Vec::new(),
            setup: SetupChoices::default(),
            on_demand_actions: host.on_demand_actions(),
            new_version: None,
            checking_updates: false,
            updating: false,
            update_asked: false,
            update_note: None,
            manual_updates: host.manual_updates(),
            paused_notice: None,
            shared_dir,
            login_hint: None,
            host,
        };
        if let Some(bridge) = &this.bridge {
            if !secondary {
                if let Ok(value) = call(bridge, "prefs", json!({})) {
                    this.prefs = Arc::new(serde_json::from_value(value).unwrap_or_default());
                }
            }
            this.account = call(bridge, "account", json!({ "cached": true }))
                .ok()
                .as_ref()
                .and_then(Account::from_json);
        }
        // A library added by version 0.1.2 next to the OneDrive of the same
        // account was taken for a folder already shown: it never got its
        // name nor its setup. It is set up now.
        if this.library && this.settings.onboarded && this.folder_enabled == Some(false) {
            let dir = this.host.data_dir().ok();
            let unnamed = dir.as_ref().is_some_and(|dir| !dir.join("folder-name").exists());
            if let (true, Some(library)) = (unnamed, dir.and_then(|dir| bd_ffi::library::load(&dir))) {
                let _ = this.host.set_folder_name(&library.title);
                this.folder_name = this.host.folder_name().map(Into::into);
                this.folder_place = place_of(this.host.as_ref());
                this.settings.onboarded = false;
                this.settings.save();
            }
        }
        // Someone who already uses the app is not asked to set it up again.
        if !this.settings.onboarded && this.folder_enabled == Some(true) {
            this.settings.onboarded = true;
            this.settings.save();
        }
        match open_error {
            Some(e) => this.status = Status::error(e),
            None => this.load_status(),
        }
        this.load_refusals();
        this.last_refusal_sig = refusal_sig(&this.refusals);
        this.update_menu_labels();
        this.update_menu();
        this.load_account(cx);
        if this.signed_in && this.folder_enabled == Some(true) {
            this.refresh_disk_usage(cx);
        }
        // Detect the official OneDrive app and migrated profile folders off the UI thread.
        // Only run the full per-drive folder audit during first-run onboarding (including
        // secondary accounts so secondary onboarding can offer takeover of remaining roots);
        // onboarded accounts and SharePoint libraries use the lightweight status probe.
        let discovery_scope = startup_discovery_scope(secondary, this.library, this.settings.onboarded)
            .or_else(|| (!this.library && !this.settings.onboarded).then_some(OneDriveDiscovery::WithDriveAudit));
        if let Some(scope) = discovery_scope {
            if let Some(token) = this.onedrive_refresh.try_begin() {
                let host = this.host.clone();
                cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                    let (found, stopped, migrated) = cx
                        .background_spawn(async move {
                            let found = match scope {
                                OneDriveDiscovery::WithDriveAudit => host.find_onedrive(),
                                OneDriveDiscovery::StatusOnly => host.find_onedrive_status(),
                            };
                            (found, host.onedrive_stopped(), host.migrated_folders())
                        })
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        if this.onedrive_refresh.finish(token) {
                            if this.login_hint.is_none() {
                                if let Some(ref f) = found {
                                    if f.accounts.len() == 1 {
                                        this.login_hint = Some(f.accounts[0].clone());
                                    }
                                }
                            }
                            this.onedrive = found;
                            this.onedrive_stopped = stopped;
                            this.migrated_folders = migrated;
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
        // Where the host does not update the app itself: look shortly after
        // start, then roughly every six hours (with randomized jitter so
        // fleets do not synchronize update checks).
        if this.host.manual_updates() && !secondary {
            cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
                cx.background_executor()
                    .timer(update_check_delay(Duration::from_secs(60), Duration::from_secs(120)))
                    .await;
                loop {
                    if this.update(cx, |this, cx| this.look_for_update(false, cx)).is_err() {
                        break;
                    }
                    cx.background_executor()
                        .timer(update_check_delay(
                            Duration::from_secs(6 * 3600),
                            Duration::from_secs(30 * 60),
                        ))
                        .await;
                }
            })
            .detach();
        }

        // Global activity, log, and preferences polling is owned centrally by `Accounts::new`
        // so multi-account setups do O(1) polling and share `Arc` snapshots across accounts.

        // Automatic remote sync: Microsoft Graph Socket.IO push notifications with
        // 60 s safety polling while connected, reverting to 10 s polling when disconnected.
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
            let Ok(job) = this.update(cx, |this, _| this.auto_refresh_job()) else {
                break;
            };
            let Some((bridge, _)) = job else {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                continue;
            };
            let wait_bridge = bridge.clone();
            let outcome = cx
                .background_spawn(async move {
                    wait_bridge.wait_push(
                        bd_ffi::SAFETY_POLL_INTERVAL,
                        bd_ffi::FALLBACK_POLL_INTERVAL,
                    )
                })
                .await;
            if outcome == bd_ffi::WaitOutcome::Stopped {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                continue;
            }
            let Ok(job) = this.update(cx, |this, _| this.auto_refresh_job()) else {
                break;
            };
            let Some((bridge, host)) = job else { continue };
            let min_interval = if outcome == bd_ffi::WaitOutcome::Push { 1 } else { 8 };
            // `Some(true)`: read. `Some(false)`: the sign-in is no longer valid.
            let done = cx
                .background_spawn(async move {
                    match call(&bridge, "refresh", json!({ "min_interval": min_interval })) {
                        Ok(reply) => {
                            if reply["skipped"].as_bool() == Some(true) {
                                return None;
                            }
                            let changed = reply["upserted"].as_u64().unwrap_or(0)
                                + reply["deleted"].as_u64().unwrap_or(0)
                                + reply["permsUpdated"].as_u64().unwrap_or(0)
                                > 0;
                            if changed {
                                host.signal();
                            }
                            Some(true)
                        }
                        Err(_) => {
                            let status = call(&bridge, "status", json!({})).ok()?;
                            (status["signedIn"].as_bool() == Some(false)).then_some(false)
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| match done {
                Some(true) => {
                    this.last_sync = Some(now());
                    if !this.busy {
                        this.status = this.idle_status();
                    }
                    this.update_menu();
                    cx.notify();
                }
                Some(false) if this.signed_in => {
                    this.signed_in = false;
                    this.status = this.idle_status();
                    if this.notification_settings().notify_sign_in {
                        this.host
                            .notify(&t!("notify.sign_in_title"), &t!("notify.sign_in_body"));
                    }
                    this.update_menu();
                    cx.notify();
                }
                _ => {}
            });
        })
        .detach();

        // The extension logs its refusals in a shared file: read it regularly off the UI thread.
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
            cx.background_executor().timer(Duration::from_secs(4)).await;
            let Ok((bridge, host)) = this.update(cx, |this, _| (this.bridge.clone(), this.host.clone())) else {
                break;
            };
            let (fetched_refusals, enabled, trouble) = cx
                .background_spawn(async move {
                    let refusals = bridge
                        .as_deref()
                        .and_then(|b| call(b, "refusals", json!({})).ok())
                        .and_then(|v| match v {
                            Value::Array(list) => Some(parse_refusals(&list)),
                            _ => None,
                        });
                    let enabled = host.folder_enabled();
                    let trouble = host.take_trouble();
                    (refusals, enabled, trouble)
                })
                .await;
            let updated = this.update(cx, |this, cx| {
                let mut changed = false;
                if let Some(refusals) = fetched_refusals {
                    let new_sig = refusal_sig(&refusals);
                    let had_new_refusal = new_sig.is_some() && new_sig != this.last_refusal_sig;
                    let list_changed = refusals.len() != this.refusals.len() || new_sig != this.last_refusal_sig;
                    if list_changed {
                        this.refusals = refusals;
                        this.last_refusal_sig = new_sig;
                        this.update_menu();
                        changed = true;
                    }
                    if had_new_refusal && this.notification_settings().notify_refused {
                        if let Some(latest) = this.refusals.first() {
                            this.host.notify(&t!("notify.refused_title"), latest.text().as_ref());
                        }
                    }
                }
                if !this.secondary {
                    this.remind_paused();
                }
                let next_enabled = enabled.or(this.folder_enabled);
                if next_enabled != this.folder_enabled {
                    this.folder_enabled = next_enabled;
                    if next_enabled == Some(false) {
                        this.disk_usage = DiskUsage::Ready { files: 0, bytes: 0 };
                    }
                    changed = true;
                }
                if this.signed_in
                    && this.folder_enabled == Some(true)
                    && matches!(this.disk_usage, DiskUsage::Idle)
                {
                    this.refresh_disk_usage(cx);
                    changed = true;
                }
                if let Some(trouble) = trouble {
                    if !this.busy {
                        this.status = Status::error(trouble);
                    } else {
                        this.tell(Status::error(trouble), cx);
                    }
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            });
            if updated.is_err() {
                break;
            }
        })
        .detach();
        this
    }

    /// Sample state with no engine behind it: shows the window filled in.
    pub fn demo(host: Arc<dyn Host>, second: bool) -> Self {
        let mut settings = Settings::default().with_overrides();
        // BD_SETUP=1 shows the first-run setup instead of the window.
        settings.onboarded = std::env::var_os("BD_SETUP").is_none();
        i18n::apply(settings.language);
        let refusal = |key: &str, time: &str, action: &str, what: &str, code: &str| Refusal {
            key: key.to_string().into(),
            time: time.to_string().into(),
            action: action.into(),
            what: what.into(),
            code: code.into(),
            reason: String::new(),
        };
        Self {
            bridge: None,
            settings,
            status: Status::info(read_summary((66_923, 0))),
            busy: false,
            signed_in: !matches!(std::env::var("BD_SETUP").as_deref(), Ok("1" | "signin")),
            sign_in_seq: 0,
            login_code: None,
            login_uri: None,
            login_gen: 0,
            last_sync: Some("01:23:45".into()),
            refusals: vec![
                refusal("2", "01:20:11", "create_file", "report?.txt", "bad_name"),
                refusal("1", "01:19:02", "replace", "Shared/Contract.docx", "access_denied"),
            ],
            last_refusal_sig: None,
            notice: None,
            frees_files: host.frees_files(),
            activity: Arc::new(demo_activity()),
            logs: Arc::new(Vec::new()),
            log_seq: 0,
            folder_enabled: Some(true),
            folder_place: None,
            place_changed: false,
            folder_name: host
                .folder_name()
                .map(|name| if second { "Contoso".into() } else { name.into() }),
            launch_at_login: false,
            updates_available: true,
            version: host.version().into(),
            data_path: {
                #[cfg(target_os = "macos")]
                {
                    "~/Library/Group Containers/…/BetterDrive"
                }
                #[cfg(windows)]
                {
                    r"%LOCALAPPDATA%\BetterDrive"
                }
                #[cfg(not(any(target_os = "macos", windows)))]
                {
                    "~/.local/share/BetterDrive"
                }
            }
            .into(),
            secondary: second,
            library: false,
            unlinked: false,
            account: Some(Account {
                name: "Sam Rivera".into(),
                email: if second {
                    "sam.rivera@contoso.example"
                } else {
                    "sam@example.com"
                }
                .into(),
                personal: !second,
                quota_total: 1_099_511_627_776,
                quota_used: 372_530_000_000,
                ..Account::default()
            }),
            prefs: Arc::new(Prefs {
                exclude: vec!["*.tmp".into(), "*.lnk".into(), "Thumbs.db".into()],
                upload_limit_kbps: 2048,
                ..Prefs::default()
            }),
            prefs_generation: 0,
            prefs_in_flight: 0,
            top_folders: FolderList::Loaded(
                [
                    ("1", "Documents", true),
                    ("2", "Pictures", true),
                    ("3", "Archive", false),
                ]
                .map(|(id, name, shown)| TopFolder {
                    id: id.into(),
                    name: name.into(),
                    shown,
                })
                .to_vec(),
            ),
            download_check: DownloadCheck::Idle,
            download_check_gen: 0,
            downloading_all: false,
            cancelling_download_all: false,
            download_all_cancel: None,
            freeing_space: false,
            op_progress: TaskProgressSnapshot::default(),
            reading_items: 0,
            reading_total: 0,
            disk_usage: DiskUsage::Ready {
                files: 1_420,
                bytes: 18_400_000_000,
            },
            disk_usage_gen: 0,
            onedrive_refresh: OneDriveRefreshGate::default(),
            onedrive: Some(OneDriveFound {
                running: true,
                autostart: true,
                accounts: vec!["sam@example.com".into()],
                folders: vec![std::path::PathBuf::from(r"C:\Users\sam\OneDrive - Contoso")],
                drives: vec![
                    crate::host::DetectedDrive {
                        kind: Some(crate::host::DetectedDriveKind::Personal),
                        label: "OneDrive - Personal".into(),
                        email: Some("sam@example.com".into()),
                        folder: std::path::PathBuf::from(r"C:\Users\sam\OneDrive"),
                        hydrated_files: 1_840,
                        hydrated_bytes: 18_400_000_000,
                        dehydrated_files: 65_083,
                        pinned_count: 12,
                        modified_local_count: 2,
                        can_take_over_in_place: true,
                        ..crate::host::DetectedDrive::default()
                    },
                    crate::host::DetectedDrive {
                        kind: Some(crate::host::DetectedDriveKind::SharePointLibrary),
                        label: "Finance - Documents".into(),
                        email: Some("sam@example.com".into()),
                        folder: std::path::PathBuf::from(r"C:\Users\sam\Contoso\Finance - Documents"),
                        hydrated_files: 94,
                        hydrated_bytes: 420_000_000,
                        dehydrated_files: 1_120,
                        can_take_over_in_place: true,
                        ..crate::host::DetectedDrive::default()
                    },
                ],
                upload_limit_kbps: 2048,
                exclude: vec!["*.tmp".into()],
                ..OneDriveFound::default()
            }),
            onedrive_stopped: false,
            supports_profile_migration: cfg!(windows),
            supports_in_place_takeover: std::env::var_os("BD_SETUP").is_some() || host.supports_in_place_takeover(),
            takeover_active: false,
            migrated_folders: Vec::new(),
            setup: SetupChoices::default(),
            on_demand_actions: true,
            new_version: None,
            checking_updates: false,
            updating: false,
            update_asked: false,
            update_note: None,
            manual_updates: false,
            paused_notice: None,
            shared_dir: None,
            login_hint: Some("sam@example.com".into()),
            host,
        }
    }

    pub fn file_manager(&self) -> &'static str {
        self.host.file_manager()
    }

    /// True when the centralized poller may replace `self.prefs` without racing an
    /// in-flight optimistic write from `change_prefs` or an active busy operation.
    pub(crate) fn can_accept_polled_prefs(&self) -> bool {
        !self.busy && self.prefs_in_flight == 0
    }

    /// Drops per-account UI-only caches (cached folder list, download estimate)
    /// when the main window closes into the system tray / menu bar.
    pub(crate) fn trim_per_account_caches(&mut self) {
        if matches!(self.top_folders, FolderList::Loaded(_) | FolderList::Failed(_)) {
            self.top_folders = FolderList::Idle;
        }
        if matches!(self.download_check, DownloadCheck::Ready(_)) {
            self.download_check = DownloadCheck::Idle;
        }
    }


    pub fn folder_path_display(&self) -> Option<SharedString> {
        self.host.folder_path().map(|p| p.display().to_string().into())
    }

    pub fn open_data_folder(&self, cx: &mut Context<Self>) {
        if let Ok(dir) = self.host.data_dir() {
            cx.open_with_system(&dir);
        }
    }

    pub fn copy_data_path(&mut self, cx: &mut Context<Self>) {
        if !self.data_path.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(self.data_path.to_string()));
            self.tell(Status::info(t!("item.path_copied")), cx);
        }
    }

    /// Copies a sanitized diagnostic summary (no tokens, emails, or filenames) for IT support tickets.
    pub fn copy_diagnostics(&mut self, cx: &mut Context<Self>) {
        let account_kind = if self.library {
            "sharepoint-library"
        } else if let Some(a) = &self.account {
            if a.personal {
                "personal"
            } else {
                "work"
            }
        } else {
            "unknown"
        };
        let folder_state = match self.folder_enabled {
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
            self.version,
            std::env::consts::OS,
            std::env::consts::ARCH,
            self.file_manager(),
            account_kind,
            self.signed_in,
            folder_state,
            self.prefs.paused,
            self.prefs.exclude.len(),
            self.prefs.download_limit_kbps,
            self.prefs.upload_limit_kbps,
            self.refusals.len(),
            self.last_sync.as_deref().unwrap_or("none"),
            last_error,
        );
        cx.write_to_clipboard(ClipboardItem::new_string(summary));
        self.tell(Status::info(t!("about.diagnostics_copied")), cx);
    }

    pub fn is_checking_updates(&self) -> bool {
        self.checking_updates
    }

    pub fn can_expedite_update(&self) -> bool {
        self.updating && !self.update_asked
    }

    pub fn is_installing_update(&self) -> bool {
        self.updating && self.update_asked
    }

    /// Reads the app-wide notification toggles fresh for secondary accounts
    /// so changes on the Notifications page apply to every account immediately.
    fn notification_settings(&self) -> Settings {
        if !self.secondary {
            return self.settings.clone();
        }
        self.shared_dir
            .as_deref()
            .map(Settings::load)
            .unwrap_or_else(|| self.settings.clone())
    }

    /// Concise live status line + alert flag for the system tray / menu bar.
    pub fn tray_status(&self) -> (String, bool) {
        let has_refusals = !self.refusals.is_empty();
        let has_error = self.status.failed;
        if let Some(overview) = self.sync_overview() {
            let line = match overview.detail {
                Some(detail) => format!("{} ({})", overview.title, detail),
                None => overview.title.to_string(),
            };
            return (line, has_refusals || has_error);
        }
        if let Some((why, seconds)) = self.activity.waiting {
            return match why {
                bd_activity::Wait::Throttled => (
                    t!("menu.throttled", seconds = seconds).into_owned(),
                    has_refusals || has_error,
                ),
                bd_activity::Wait::Network => (t!("menu.network", seconds = seconds).into_owned(), true),
            };
        }
        if !self.signed_in {
            return (t!("menu.not_connected").into_owned(), self.settings.onboarded);
        }
        if has_error {
            return (self.status.text.to_string(), true);
        }
        if has_refusals {
            return (t!("refusals.title", count = self.refusals.len()).into_owned(), true);
        }
        if self.prefs.paused {
            return (t!("menu.paused").into_owned(), false);
        }
        let line = match &self.last_sync {
            Some(at) => t!("menu.up_to_date", time = &at[..at.len().min(5)]).into_owned(),
            None => t!("menu.connected").into_owned(),
        };
        (line, false)
    }

    /// Short display label for this account when disambiguating multi-account tray summaries.
    pub fn tray_label(&self) -> Option<String> {
        if let Some(folder) = self.folder_name.as_deref().filter(|s| !s.is_empty()) {
            return Some(folder.to_owned());
        }
        self.account
            .as_ref()
            .map(|a| if a.email.is_empty() { a.name.as_ref() } else { a.email.as_ref() })
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    fn update_menu(&self) {
        let (summary, alert) = self.tray_status();
        self.host.set_menu(&summary, alert);
    }

    fn update_menu_labels(&self) {
        self.host.set_menu_labels(&MenuLabels {
            show: t!("menu.show").into_owned(),
            folder: t!("menu.folder").into_owned(),
            refresh: t!("menu.refresh").into_owned(),
            updates: t!("menu.updates").into_owned(),
            quit: t!("menu.quit").into_owned(),
        });
    }

    /// True when the status line only repeats whether the account is connected.
    pub fn is_idle(&self) -> bool {
        !self.busy && !self.status.failed && self.status.text == self.idle_status().text
    }

    fn idle_status(&self) -> Status {
        Status::info(if self.signed_in {
            t!("status.connected")
        } else {
            t!("status.not_connected")
        })
    }

    fn load_status(&mut self) {
        let Some(bridge) = self.bridge.clone() else {
            return;
        };
        match call(&bridge, "status", json!({})) {
            Ok(reply) => {
                self.signed_in =
                    reply["signedIn"].as_bool().unwrap_or(false) && reply["ready"].as_bool().unwrap_or(false);
                self.status = self.idle_status();
            }
            Err(e) => self.status = Status::error(e),
        }
    }

    /// Re-checks auth status when a sibling space sharing `token.json` just signed in,
    /// clearing an expired state automatically without requiring a second sign-in.
    pub(crate) fn check_recovered_auth(&mut self, cx: &mut Context<Self>) {
        if self.signed_in || self.busy || self.unlinked || !self.settings.onboarded {
            return;
        }
        let Some(bridge) = self.bridge.clone() else {
            return;
        };
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let recovered = cx
                .background_spawn(async move {
                    call(&bridge, "status", json!({}))
                        .ok()
                        .is_some_and(|reply| {
                            reply["signedIn"].as_bool().unwrap_or(false)
                                && reply["ready"].as_bool().unwrap_or(false)
                        })
                })
                .await;
            if recovered {
                let _ = this.update(cx, |this, cx| {
                    if !this.signed_in && !this.unlinked {
                        this.signed_in = true;
                        this.status = this.idle_status();
                        this.update_menu();
                        this.load_account(cx);
                        if !this.prefs.paused && !this.busy {
                            this.refresh(cx);
                        }
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    /// Reads the journal of refused writes (a small file, no network).
    fn load_refusals(&mut self) {
        let Some(bridge) = self.bridge.clone() else {
            return;
        };
        let Ok(Value::Array(list)) = call(&bridge, "refusals", json!({})) else {
            return;
        };
        self.refusals = parse_refusals(&list);
    }

    fn auto_refresh_job(&self) -> Option<(Arc<Bridge>, Arc<dyn Host>)> {
        // Nothing is read before the person starts the first sync.
        if !self.signed_in || self.busy || self.prefs.paused || !self.settings.onboarded {
            return None;
        }
        Some((self.bridge.clone()?, self.host.clone()))
    }

    /// Runs work off the main thread, then applies its result.
    fn run<T: Send + 'static>(
        &mut self,
        label: String,
        cx: &mut Context<Self>,
        work: impl FnOnce(Option<Arc<Bridge>>, Arc<dyn Host>) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&mut Self, T) -> String + 'static,
    ) {
        self.run_status(label, cx, work, move |this, value| Status::info(done(this, value)));
    }

    /// Runs work off the main thread, then applies its result with an explicit status level.
    fn run_status<T: Send + 'static>(
        &mut self,
        label: String,
        cx: &mut Context<Self>,
        work: impl FnOnce(Option<Arc<Bridge>>, Arc<dyn Host>) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&mut Self, T) -> Status + 'static,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status = Status::info(label);
        self.update_menu();
        cx.notify();
        let bridge = self.bridge.clone();
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = cx.background_spawn(async move { work(bridge, host) }).await;
            let _ = this.update(cx, |this, cx| {
                let prev_notice = this.notice.as_ref().map(|n| n.text.clone());
                this.busy = false;
                this.status = match result {
                    Ok(value) => done(this, value),
                    Err(e) => Status::error(e),
                };
                if let Some(notice) = this.notice.clone() {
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

    /// Shows how many items the read in progress has received, until it ends.
    fn watch_read(&self, first: bool, cx: &mut Context<Self>) {
        let Some(bridge) = self.bridge.clone() else {
            return;
        };
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let mut last_items = 0u64;
            let mut last_total = 0u64;
            loop {
                cx.background_executor().timer(Duration::from_millis(400)).await;
                let still_busy = this.update(cx, |this, _| this.busy).unwrap_or(false);
                if !still_busy {
                    break;
                }
                let engine = bridge.clone();
                let (items, total) = cx
                    .background_spawn(async move {
                        call(&engine, "progress", json!({}))
                            .ok()
                            .map(|reply| {
                                (
                                    reply["reading"].as_u64().unwrap_or(0),
                                    reply["total"].as_u64().unwrap_or(0),
                                )
                            })
                            .unwrap_or((0, 0))
                    })
                    .await;
                let going = this.update(cx, |this, cx| {
                    if !this.busy {
                        return false;
                    }
                    if (items > 0 && items != last_items) || (total > 0 && total != last_total) {
                        last_items = items;
                        last_total = total;
                        this.reading_items = items;
                        this.reading_total = total;
                        if items > 0 {
                            let formatted = group_thousands(items);
                            this.status = Status::info(if first {
                                t!("status.first_read_progress", items = formatted)
                            } else {
                                t!("status.reading_progress", items = formatted)
                            });
                        }
                        this.update_menu();
                        cx.notify();
                    }
                    true
                });
                if !matches!(going, Ok(true)) {
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| {
                if this.reading_items > 0 || this.reading_total > 0 {
                    this.reading_items = 0;
                    this.reading_total = 0;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Cancels an in-progress sign-in so the user is never stuck waiting.
    pub fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        if self.login_code.is_none() && self.login_uri.is_none() && !self.busy {
            return;
        }
        self.login_gen = self.login_gen.wrapping_add(1);
        self.busy = false;
        self.login_code = None;
        self.login_uri = None;
        self.status = self.idle_status();
        self.update_menu();
        if let Some(bridge) = self.bridge.clone() {
            cx.background_spawn(async move {
                let _ = call(&bridge, "login_cancel", json!({}));
            })
            .detach();
        }
        cx.notify();
    }

    pub fn copy_login_code(&mut self, cx: &mut Context<Self>) {
        if let Some(code) = &self.login_code {
            cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
            self.tell(Status::info(t!("account.code_copied")), cx);
        }
    }

    pub fn open_login_page(&self, cx: &mut Context<Self>) {
        let uri = self
            .login_uri
            .as_deref()
            .filter(|u| !u.is_empty())
            .unwrap_or("https://microsoft.com/devicelogin");
        cx.open_url(uri);
    }

    /// Best human-readable identifier of the Microsoft account expected for this space.
    fn sign_in_account_label(&self) -> Option<String> {
        if let Some(email) = self
            .account
            .as_ref()
            .map(|a| a.email.trim())
            .filter(|e| !e.is_empty())
        {
            return Some(email.to_owned());
        }
        if let Ok(dir) = self.host.data_dir() {
            if let Some(lib) = bd_ffi::library::load(&dir) {
                if !lib.email.trim().is_empty() {
                    return Some(lib.email);
                }
            }
        }
        self.account
            .as_ref()
            .map(|a| a.name.trim())
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
    }

    /// Returns the preferred OAuth `login_hint` for this account (explicit hint,
    /// signed-in account email, or single detected OneDrive account email).
    pub fn preferred_login_hint(&self) -> Option<String> {
        if let Some(hint) = self.login_hint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(hint.to_owned());
        }
        if let Some(email) = self
            .account
            .as_ref()
            .map(|a| a.email.trim())
            .filter(|e| !e.is_empty())
        {
            return Some(email.to_owned());
        }
        if let Some(found) = &self.onedrive {
            if found.accounts.len() == 1 && !found.accounts[0].trim().is_empty() {
                return Some(found.accounts[0].trim().to_owned());
            }
        }
        None
    }

    /// Browser PKCE sign-in (falling back to device code if loopback binding is unavailable),
    /// pre-filling `login_hint` when a detected OneDrive account email is known.
    pub fn sign_in(&mut self, cx: &mut Context<Self>) {
        let hint = self.preferred_login_hint();
        self.sign_in_with_options(None, None, hint.as_deref(), cx);
    }

    /// Browser PKCE sign-in forcing `prompt=select_account` (no `login_hint`) so the user
    /// can choose a different Microsoft account.
    pub fn sign_in_different_account(&mut self, cx: &mut Context<Self>) {
        self.sign_in_with_options(None, None, None, cx);
    }

    /// Explicit device-code sign-in fallback for restricted networks or locked-down browsers.
    pub fn sign_in_with_device_code(&mut self, cx: &mut Context<Self>) {
        let hint = self.preferred_login_hint();
        self.sign_in_with_options(None, Some("device_code"), hint.as_deref(), cx);
    }

    /// Sign-in requesting optional custom OAuth scopes (e.g. incremental SharePoint consent).
    pub fn sign_in_with_scopes(&mut self, scopes: Option<&str>, cx: &mut Context<Self>) {
        let hint = self.preferred_login_hint();
        self.sign_in_with_options(scopes, None, hint.as_deref(), cx);
    }

    /// Sign-in requesting optional custom OAuth scopes and optional `login_hint`.
    pub fn sign_in_with_hint(
        &mut self,
        scopes: Option<&str>,
        login_hint: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        self.sign_in_with_options(scopes, None, login_hint, cx);
    }

    fn sign_in_with_options(
        &mut self,
        scopes: Option<&str>,
        mode: Option<&str>,
        login_hint: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let client_id = self.host.client_id();
        let Some(bridge) = self.bridge.clone() else {
            // Demo mode: advance immediately into the guided wizard without network I/O.
            self.signed_in = true;
            self.status = Status::info(t!("status.connected"));
            cx.notify();
            return;
        };
        if client_id.is_empty() {
            self.status = Status::error(t!("error.no_client_id"));
            cx.notify();
            return;
        }
        if self.busy {
            return;
        }
        self.login_gen = self.login_gen.wrapping_add(1);
        let gen = self.login_gen;
        self.busy = true;
        self.login_code = None;
        self.login_uri = None;
        self.status = Status::info(t!("status.requesting_code"));
        cx.notify();
        let host = self.host.clone();
        let scopes = scopes.map(str::to_owned);
        let login_hint = login_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let mode = mode.map(str::to_owned);
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let engine = bridge.clone();
            let mut params = json!({ "client_id": client_id });
            if let Some(s) = scopes {
                params["scopes"] = json!(s);
            }
            if let Some(h) = login_hint {
                params["login_hint"] = json!(h);
            }
            if let Some(m) = mode {
                params["mode"] = json!(m);
            }
            let begin = cx
                .background_spawn(async move {
                    call_detailed(&engine, "login_begin", params)
                        .map_err(|(code, message)| format_sign_in_error(&code, &message))
                })
                .await;
            let mut restore_after_error = false;
            let outcome: Result<Option<(u64, u64)>, String> = match begin {
                Err(e) => Err(e),
                Ok(begin) => {
                    let code = begin["code"].as_str().unwrap_or("").to_string();
                    let uri = begin["uri"].as_str().unwrap_or("").to_string();
                    let reconnect_notice = this
                        .update(cx, |this, cx| {
                            if this.login_gen != gen {
                                return None;
                            }
                            if !code.is_empty() {
                                cx.write_to_clipboard(ClipboardItem::new_string(code.clone()));
                            }
                            if !uri.is_empty() {
                                cx.open_url(&uri);
                            }
                            this.login_uri = (!uri.is_empty()).then(|| uri.into());
                            if !code.is_empty() {
                                this.login_code = Some(code.clone().into());
                                this.status = Status::info(t!("status.enter_code", code = code));
                            } else {
                                this.login_code = None;
                                this.status = Status::info(t!("status.waiting_browser"));
                            }
                            let toast = if this.settings.onboarded && this.login_uri.is_some() {
                                let title = t!("notify.reconnect_title").into_owned();
                                let body = match (this.sign_in_account_label(), code.is_empty()) {
                                    (Some(account), true) => {
                                        t!("notify.reconnect_body_account", account = account).into_owned()
                                    }
                                    (Some(account), false) => {
                                        t!("notify.reconnect_body_code", account = account, code = code).into_owned()
                                    }
                                    (None, _) => t!("notify.reconnect_body").into_owned(),
                                };
                                Some((title, body))
                            } else {
                                None
                            };
                            cx.notify();
                            Some(toast)
                        })
                        .ok()
                        .flatten();
                    let Some(reconnect_notice) = reconnect_notice else {
                        return;
                    };
                    if let Some((title, body)) = reconnect_notice {
                        let notify_host = host.clone();
                        cx.background_spawn(async move {
                            notify_host.notify(&title, &body);
                        })
                        .detach();
                    }
                    let engine = bridge.clone();
                    let finish = cx
                        .background_spawn(async move {
                            call_detailed(&engine, "login_finish", json!({}))
                                .map_err(|(code, message)| format_sign_in_error(&code, &message))
                        })
                        .await;
                    let still_active = this.update(cx, |this, _| this.login_gen == gen).unwrap_or(false);
                    if !still_active {
                        return;
                    }
                    let browser_completed = finish.is_ok();
                    // The same account twice would be one folder served twice.
                    let finish = match finish {
                        Ok(reply) => {
                            let engine = bridge.clone();
                            cx.background_spawn(async move { refuse_duplicate(&engine).map(|()| reply) })
                                .await
                        }
                        failed => failed,
                    };
                    match finish {
                        Err(e) => {
                            restore_after_error = browser_completed;
                            Err(e)
                        }
                        Ok(_) => {
                            // During the first-run setup nothing is read yet:
                            // the person starts the first sync themselves.
                            let read_now = this
                                .update(cx, |this, cx| {
                                    if this.login_gen != gen {
                                        return None;
                                    }
                                    this.login_code = None;
                                    this.login_uri = None;
                                    this.signed_in = true;
                                    this.sign_in_seq = this.sign_in_seq.wrapping_add(1);
                                    let read_now = this.settings.onboarded;
                                    if read_now {
                                        this.status = Status::info(t!("status.first_read"));
                                        this.watch_read(true, cx);
                                    }
                                    cx.notify();
                                    Some(read_now)
                                })
                                .ok()
                                .flatten();
                            let Some(read_now) = read_now else { return };
                            cx.update(crate::show_window);
                            if read_now {
                                let engine = bridge.clone();
                                cx.background_spawn(async move { read_remote(&engine, host.as_ref()).map(Some) })
                                    .await
                            } else {
                                Ok(None)
                            }
                        }
                    }
                }
            };
            let updated = this
                .update(cx, |this, cx| {
                    if this.login_gen != gen {
                        return false;
                    }
                    this.busy = false;
                    this.login_code = None;
                    this.login_uri = None;
                    this.status = match outcome {
                        Ok(Some(read)) => Status::info(t!("status.signed_in", summary = read_summary(read))),
                        Ok(None) => Status::info(t!("status.connected")),
                        Err(e) => Status::error(e),
                    };
                    this.load_account(cx);
                    this.update_menu();
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if updated && restore_after_error {
                cx.update(crate::show_window);
            }
        })
        .detach();
    }

    pub fn set_folder(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let label = if enabled {
            t!("status.enabling")
        } else {
            t!("status.removing")
        };
        self.run(
            label.into_owned(),
            cx,
            move |_, host| {
                host.set_folder(enabled)?;
                let usage = if enabled {
                    host.local_disk_usage()
                } else {
                    Some((0, 0))
                };
                Ok(usage)
            },
            move |this, usage| {
                this.folder_enabled = this.host.folder_enabled().or(Some(enabled));
                this.disk_usage = match usage {
                    Some((files, bytes)) => DiskUsage::Ready { files, bytes },
                    None => DiskUsage::Unavailable,
                };
                match (enabled, cfg!(target_os = "macos")) {
                    (true, true) => t!("status.enabled_macos"),
                    (true, false) => t!("status.enabled"),
                    (false, _) => t!("status.removed"),
                }
                .into_owned()
            },
        );
    }

    /// Is the first-run setup still to do?
    /// Expired sessions on already-onboarded accounts re-authenticate in place
    /// instead of re-entering onboarding (where Cancel would delete the profile).
    pub fn needs_setup(&self) -> bool {
        !self.settings.onboarded
    }

    /// Asks OneDrive who the drive belongs to and how full it is.
    pub fn load_account(&mut self, cx: &mut Context<Self>) {
        let Some(bridge) = self.bridge.clone() else { return };
        if !self.signed_in {
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let reply = cx
                .background_spawn(async move { call(&bridge, "account", json!({})) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(account) = reply.ok().as_ref().and_then(Account::from_json) {
                    this.account = Some(account);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Changes the engine's preferences: shown at once, saved off the main thread.
    fn change_prefs(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Prefs)) {
        change(Arc::make_mut(&mut self.prefs));
        self.prefs_generation = self.prefs_generation.wrapping_add(1);
        let gen = self.prefs_generation;
        self.update_menu();
        cx.notify();
        let Some(bridge) = self.bridge.clone() else { return };
        self.prefs_in_flight += 1;
        let wanted = (*self.prefs).clone();
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let saved = cx
                .background_spawn(async move {
                    let saved = call(&bridge, "set_prefs", json!({ "prefs": wanted }));
                    host.signal();
                    saved
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.prefs_in_flight = this.prefs_in_flight.saturating_sub(1);
                match saved.map(serde_json::from_value::<Prefs>) {
                    Ok(Ok(prefs)) if this.prefs_generation == gen => this.prefs = Arc::new(prefs),
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        this.rollback_prefs();
                        this.status = Status::error(e);
                    }
                    Err(e) => {
                        this.rollback_prefs();
                        this.status = Status::error(e);
                    }
                }
                this.update_menu();
                cx.notify();
            });
        })
        .detach();
    }

    fn rollback_prefs(&mut self) {
        self.prefs = bd_ffi::prefs::current();
        if let FolderList::Loaded(folders) = &mut self.top_folders {
            for f in folders.iter_mut() {
                f.shown = !self.prefs.hides(&f.id);
            }
        }
    }

    pub fn set_paused(&mut self, paused: bool, cx: &mut Context<Self>) {
        self.paused_notice = paused.then(std::time::Instant::now);
        self.change_prefs(cx, |prefs| prefs.paused = paused);
        if !paused {
            self.refresh(cx);
        }
    }

    /// Once a day while paused, so that a pause is not forgotten.
    fn remind_paused(&mut self) {
        const EVERY: Duration = Duration::from_secs(24 * 3600);
        if !self.prefs.paused || !self.settings.notify_paused {
            return;
        }
        match self.paused_notice {
            Some(at) if at.elapsed() < EVERY => {}
            Some(_) => {
                self.paused_notice = Some(std::time::Instant::now());
                self.host.notify(&t!("notify.paused_title"), &t!("notify.paused_body"));
            }
            // Paused before this launch: count from now.
            None => self.paused_notice = Some(std::time::Instant::now()),
        }
    }

    /// Adds names that are never sent to OneDrive. False when nothing usable was typed.
    pub fn add_exclusion(&mut self, typed: &str, cx: &mut Context<Self>) -> bool {
        let patterns: Vec<String> = typed
            .split([',', ';', ' '])
            .filter_map(bd_ffi::prefs::normalize_pattern)
            .filter(|p| !self.prefs.exclude.contains(p))
            .collect();
        if patterns.is_empty() {
            return false;
        }
        self.change_prefs(cx, |prefs| prefs.exclude.extend(patterns));
        true
    }

    pub fn remove_exclusion(&mut self, pattern: &str, cx: &mut Context<Self>) {
        self.change_prefs(cx, |prefs| prefs.exclude.retain(|p| p != pattern));
    }

    /// Kilobytes per second; 0 removes the limit.
    pub fn set_limits(&mut self, download: Option<u64>, upload: Option<u64>, cx: &mut Context<Self>) {
        self.change_prefs(cx, |prefs| {
            if let Some(limit) = download {
                prefs.download_limit_kbps = limit;
            }
            if let Some(limit) = upload {
                prefs.upload_limit_kbps = limit;
            }
        });
    }

    /// Reads the folders at the top of OneDrive, for the choice of folders.
    pub fn load_top_folders(&mut self, cx: &mut Context<Self>) {
        let Some(bridge) = self.bridge.clone() else {
            self.top_folders = FolderList::Failed(t!("error.engine_unavailable").into_owned().into());
            cx.notify();
            return;
        };
        self.top_folders = FolderList::Loading;
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let reply = cx
                .background_spawn(async move { call(&bridge, "top_folders", json!({})) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.top_folders = match reply {
                    Ok(Value::Array(list)) => {
                        let mut folders: Vec<TopFolder> = list
                            .iter()
                            .map(|f| TopFolder {
                                id: f["id"].as_str().unwrap_or_default().to_string().into(),
                                name: f["name"].as_str().unwrap_or_default().to_string().into(),
                                shown: f["shown"].as_bool().unwrap_or(true),
                            })
                            .collect();
                        folders.sort_by_key(|f| f.name.to_lowercase());
                        FolderList::Loaded(folders)
                    }
                    Ok(_) => FolderList::Failed(t!("error.engine_unavailable").into_owned().into()),
                    Err(e) => FolderList::Failed(e.into()),
                };
                cx.notify();
            });
        })
        .detach();
    }

    /// Shows a top folder on this computer, or leaves it out. Nothing changes on OneDrive.
    pub fn set_folder_shown(&mut self, id: &str, shown: bool, cx: &mut Context<Self>) {
        if let FolderList::Loaded(folders) = &mut self.top_folders {
            if let Some(folder) = folders.iter_mut().find(|f| f.id.as_ref() == id) {
                folder.shown = shown;
            }
        }
        let id = id.to_owned();
        self.change_prefs(cx, |prefs| {
            prefs.hidden_folders.retain(|hidden| *hidden != id);
            if !shown {
                prefs.hidden_folders.push(id);
            }
        });
    }

    /// Unlinks this computer: the folder leaves the file manager, the sign-in
    /// and everything read from OneDrive are forgotten. Nothing changes on OneDrive.
    pub fn sign_out(&mut self, cx: &mut Context<Self>) {
        if self.bridge.is_none() {
            self.signed_in = false;
            self.settings.onboarded = false;
            cx.notify();
            return;
        }
        let had_folder = self.folder_enabled == Some(true);
        self.run(
            t!("status.unlinking").into_owned(),
            cx,
            move |bridge, host| {
                // Propagate an error when an active folder could not be removed;
                // when no folder was enabled, nothing needs to be removed.
                if had_folder {
                    host.set_folder(false)?;
                } else {
                    let _ = host.set_folder(false);
                }
                call(engine(bridge)?.as_ref(), "sign_out", json!({})).map(|_| ())
            },
            |this, ()| {
                this.signed_in = false;
                this.account = None;
                this.top_folders = FolderList::Idle;
                this.last_sync = None;
                this.refusals.clear();
                this.last_refusal_sig = None;
                this.folder_enabled = this.host.folder_enabled().or(Some(false));
                let was_onboarded = this.settings.onboarded;
                this.settings.onboarded = false;
                this.settings.save();
                this.unlinked = was_onboarded;
                t!("status.not_connected").into_owned()
            },
        );
    }

    /// Recomputes actual local disk space used by synced/downloaded files off the UI thread.
    pub fn refresh_disk_usage(&mut self, cx: &mut Context<Self>) {
        if self.bridge.is_none() {
            return;
        }
        self.disk_usage_gen = self.disk_usage_gen.wrapping_add(1);
        let gen = self.disk_usage_gen;
        if self.folder_enabled == Some(false) {
            self.disk_usage = DiskUsage::Ready { files: 0, bytes: 0 };
            cx.notify();
            return;
        }
        if matches!(self.disk_usage, DiskUsage::Idle | DiskUsage::Unavailable) {
            self.disk_usage = DiskUsage::Loading;
            cx.notify();
        }
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let measured = cx.background_spawn(async move { host.local_disk_usage() }).await;
            let _ = this.update(cx, |this, cx| {
                if this.disk_usage_gen == gen {
                    this.disk_usage = match measured {
                        Some((files, bytes)) => DiskUsage::Ready { files, bytes },
                        None => DiskUsage::Unavailable,
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Unified progress view for any active sync operation on this account
    /// (bulk Download all, Free up space, file transfers, file-list read, or other busy task).
    pub fn sync_overview(&self) -> Option<SyncOverview> {
        use bd_activity::Kind;
        let account_tasks: Vec<&bd_activity::Running> = self
            .activity
            .running
            .iter()
            .filter(|task| task_belongs_to_account(task, self.data_path.as_ref()))
            .collect();
        let file_tasks: Vec<&bd_activity::Running> = account_tasks
            .iter()
            .copied()
            .filter(|t| t.kind != Kind::Read)
            .collect();
        let read_task = account_tasks.iter().copied().find(|t| t.kind == Kind::Read);

        if self.downloading_all {
            let snap = &self.op_progress;
            let pct = snap.percent();
            let base_title = if self.cancelling_download_all {
                t!("status.cancelling_download_all")
            } else {
                t!("status.downloading_all")
            };
            let title: SharedString = if !self.cancelling_download_all && !snap.current_name.is_empty() {
                format!("{base_title} · {}", snap.current_name).into()
            } else {
                base_title.into_owned().into()
            };
            let mut detail_parts = Vec::new();
            if snap.total_files > 0 {
                detail_parts.push(format!(
                    "{} / {}",
                    group_thousands(snap.files_done.min(snap.total_files)),
                    group_thousands(snap.total_files)
                ));
            } else if snap.files_done > 0 {
                detail_parts.push(group_thousands(snap.files_done));
            }
            if snap.total_bytes > 0 {
                detail_parts.push(format!(
                    "{} / {}",
                    human_size(snap.bytes_done.min(snap.total_bytes)),
                    human_size(snap.total_bytes)
                ));
            } else if snap.bytes_done > 0 {
                detail_parts.push(human_size(snap.bytes_done));
            }
            if let Some(p) = pct {
                detail_parts.push(format!("{p:.0}%"));
            }
            let detail = (!detail_parts.is_empty()).then(|| SharedString::from(detail_parts.join(" · ")));
            let sidebar_label: SharedString = if self.cancelling_download_all {
                t!("status.cancelling_download_all").into_owned().into()
            } else if let Some(p) = pct {
                t!("sync.sidebar_downloading_pct", pct = format!("{p:.0}%"))
                    .into_owned()
                    .into()
            } else {
                t!("sync.sidebar_downloading").into_owned().into()
            };
            return Some(SyncOverview {
                title,
                sidebar_label,
                detail,
                percent: pct,
                show_activity_link: !file_tasks.is_empty(),
                cancellable: true,
            });
        }

        if self.freeing_space {
            let snap = &self.op_progress;
            let pct = snap.percent();
            let mut detail_parts = Vec::new();
            if snap.total_files > 0 {
                detail_parts.push(format!(
                    "{} / {}",
                    group_thousands(snap.files_done.min(snap.total_files)),
                    group_thousands(snap.total_files)
                ));
            }
            if snap.bytes_done > 0 {
                detail_parts.push(human_size(snap.bytes_done));
            }
            if let Some(p) = pct {
                detail_parts.push(format!("{p:.0}%"));
            }
            let detail = (!detail_parts.is_empty()).then(|| SharedString::from(detail_parts.join(" · ")));
            let sidebar_label: SharedString = if let Some(p) = pct {
                t!("sync.sidebar_freeing_pct", pct = format!("{p:.0}%"))
                    .into_owned()
                    .into()
            } else {
                t!("sync.sidebar_freeing").into_owned().into()
            };
            return Some(SyncOverview {
                title: t!("status.freeing").into_owned().into(),
                sidebar_label,
                detail,
                percent: pct,
                show_activity_link: false,
                cancellable: false,
            });
        }

        if !file_tasks.is_empty() {
            let count = file_tasks.len();
            let count_label = if count == 1 {
                t!("sync.progress_one").into_owned()
            } else {
                t!("sync.progress_many", count = group_thousands(count as u64)).into_owned()
            };
            let current_name = file_tasks
                .first()
                .and_then(|t| t.what.rsplit(['/', '\\']).next())
                .filter(|n| !n.is_empty());
            let (done_bytes, total_bytes) = file_tasks.iter().fold((0u64, 0u64), |(d, tot), t| {
                if t.total > 0 {
                    (d.saturating_add(t.done.min(t.total)), tot.saturating_add(t.total))
                } else {
                    (d, tot)
                }
            });
            let pct = (total_bytes > 0)
                .then(|| ((done_bytes as f64 / total_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32);
            let title: SharedString = match current_name {
                Some(name) if count > 1 => format!("{count_label} · {name} +{}", count - 1).into(),
                Some(name) => format!("{count_label} · {name}").into(),
                None => count_label.into(),
            };
            let detail = pct.map(|p| {
                SharedString::from(format!(
                    "{} / {} · {:.0}%",
                    human_size(done_bytes),
                    human_size(total_bytes),
                    p
                ))
            });
            let sidebar_label: SharedString = match (count, pct) {
                (1, Some(p)) => t!("sync.sidebar_one_pct", pct = format!("{p:.0}%"))
                    .into_owned()
                    .into(),
                (n, Some(p)) => t!(
                    "sync.sidebar_many_pct",
                    count = group_thousands(n as u64),
                    pct = format!("{p:.0}%")
                )
                .into_owned()
                .into(),
                (1, None) => t!("sync.sidebar_one").into_owned().into(),
                (n, None) => t!("sync.sidebar_many", count = group_thousands(n as u64))
                    .into_owned()
                    .into(),
            };
            return Some(SyncOverview {
                title,
                sidebar_label,
                detail,
                percent: pct,
                show_activity_link: true,
                cancellable: false,
            });
        }

        let read_items = read_task.map(|r| r.done).unwrap_or(self.reading_items);
        let read_total = read_task
            .map(|r| r.total)
            .filter(|&t| t > 0)
            .or_else(|| (self.reading_total > 0).then_some(self.reading_total))
            .unwrap_or(0);
        if read_task.is_some() || self.reading_items > 0 {
            let shown_total = read_total.max(read_items);
            let pct = (read_total > 0 && read_items > 0).then(|| {
                ((read_items as f64 / shown_total as f64) * 100.0).clamp(1.0, 99.0) as f32
            });
            let title: SharedString = match (self.library, read_items > 0) {
                (true, true) => t!(
                    "sync.progress_reading_sharepoint",
                    items = group_thousands(read_items)
                )
                .into_owned()
                .into(),
                (true, false) => t!("sync.progress_reading_sharepoint_start").into_owned().into(),
                (false, true) => t!("sync.progress_reading", items = group_thousands(read_items))
                    .into_owned()
                    .into(),
                (false, false) => t!("sync.progress_reading_start").into_owned().into(),
            };
            let detail = pct.map(|p| {
                SharedString::from(format!(
                    "{} / {} · {:.0}%",
                    group_thousands(read_items),
                    group_thousands(shown_total),
                    p
                ))
            });
            let sidebar_label: SharedString = match pct {
                Some(p) => t!("sync.sidebar_reading_pct", pct = format!("{p:.0}%"))
                    .into_owned()
                    .into(),
                None => t!("sync.sidebar_reading").into_owned().into(),
            };
            return Some(SyncOverview {
                title,
                sidebar_label,
                detail,
                percent: pct,
                show_activity_link: false,
                cancellable: false,
            });
        }

        if self.busy {
            return Some(SyncOverview {
                title: self.status.text.clone(),
                sidebar_label: self.status.text.clone(),
                detail: None,
                percent: None,
                show_activity_link: false,
                cancellable: false,
            });
        }

        None
    }

    pub fn free_space(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (total_files, total_bytes) = match self.disk_usage {
            DiskUsage::Ready { files, bytes } => (files, bytes),
            _ => (0, 0),
        };
        let progress = Arc::new(TaskProgress::with_totals(total_files, total_bytes));
        self.busy = true;
        self.freeing_space = true;
        self.op_progress = progress.snapshot();
        self.status = Status::info(t!("status.freeing"));
        cx.notify();

        let host = self.host.clone();
        let progress_poll = progress.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
            cx.background_executor().timer(Duration::from_millis(180)).await;
            let snap = progress_poll.snapshot();
            let keep_going = this
                .update(cx, |this, cx| {
                    if !this.freeing_space {
                        return false;
                    }
                    if this.op_progress != snap {
                        this.op_progress = snap;
                        this.update_menu();
                        cx.notify();
                    }
                    true
                })
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        })
        .detach();

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = cx
                .background_spawn(async move {
                    let bytes = host.free_space(&progress);
                    let usage = host.local_disk_usage();
                    (bytes, usage)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.freeing_space = false;
                this.op_progress = TaskProgressSnapshot::default();
                let (res, usage) = result;
                if let Some((files, used)) = usage {
                    this.disk_usage = DiskUsage::Ready { files, bytes: used };
                }
                this.status = match res {
                    Ok(bytes) => Status::info(t!("status.freed", size = human_size(bytes))),
                    Err(e) => Status::error(e),
                };
                this.update_menu();
                cx.notify();
            });
        })
        .detach();
    }

    /// Checks total drive file size (respecting hidden folders) against available disk space
    /// before the user confirms "Download all".
    pub fn check_download_all(&mut self, cx: &mut Context<Self>) {
        self.download_check_gen = self.download_check_gen.wrapping_add(1);
        let gen = self.download_check_gen;
        self.download_check = DownloadCheck::Loading;
        cx.notify();
        let bridge = self.bridge.clone();
        let host = self.host.clone();
        let quota_fallback = self.account.as_ref().map(|a| a.quota_used).unwrap_or(0);
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let estimate = cx
                .background_spawn(async move {
                    let (mut file_count, mut total_bytes) = bridge
                        .as_ref()
                        .and_then(|b| call(b, "drive_stats", json!({})).ok())
                        .map(|reply| {
                            (
                                reply["files"].as_u64().unwrap_or(0),
                                reply["bytes"].as_u64().unwrap_or(0),
                            )
                        })
                        .unwrap_or((0, 0));
                    if total_bytes == 0 && file_count == 0 && quota_fallback > 0 {
                        total_bytes = quota_fallback;
                        file_count = 0;
                    }
                    let disk_free = host.available_disk_space();
                    DownloadEstimate {
                        total_bytes,
                        file_count,
                        disk_free,
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.download_check_gen == gen {
                    this.download_check = DownloadCheck::Ready(estimate);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn clear_download_check(&mut self, cx: &mut Context<Self>) {
        self.download_check_gen = self.download_check_gen.wrapping_add(1);
        if self.download_check != DownloadCheck::Idle {
            self.download_check = DownloadCheck::Idle;
            cx.notify();
        }
    }

    pub fn download_all(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (init_files, init_bytes) = match &self.download_check {
            DownloadCheck::Ready(est) => (est.file_count, est.total_bytes),
            _ => (0, self.account.as_ref().map(|a| a.quota_used).unwrap_or(0)),
        };
        self.download_check_gen = self.download_check_gen.wrapping_add(1);
        self.download_check = DownloadCheck::Idle;
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(TaskProgress::with_totals(init_files, init_bytes));
        self.busy = true;
        self.downloading_all = true;
        self.cancelling_download_all = false;
        self.download_all_cancel = Some(cancel.clone());
        self.op_progress = progress.snapshot();
        self.status = Status::info(t!("status.downloading_all"));
        cx.notify();

        let progress_poll = progress.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
            cx.background_executor().timer(Duration::from_millis(180)).await;
            let snap = progress_poll.snapshot();
            let keep_going = this
                .update(cx, |this, cx| {
                    if !this.downloading_all {
                        return false;
                    }
                    if this.op_progress != snap {
                        this.op_progress = snap;
                        this.update_menu();
                        cx.notify();
                    }
                    true
                })
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        })
        .detach();

        let host = self.host.clone();
        let bridge = self.bridge.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let cancel_bg = cancel.clone();
            let result = cx
                .background_spawn(async move {
                    if init_files == 0 && init_bytes == 0 {
                        if let Some(reply) = bridge.as_ref().and_then(|b| call(b, "drive_stats", json!({})).ok()) {
                            progress.set_totals(
                                reply["files"].as_u64().unwrap_or(0),
                                reply["bytes"].as_u64().unwrap_or(0),
                            );
                        }
                    }
                    let res = host.download_all(&cancel_bg, &progress);
                    let usage = host.local_disk_usage();
                    (res, usage)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let cancelled = cancel.load(Ordering::Relaxed);
                this.busy = false;
                this.downloading_all = false;
                this.cancelling_download_all = false;
                this.download_all_cancel = None;
                this.op_progress = TaskProgressSnapshot::default();
                let (res, usage) = result;
                if let Some((files, used)) = usage {
                    this.disk_usage = DiskUsage::Ready { files, bytes: used };
                }
                this.status = if cancelled {
                    Status::info(t!("status.download_all_cancelled"))
                } else {
                    match res {
                        Ok(bytes) => Status::info(t!("status.downloaded_all", size = human_size(bytes))),
                        Err(e) => Status::error(e),
                    }
                };
                this.update_menu();
                cx.notify();
            });
        })
        .detach();
    }

    /// Cancels an active "Download all" task promptly.
    pub fn cancel_download_all(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.download_all_cancel {
            cancel.store(true, Ordering::Relaxed);
            self.cancelling_download_all = true;
            self.status = Status::info(t!("status.cancelling_download_all"));
            self.update_menu();
            cx.notify();
        }
    }

    /// Returns the detected OneDrive profile currently selected for settings/sync_list
    /// migration (either explicitly chosen by the user, auto-matched for takeover, or
    /// the sole detected profile).
    pub fn selected_migration_drive(&self) -> Option<crate::host::DetectedDrive> {
        let found = self.onedrive.as_ref()?;
        if let Some(idx) = self.setup.selected_drive {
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
        if !self.supports_in_place_takeover {
            return None;
        }
        let found = self.onedrive.as_ref()?;
        if let Some(idx) = self.setup.selected_drive {
            if let Some(drive) = found.drives.get(idx).filter(|d| d.can_take_over_in_place) {
                if self.account.as_ref().is_some_and(|acc| drive_matches_account(drive, acc)) {
                    return Some(drive.clone());
                }
            }
        }
        let library_meta = self
            .library
            .then(|| self.host.data_dir().ok().and_then(|d| bd_ffi::library::load(&d)))
            .flatten();
        match_takeover_drive(&found.drives, self.account.as_ref(), self.library, library_meta.as_ref())
    }

    pub fn toggle_setup(&mut self, change: impl FnOnce(&mut SetupChoices), cx: &mut Context<Self>) {
        change(&mut self.setup);
        cx.notify();
    }

    /// Leaves the onboarding / migration wizard without touching or migrating OneDrive.
    pub fn skip_setup(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.setup.take_over_in_place = false;
        self.setup.stop_onedrive = false;
        self.setup.migrate_folders = false;
        self.setup.import_settings = false;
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
        let mut choices = self.setup;
        if self.secondary {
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
        let current_name = self.folder_name.clone();
        let place_changed = self.place_changed;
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
                    self.folder_name = self.host.folder_name().map(Into::into);
                }
            }
        }
        self.place_changed = false;
        let found = self.onedrive.clone();
        // Only stop OneDrive separately when not already stopped by in-place takeover.
        let stop_onedrive = takeover_drive.is_none()
            && choices.stop_onedrive
            && found.as_ref().is_some_and(|f| f.running || f.autostart);
        let migrate_folders = takeover_drive.is_none()
            && choices.migrate_folders
            && choices.folder
            && !self.library
            && self.supports_profile_migration
            && found.as_ref().is_some_and(|f| !f.redirected.is_empty());
        let account_email = self
            .account
            .as_ref()
            .map(|a| a.email.to_string())
            .filter(|e| !e.is_empty());
        let account_personal = self.account.as_ref().map(|a| a.personal);
        let is_library = self.library;
        let audit_and_copy_unsynced = takeover_drive.is_none()
            && choices.folder
            && !self.secondary
            && !self.library
            && found
                .as_ref()
                .is_some_and(|f| !f.drives.is_empty() && !f.needs_folder_access);
        let mut prefs = (*self.prefs).clone();
        if self.bridge.is_none() {
            // Demo mode: complete the wizard cleanly without touching the host OS.
            self.settings.onboarded = true;
            self.settings.save();
            if let Some(drive) = takeover_drive {
                self.takeover_active = true;
                self.onedrive_stopped = true;
                self.folder_name = Some(drive.label.clone().into());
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
                self.onedrive_stopped = true;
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
                    call(&bridge, "set_prefs", json!({ "prefs": prefs }))?;
                }
                let launch = if choices.launch_at_login {
                    host.set_launch_at_login(true).unwrap_or(false)
                } else {
                    host.launch_at_login()
                };
                // Phase 2: enumerate the full remote tree into SQLite while OneDrive is still untouched.
                let first_read = call(&bridge, "refresh", json!({}))?;
                // Import Linux `sync_list` selective sync exclusions into `Prefs.hidden_folders`
                // now that `state.db` holds the remote folder tree.
                #[cfg(target_os = "linux")]
                if choices.import_settings {
                    if let Some(sync_list_path) = selected_drive.as_ref().and_then(|d| d.sync_list.as_ref()) {
                        let account_label = account_email.as_deref().unwrap_or("linux");
                        let hidden_ids = crate::onedrive_linux::resolve_sync_list_from_file(
                            &bridge,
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
                            call(&bridge, "set_prefs", json!({ "prefs": prefs }))?;
                        }
                    }
                }
                let mut synced_items = first_read["upserted"].as_u64().unwrap_or(0);
                if synced_items == 0 {
                    if let Ok(stats) = call(&bridge, "drive_stats", json!({})) {
                        synced_items =
                            stats["files"].as_u64().unwrap_or(0) + stats["folders"].as_u64().unwrap_or(0);
                    }
                }
                // Re-fetch account metadata from Graph and re-verify identity before any in-place takeover.
                let loaded_account = call(&bridge, "account", json!({}))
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
                        &bridge,
                        &mut prefs,
                        found,
                        effective_email.as_deref(),
                        effective_personal,
                    );
                }
                let takeover_verified = takeover_drive
                    .as_ref()
                    .is_some_and(|drive| loaded_account.as_ref().is_some_and(|acc| drive_matches_account(drive, acc)));
                let mut takeover_notice = match apply_setup_folder(
                    host.as_ref(),
                    choices.folder,
                    takeover_drive.as_ref(),
                    loaded_account.as_ref(),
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
                // by QuickXorHash against state.db and copy confirmed unsynced files into
                // the mounted BetterDrive domain without altering source files.
                let mut audited_counts: Vec<(std::path::PathBuf, u64)> = Vec::new();
                if audit_and_copy_unsynced {
                    if let Ok(account_data_dir) = host.data_dir() {
                        if let Ok(audit_results) = host.audit_onedrive_unsynced(&account_data_dir) {
                            let mut total_copied = 0u64;
                            for (drive_folder, unsynced_paths) in audit_results {
                                audited_counts.push((drive_folder.clone(), unsynced_paths.len() as u64));
                                if !choices.copy_unsynced_files || unsynced_paths.is_empty() || is_library {
                                    continue;
                                }
                                let matches_account = found
                                    .as_ref()
                                    .and_then(|f| f.drives.iter().find(|d| d.folder == drive_folder))
                                    .is_some_and(|d| {
                                        if d.kind == Some(crate::host::DetectedDriveKind::SharePointLibrary) {
                                            return false;
                                        }
                                        match effective_personal {
                                            Some(true) => d.kind == Some(crate::host::DetectedDriveKind::Personal),
                                            Some(false) => d.kind == Some(crate::host::DetectedDriveKind::Business),
                                            None => true,
                                        }
                                    });
                                if matches_account {
                                    if let Ok(copied) = host.copy_onedrive_unsynced(&drive_folder, &unsynced_paths) {
                                        total_copied += copied;
                                    }
                                }
                            }
                            if total_copied > 0 && takeover_notice.is_none() {
                                takeover_notice = Some(
                                    t!("status.unsynced_copied", count = total_copied).into_owned(),
                                );
                            }
                        }
                    }
                }
                // Migrate Windows profile folders AFTER the BetterDrive folder is ready
                // and BEFORE stopping OneDrive so Explorer stops touching OneDrive's root.
                let migrate_result: Option<Result<MigrationReport, String>> = if migrate_folders {
                    match (host.data_dir(), host.folder_path()) {
                        (Ok(account_data_dir), Some(folder)) => Some(host.migrate_profile_folders(
                            &account_data_dir,
                            &folder,
                            effective_email.as_deref(),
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
                let saved = call(&bridge, "prefs", json!({}))?;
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
                    onedrive_err,
                    onedrive_kept_running,
                    synced_items,
                })
            },
            |this, outcome| this.apply_setup_outcome(outcome),
        );
    }

    fn sync_host_takeover_state(&mut self, snapshot: HostTakeoverSnapshot) {
        self.folder_enabled = self.host.folder_enabled().or(self.folder_enabled);
        self.folder_name = self.host.folder_name().map(Into::into);
        self.folder_place = place_of(self.host.as_ref());
        self.onedrive_refresh.supersede();
        self.onedrive = snapshot.onedrive;
        self.onedrive_stopped = snapshot.onedrive_stopped;
        self.takeover_active = snapshot.takeover_active;
    }

    fn apply_setup_outcome(&mut self, outcome: SetupOutcome) -> Status {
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
                    self.account = Some(account);
                }
                self.launch_at_login = launch;
                self.prefs = Arc::new(prefs);
                self.sync_host_takeover_state(host_state);
                self.migrated_folders = migrated_folders;
                self.last_sync = Some(now());
                if !self.secondary {
                    self.host.take_sync_links();
                }
                let outcome = format_migration_outcome(
                    migrate_result.as_ref(),
                    onedrive_err.as_deref(),
                    onedrive_kept_running,
                );
                if let Some(err) = outcome.error {
                    self.notice = Some(Status::error(err));
                } else if let Some(msg) = takeover_notice {
                    self.notice = Some(Status::info(msg));
                }
                let notify_title = if self.library {
                    let name = self
                        .folder_name
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .or_else(|| {
                            self.account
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

    pub fn open_login_items(&self) {
        self.host.open_login_items();
    }

    /// Where an item of OneDrive is on this computer.
    pub fn local_path(&self, what: &str) -> Option<std::path::PathBuf> {
        resolve_local_path(self.host.folder_path(), what)
    }

    /// Says what a file's menu did, for a few seconds.
    pub(crate) fn bridge(&self) -> Option<Arc<Bridge>> {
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
        self.notice = Some(notice);
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            let _ = this.update(cx, |this, cx| {
                // A later notice stays its own five seconds.
                if this.notice.as_ref().is_some_and(|shown| shown.text == text) {
                    this.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Opens a file or a folder of the BetterDrive folder.
    pub fn open_item(&mut self, what: &str, cx: &mut Context<Self>) {
        if !bd_model::names::is_safe_relative_path(what) {
            return;
        }
        if self.host.open_item(what) {
            return;
        }
        if let Some(path) = self.local_path(what) {
            cx.open_with_system(&path);
        }
    }

    /// Opens a synced Office document with native AutoSave (`ms-word:`, `ms-excel:`,
    /// `ms-powerpoint:`), falling back cleanly to opening the local file or reporting an error.
    pub fn open_office_item(&mut self, what: &str, cx: &mut Context<Self>) {
        if !bd_model::names::is_safe_relative_path(what) {
            return;
        }
        let name = what.rsplit('/').next().unwrap_or(what);
        if bd_ffi::office_integration::core::office_uri_scheme(name).is_none() {
            self.open_item(what, cx);
            return;
        }
        let Some(bridge) = self.bridge.clone() else {
            self.open_item(what, cx);
            return;
        };
        let path = what.to_owned();
        let req_path = path.clone();
        let filename = name.to_owned();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let reply = cx
                .background_spawn(async move { call(&bridge, "web_url", json!({ "path": req_path })) })
                .await;
            let _ = this.update(cx, |this, cx| match reply {
                Ok(reply) => match reply["url"].as_str().filter(|u| is_safe_https_url(u)) {
                    Some(url) => {
                        if let Some(office_uri) =
                            bd_ffi::office_integration::core::build_office_open_uri(url, &filename)
                        {
                            if !this.host.open_office_item(&path, &office_uri, url) {
                                cx.open_url(&office_uri);
                            }
                        } else {
                            cx.open_url(url);
                        }
                    }
                    None => this.open_item(&path, cx),
                },
                Err(e) => {
                    if this.local_path(&path).is_some_and(|p| p.exists()) {
                        this.open_item(&path, cx);
                    } else {
                        this.tell(Status::error(e), cx);
                    }
                }
            });
        })
        .detach();
    }

    /// Shows an item in the file manager.
    pub fn reveal_item(&mut self, what: &str, cx: &mut Context<Self>) {
        if !bd_model::names::is_safe_relative_path(what) {
            return;
        }
        if self.host.reveal_item(what) {
            return;
        }
        if let Some(path) = self.local_path(what) {
            cx.reveal_path(&path);
        }
    }

    pub fn copy_item_path(&mut self, what: &str, cx: &mut Context<Self>) {
        if let Some(path) = self.local_path(what) {
            cx.write_to_clipboard(ClipboardItem::new_string(path.display().to_string()));
            self.tell(Status::info(t!("item.path_copied")), cx);
        }
    }

    /// Asks the engine for an address of the item, off the main thread.
    fn item_address(
        &mut self,
        op: &'static str,
        what: &str,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, String, Option<String>, &mut Context<Self>) + 'static,
    ) {
        let Some(bridge) = self.bridge.clone() else {
            return self.tell(Status::error(t!("error.engine_unavailable")), cx);
        };
        let path = what.to_owned();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let reply = cx
                .background_spawn(async move { call(&bridge, op, json!({ "path": path })) })
                .await;
            let _ = this.update(cx, |this, cx| match reply {
                Ok(reply) => match reply["url"].as_str().filter(|u| !u.is_empty()) {
                    Some(url) => {
                        let scope = reply["scope"].as_str().map(str::to_owned);
                        then(this, url.to_owned(), scope, cx);
                    }
                    None => this.tell(Status::error(t!("error.engine_unavailable")), cx),
                },
                Err(e) => this.tell(Status::error(e), cx),
            });
        })
        .detach();
    }

    /// Opens the item on the OneDrive website.
    pub fn view_online(&mut self, what: &str, cx: &mut Context<Self>) {
        self.item_address("web_url", what, cx, |this, url, _, cx| {
            if is_safe_https_url(&url) {
                cx.open_url(&url);
            } else {
                this.tell(Status::error(t!("error.engine_unavailable")), cx);
            }
        });
    }

    /// Puts a view-only sharing link of the item in the clipboard.
    pub fn copy_share_link(&mut self, what: &str, cx: &mut Context<Self>) {
        self.item_address("share_link", what, cx, |this, url, scope, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(url));
            let msg = if scope.as_deref() == Some("organization") {
                t!("item.link_copied_org")
            } else {
                t!("item.link_copied")
            };
            this.tell(Status::info(msg), cx);
        });
    }

    /// Removes the local copy of one file; it downloads again when opened.
    pub fn free_item(&mut self, what: &str, cx: &mut Context<Self>) {
        let Some(path) = self.local_path(what) else { return };
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let freed = cx.background_spawn(async move { host.free_file(&path) }).await;
            let _ = this.update(cx, |this, cx| {
                let freed_any = matches!(freed, Ok(b) if b > 0);
                let notice = match freed {
                    Ok(0) => Status::info(t!("item.nothing_to_free")),
                    Ok(bytes) => Status::info(t!("item.freed", size = human_size(bytes))),
                    Err(e) => Status::error(e),
                };
                if freed_any {
                    this.refresh_disk_usage(cx);
                }
                this.tell(notice, cx);
            });
        })
        .detach();
    }

    pub fn copy_logs(&mut self, entries: &[bd_activity::LogEntry], cx: &mut Context<Self>) {
        let mut out = String::new();
        for entry in entries.iter().rev() {
            let secs = (entry.time_ms / 1000) as i64;
            let millis = entry.time_ms % 1000;
            let ts = chrono::DateTime::from_timestamp(secs, (millis * 1_000_000) as u32)
                .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S%.3f").to_string())
                .unwrap_or_default();
            let lvl = match entry.level {
                bd_activity::LogLevel::Info => "INFO",
                bd_activity::LogLevel::Warn => "WARN",
                bd_activity::LogLevel::Error => "ERR ",
            };
            if entry.account.is_empty() {
                out.push_str(&format!("{ts} [{lvl}] [{}] {}\n", entry.area, entry.message));
            } else {
                out.push_str(&format!(
                    "{ts} [{lvl}] [{} · {}] {}\n",
                    entry.area, entry.account, entry.message
                ));
            }
        }
        cx.write_to_clipboard(ClipboardItem::new_string(out));
        self.show_notice(t!("logs.copied"), cx);
    }

    /// Gives the folder another name in the file manager.
    /// Asks where the folder should be, with the system's own dialog.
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
                        this.folder_place = place_of(this.host.as_ref());
                        this.place_changed = true;
                        this.status = this.idle_status();
                    }
                    Err(e) => this.status = Status::error(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Number of active OneDrive migration warnings (running/autostarting OneDrive
    /// and/or Windows profile folders still redirected into the old OneDrive folder).
    pub fn onedrive_warning_count(&self) -> usize {
        onedrive_warning_count(self.onedrive.as_ref(), self.supports_profile_migration)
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
                        this.onedrive = found;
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
        if self.secondary {
            return;
        }
        let Some(token) = self.onedrive_refresh.try_begin() else {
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
                if !this.onedrive_refresh.finish(token) {
                    return;
                }
                if this.onedrive != found
                    || this.onedrive_stopped != stopped
                    || this.takeover_active != takeover
                    || this.migrated_folders != migrated
                {
                    this.onedrive = found;
                    this.onedrive_stopped = stopped;
                    this.takeover_active = takeover;
                    this.migrated_folders = migrated;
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
                Ok((
                    host.find_onedrive_status(),
                    host.onedrive_stopped(),
                    host.migrated_folders(),
                ))
            },
            |this, (onedrive, stopped, migrated)| {
                this.onedrive_refresh.supersede();
                this.onedrive = onedrive;
                this.onedrive_stopped = stopped;
                this.migrated_folders = migrated;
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
        let active_takeover = self.takeover_active;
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
                    host.find_onedrive_status(),
                    host.onedrive_stopped(),
                    host.takeover_active(),
                    host.migrated_folders(),
                ))
            },
            |this, (onedrive, stopped, takeover, migrated)| {
                this.onedrive_refresh.supersede();
                this.onedrive = onedrive;
                this.onedrive_stopped = stopped;
                this.takeover_active = takeover;
                this.folder_enabled = this.host.folder_enabled().or(this.folder_enabled);
                this.migrated_folders = migrated;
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
                    host.find_onedrive_status(),
                    host.onedrive_stopped(),
                    host.migrated_folders(),
                ))
            },
            |this, (report, onedrive, stopped, migrated)| {
                this.onedrive_refresh.supersede();
                this.onedrive = onedrive;
                this.onedrive_stopped = stopped;
                this.migrated_folders = migrated;
                let outcome = format_migration_outcome(Some(&Ok(report)), None, false);
                if let Some(err) = outcome.error {
                    this.notice = Some(Status::error(err));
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
                    host.find_onedrive_status(),
                    host.onedrive_stopped(),
                    host.migrated_folders(),
                ))
            },
            |this, (restored, onedrive, stopped, migrated)| {
                this.onedrive_refresh.supersede();
                this.onedrive = onedrive;
                this.onedrive_stopped = stopped;
                this.migrated_folders = migrated;
                if restored.is_empty() {
                    return this.idle_status().text.to_string();
                }
                t!("status.folders_restored", folders = format_profile_folders(&restored)).into_owned()
            },
        );
    }

    pub fn set_notifications(&mut self, change: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
        change(&mut self.settings);
        self.settings.save();
        cx.notify();
    }

    /// Opens the storage page of the account in the browser.
    pub fn manage_storage(&self, cx: &mut Context<Self>) {
        cx.open_url("https://onedrive.live.com/?v=managestorage");
    }

    pub fn open_url(&self, url: &str, cx: &mut Context<Self>) {
        if is_safe_https_url(url) {
            cx.open_url(url);
        }
    }

    /// Shows the BetterDrive folder in the file manager.
    pub fn open_folder(&mut self, cx: &mut Context<Self>) {
        if self.host.open_folder() {
            return;
        }
        if let Some(folder) = self.host.folder_path() {
            cx.open_with_system(&folder);
        }
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if !self.signed_in || !self.settings.onboarded || self.prefs.paused || self.busy {
            return;
        }
        self.watch_read(false, cx);
        self.run(
            t!("status.reading").into_owned(),
            cx,
            |bridge, host| read_remote(engine(bridge)?.as_ref(), host.as_ref()),
            |this, read| {
                this.last_sync = Some(now());
                read_summary(read)
            },
        );
    }

    pub fn clear_refusals(&mut self, cx: &mut Context<Self>) {
        if let Some(bridge) = &self.bridge {
            let _ = call(bridge, "clear_refusals", json!({}));
        }
        self.refusals.clear();
        self.last_refusal_sig = None;
        self.update_menu();
        cx.notify();
    }

    pub fn set_launch_at_login(&mut self, wanted: bool, cx: &mut Context<Self>) {
        match self.host.set_launch_at_login(wanted) {
            Ok(state) => self.launch_at_login = state,
            Err(e) => self.status = Status::error(e),
        }
        cx.notify();
    }

    pub fn check_updates(&mut self, cx: &mut Context<Self>) {
        if self.host.updates_available() {
            self.host.check_updates();
        } else if self.host.manual_updates() {
            if self.updating {
                // Expedite an already-downloaded update that is waiting for idle transfers.
                self.update_asked = true;
                cx.notify();
            } else {
                self.look_for_update(true, cx);
            }
        }
    }

    /// Looks at the project's releases for a newer version. `asked`: the
    /// person clicked, so the answer is shown either way and the page opens.
    fn look_for_update(&mut self, asked: bool, cx: &mut Context<Self>) {
        let Some(bridge) = self.bridge.clone() else { return };
        if self.checking_updates {
            if asked {
                self.update_asked = true;
            }
            return;
        }
        self.checking_updates = true;
        if asked {
            // A download already under way is installed without waiting.
            self.update_asked = true;
            if !self.updating {
                self.update_note = Some(Status::info(t!("status.update_checking")));
            }
            cx.notify();
        }
        // `BD_VERSION=0.1.0` makes this copy take itself for an older one,
        // to try an update without waiting for the next release.
        let current = std::env::var("BD_VERSION").unwrap_or_else(|_| self.version.to_string());
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let reply = cx
                .background_spawn(async move { call(&bridge, "latest_release", json!({ "repo": crate::REPOSITORY })) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.checking_updates = false;
                match reply {
                    Ok(release) => {
                        let version = release["version"].as_str().unwrap_or_default().to_string();
                        if bd_ffi::is_newer(&version, &current) {
                            let line = t!("status.update_available", version = version).into_owned();
                            // The file this copy can install by itself, with
                            // the checksum and detached Ed25519 signature its
                            // release publishes. If the release lacks a `.sig`
                            // asset, skip automatic installation and fall back
                            // to manual notification.
                            let file = this
                                .host
                                .update_file()
                                .and_then(|ending| select_update_asset(&release, ending));
                            this.new_version = Some(version.clone().into());
                            match file {
                                Some(file) => this.install_update(version, file, asked, cx),
                                None => {
                                    if asked {
                                        if let Some(page) = release["page"].as_str().filter(|u| is_safe_https_url(u)) {
                                            cx.open_url(page);
                                        }
                                    } else {
                                        this.host.notify("BetterDrive", &line);
                                    }
                                    this.update_note = Some(Status::info(line.clone()));
                                    if !this.busy {
                                        this.status = Status::info(line);
                                    }
                                }
                            }
                        } else if asked {
                            this.update_note = Some(Status::info(t!("status.up_to_date")));
                        }
                    }
                    Err(e) if asked => this.update_note = Some(Status::error(e)),
                    Err(_) => {}
                }
                if !this.updating {
                    this.update_asked = false;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Downloads the new version, checks it, then installs it and restarts
    /// the app. Not asked for by a click: waits until nothing is in progress.
    fn install_update(
        &mut self,
        version: String,
        asset: UpdateAsset,
        asked: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(bridge) = self.bridge.clone() else { return };
        if self.updating {
            return;
        }
        self.updating = true;
        self.update_asked |= asked;
        self.update_note = Some(Status::info(t!("status.update_downloading", version = version.clone())));
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let request = json!({
                "repo": crate::REPOSITORY,
                "name": asset.name,
                "url": asset.url,
                "digest": asset.digest,
                "sig_url": asset.sig_url,
            });
            let downloaded = cx
                .background_spawn(async move { call(&bridge, "download_update", request) })
                .await
                .and_then(|reply| {
                    reply["path"]
                        .as_str()
                        .map(std::path::PathBuf::from)
                        .ok_or_else(|| t!("error.engine_unavailable").into_owned())
                });
            // Transfers in progress are left to finish, for up to an hour.
            // Never force-quit mid-transfer if the user did not explicitly ask to install now.
            if downloaded.is_ok() {
                let mut ready_to_install = false;
                for _ in 0..360 {
                    let quiet = bd_activity::snapshot().running.is_empty();
                    let go = this
                        .update(cx, |this, cx| {
                            if this.update_asked || (quiet && !this.busy) {
                                return true;
                            }
                            let waiting = t!("status.update_waiting", version = version.clone());
                            this.update_note = Some(Status::info(waiting));
                            cx.notify();
                            false
                        })
                        .unwrap_or(false);
                    if go {
                        ready_to_install = true;
                        break;
                    }
                    cx.background_executor().timer(Duration::from_secs(10)).await;
                }
                if !ready_to_install {
                    let _ = this.update(cx, |this, cx| {
                        this.updating = false;
                        this.update_asked = false;
                        this.update_note = Some(Status::info(t!("status.update_ready_manual", version = version)));
                        cx.notify();
                    });
                    return;
                }
            }
            let host = this.update(cx, |this, _| this.host.clone()).ok();
            let installed = match (downloaded, host) {
                (Ok(file), Some(host)) => cx.background_spawn(async move { host.install_update(&file) }).await,
                (Err(e), _) => Err(e),
                (Ok(_), None) => return,
            };
            let _ = this.update(cx, |this, cx| match installed {
                Ok(()) => {
                    let line = t!("status.update_installing", version = version).into_owned();
                    this.host.notify("BetterDrive", &line);
                    this.update_note = Some(Status::info(line.clone()));
                    this.status = Status::info(line);
                    cx.notify();
                    cx.quit();
                }
                Err(e) => {
                    this.updating = false;
                    this.update_asked = false;
                    this.update_note = Some(Status::error(e));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Records the appearance choice. Applying it to the windows is the caller's job.
    pub fn set_appearance(&mut self, appearance: Appearance, cx: &mut Context<Self>) {
        self.settings.appearance = appearance;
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct UpdateAsset {
    name: String,
    url: String,
    digest: String,
    sig_url: String,
}

/// Finds the release asset matching `ending` together with its detached
/// `<name>.sig` Ed25519 signature asset. Returns `None` if either asset or
/// required metadata is missing so callers fall back to manual notification.
fn select_update_asset(release: &serde_json::Value, ending: &str) -> Option<UpdateAsset> {
    let assets = release["assets"].as_array()?;
    let asset = assets.iter().find(|a| {
        a["name"]
            .as_str()
            .is_some_and(|name| name.to_lowercase().ends_with(ending))
    })?;
    let name = asset["name"].as_str().filter(|s| !s.is_empty())?;
    let url = asset["url"].as_str().filter(|s| !s.is_empty())?;
    let digest = asset["digest"].as_str().filter(|s| !s.is_empty())?;
    let sig_name = format!("{name}.sig");
    let sig_asset = assets.iter().find(|a| {
        a["name"]
            .as_str()
            .is_some_and(|n| n.eq_ignore_ascii_case(&sig_name))
    })?;
    let sig_url = sig_asset["url"].as_str().filter(|s| !s.is_empty())?;
    Some(UpdateAsset {
        name: name.to_owned(),
        url: url.to_owned(),
        digest: digest.to_owned(),
        sig_url: sig_url.to_owned(),
    })
}

fn update_check_delay(base: Duration, max_jitter: Duration) -> Duration {
    use std::hash::{BuildHasher as _, Hasher as _};
    let max_secs = max_jitter.as_secs();
    if max_secs == 0 {
        return base;
    }
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    let jitter_secs = hasher.finish() % (max_secs + 1);
    base + Duration::from_secs(jitter_secs)
}

/// Pure matching logic for selecting the detected OneDrive or SharePoint root
/// eligible for safe in-place takeover for a given account or SharePoint library.
///
/// Personal and Business accounts require strict Graph-to-local identity verification
/// via [`drive_matches_account`] (failing closed when identity is absent or conflicting).
pub(crate) fn match_takeover_drive(
    drives: &[crate::host::DetectedDrive],
    account: Option<&Account>,
    is_library: bool,
    library_meta: Option<&bd_ffi::library::Library>,
) -> Option<crate::host::DetectedDrive> {
    if is_library {
        let lib = library_meta?;
        let candidates: Vec<&crate::host::DetectedDrive> = drives
            .iter()
            .filter(|d| {
                d.can_take_over_in_place && d.kind == Some(crate::host::DetectedDriveKind::SharePointLibrary)
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        // 1. Match by SharePoint ListId GUID.
        if !lib.list_id.is_empty() {
            if let Some(exact) = candidates.iter().find(|d| {
                d.list_id
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(&lib.list_id))
            }) {
                return Some((*exact).clone());
            }
        }
        // 2. Match by normalized webUrl.
        if !lib.web_url.is_empty() {
            let target = lib.web_url.trim_end_matches('/').to_lowercase();
            if let Some(exact) = candidates.iter().find(|d| {
                d.web_url
                    .as_deref()
                    .map(|u| u.trim_end_matches('/').to_lowercase())
                    .is_some_and(|u| {
                        u == target || u.starts_with(&format!("{target}/")) || target.starts_with(&format!("{u}/"))
                    })
            }) {
                return Some((*exact).clone());
            }
        }
        // 3. Match by title + owning email.
        if !lib.title.is_empty() {
            if let Some(exact) = candidates.iter().find(|d| {
                d.label.eq_ignore_ascii_case(&lib.title)
                    && (lib.email.is_empty()
                        || d.email
                            .as_deref()
                            .is_none_or(|e| e.eq_ignore_ascii_case(&lib.email)))
            }) {
                return Some((*exact).clone());
            }
        }
        return None;
    }

    let account = account?;
    drives.iter().find(|d| drive_matches_account(d, account)).cloned()
}

fn resolve_local_path(base: Option<std::path::PathBuf>, what: &str) -> Option<std::path::PathBuf> {
    let base = base?;
    bd_model::names::safe_join(&base, what)
}

fn is_safe_https_url(url: &str) -> bool {
    bd_ffi::is_valid_https_url(url)
}

struct HostTakeoverSnapshot {
    onedrive: Option<OneDriveFound>,
    onedrive_stopped: bool,
    takeover_active: bool,
}

impl HostTakeoverSnapshot {
    fn capture(host: &dyn Host) -> Self {
        Self {
            onedrive: host.find_onedrive_status(),
            onedrive_stopped: host.onedrive_stopped(),
            takeover_active: host.takeover_active(),
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum SetupOutcome {
    Completed {
        launch: bool,
        loaded_account: Option<Account>,
        prefs: Prefs,
        host_state: HostTakeoverSnapshot,
        migrated_folders: Vec<String>,
        takeover_notice: Option<String>,
        migrate_result: Option<Result<MigrationReport, String>>,
        onedrive_err: Option<String>,
        onedrive_kept_running: bool,
        synced_items: u64,
    },
    TakeoverFailed {
        error: String,
        host_state: HostTakeoverSnapshot,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MatchState {
    Matched,
    Conflicted,
    Absent,
}

fn normalize_guid(raw: &str) -> Option<String> {
    let cleaned = raw
        .trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .trim()
        .to_ascii_lowercase();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn normalize_personal_cid_opt(raw: &str) -> Option<String> {
    let cid = bd_ffi::office_integration::core::normalize_personal_cid(raw);
    (!cid.is_empty()).then_some(cid)
}

fn extract_query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k.eq_ignore_ascii_case(key) && !v.trim().is_empty()).then_some(v.trim())
    })
}

/// Normalizes a OneDrive `webUrl` / `UrlNamespace` / `ServiceEndpointUri` for strict
/// Graph-to-local identity comparison.
///
/// Handles trailing slashes, case differences, percent-encoding, legacy `d.docs.live.net`
/// vs `my.microsoftpersonalcontent.com` vs `onedrive.live.com?cid=...` personal namespaces,
/// and SharePoint `/personal/<user>/Documents` vs `/personal/<user>` vs `/_api` suffixes.
fn normalize_web_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_frag = trimmed.split('#').next().unwrap_or(trimmed).trim();
    let (before_query, query) = match without_frag.split_once('?') {
        Some((base, q)) => (base, Some(q)),
        None => (without_frag, None),
    };
    let rest = before_query
        .strip_prefix("https://")
        .or_else(|| before_query.strip_prefix("HTTPS://"))
        .or_else(|| before_query.strip_prefix("http://"))
        .or_else(|| before_query.strip_prefix("HTTP://"))
        .or_else(|| {
            let (scheme, after) = before_query.split_once("://")?;
            (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")).then_some(after)
        })?;
    let (host_raw, path_raw) = match rest.split_once('/') {
        Some((h, p)) => (h, p),
        None => (rest, ""),
    };
    let host = host_raw.trim().to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }

    if host == "d.docs.live.net" {
        let first_seg = path_raw.split('/').find(|s| !s.is_empty())?;
        let cid = normalize_personal_cid_opt(first_seg)?;
        return Some(format!("https://d.docs.live.net/{cid}"));
    }

    if host == "my.microsoftpersonalcontent.com" {
        let mut segs = path_raw.split('/').filter(|s| !s.is_empty());
        let first = segs.next()?;
        if first.eq_ignore_ascii_case("personal") {
            let cid_seg = segs.next()?;
            let cid = normalize_personal_cid_opt(cid_seg)?;
            return Some(format!("https://d.docs.live.net/{cid}"));
        }
    }

    if host == "onedrive.live.com" {
        let cid_raw = extract_query_param(query?, "cid")?;
        let cid = normalize_personal_cid_opt(cid_raw)?;
        return Some(format!("https://d.docs.live.net/{cid}"));
    }

    let decoded = bd_ffi::office_integration::core::normalize_url_namespace(before_query);
    let mut normalized = decoded.trim_end_matches('/').to_ascii_lowercase();
    if let Some(after_scheme) = normalized.strip_prefix("http://") {
        normalized = format!("https://{after_scheme}");
    }
    for suffix in ["/_api/v2.0", "/_api"] {
        if let Some(stripped) = normalized.strip_suffix(suffix) {
            normalized = stripped.to_owned();
            break;
        }
    }
    if let Some(after_host) = normalized.strip_prefix(&format!("https://{host}/")) {
        let segs: Vec<&str> = after_host.split('/').filter(|s| !s.is_empty()).collect();
        if segs.len() == 3 && segs[0] == "personal" && segs[2] == "documents" {
            normalized = format!("https://{host}/personal/{}", segs[1]);
        }
    }
    (!normalized.is_empty()).then_some(normalized)
}

fn personal_cid_from_web_url(raw: &str) -> Option<String> {
    let normalized = normalize_web_url(raw)?;
    normalized
        .strip_prefix("https://d.docs.live.net/")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn drive_matches_account(drive: &crate::host::DetectedDrive, account: &Account) -> bool {
    if !drive.can_take_over_in_place || drive.kind == Some(crate::host::DetectedDriveKind::SharePointLibrary) {
        return false;
    }
    let wanted_kind = if account.personal {
        crate::host::DetectedDriveKind::Personal
    } else {
        crate::host::DetectedDriveKind::Business
    };
    if drive.kind.is_some_and(|k| k != wanted_kind) {
        return false;
    }

    let drive_id_match = match (
        account.drive_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        drive.drive_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(a), Some(d)) => {
            let equal = if account.personal {
                normalize_personal_cid_opt(a) == normalize_personal_cid_opt(d)
            } else {
                a == d
            };
            if equal {
                MatchState::Matched
            } else {
                MatchState::Conflicted
            }
        }
        _ => MatchState::Absent,
    };

    let cid_match = if account.personal {
        let acc_cid = account
            .drive_id
            .as_deref()
            .and_then(normalize_personal_cid_opt)
            .or_else(|| account.web_url.as_deref().and_then(personal_cid_from_web_url));
        let drv_cid = drive.cid.as_deref().and_then(normalize_personal_cid_opt);
        match (acc_cid, drv_cid) {
            (Some(a), Some(d)) if a == d => MatchState::Matched,
            (Some(_), Some(_)) => MatchState::Conflicted,
            _ => MatchState::Absent,
        }
    } else {
        MatchState::Absent
    };

    let tenant_match = match (
        account.tenant_id.as_deref().and_then(normalize_guid),
        drive.tenant_id.as_deref().and_then(normalize_guid),
    ) {
        (Some(a), Some(d)) if a == d => MatchState::Matched,
        (Some(_), Some(_)) => MatchState::Conflicted,
        _ => MatchState::Absent,
    };

    let web_url_match = match (
        account.web_url.as_deref().and_then(normalize_web_url),
        drive.web_url.as_deref().and_then(normalize_web_url),
    ) {
        (Some(a), Some(d)) if a == d => MatchState::Matched,
        (Some(_), Some(_)) => MatchState::Conflicted,
        _ => MatchState::Absent,
    };

    let email_match = match (
        Some(account.email.trim()).filter(|s| !s.is_empty()),
        drive.email.as_deref().map(str::trim).filter(|s| !s.is_empty()),
    ) {
        (Some(a), Some(d)) if a.eq_ignore_ascii_case(d) => MatchState::Matched,
        (Some(_), Some(_)) => MatchState::Conflicted,
        _ => MatchState::Absent,
    };

    if matches!(drive_id_match, MatchState::Conflicted)
        || matches!(cid_match, MatchState::Conflicted)
        || matches!(tenant_match, MatchState::Conflicted)
        || matches!(web_url_match, MatchState::Conflicted)
    {
        return false;
    }

    // A differing email rejects the candidate unless Business tenant_id + web_url both match
    // (covering UPN vs. email alias differences).
    let business_alias_verified = !account.personal
        && matches!(tenant_match, MatchState::Matched)
        && matches!(web_url_match, MatchState::Matched);
    if matches!(email_match, MatchState::Conflicted) && !business_alias_verified {
        return false;
    }

    // Fail closed: require at least one strong user-level identifier match.
    // (`tenant_id` alone is shared across all users in a tenant and is never sufficient.)
    matches!(drive_id_match, MatchState::Matched)
        || matches!(cid_match, MatchState::Matched)
        || matches!(web_url_match, MatchState::Matched)
        || matches!(email_match, MatchState::Matched)
}

/// Selects the unique detected OneDrive root that passes strict Graph-to-local identity
/// verification against `account`. Fails closed (`None`) when `account` is absent or when
/// local identity metadata is missing, unreadable, or conflicting.
#[cfg(test)]
pub(crate) fn select_matching_takeover_drive(
    account: Option<&Account>,
    found: Option<&OneDriveFound>,
    secondary: bool,
    library: bool,
    supports_in_place_takeover: bool,
) -> Option<crate::host::DetectedDrive> {
    if secondary || library || !supports_in_place_takeover {
        return None;
    }
    let account = account?;
    let found = found?;
    found
        .drives
        .iter()
        .find(|d| drive_matches_account(d, account))
        .cloned()
}

/// Executes the folder setup step of `finish_setup`, re-verifying the takeover candidate
/// against freshly loaded Graph `account` metadata before calling `host.take_over_onedrive_folder`.
fn apply_setup_folder(
    host: &dyn Host,
    enable_folder: bool,
    takeover_candidate: Option<&crate::host::DetectedDrive>,
    loaded_account: Option<&Account>,
) -> Result<Option<String>, String> {
    let verified_drive = takeover_candidate
        .filter(|drive| loaded_account.is_some_and(|acc| drive_matches_account(drive, acc)));
    if let Some(drive) = verified_drive {
        // In-place takeover is explicit: if it fails, surface the error directly
        // instead of silently creating a duplicate side-by-side folder.
        let account_data_dir = host.data_dir()?;
        let summary = host.take_over_onedrive_folder(&drive.folder, &account_data_dir)?;
        Ok(Some(
            t!(
                "status.takeover_done",
                folder = drive.label,
                size = human_size(summary.hydrated_kept_bytes),
                pins = summary.pins_restored
            )
            .into_owned(),
        ))
    } else if enable_folder {
        host.set_folder(true)?;
        Ok(None)
    } else {
        Ok(None)
    }
}

/// Counts active OneDrive migration warnings:
/// - +1 when official OneDrive is running or configured to start automatically
/// - +1 when Windows profile folders (Desktop, Documents, …) still point to OneDrive
pub fn onedrive_warning_count(onedrive: Option<&OneDriveFound>, supports_profile_migration: bool) -> usize {
    let Some(found) = onedrive else {
        return 0;
    };
    let mut count = 0;
    if found.running || found.autostart {
        count += 1;
    }
    if supports_profile_migration && !found.redirected.is_empty() {
        count += 1;
    }
    count
}

/// Whether the Overview OneDrive migration warning card should be shown.
/// Hidden when dismissed for the current session or when no warnings are active.
pub fn show_overview_onedrive_card(
    onedrive: Option<&OneDriveFound>,
    supports_profile_migration: bool,
    dismissed: bool,
) -> bool {
    !dismissed && onedrive_warning_count(onedrive, supports_profile_migration) > 0
}

/// Whether the dedicated Settings "OneDrive migration" section should be shown.
pub fn show_settings_onedrive_section(
    onedrive: Option<&OneDriveFound>,
    takeover_active: bool,
    supports_profile_migration: bool,
    migrated_folders: &[String],
) -> bool {
    onedrive.is_some() || takeover_active || (supports_profile_migration && !migrated_folders.is_empty())
}

/// Resolves account-scoped selective sync folder exclusions to OneDrive item IDs
/// via the engine bridge and persists them into `prefs.hidden_folders`.
///
/// Unresolved folder names, stale IDs, or non-folder items are silently skipped so
/// onboarding never fails due to outdated OneDrive settings.
fn apply_selective_sync_exclusions(
    bridge: &Bridge,
    prefs: &mut Prefs,
    found: &OneDriveFound,
    account_email: Option<&str>,
    is_personal: Option<bool>,
) -> usize {
    let exclusions = found.selective_sync_exclusions_for(account_email, is_personal);
    if exclusions.is_empty() {
        return 0;
    }

    // Fetch top-level folders once (covers most selective sync exclusions in a single call).
    let top_folders: Vec<(String, String)> = call(bridge, "top_folders", json!({}))
        .ok()
        .and_then(|v| v.as_array().cloned())
        .map(|arr| {
            arr.into_iter()
                .filter_map(|entry| {
                    let id = entry.get("id")?.as_str()?.to_owned();
                    let name = entry.get("name")?.as_str()?.to_owned();
                    Some((id, name))
                })
                .collect()
        })
        .unwrap_or_default();

    let mut root_id: Option<Option<String>> = None;
    let mut resolve_root = || -> Option<String> {
        root_id
            .get_or_insert_with(|| {
                call(bridge, "root", json!({}))
                    .ok()
                    .and_then(|v| v.get("id").and_then(|id| id.as_str()).map(str::to_owned))
            })
            .clone()
    };

    let mut added = 0usize;
    for ex in exclusions {
        let mut resolved: Option<String> = None;

        // 1. Try matching by explicit OneDrive item ID if present and still a valid folder.
        if let Some(id) = ex.item_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if let Some((found_id, _)) = top_folders.iter().find(|(tid, _)| tid == id) {
                resolved = Some(found_id.clone());
            } else if let Ok(item) = call(bridge, "item", json!({ "id": id })) {
                if item.get("folder").and_then(|f| f.as_bool()).unwrap_or(false) {
                    if let Some(found_id) = item.get("id").and_then(|v| v.as_str()) {
                        resolved = Some(found_id.to_owned());
                    }
                }
            }
        }

        // 2. Otherwise resolve by relative folder path / name from the OneDrive root.
        if resolved.is_none() {
            if let Some(rel) = ex.relative_path.as_deref() {
                let segments: Vec<&str> = rel
                    .split(['/', '\\'])
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != ".")
                    .collect();
                if !segments.is_empty() && !segments.contains(&"..") {
                    if segments.len() == 1 {
                        if let Some((found_id, _)) = top_folders
                            .iter()
                            .find(|(_, name)| name.eq_ignore_ascii_case(segments[0]))
                        {
                            resolved = Some(found_id.clone());
                        }
                    } else if let Some(root) = resolve_root() {
                        let mut cur = if let Some((first_id, _)) = top_folders
                            .iter()
                            .find(|(_, name)| name.eq_ignore_ascii_case(segments[0]))
                        {
                            Some((first_id.clone(), 1usize))
                        } else {
                            Some((root, 0usize))
                        };
                        while let Some((parent, idx)) = cur {
                            if idx >= segments.len() {
                                resolved = Some(parent);
                                break;
                            }
                            let next = call(
                                bridge,
                                "child",
                                json!({ "parent": parent, "name": segments[idx] }),
                            )
                            .ok()
                            .filter(|v| v.get("folder").and_then(|f| f.as_bool()).unwrap_or(false))
                            .and_then(|v| v.get("id").and_then(|id| id.as_str()).map(str::to_owned));
                            cur = next.map(|id| (id, idx + 1));
                        }
                    }
                }
            }
        }

        if let Some(folder_id) = resolved {
            if !prefs.hidden_folders.contains(&folder_id) {
                prefs.hidden_folders.push(folder_id);
                added += 1;
            }
        }
    }

    if added > 0 {
        let _ = call(bridge, "set_prefs", json!({ "prefs": prefs }));
    }
    added
}

/// Maps structured `bd-ffi` / Entra ID rejection codes into actionable, localized
/// guidance in English or French instead of raw OAuth error payloads.
pub(crate) fn format_sign_in_error(code: &str, raw_message: &str) -> String {
    let locale = rust_i18n::locale();
    format_sign_in_error_in_locale(code, raw_message, &locale)
}

fn format_sign_in_error_in_locale(code: &str, raw_message: &str, locale: &str) -> String {
    match code {
        "auth_admin_consent" => t!("error.auth_admin_consent", locale = locale).into_owned(),
        "auth_conditional_access" => t!("error.auth_conditional_access", locale = locale).into_owned(),
        "auth_unauthorized_client" => t!("error.auth_unauthorized_client", locale = locale).into_owned(),
        "auth_access_denied" => t!("error.auth_access_denied", locale = locale).into_owned(),
        "auth_expired" => t!("error.auth_expired", locale = locale).into_owned(),
        "auth_rejected" => t!("error.auth_rejected", locale = locale, detail = raw_message).into_owned(),
        _ => match bd_auth::classify_rejection(code, raw_message) {
            bd_auth::AuthRejectionKind::AdminConsentRequired => {
                t!("error.auth_admin_consent", locale = locale).into_owned()
            }
            bd_auth::AuthRejectionKind::ConditionalAccess => {
                t!("error.auth_conditional_access", locale = locale).into_owned()
            }
            bd_auth::AuthRejectionKind::UnauthorizedClient => {
                t!("error.auth_unauthorized_client", locale = locale).into_owned()
            }
            bd_auth::AuthRejectionKind::AccessDenied => {
                t!("error.auth_access_denied", locale = locale).into_owned()
            }
            bd_auth::AuthRejectionKind::Expired => {
                t!("error.auth_expired", locale = locale).into_owned()
            }
            bd_auth::AuthRejectionKind::Other => raw_message.to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::{
        apply_setup_folder, clean_reason_detail, format_migration_outcome, format_profile_folders, normalize_web_url,
        onedrive_warning_count, profile_folder_label, resolve_local_path, select_matching_takeover_drive,
        select_update_asset, should_stop_onedrive, show_overview_onedrive_card, show_settings_onedrive_section,
        Account, AppState, DiskUsage, DownloadCheck, DownloadEstimate, FolderList, HostTakeoverSnapshot,
        MigrationOutcome, SetupChoices, SetupOutcome, Status, UpdateAsset,
    };
    use crate::host::{
        DetectedDrive, DetectedDriveKind, FolderConfigSnapshot, Host, MigrationReport, OneDriveFound,
        TakeoverSummary, TaskProgressSnapshot,
    };
    use crate::settings::Settings;
    use bd_ffi::prefs::Prefs;
    use rust_i18n::t;

    #[test]
    fn resolve_local_path_rejects_traversal_and_unsafe_segments() {
        let root = std::path::PathBuf::from("/sync/root");
        for bad in [
            "..",
            ".",
            "../../canary.txt",
            "..\\canary.txt",
            "Documents/../secret.txt",
            "Documents\\..\\secret.txt",
            "C:canary.txt",
            "Documents/C:canary.txt",
            "Documents/file\0.txt",
        ] {
            assert_eq!(
                resolve_local_path(Some(root.clone()), bad),
                None,
                "expected None for {bad:?}"
            );
        }
        assert_eq!(resolve_local_path(None, "Documents/report.docx"), None);
        assert_eq!(
            resolve_local_path(Some(root.clone()), "Documents/report.docx"),
            Some(root.join("Documents").join("report.docx"))
        );
        assert_eq!(
            resolve_local_path(Some(root.clone()), ""),
            Some(root)
        );
    }

    struct MockTakeoverHost {
        folder_enabled: Option<bool>,
        folder_name: Option<String>,
        folder_path: Option<PathBuf>,
        onedrive: Option<OneDriveFound>,
        onedrive_stopped: bool,
        takeover_active: bool,
    }

    impl Host for MockTakeoverHost {
        fn data_dir(&self) -> Result<PathBuf, String> {
            Ok(std::env::temp_dir())
        }
        fn client_id(&self) -> String {
            "test-client".into()
        }
        fn version(&self) -> String {
            "0.0.0-test".into()
        }
        fn file_manager(&self) -> &'static str {
            "File Explorer"
        }
        fn folder_enabled(&self) -> Option<bool> {
            self.folder_enabled
        }
        fn set_folder(&self, _enabled: bool) -> Result<(), String> {
            Ok(())
        }
        fn signal(&self) {}
        fn folder_name(&self) -> Option<String> {
            self.folder_name.clone()
        }
        fn folder_path(&self) -> Option<PathBuf> {
            self.folder_path.clone()
        }
        fn find_onedrive(&self) -> Option<OneDriveFound> {
            self.onedrive.clone()
        }
        fn onedrive_stopped(&self) -> bool {
            self.onedrive_stopped
        }
        fn takeover_active(&self) -> bool {
            self.takeover_active
        }
        fn updates_available(&self) -> bool {
            false
        }
        fn check_updates(&self) {}
        fn launch_at_login(&self) -> bool {
            false
        }
        fn set_launch_at_login(&self, _wanted: bool) -> Result<bool, String> {
            Ok(false)
        }
        fn set_menu(&self, _summary: &str, _alert: bool) {}
    }

    fn test_app_state(host: Arc<dyn Host>) -> AppState {
        AppState {
            host,
            bridge: None,
            settings: Settings::default(),
            status: Status::info("idle"),
            busy: false,
            signed_in: true,
            sign_in_seq: 0,
            login_code: None,
            login_uri: None,
            login_gen: 0,
            last_sync: None,
            refusals: Vec::new(),
            last_refusal_sig: None,
            notice: None,
            frees_files: false,
            activity: Arc::new(bd_activity::Snapshot::default()),
            logs: Arc::new(Vec::new()),
            log_seq: 0,
            folder_enabled: Some(true),
            folder_name: Some("OldFolder".into()),
            folder_place: Some("/old/place".into()),
            place_changed: false,
            launch_at_login: false,
            updates_available: false,
            version: "0.0.0-test".into(),
            data_path: "".into(),
            secondary: false,
            library: false,
            unlinked: false,
            account: None,
            prefs: Arc::new(Prefs::default()),
            prefs_generation: 0,
            prefs_in_flight: 0,
            top_folders: FolderList::Idle,
            download_check: DownloadCheck::Idle,
            download_check_gen: 0,
            downloading_all: false,
            cancelling_download_all: false,
            download_all_cancel: None,
            freeing_space: false,
            op_progress: TaskProgressSnapshot::default(),
            reading_items: 0,
            reading_total: 0,
            login_hint: None,
            disk_usage: DiskUsage::Idle,
            disk_usage_gen: 0,
            onedrive: None,
            onedrive_refresh: super::OneDriveRefreshGate::default(),
            onedrive_stopped: false,
            supports_profile_migration: false,
            supports_in_place_takeover: true,
            takeover_active: false,
            migrated_folders: Vec::new(),
            setup: SetupChoices::default(),
            on_demand_actions: false,
            new_version: None,
            checking_updates: false,
            updating: false,
            update_asked: false,
            update_note: None,
            manual_updates: false,
            paused_notice: None,
            shared_dir: None,
        }
    }

    fn found_with(drives: Vec<DetectedDrive>) -> OneDriveFound {
        OneDriveFound {
            drives,
            ..OneDriveFound::default()
        }
    }

    #[test]
    fn account_from_json_parses_identity_fields() {
        let acc = Account::from_json(&json!({
            "name": "Alice",
            "email": "alice@contoso.com",
            "driveType": "business",
            "driveId": "b!drive-123",
            "webUrl": "https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents",
            "tenantId": "72f988bf-86f1-41af-91ab-2d7cd011db47",
            "quotaTotal": 1000,
            "quotaUsed": 250,
        }))
        .unwrap();
        assert!(!acc.personal);
        assert_eq!(acc.drive_id.as_deref(), Some("b!drive-123"));
        assert_eq!(
            acc.web_url.as_deref(),
            Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents")
        );
        assert_eq!(
            acc.tenant_id.as_deref(),
            Some("72f988bf-86f1-41af-91ab-2d7cd011db47")
        );
    }

    #[test]
    fn matching_takeover_drive_fails_closed_when_account_is_none() {
        let drive = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            email: Some("alice@outlook.com".into()),
            cid: Some("0123456789abcdef".into()),
            folder: PathBuf::from("/tmp/OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        let found = found_with(vec![drive]);
        assert!(select_matching_takeover_drive(None, Some(&found), false, false, true).is_none());
    }

    #[test]
    fn matching_takeover_drive_rejects_mismatched_email_without_tenant_and_web_url_match() {
        let account = Account {
            email: "alice@contoso.com".into(),
            personal: false,
            tenant_id: Some("72f988bf-86f1-41af-91ab-2d7cd011db47".into()),
            web_url: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents".into()),
            ..Account::default()
        };
        // Same tenant, different email, no web_url on local drive -> reject.
        let no_url_drive = DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive - Contoso".into(),
            email: Some("bob@contoso.com".into()),
            tenant_id: Some("72F988BF-86F1-41AF-91AB-2D7CD011DB47".into()),
            folder: PathBuf::from("/tmp/OneDrive - Contoso"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(select_matching_takeover_drive(
            Some(&account),
            Some(&found_with(vec![no_url_drive])),
            false,
            false,
            true,
        )
        .is_none());

        // Same tenant, no email, no web_url -> tenant_id alone must fail closed.
        let tenant_only = DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive - Contoso".into(),
            tenant_id: Some("72f988bf-86f1-41af-91ab-2d7cd011db47".into()),
            folder: PathBuf::from("/tmp/OneDrive - Contoso"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(select_matching_takeover_drive(
            Some(&account),
            Some(&found_with(vec![tenant_only])),
            false,
            false,
            true,
        )
        .is_none());
    }

    #[test]
    fn matching_takeover_drive_rejects_conflicting_cid_or_tenant_id() {
        // Conflicting CID even when email matches.
        let personal_acc = Account {
            email: "alice@outlook.com".into(),
            personal: true,
            drive_id: Some("aaaaaaaaaaaaaaaa".into()),
            ..Account::default()
        };
        let conflicting_cid = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            email: Some("alice@outlook.com".into()),
            cid: Some("bbbbbbbbbbbbbbbb".into()),
            folder: PathBuf::from("/tmp/OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(select_matching_takeover_drive(
            Some(&personal_acc),
            Some(&found_with(vec![conflicting_cid])),
            false,
            false,
            true,
        )
        .is_none());

        // Conflicting tenant_id even when email matches.
        let biz_acc = Account {
            email: "alice@contoso.com".into(),
            personal: false,
            tenant_id: Some("11111111-1111-1111-1111-111111111111".into()),
            web_url: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents".into()),
            ..Account::default()
        };
        let conflicting_tenant = DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive - Contoso".into(),
            email: Some("alice@contoso.com".into()),
            tenant_id: Some("22222222-2222-2222-2222-222222222222".into()),
            web_url: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents/".into()),
            folder: PathBuf::from("/tmp/OneDrive - Contoso"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(select_matching_takeover_drive(
            Some(&biz_acc),
            Some(&found_with(vec![conflicting_tenant])),
            false,
            false,
            true,
        )
        .is_none());
    }

    #[test]
    fn matching_takeover_drive_matches_windows_business_with_email_alias_via_tenant_and_web_url() {
        let account = Account {
            email: "alice.smith@contoso.com".into(),
            personal: false,
            drive_id: Some("b!business-drive-id".into()),
            tenant_id: Some("72f988bf-86f1-41af-91ab-2d7cd011db47".into()),
            web_url: Some("https://Contoso-My.SharePoint.com/personal/alice_contoso_com/Documents".into()),
            ..Account::default()
        };
        let local_drive = DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive - Contoso".into(),
            email: Some("alice@contoso.onmicrosoft.com".into()),
            tenant_id: Some("{72F988BF-86F1-41AF-91AB-2D7CD011DB47}".into()),
            // Business registry Cid is Entra OID, not Graph driveId; must not conflict.
            cid: Some("88203ce3-4a08-4099-8d14-79d9ff58d50c".into()),
            web_url: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents/".into()),
            folder: PathBuf::from(r"C:\Users\alice\OneDrive - Contoso"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert_eq!(
            select_matching_takeover_drive(
                Some(&account),
                Some(&found_with(vec![local_drive.clone()])),
                false,
                false,
                true,
            ),
            Some(local_drive)
        );
    }

    #[test]
    fn matching_takeover_drive_windows_personal_matches_cid_or_web_url_and_rejects_other_account() {
        // Match via zero-padded normalized CID (15-char lowercase vs 16-char uppercase).
        let account = Account {
            email: "alice@outlook.com".into(),
            personal: true,
            drive_id: Some("1234567890abcde".into()),
            web_url: Some("https://my.microsoftpersonalcontent.com/personal/01234567890ABCDE/Documents".into()),
            ..Account::default()
        };
        let cid_drive = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            cid: Some("01234567890ABCDE".into()),
            folder: PathBuf::from(r"C:\Users\alice\OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert_eq!(
            select_matching_takeover_drive(
                Some(&account),
                Some(&found_with(vec![cid_drive.clone()])),
                false,
                false,
                true,
            ),
            Some(cid_drive)
        );

        // Match via legacy d.docs.live.net vs modern my.microsoftpersonalcontent.com web_url.
        let legacy_url_drive = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            web_url: Some("https://D.DOCS.LIVE.NET/1234567890abcde/".into()),
            folder: PathBuf::from(r"C:\Users\alice\OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert_eq!(
            normalize_web_url("https://my.microsoftpersonalcontent.com/personal/01234567890ABCDE/Documents"),
            normalize_web_url("https://D.DOCS.LIVE.NET/1234567890abcde/")
        );
        assert_eq!(
            select_matching_takeover_drive(
                Some(&account),
                Some(&found_with(vec![legacy_url_drive.clone()])),
                false,
                false,
                true,
            ),
            Some(legacy_url_drive)
        );

        // Reject a different personal account even when only one local drive exists.
        let other_personal = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            email: Some("bob@outlook.com".into()),
            cid: Some("fedcba9876543210".into()),
            folder: PathBuf::from(r"C:\Users\bob\OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(select_matching_takeover_drive(
            Some(&account),
            Some(&found_with(vec![other_personal])),
            false,
            false,
            true,
        )
        .is_none());

        // Reject single local personal drive with no identity metadata at all (fail closed).
        let anonymous_personal = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            folder: PathBuf::from(r"C:\Users\unknown\OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(select_matching_takeover_drive(
            Some(&account),
            Some(&found_with(vec![anonymous_personal])),
            false,
            false,
            true,
        )
        .is_none());
    }

    struct RecordingHost {
        takeover_called: AtomicBool,
        set_folder_called: AtomicBool,
    }

    impl RecordingHost {
        fn new() -> Self {
            Self {
                takeover_called: AtomicBool::new(false),
                set_folder_called: AtomicBool::new(false),
            }
        }
    }

    impl Host for RecordingHost {
        fn data_dir(&self) -> Result<PathBuf, String> {
            Ok(PathBuf::from("/tmp/bd-test-data"))
        }
        fn client_id(&self) -> String {
            "test-client".into()
        }
        fn version(&self) -> String {
            "0.0.0-test".into()
        }
        fn file_manager(&self) -> &'static str {
            "Files"
        }
        fn folder_enabled(&self) -> Option<bool> {
            Some(false)
        }
        fn set_folder(&self, _enabled: bool) -> Result<(), String> {
            self.set_folder_called.store(true, Ordering::SeqCst);
            Ok(())
        }
        fn signal(&self) {}
        fn updates_available(&self) -> bool {
            false
        }
        fn check_updates(&self) {}
        fn launch_at_login(&self) -> bool {
            false
        }
        fn set_launch_at_login(&self, wanted: bool) -> Result<bool, String> {
            Ok(wanted)
        }
        fn set_menu(&self, _summary: &str, _alert: bool) {}
        fn take_over_onedrive_folder(
            &self,
            onedrive_folder: &Path,
            _account_data_dir: &Path,
        ) -> Result<TakeoverSummary, String> {
            self.takeover_called.store(true, Ordering::SeqCst);
            Ok(TakeoverSummary {
                folder: onedrive_folder.to_path_buf(),
                ..TakeoverSummary::default()
            })
        }
    }

    #[test]
    fn finish_setup_never_calls_take_over_without_verified_identity_match() {
        let candidate = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            email: Some("alice@outlook.com".into()),
            cid: Some("0123456789abcdef".into()),
            folder: PathBuf::from("/tmp/OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };

        // 1. Account metadata failed to load (None) -> never calls take_over_onedrive_folder.
        let host_none = RecordingHost::new();
        let notice = apply_setup_folder(&host_none, true, Some(&candidate), None).unwrap();
        assert!(notice.is_none());
        assert!(!host_none.takeover_called.load(Ordering::SeqCst));
        assert!(host_none.set_folder_called.load(Ordering::SeqCst));

        // 2. Loaded account belongs to a different CID -> never calls take_over_onedrive_folder.
        let wrong_account = Account {
            email: "bob@outlook.com".into(),
            personal: true,
            drive_id: Some("fedcba9876543210".into()),
            ..Account::default()
        };
        let host_wrong = RecordingHost::new();
        let notice = apply_setup_folder(&host_wrong, true, Some(&candidate), Some(&wrong_account)).unwrap();
        assert!(notice.is_none());
        assert!(!host_wrong.takeover_called.load(Ordering::SeqCst));
        assert!(host_wrong.set_folder_called.load(Ordering::SeqCst));

        // 3. Loaded account matches CID -> calls take_over_onedrive_folder and skips set_folder.
        let matching_account = Account {
            email: "alice@outlook.com".into(),
            personal: true,
            drive_id: Some("123456789abcdef".into()),
            ..Account::default()
        };
        let host_ok = RecordingHost::new();
        let notice = apply_setup_folder(&host_ok, true, Some(&candidate), Some(&matching_account)).unwrap();
        assert!(notice.is_some());
        assert!(host_ok.takeover_called.load(Ordering::SeqCst));
        assert!(!host_ok.set_folder_called.load(Ordering::SeqCst));
    }

    #[test]
    fn cleans_graph_html_and_json_error_details() {
        let html = "Graph response 411: <!DOCTYPE HTML><HTML><HEAD><TITLE>Length Required</TITLE></HEAD></HTML>";
        assert_eq!(clean_reason_detail(html).as_deref(), Some("HTTP 411: Length Required"));

        let json = r#"Graph response 400: {"error":{"code":"invalidRequest","message":"The name is invalid"}}"#;
        assert_eq!(
            clean_reason_detail(json).as_deref(),
            Some("HTTP 400: The name is invalid")
        );

        assert_eq!(clean_reason_detail("   "), None);
    }

    #[test]
    fn download_estimate_reports_fit_margin_and_shortage() {
        const GB: u64 = 1024 * 1024 * 1024;

        let comfortable = DownloadEstimate {
            total_bytes: 20 * GB,
            file_count: 100,
            disk_free: Some(100 * GB),
        };
        assert_eq!(comfortable.fits(), Some(true));
        assert_eq!(comfortable.remaining_after(), Some(80 * GB));
        assert_eq!(comfortable.shortage(), None);
        assert!(!comfortable.low_margin());

        let tight = DownloadEstimate {
            total_bytes: 20 * GB,
            file_count: 100,
            disk_free: Some(22 * GB),
        };
        assert_eq!(tight.fits(), Some(true));
        assert_eq!(tight.remaining_after(), Some(2 * GB));
        assert!(tight.low_margin());

        let too_big = DownloadEstimate {
            total_bytes: 120 * GB,
            file_count: 500,
            disk_free: Some(80 * GB),
        };
        assert_eq!(too_big.fits(), Some(false));
        assert_eq!(too_big.remaining_after(), None);
        assert_eq!(too_big.shortage(), Some(40 * GB));
        assert!(!too_big.low_margin());

        let unknown_disk = DownloadEstimate {
            total_bytes: 20 * GB,
            file_count: 50,
            disk_free: None,
        };
        assert_eq!(unknown_disk.fits(), None);
        assert_eq!(unknown_disk.remaining_after(), None);
        assert_eq!(unknown_disk.shortage(), None);

        // Current temp dir should yield a positive available disk size on supported OSes.
        assert!(crate::host::available_disk_space_at(&std::env::temp_dir()).is_some());
    }

    #[test]
    fn task_progress_prefers_bytes_then_files_then_indeterminate() {
        let p = crate::host::TaskProgress::with_totals(10, 1_000);
        p.update(2, 250, "report.pdf");
        let snap = p.snapshot();
        assert_eq!(snap.percent(), Some(25.0));
        assert_eq!(snap.current_name, "report.pdf");

        let by_files = crate::host::TaskProgress::with_totals(4, 0);
        by_files.update(3, 0, "");
        assert_eq!(by_files.snapshot().percent(), Some(75.0));

        let unknown = crate::host::TaskProgress::default();
        assert_eq!(unknown.snapshot().percent(), None);
    }

    #[test]
    fn select_update_asset_requires_matching_signature_asset() {
        let signed_release = serde_json::json!({
            "version": "0.3.33",
            "assets": [
                {
                    "name": "BetterDrive-0.3.33-linux-x86_64.tar.gz",
                    "url": "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/BetterDrive-0.3.33-linux-x86_64.tar.gz",
                    "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                },
                {
                    "name": "BetterDrive-0.3.33-linux-x86_64.tar.gz.sig",
                    "url": "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/BetterDrive-0.3.33-linux-x86_64.tar.gz.sig",
                    "digest": "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                }
            ]
        });
        assert_eq!(
            select_update_asset(&signed_release, "-linux-x86_64.tar.gz"),
            Some(UpdateAsset {
                name: "BetterDrive-0.3.33-linux-x86_64.tar.gz".into(),
                url: "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/BetterDrive-0.3.33-linux-x86_64.tar.gz".into(),
                digest: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
                sig_url: "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/BetterDrive-0.3.33-linux-x86_64.tar.gz.sig".into(),
            })
        );

        let unsigned_release = serde_json::json!({
            "version": "0.3.33",
            "assets": [
                {
                    "name": "BetterDrive-0.3.33-windows-x64-setup.exe",
                    "url": "https://github.com/keytrap-x86/BetterDrive/releases/download/v0.3.33/BetterDrive-0.3.33-windows-x64-setup.exe",
                    "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                }
            ]
        });
        assert_eq!(
            select_update_asset(&unsigned_release, "-windows-x64-setup.exe"),
            None
        );
    }

    #[test]
    fn update_check_delay_stays_within_jitter_bounds() {
        let base = super::Duration::from_secs(60);
        let max_jitter = super::Duration::from_secs(120);
        for _ in 0..32 {
            let d = super::update_check_delay(base, max_jitter);
            assert!(d >= base && d <= base + max_jitter, "{d:?}");
        }
        assert_eq!(super::update_check_delay(base, super::Duration::ZERO), base);
    }

    #[test]
    fn match_takeover_drive_supports_personal_business_and_sharepoint() {
        use crate::host::{DetectedDrive, DetectedDriveKind};
        let drives = vec![
            DetectedDrive {
                kind: Some(DetectedDriveKind::Personal),
                label: "OneDrive".into(),
                email: Some("me@outlook.com".into()),
                folder: std::path::PathBuf::from("/tmp/OneDrive"),
                can_take_over_in_place: true,
                ..DetectedDrive::default()
            },
            DetectedDrive {
                kind: Some(DetectedDriveKind::Business),
                label: "OneDrive - Contoso".into(),
                email: Some("alice@contoso.com".into()),
                folder: std::path::PathBuf::from("/tmp/OneDrive - Contoso"),
                can_take_over_in_place: true,
                ..DetectedDrive::default()
            },
            DetectedDrive {
                kind: Some(DetectedDriveKind::SharePointLibrary),
                label: "Engineering - Documents".into(),
                email: Some("alice@contoso.com".into()),
                list_id: Some("11111111-2222-3333-4444-555555555555".into()),
                web_url: Some("https://contoso.sharepoint.com/sites/Engineering/Shared Documents".into()),
                folder: std::path::PathBuf::from("/tmp/Contoso/Engineering - Documents"),
                can_take_over_in_place: true,
                ..DetectedDrive::default()
            },
        ];

        let personal = super::Account {
            name: "Me".into(),
            email: "me@outlook.com".into(),
            personal: true,
            ..super::Account::default()
        };
        let matched_personal = super::match_takeover_drive(&drives, Some(&personal), false, None).unwrap();
        assert_eq!(matched_personal.label, "OneDrive");

        let business = super::Account {
            name: "Alice".into(),
            email: "alice@contoso.com".into(),
            personal: false,
            ..super::Account::default()
        };
        let matched_business = super::match_takeover_drive(&drives, Some(&business), false, None).unwrap();
        assert_eq!(matched_business.label, "OneDrive - Contoso");

        let sp_lib = bd_ffi::library::Library {
            drive_id: "b!drive-1".into(),
            list_id: "11111111-2222-3333-4444-555555555555".into(),
            title: "Engineering - Documents".into(),
            web_url: "https://contoso.sharepoint.com/sites/Engineering/Shared Documents".into(),
            email: "alice@contoso.com".into(),
            account_profile: Some(2),
        };
        let matched_sp = super::match_takeover_drive(&drives, Some(&business), true, Some(&sp_lib)).unwrap();
        assert_eq!(matched_sp.label, "Engineering - Documents");
    }

    #[test]
    fn entra_id_sign_in_errors_map_to_localized_guidance() {
        use super::format_sign_in_error_in_locale;
        let admin_en = format_sign_in_error_in_locale(
            "auth_admin_consent",
            "sign-in refused by Microsoft: consent_required: AADSTS65001",
            "en",
        );
        assert!(admin_en.contains("IT administrator"), "got: {admin_en}");
        let ca_en = format_sign_in_error_in_locale(
            "auth_conditional_access",
            "sign-in refused by Microsoft: invalid_grant: AADSTS53003",
            "en",
        );
        assert!(ca_en.contains("Conditional Access"), "got: {ca_en}");
        let unauth_en = format_sign_in_error_in_locale(
            "auth_unauthorized_client",
            "sign-in refused by Microsoft: unauthorized_client: AADSTS700016",
            "en",
        );
        assert!(unauth_en.contains("Entra ID"), "got: {unauth_en}");
        let fallback_ca = format_sign_in_error_in_locale(
            "sign_in_failed",
            "sign-in refused by Microsoft: invalid_grant: AADSTS53003 blocked",
            "en",
        );
        assert_eq!(fallback_ca, ca_en);

        let admin_fr = format_sign_in_error_in_locale("auth_admin_consent", "AADSTS90094", "fr");
        assert!(admin_fr.contains("administrateur"), "got: {admin_fr}");
        let ca_fr = format_sign_in_error_in_locale("auth_conditional_access", "AADSTS53000", "fr");
        assert!(ca_fr.contains("accès conditionnel"), "got: {ca_fr}");
    }

    #[test]
    fn migration_outcome_formats_full_migration_with_and_without_copied_files() {
        let no_copies = Ok(MigrationReport {
            migrated: vec!["Desktop".into(), "Documents".into()],
            copied_files: 0,
            skipped: Vec::new(),
            failed_files: Vec::new(),
        });
        let expected_names = format_profile_folders(&["Desktop".into(), "Documents".into()]);
        assert_eq!(
            format_migration_outcome(Some(&no_copies), None, false),
            MigrationOutcome {
                status: Some(t!("status.folders_migrated", folders = expected_names.clone()).into_owned()),
                error: None,
            }
        );

        let with_copies = Ok(MigrationReport {
            migrated: vec!["Desktop".into(), "Documents".into()],
            copied_files: 7,
            skipped: Vec::new(),
            failed_files: Vec::new(),
        });
        assert_eq!(
            format_migration_outcome(Some(&with_copies), None, false),
            MigrationOutcome {
                status: Some(
                    t!(
                        "status.folders_migrated_copied",
                        folders = expected_names,
                        copied = 7u64
                    )
                    .into_owned()
                ),
                error: None,
            }
        );
    }

    #[test]
    fn migration_outcome_surfaces_all_skipped_reasons_and_kept_running_warning() {
        let partial = Ok(MigrationReport {
            migrated: vec!["Desktop".into()],
            copied_files: 3,
            skipped: vec![
                ("Documents".into(), "permission denied".into()),
                ("Pictures".into(), "path locked".into()),
            ],
            failed_files: Vec::new(),
        });
        let outcome = format_migration_outcome(Some(&partial), None, true);
        let expected_names = format_profile_folders(&["Desktop".into()]);
        assert_eq!(
            outcome.status,
            Some(
                t!(
                    "status.folders_migrated_copied",
                    folders = expected_names,
                    copied = 3u64
                )
                .into_owned()
            )
        );
        let expected_error = [
            format!("{}: permission denied", profile_folder_label("Documents")),
            format!("{}: path locked", profile_folder_label("Pictures")),
            t!("error.onedrive_kept_running").into_owned(),
        ]
        .join(" · ");
        assert_eq!(outcome.error, Some(expected_error));
    }

    #[test]
    fn migration_outcome_warns_on_zero_folder_unmatched_report() {
        let empty = Ok(MigrationReport::default());

        let settings_outcome = format_migration_outcome(Some(&empty), None, false);
        assert_eq!(settings_outcome.status, None);
        assert_eq!(
            settings_outcome.error,
            Some(t!("error.migration_no_folders").into_owned())
        );

        let setup_outcome = format_migration_outcome(Some(&empty), None, true);
        assert_eq!(setup_outcome.status, None);
        assert_eq!(
            setup_outcome.error,
            Some(
                [
                    t!("error.migration_no_folders").into_owned(),
                    t!("error.onedrive_kept_running").into_owned(),
                ]
                .join(" · ")
            )
        );
    }

    #[test]
    fn should_stop_onedrive_gates_on_complete_migration() {
        let full = Ok(MigrationReport {
            migrated: vec!["Desktop".into()],
            copied_files: 0,
            skipped: Vec::new(),
            failed_files: Vec::new(),
        });
        let partial = Ok(MigrationReport {
            migrated: vec!["Desktop".into()],
            copied_files: 0,
            skipped: vec![("Documents".into(), "locked".into())],
            failed_files: Vec::new(),
        });
        let empty = Ok(MigrationReport::default());
        let failed: Result<MigrationReport, String> = Err("folder unavailable".into());

        // User did not ask to stop OneDrive.
        assert!(!should_stop_onedrive(false, None));
        assert!(!should_stop_onedrive(false, Some(&full)));

        // Setup without folder migration requested still stops OneDrive.
        assert!(should_stop_onedrive(true, None));

        // Full migration allows stopping OneDrive.
        assert!(should_stop_onedrive(true, Some(&full)));

        // Partial, unmatched zero-folder, or errored migration blocks stopping OneDrive.
        assert!(!should_stop_onedrive(true, Some(&partial)));
        assert!(!should_stop_onedrive(true, Some(&empty)));
        assert!(!should_stop_onedrive(true, Some(&failed)));
    }

    #[test]
    fn migration_outcome_combines_migration_and_onedrive_errors() {
        let failed: Result<MigrationReport, String> = Err("migration failed".into());
        let combined = format_migration_outcome(Some(&failed), Some("OneDrive is still running"), false);
        assert_eq!(combined.status, None);
        assert_eq!(
            combined.error,
            Some("migration failed · OneDrive is still running".to_owned())
        );

        let full = Ok(MigrationReport {
            migrated: vec!["Desktop".into()],
            copied_files: 0,
            skipped: Vec::new(),
            failed_files: Vec::new(),
        });
        let full_with_od_err = format_migration_outcome(Some(&full), Some("OneDrive is still running"), false);
        assert_eq!(
            full_with_od_err.status,
            Some(
                t!(
                    "status.folders_migrated",
                    folders = format_profile_folders(&["Desktop".into()])
                )
                .into_owned()
            )
        );
        assert_eq!(
            full_with_od_err.error,
            Some("OneDrive is still running".to_owned())
        );

        let no_migration_od_err = format_migration_outcome(None, Some("OneDrive is still running"), false);
        assert_eq!(no_migration_od_err.status, None);
        assert_eq!(
            no_migration_od_err.error,
            Some("OneDrive is still running".to_owned())
        );
    }

    #[test]
    fn migration_report_error_summarizes_failed_files_and_skipped_folders() {
        use std::path::PathBuf;

        let empty = crate::host::MigrationReport::default();
        assert_eq!(super::migration_report_error(&empty), None);

        let skipped_only = crate::host::MigrationReport {
            skipped: vec![("Desktop".into(), "access denied".into())],
            ..Default::default()
        };
        let skipped_msg = super::migration_report_error(&skipped_only).expect("skipped notice");
        assert!(skipped_msg.contains("access denied"));

        let one_failed = crate::host::MigrationReport {
            failed_files: vec![(PathBuf::from("C:/Users/me/OneDrive/Documents/report.docx"), "locked".into())],
            ..Default::default()
        };
        let one_msg = super::migration_report_error(&one_failed).expect("single failure notice");
        assert!(one_msg.contains("report.docx"));

        let many_failed = crate::host::MigrationReport {
            failed_files: vec![
                (PathBuf::from("a.docx"), "locked".into()),
                (PathBuf::from("b.xlsx"), "locked".into()),
                (PathBuf::from("c.pptx"), "locked".into()),
                (PathBuf::from("d.pdf"), "locked".into()),
                (PathBuf::from("e.txt"), "locked".into()),
            ],
            ..Default::default()
        };
        let many_msg = super::migration_report_error(&many_failed).expect("capped failure notice");
        assert!(many_msg.contains("a.docx"));
        assert!(many_msg.contains("b.xlsx"));
        assert!(many_msg.contains("c.pptx"));
        assert!(!many_msg.contains("d.pdf"));
        assert!(many_msg.contains("+2"));
    }

    #[test]
    fn open_url_guard_allows_only_https_with_host() {
        assert!(super::is_safe_https_url("https://onedrive.live.com/"));
        assert!(super::is_safe_https_url("https://github.com/keytrap-x86/BetterDrive/releases"));
        for bad in [
            "",
            "file:///tmp/canary.txt",
            "FILE:///tmp/canary.txt",
            "javascript:alert(1)",
            "JavaScript:alert(1)",
            "http://onedrive.live.com/",
            "HTTP://onedrive.live.com/",
            "https://",
            "https:///path",
        ] {
            assert!(!super::is_safe_https_url(bad), "expected {bad:?} to be rejected");
        }
    }

    #[test]
    fn folder_config_snapshot_restores_previous_and_absent_files_on_failure() {
        let dir = std::env::temp_dir().join(format!("bd-takeover-rollback-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Case 1: previously absent config files are removed on rollback.
        let orig_default = PathBuf::from("/home/alice/BetterDrive");
        let slot = Mutex::new(orig_default.clone());
        let snap_absent = FolderConfigSnapshot::capture(&dir, orig_default.clone());

        std::fs::write(dir.join("folder-place"), b"/home/alice").unwrap();
        std::fs::write(dir.join("folder-name"), b"OneDrive - Acme").unwrap();
        *slot.lock().unwrap() = PathBuf::from("/home/alice/OneDrive - Acme");

        snap_absent.restore(&dir, &slot);
        assert!(!dir.join("folder-place").exists());
        assert!(!dir.join("folder-name").exists());
        assert_eq!(*slot.lock().unwrap(), orig_default);

        // Case 2: previously existing config files are restored verbatim on rollback.
        let custom_folder = PathBuf::from("/data/CustomDrive");
        std::fs::write(dir.join("folder-place"), b"/data").unwrap();
        std::fs::write(dir.join("folder-name"), b"CustomDrive").unwrap();
        *slot.lock().unwrap() = custom_folder.clone();
        let snap_present = FolderConfigSnapshot::capture(&dir, custom_folder.clone());

        std::fs::write(dir.join("folder-place"), b"/other").unwrap();
        std::fs::write(dir.join("folder-name"), b"OneDrive").unwrap();
        *slot.lock().unwrap() = PathBuf::from("/other/OneDrive");

        snap_present.restore(&dir, &slot);
        assert_eq!(std::fs::read(dir.join("folder-place")).unwrap(), b"/data");
        assert_eq!(std::fs::read(dir.join("folder-name")).unwrap(), b"CustomDrive");
        assert_eq!(*slot.lock().unwrap(), custom_folder);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finish_setup_takeover_failure_syncs_host_state_and_keeps_unboarded() {
        let expected_od = OneDriveFound {
            running: false,
            autostart: false,
            accounts: vec!["alice@acme.com".into()],
            ..OneDriveFound::default()
        };
        let host: Arc<dyn Host> = Arc::new(MockTakeoverHost {
            folder_enabled: Some(false),
            folder_name: Some("BetterDrive".into()),
            folder_path: Some(PathBuf::from("/home/alice/BetterDrive")),
            onedrive: Some(expected_od.clone()),
            onedrive_stopped: true,
            takeover_active: true,
        });
        let mut state = test_app_state(host.clone());
        assert!(!state.settings.onboarded);

        let status = state.apply_setup_outcome(SetupOutcome::TakeoverFailed {
            error: "locked file (failed to restore OneDrive: access denied)".into(),
            host_state: HostTakeoverSnapshot::capture(host.as_ref()),
        });

        assert!(status.failed);
        assert!(status.text.contains("locked file"));
        assert!(!state.settings.onboarded, "failed takeover must keep settings.onboarded false");
        assert_eq!(state.folder_enabled, Some(false));
        assert_eq!(state.folder_name.as_deref(), Some("BetterDrive"));
        assert_eq!(state.folder_place.as_deref(), Some("/home/alice"));
        assert_eq!(state.onedrive, Some(expected_od));
        assert!(state.onedrive_stopped);
        assert!(state.takeover_active);
    }

    #[test]
    fn onedrive_refresh_gate_deduplicates_and_discards_stale_results() {
        let mut gate = super::OneDriveRefreshGate::default();
        let t1 = gate.try_begin().expect("first refresh should start");
        assert!(gate.try_begin().is_none(), "overlapping refresh must be skipped");
        assert!(gate.finish(t1), "matching token should complete");

        let t2 = gate.try_begin().expect("new refresh should start after completion");
        // An explicit mutation (e.g. stop_onedrive) supersedes the in-flight probe.
        gate.supersede();
        assert!(!gate.finish(t2), "superseded refresh must be ignored");

        let t3 = gate.try_begin().expect("refresh should start after supersede");
        assert!(gate.try_begin().is_none());
        assert!(!gate.finish(t2), "stale token must not clear active refresh");
        assert!(gate.try_begin().is_none(), "active refresh must remain in flight");
        assert!(gate.finish(t3));
    }

    #[test]
    fn startup_discovery_scope_routes_only_first_run_onboarding_to_full_audit() {
        use crate::host::OneDriveDiscovery;
        assert_eq!(
            super::startup_discovery_scope(false, false, false),
            Some(OneDriveDiscovery::WithDriveAudit)
        );
        assert_eq!(
            super::startup_discovery_scope(false, false, true),
            Some(OneDriveDiscovery::StatusOnly)
        );
        assert_eq!(
            super::startup_discovery_scope(false, true, false),
            Some(OneDriveDiscovery::StatusOnly)
        );
        assert_eq!(super::startup_discovery_scope(true, false, false), None);
        assert_eq!(super::startup_discovery_scope(true, false, true), None);
    }

    #[test]
    fn host_status_probe_defaults_to_find_onedrive_and_supports_lightweight_override() {
        use crate::host::{Host, OneDriveFound, StubHost};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let stub = StubHost {
            data_dir: std::env::temp_dir(),
        };
        assert_eq!(stub.find_onedrive(), None);
        assert_eq!(stub.find_onedrive_status(), None);

        struct CountingHost {
            full_calls: AtomicUsize,
            status_calls: AtomicUsize,
        }
        impl Host for CountingHost {
            fn data_dir(&self) -> Result<std::path::PathBuf, String> {
                Ok(std::env::temp_dir())
            }
            fn client_id(&self) -> String {
                String::new()
            }
            fn version(&self) -> String {
                String::new()
            }
            fn file_manager(&self) -> &'static str {
                "Files"
            }
            fn folder_enabled(&self) -> Option<bool> {
                None
            }
            fn set_folder(&self, _: bool) -> Result<(), String> {
                Ok(())
            }
            fn signal(&self) {}
            fn updates_available(&self) -> bool {
                false
            }
            fn check_updates(&self) {}
            fn launch_at_login(&self) -> bool {
                false
            }
            fn set_launch_at_login(&self, v: bool) -> Result<bool, String> {
                Ok(v)
            }
            fn set_menu(&self, _: &str, _: bool) {}
            fn find_onedrive(&self) -> Option<OneDriveFound> {
                self.full_calls.fetch_add(1, Ordering::SeqCst);
                Some(OneDriveFound {
                    running: true,
                    ..OneDriveFound::default()
                })
            }
            fn find_onedrive_status(&self) -> Option<OneDriveFound> {
                self.status_calls.fetch_add(1, Ordering::SeqCst);
                Some(OneDriveFound {
                    running: true,
                    ..OneDriveFound::default()
                })
            }
        }

        let host = CountingHost {
            full_calls: AtomicUsize::new(0),
            status_calls: AtomicUsize::new(0),
        };
        assert!(host.find_onedrive_status().is_some());
        assert_eq!(host.status_calls.load(Ordering::SeqCst), 1);
        assert_eq!(host.full_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn onedrive_warning_count_tracks_active_app_and_redirected_folders() {
        assert_eq!(onedrive_warning_count(None, true), 0);

        let idle = OneDriveFound::default();
        assert_eq!(onedrive_warning_count(Some(&idle), true), 0);

        let running_only = OneDriveFound {
            running: true,
            ..Default::default()
        };
        assert_eq!(onedrive_warning_count(Some(&running_only), true), 1);

        let autostart_only = OneDriveFound {
            autostart: true,
            ..Default::default()
        };
        assert_eq!(onedrive_warning_count(Some(&autostart_only), false), 1);

        let redirected_only = OneDriveFound {
            redirected: vec!["Desktop".into(), "Documents".into()],
            ..Default::default()
        };
        assert_eq!(onedrive_warning_count(Some(&redirected_only), true), 1);
        assert_eq!(onedrive_warning_count(Some(&redirected_only), false), 0);

        let both = OneDriveFound {
            running: true,
            autostart: true,
            redirected: vec!["Desktop".into()],
            ..Default::default()
        };
        assert_eq!(onedrive_warning_count(Some(&both), true), 2);
        assert_eq!(onedrive_warning_count(Some(&both), false), 1);
    }

    #[test]
    fn overview_onedrive_card_respects_warnings_and_session_dismissal() {
        let settled = OneDriveFound::default();
        assert!(!show_overview_onedrive_card(None, true, false));
        assert!(!show_overview_onedrive_card(Some(&settled), true, false));

        let active = OneDriveFound {
            running: true,
            redirected: vec!["Documents".into()],
            ..Default::default()
        };
        assert!(show_overview_onedrive_card(Some(&active), true, false));
        // Dismissing hides the Overview card without affecting the warning count or Settings section.
        assert!(!show_overview_onedrive_card(Some(&active), true, true));
        assert_eq!(onedrive_warning_count(Some(&active), true), 2);
        assert!(show_settings_onedrive_section(Some(&active), false, true, &[]));
    }

    #[test]
    fn settings_onedrive_section_visibility_covers_install_takeover_and_migrated() {
        assert!(!show_settings_onedrive_section(None, false, true, &[]));
        assert!(show_settings_onedrive_section(
            Some(&OneDriveFound::default()),
            false,
            false,
            &[]
        ));
        assert!(show_settings_onedrive_section(None, true, false, &[]));
        let migrated = vec!["Desktop".to_string()];
        assert!(show_settings_onedrive_section(None, false, true, &migrated));
        assert!(!show_settings_onedrive_section(None, false, false, &migrated));
    }

    #[test]
    fn selective_sync_matching_is_account_scoped() {
        use crate::host::{DetectedDriveKind, OneDriveFound, SelectiveSyncExclusion};

        let found = OneDriveFound {
            selective_sync_exclusions: vec![
                SelectiveSyncExclusion {
                    account_email: Some("alice@outlook.com".into()),
                    account_kind: Some(DetectedDriveKind::Personal),
                    item_id: Some("CID!101".into()),
                    relative_path: Some("Photos".into()),
                },
                SelectiveSyncExclusion {
                    account_email: Some("alice@acme.com".into()),
                    account_kind: Some(DetectedDriveKind::Business),
                    item_id: None,
                    relative_path: Some("Archive".into()),
                },
                SelectiveSyncExclusion {
                    account_email: Some("alice@acme.com".into()),
                    account_kind: Some(DetectedDriveKind::Business),
                    item_id: None,
                    relative_path: Some("Old/2023".into()),
                },
            ],
            ..OneDriveFound::default()
        };

        let personal = found.selective_sync_exclusions_for(Some("ALICE@OUTLOOK.COM"), Some(true));
        assert_eq!(personal.len(), 1);
        assert_eq!(personal[0].relative_path.as_deref(), Some("Photos"));

        let business = found.selective_sync_exclusions_for(Some("alice@acme.com"), Some(false));
        assert_eq!(business.len(), 2);

        // Unrelated account must never inherit another account's exclusions.
        let other = found.selective_sync_exclusions_for(Some("bob@other.com"), Some(false));
        assert!(other.is_empty());
    }

    #[test]
    fn selective_sync_exclusions_resolve_and_persist_into_hidden_folders() {
        use super::{apply_selective_sync_exclusions, call};
        use crate::host::{DetectedDriveKind, OneDriveFound, SelectiveSyncExclusion};
        use bd_ffi::prefs::Prefs;
        use bd_ffi::Bridge;
        use bd_model::{AccountKind, RemoteChange, RemoteItem};
        use bd_store::Store;
        use serde_json::json;

        let item = |id: &str, parent: Option<&str>, name: &str, folder: bool| {
            RemoteChange::Upsert(RemoteItem {
                id: id.into(),
                parent_id: parent.map(Into::into),
                name: name.into(),
                is_folder: folder,
                size: 10,
                etag: Some(format!("e-{id}")),
                ctag: None,
                quick_xor_hash: None,
                modified: None,
                package: false,
                shared: false,
                checked_out_by: None,
                remote_drive_id: None,
                remote_item_id: None,
            })
        };

        let dir = tempfile::tempdir().unwrap();
        {
            let mut store = Store::open(&dir.path().join("state.db")).unwrap();
            let account = store
                .upsert_account(AccountKind::Personal, None, "alice@outlook.com")
                .unwrap();
            let drive = store.upsert_drive(account, "d1").unwrap();
            store
                .apply_delta_page(
                    drive,
                    &[
                        item("R", None, "root", true),
                        item("F_DOCS", Some("R"), "Documents", true),
                        item("F_OLD", Some("F_DOCS"), "Old", true),
                        item("F_PHOTOS", Some("R"), "Photos", true),
                        item("F_VIDEOS", Some("R"), "Videos", true),
                        item("FILE_NOTE", Some("R"), "notes.txt", false),
                    ],
                    None,
                    Some("tok"),
                )
                .unwrap();
        }
        let bridge = Bridge::open(dir.path()).unwrap();
        let found = OneDriveFound {
            selective_sync_exclusions: vec![
                // Match by top-level folder name (case-insensitive)
                SelectiveSyncExclusion {
                    account_email: Some("alice@outlook.com".into()),
                    account_kind: Some(DetectedDriveKind::Personal),
                    item_id: None,
                    relative_path: Some("photos".into()),
                },
                // Match by nested relative path
                SelectiveSyncExclusion {
                    account_email: Some("alice@outlook.com".into()),
                    account_kind: Some(DetectedDriveKind::Personal),
                    item_id: None,
                    relative_path: Some(r"Documents\Old".into()),
                },
                // Match by valid OneDrive item ID
                SelectiveSyncExclusion {
                    account_email: Some("alice@outlook.com".into()),
                    account_kind: Some(DetectedDriveKind::Personal),
                    item_id: Some("F_VIDEOS".into()),
                    relative_path: None,
                },
                // Stale ID + missing folder name -> silently skipped
                SelectiveSyncExclusion {
                    account_email: Some("alice@outlook.com".into()),
                    account_kind: Some(DetectedDriveKind::Personal),
                    item_id: Some("STALE!999".into()),
                    relative_path: Some("DoesNotExist".into()),
                },
                // File ID (not a folder) -> silently skipped
                SelectiveSyncExclusion {
                    account_email: Some("alice@outlook.com".into()),
                    account_kind: Some(DetectedDriveKind::Personal),
                    item_id: Some("FILE_NOTE".into()),
                    relative_path: Some("notes.txt".into()),
                },
                // Different account -> ignored
                SelectiveSyncExclusion {
                    account_email: Some("work@acme.com".into()),
                    account_kind: Some(DetectedDriveKind::Business),
                    item_id: None,
                    relative_path: Some("Documents".into()),
                },
            ],
            ..OneDriveFound::default()
        };

        let mut prefs = Prefs::default();
        let applied = apply_selective_sync_exclusions(
            &bridge,
            &mut prefs,
            &found,
            Some("alice@outlook.com"),
            Some(true),
        );
        assert_eq!(applied, 3);
        assert_eq!(prefs.hidden_folders, vec!["F_PHOTOS", "F_OLD", "F_VIDEOS"]);

        // Persisted in prefs.json and visible via bridge `prefs` call.
        let saved: Prefs = serde_json::from_value(call(&bridge, "prefs", json!({})).unwrap()).unwrap();
        assert_eq!(saved.hidden_folders, vec!["F_PHOTOS", "F_OLD", "F_VIDEOS"]);
    }
}
