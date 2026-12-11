//! Data types, formatting helpers, and pure parsers for [`super::AppState`].

use std::sync::Arc;

use bd_ffi::prefs::Prefs;
use gpui_kit::SharedString;
use rust_i18n::t;
use serde_json::Value;

/// A write the engine refused. Kept as codes so it follows the language.
#[derive(Clone)]
pub struct Refusal {
    pub key: SharedString,
    pub time: SharedString,
    pub(super) action: String,
    pub(super) what: String,
    pub(super) code: String,
    pub(super) reason: String,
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
pub(super) fn clean_reason_detail(raw: &str) -> Option<String> {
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
    pub(crate) fn error(message: impl std::fmt::Display) -> Self {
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
    pub(super) fn from_json(value: &Value) -> Option<Self> {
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
        self.total_bytes > 0 && self.remaining_after().is_some_and(|rem| rem < Self::LOW_MARGIN_BYTES)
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
    Ready {
        files: u64,
        bytes: u64,
    },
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

/// Tracks single-flight OneDrive status refreshes and invalidates stale background
/// probes when an explicit mutation (stop/restore/migrate/setup) supersedes them.
#[derive(Default)]
pub(super) struct OneDriveRefreshGate {
    in_flight: bool,
    generation: u64,
}

impl OneDriveRefreshGate {
    /// Begins a refresh if none is currently in flight, returning its generation token.
    pub(super) fn try_begin(&mut self) -> Option<u64> {
        if self.in_flight {
            return None;
        }
        self.in_flight = true;
        self.generation = self.generation.wrapping_add(1);
        Some(self.generation)
    }

    /// Returns `true` while `token` is still the active in-flight refresh (used by
    /// intermediate Phase 1 progressive updates before Phase 2 finishes).
    pub(super) fn is_current(&self, token: u64) -> bool {
        self.in_flight && self.generation == token
    }

    /// Completes a refresh, returning `true` only if no newer mutation invalidated it.
    pub(super) fn finish(&mut self, token: u64) -> bool {
        if self.generation == token {
            self.in_flight = false;
            true
        } else {
            false
        }
    }

    /// Advances the generation after an explicit state mutation so any older
    /// in-flight probe cannot overwrite newer state, and clears `in_flight`.
    pub(super) fn supersede(&mut self) {
        self.in_flight = false;
        self.generation = self.generation.wrapping_add(1);
    }
}

/// Shared process-global snapshots owned by [`crate::accounts::Accounts`] and
/// distributed to every [`super::AppState`] via O(1) `Arc::clone`.
#[derive(Clone)]
pub(crate) struct SharedGlobalSnapshot {
    pub activity: Arc<bd_activity::Snapshot>,
    pub logs: Arc<Vec<bd_activity::LogEntry>>,
    pub log_seq: u64,
    pub prefs: Arc<Prefs>,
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
    ids.iter()
        .map(|id| profile_folder_label(id))
        .collect::<Vec<_>>()
        .join(", ")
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

/// 12345 → "12,345" in English, "12 345" in French.
pub fn group_thousands(n: u64) -> String {
    let locale = rust_i18n::locale();
    group_thousands_in_locale(n, &locale)
}

pub(crate) fn group_thousands_in_locale(n: u64, locale: &str) -> String {
    let separator = t!("number.thousands", locale = locale);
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

pub(crate) fn parse_refusals(list: &[Value]) -> Vec<Refusal> {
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

pub(super) fn refusal_sig(refusals: &[Refusal]) -> Option<(String, String, String, String)> {
    refusals
        .first()
        .map(|r| (r.time.to_string(), r.action.clone(), r.what.clone(), r.code.clone()))
}

pub(super) fn read_summary((items, deleted): (u64, u64)) -> String {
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
