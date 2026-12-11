//! Pure OneDrive/SharePoint identity verification, selective sync exclusion
//! resolution, and migration visibility helpers.

use bd_ffi::prefs::Prefs;
use rust_i18n::t;
use serde_json::json;

use crate::host::{DetectedDrive, DetectedDriveKind, Host, MigrationReport, OneDriveFound, UnsyncedCopyReport};

use super::engine::{call, EngineClient};
use super::types::human_size;
use super::Account;

pub(crate) struct HostTakeoverSnapshot {
    pub(crate) onedrive: Option<OneDriveFound>,
    pub(crate) onedrive_stopped: bool,
    pub(crate) takeover_active: bool,
}

impl HostTakeoverSnapshot {
    pub(super) fn capture(host: &dyn Host) -> Self {
        Self {
            onedrive: host.find_onedrive_status(),
            onedrive_stopped: host.onedrive_stopped(),
            takeover_active: host.takeover_active(),
        }
    }
}

/// Fail-closed resolution of the single OneDrive source folder eligible for macOS
/// unsynced-file audit and copy for the active account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UnsyncedSourceResolution {
    /// Unambiguously resolved to a single source folder.
    Matched(Box<DetectedDrive>),
    /// No eligible OneDrive folder exists for this account.
    None,
    /// Could not safely identify a single source folder; fail closed and warn.
    Ambiguous(String),
}

/// Outcome of macOS unsynced-file audit and optional copy during first-run setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UnsyncedMigrationResult {
    /// Audit and (if requested) copy completed cleanly with zero errors.
    Completed { copied: u64, conflict_copies: u64 },
    /// Automatic matching was skipped because the source folder could not be
    /// unambiguously identified for the active account.
    SkippedAmbiguous(String),
    /// Auditing materialized files against `state.db` failed.
    AuditFailed(String),
    /// Copying unsynced files failed fatally or recorded per-file errors.
    CopyFailed(UnsyncedCopyReport),
}

#[allow(clippy::large_enum_variant)]
pub(super) enum SetupOutcome {
    Completed {
        launch: bool,
        loaded_account: Option<Account>,
        prefs: Prefs,
        host_state: HostTakeoverSnapshot,
        migrated_folders: Vec<String>,
        takeover_notice: Option<String>,
        migrate_result: Option<Result<MigrationReport, String>>,
        unsynced_result: Option<UnsyncedMigrationResult>,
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
pub(super) fn normalize_web_url(raw: &str) -> Option<String> {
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

pub(crate) fn drive_matches_account(drive: &DetectedDrive, account: &Account) -> bool {
    if !drive.can_take_over_in_place || drive.kind == Some(DetectedDriveKind::SharePointLibrary) {
        return false;
    }
    let wanted_kind = if account.personal {
        DetectedDriveKind::Personal
    } else {
        DetectedDriveKind::Business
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

/// Pure matching logic for selecting the detected OneDrive or SharePoint root
/// eligible for safe in-place takeover for a given account or SharePoint library.
///
/// Personal and Business accounts require strict Graph-to-local identity verification
/// via [`drive_matches_account`] (failing closed when identity is absent or conflicting).
pub(crate) fn match_takeover_drive(
    drives: &[DetectedDrive],
    account: Option<&Account>,
    is_library: bool,
    library_meta: Option<&bd_ffi::library::Library>,
) -> Option<DetectedDrive> {
    if is_library {
        let lib = library_meta?;
        let target_drive_id = lib.drive_id.trim();
        let candidates: Vec<&DetectedDrive> = drives
            .iter()
            .filter(|d| d.can_take_over_in_place && d.kind == Some(DetectedDriveKind::SharePointLibrary))
            .filter(|d| {
                // Reject candidates whose non-empty drive_id conflicts with the library's drive_id.
                match (
                    (!target_drive_id.is_empty()).then_some(target_drive_id),
                    d.drive_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                ) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                }
            })
            .collect();
        if candidates.is_empty() {
            tracing::debug!(
                target: "bd::migration",
                is_library = true,
                drives = drives.len(),
                "match_takeover_drive: no SharePointLibrary candidates"
            );
            return None;
        }
        // 1. Match by Graph drive_id (e.g. Linux onedrive config / items.sqlite3).
        if !target_drive_id.is_empty() {
            if let Some(exact) = candidates.iter().find(|d| {
                d.drive_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some_and(|id| id == target_drive_id)
            }) {
                tracing::debug!(target: "bd::migration", tier = "drive_id", "matched SharePoint library takeover drive");
                return Some((*exact).clone());
            }
        }
        // 2. Match by SharePoint ListId GUID.
        if !lib.list_id.is_empty() {
            if let Some(exact) = candidates.iter().find(|d| {
                d.list_id
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case(&lib.list_id))
            }) {
                tracing::debug!(target: "bd::migration", tier = "list_id", "matched SharePoint library takeover drive");
                return Some((*exact).clone());
            }
        }
        // 3. Match by normalized webUrl.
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
                tracing::debug!(target: "bd::migration", tier = "web_url", "matched SharePoint library takeover drive");
                return Some((*exact).clone());
            }
        }
        // 4. Match by title + owning email.
        if !lib.title.is_empty() {
            if let Some(exact) = candidates.iter().find(|d| {
                d.label.eq_ignore_ascii_case(&lib.title)
                    && (lib.email.is_empty() || d.email.as_deref().is_none_or(|e| e.eq_ignore_ascii_case(&lib.email)))
            }) {
                tracing::debug!(target: "bd::migration", tier = "title_email", "matched SharePoint library takeover drive");
                return Some((*exact).clone());
            }
        }
        tracing::info!(
            target: "bd::migration",
            candidates = candidates.len(),
            "match_takeover_drive: no SharePoint library match"
        );
        return None;
    }

    let account = account?;
    let found = drives.iter().find(|d| drive_matches_account(d, account)).cloned();
    if found.is_none() {
        tracing::debug!(
            target: "bd::migration",
            is_library = false,
            drives = drives.len(),
            "match_takeover_drive: no OneDrive match"
        );
    }
    found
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
) -> Option<DetectedDrive> {
    if secondary || library || !supports_in_place_takeover {
        return None;
    }
    let account = account?;
    let found = found?;
    found.drives.iter().find(|d| drive_matches_account(d, account)).cloned()
}

/// Executes the folder setup step of `finish_setup`, re-verifying the takeover candidate
/// against freshly loaded Graph `account` or SharePoint `library_meta` before calling
/// `host.take_over_onedrive_folder`.
pub(super) fn apply_setup_folder(
    host: &dyn Host,
    enable_folder: bool,
    takeover_candidate: Option<&DetectedDrive>,
    loaded_account: Option<&Account>,
    is_library: bool,
    library_meta: Option<&bd_ffi::library::Library>,
) -> Result<Option<String>, String> {
    let verified_drive = takeover_candidate.filter(|drive| {
        match_takeover_drive(std::slice::from_ref(drive), loaded_account, is_library, library_meta).is_some()
    });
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
                pins = summary.pins_queued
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

/// Resolves at most one OneDrive source folder for macOS unsynced-file audit and copy
/// using fail-closed rules:
/// - Rejects automatic matching when `account` is `None` (unknown account type).
/// - Excludes SharePoint libraries.
/// - Honors an explicit user selection when it matches the active account's kind.
/// - Allows automatic selection when exactly one folder of the account's kind exists.
/// - When multiple business folders exist without explicit selection, matches ONLY if
///   exactly one folder's organization suffix matches Graph account metadata (`web_url`
///   or `email` domain); otherwise fails closed with [`UnsyncedSourceResolution::Ambiguous`].
pub(crate) fn resolve_unsynced_source_drive(
    drives: &[DetectedDrive],
    explicit_selected: Option<&DetectedDrive>,
    account: Option<&Account>,
    is_library: bool,
) -> UnsyncedSourceResolution {
    if is_library || drives.is_empty() {
        return UnsyncedSourceResolution::None;
    }
    let has_non_library = drives
        .iter()
        .any(|d| d.kind != Some(DetectedDriveKind::SharePointLibrary));
    if !has_non_library {
        return UnsyncedSourceResolution::None;
    }
    let Some(account) = account else {
        return UnsyncedSourceResolution::Ambiguous(t!("error.unsynced_account_unknown").into_owned());
    };
    let wanted_kind = if account.personal {
        DetectedDriveKind::Personal
    } else {
        DetectedDriveKind::Business
    };
    let candidates: Vec<&DetectedDrive> = drives.iter().filter(|d| d.kind == Some(wanted_kind)).collect();
    if candidates.is_empty() {
        return UnsyncedSourceResolution::None;
    }
    if let Some(selected) = explicit_selected {
        if selected.kind == Some(wanted_kind) && candidates.iter().any(|c| c.folder == selected.folder) {
            return UnsyncedSourceResolution::Matched(Box::new(selected.clone()));
        }
    }
    if candidates.len() == 1 {
        return UnsyncedSourceResolution::Matched(Box::new(candidates[0].clone()));
    }
    if wanted_kind == DetectedDriveKind::Business {
        let hints = account_org_hints(account);
        if !hints.is_empty() {
            let matched: Vec<&DetectedDrive> = candidates
                .iter()
                .copied()
                .filter(|d| drive_org_token(d).is_some_and(|tok| hints.iter().any(|h| h == &tok)))
                .collect();
            if matched.len() == 1 {
                return UnsyncedSourceResolution::Matched(Box::new(matched[0].clone()));
            }
        }
    }
    tracing::warn!(
        target: "bd::migration",
        candidates = candidates.len(),
        kind = ?wanted_kind,
        "resolve_unsynced_source_drive: ambiguous source drive"
    );
    UnsyncedSourceResolution::Ambiguous(t!("error.unsynced_ambiguous_business").into_owned())
}

fn normalize_org_token(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

fn drive_org_token(drive: &DetectedDrive) -> Option<String> {
    if let Some(org) = drive.organization.as_deref().and_then(normalize_org_token) {
        return Some(org);
    }
    let suffix = drive.label.strip_prefix("OneDrive-")?.trim();
    if suffix.is_empty()
        || suffix.eq_ignore_ascii_case("Personal")
        || suffix.eq_ignore_ascii_case("Personnel")
        || (suffix.len() >= "sharedlibraries-".len()
            && suffix[.."sharedlibraries-".len()].eq_ignore_ascii_case("sharedlibraries-"))
    {
        return None;
    }
    normalize_org_token(suffix)
}

fn account_org_hints(account: &Account) -> Vec<String> {
    const GENERIC_DOMAINS: &[&str] = &[
        "outlook",
        "hotmail",
        "live",
        "msn",
        "gmail",
        "yahoo",
        "icloud",
        "me",
        "proton",
        "protonmail",
    ];

    let mut hints = Vec::new();
    if let Some(web_url) = account.web_url.as_deref() {
        let trimmed = web_url.trim();
        let after_scheme = trimmed.split_once("://").map(|(_, rest)| rest).unwrap_or(trimmed);
        let host = after_scheme
            .split('/')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        for suffix in [
            "-my.sharepoint.com",
            "-my.sharepoint.us",
            "-my.sharepoint.de",
            "-my.sharepoint.cn",
            ".sharepoint.com",
            ".sharepoint.us",
            ".sharepoint.de",
            ".sharepoint.cn",
        ] {
            if let Some(org) = host.strip_suffix(suffix) {
                if let Some(tok) = normalize_org_token(org) {
                    hints.push(tok);
                }
                break;
            }
        }
    }
    if let Some((_, domain)) = account.email.trim().split_once('@') {
        let domain_lower = domain.trim().to_ascii_lowercase();
        if let Some(org) = domain_lower
            .strip_suffix(".onmicrosoft.com")
            .or_else(|| domain_lower.strip_suffix(".onmicrosoft.us"))
        {
            if let Some(tok) = normalize_org_token(org) {
                if !hints.contains(&tok) {
                    hints.push(tok);
                }
            }
        } else if let Some(first_label) = domain_lower.split('.').next() {
            if !GENERIC_DOMAINS.contains(&first_label) {
                if let Some(tok) = normalize_org_token(first_label) {
                    if !hints.contains(&tok) {
                        hints.push(tok);
                    }
                }
            }
        }
    }
    hints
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

/// Whether the macOS "Login Items" shortcut button should be shown in Settings.
/// Shown whenever OneDrive is detected on macOS so the user can disable OneDrive
/// autostart even if BetterDrive could not stop OneDrive automatically.
pub fn show_macos_login_items_button(onedrive: Option<&OneDriveFound>, is_macos: bool) -> bool {
    is_macos && onedrive.is_some()
}

/// Resolves account-scoped selective sync folder exclusions to OneDrive item IDs
/// via the engine bridge and persists them into `prefs.hidden_folders`.
///
/// Unresolved folder names, stale IDs, or non-folder items are silently skipped so
/// onboarding never fails due to outdated OneDrive settings.
pub(super) fn apply_selective_sync_exclusions(
    bridge: &dyn EngineClient,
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
                            let next = call(bridge, "child", json!({ "parent": parent, "name": segments[idx] }))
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
