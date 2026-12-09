//! The accounts of this computer: one [`AppState`] each, and the one the
//! window shows. The first account's state also carries what belongs to the
//! app itself (language, appearance, updates, the tray menu).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::{AppContext, Context, Entity, Subscription};

use crate::host::{DetectedDrive, DetectedDriveKind, Host, OneDriveFound, TakeoverSummary};
use crate::state::{AppState, Status};

/// Normalizes a folder path into a comparable key for selection tracking.
pub(crate) fn folder_key(path: &Path) -> String {
    let s = path.to_string_lossy();
    let trimmed = s.trim_end_matches(['/', '\\']);
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.to_owned()
    }
}

/// A group of detected OneDrive / SharePoint drives owned by the same Microsoft account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedDriveGroup {
    pub email: Option<String>,
    pub drives: Vec<DetectedDrive>,
}

/// Groups detected drives by owning account email, placing Personal/Business roots
/// before SharePoint document libraries within each group.
pub(crate) fn group_detected_drives(drives: &[DetectedDrive]) -> Vec<DetectedDriveGroup> {
    let mut grouped: BTreeMap<String, (Option<String>, Vec<DetectedDrive>)> = BTreeMap::new();
    let mut no_email: Vec<DetectedDrive> = Vec::new();
    for drive in drives {
        if let Some(email) = drive.email.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
            let key = email.to_ascii_lowercase();
            let entry = grouped
                .entry(key)
                .or_insert_with(|| (Some(email.to_owned()), Vec::new()));
            entry.1.push(drive.clone());
        } else {
            no_email.push(drive.clone());
        }
    }
    let sort_drives = |list: &mut Vec<DetectedDrive>| {
        list.sort_by(|a, b| {
            let rank = |k: Option<DetectedDriveKind>| match k {
                Some(DetectedDriveKind::Business) => 0,
                Some(DetectedDriveKind::Personal) => 1,
                None => 2,
                Some(DetectedDriveKind::SharePointLibrary) => 3,
            };
            rank(a.kind)
                .cmp(&rank(b.kind))
                .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
        });
    };
    let mut out: Vec<DetectedDriveGroup> = grouped
        .into_values()
        .map(|(email, mut list)| {
            sort_drives(&mut list);
            DetectedDriveGroup { email, drives: list }
        })
        .collect();
    if !no_email.is_empty() {
        sort_drives(&mut no_email);
        out.push(DetectedDriveGroup {
            email: None,
            drives: no_email,
        });
    }
    out
}

/// Filters out detected OneDrive/SharePoint roots that are already mounted by BetterDrive.
pub(crate) fn filter_unmigrated_drives(drives: &[DetectedDrive], mounted_folders: &[PathBuf]) -> Vec<DetectedDrive> {
    let mounted: HashSet<String> = mounted_folders.iter().map(|p| folder_key(p)).collect();
    drives
        .iter()
        .filter(|d| !mounted.contains(&folder_key(&d.folder)))
        .cloned()
        .collect()
}

/// Safety guardrail: never stop OneDrive automatically if the user left detected drives
/// unselected unless they explicitly confirmed stopping OneDrive.
pub(crate) fn should_stop_onedrive(
    all_selected: bool,
    confirm_stop_with_unselected: bool,
    want_stop_or_takeover: bool,
) -> bool {
    want_stop_or_takeover && (all_selected || confirm_stop_with_unselected)
}

/// Cross-account migration orchestrator state owned by [`Accounts`].
#[derive(Debug, Default)]
pub struct MigrationOrchestrator {
    /// Normalized folder keys explicitly unchecked by the user in `WizardStep::Detected`.
    /// All detected drives are selected by default.
    deselected_folders: HashSet<String>,
    /// Explicit user confirmation to stop OneDrive even when some detected drives remain unselected.
    pub confirm_stop_with_unselected: bool,
    /// True while a multi-drive batch migration or atomic rollback is running.
    pub running: bool,
    /// Current human-readable phase status during batch execution.
    pub phase_status: Option<String>,
}

impl MigrationOrchestrator {
    pub fn is_selected(&self, folder: &Path) -> bool {
        !self.deselected_folders.contains(&folder_key(folder))
    }

    pub fn toggle(&mut self, folder: &Path) {
        let key = folder_key(folder);
        if !self.deselected_folders.remove(&key) {
            self.deselected_folders.insert(key);
        }
    }

    pub fn selected_drives(&self, drives: &[DetectedDrive]) -> Vec<DetectedDrive> {
        drives
            .iter()
            .filter(|d| self.is_selected(&d.folder))
            .cloned()
            .collect()
    }

    pub fn all_selected(&self, drives: &[DetectedDrive]) -> bool {
        drives.iter().all(|d| self.is_selected(&d.folder))
    }
}

/// A validated `odopen://` SharePoint library link waiting for explicit user
/// confirmation before escalating OAuth scopes or adding the library.
#[derive(Clone)]
pub struct PendingLibraryLink {
    pub raw_link: String,
    pub link: bd_ffi::library::SyncLink,
    pub root: std::path::PathBuf,
    pub account_idx: usize,
    pub source: std::path::PathBuf,
    pub account_email: String,
    pub bridge: Arc<bd_ffi::Bridge>,
}

pub struct Accounts {
    pub list: Vec<Entity<AppState>>,
    /// Index of the account the window shows.
    pub current: usize,
    /// The first account's host: it makes the hosts of the others.
    host: Arc<dyn Host>,
    /// Cross-account multi-drive migration orchestrator.
    pub migration: MigrationOrchestrator,
    /// SharePoint library `list_id`s currently awaiting confirmation or being added
    /// (prevents duplicate rapid clicks).
    adding_links: std::collections::HashSet<String>,
    /// Validated SharePoint links awaiting explicit user confirmation.
    pending_links: std::collections::VecDeque<PendingLibraryLink>,
    /// Watches secondary accounts so unlinking cleans them up even if the user switched away.
    _watchers: Vec<Subscription>,
}

impl Accounts {
    /// The first account, then those found in the data folder. A further
    /// account that never signed in (an addition given up) is forgotten.
    pub fn new(host: Arc<dyn Host>, cx: &mut Context<Self>) -> Self {
        let first = cx.new(|cx| AppState::new(host.clone(), cx));
        let mut watchers = vec![Self::watch_account(&first, cx)];
        let mut list = vec![first];
        if let Ok(root) = host.data_dir() {
            for dir in bd_ffi::profiles::all(&root).into_iter().skip(1) {
                if !bd_ffi::library::token_path(&dir).exists() {
                    if let Err(err) = bd_ffi::profiles::remove(&dir) {
                        tracing::warn!(
                            dir = %dir.display(),
                            error = %err,
                            "failed to remove unauthenticated profile directory"
                        );
                    }
                    continue;
                }
                if let Some(account) = host.for_account(&dir) {
                    // Its folder is served again, as the first one's is.
                    account.clone().ready();
                    let entity = cx.new(|cx| AppState::new(account, cx));
                    watchers.push(Self::watch_account(&entity, cx));
                    list.push(entity);
                }
            }
        }
        let accounts = Self {
            list,
            current: 0,
            host,
            migration: MigrationOrchestrator::default(),
            adding_links: std::collections::HashSet::new(),
            pending_links: std::collections::VecDeque::new(),
            _watchers: watchers,
        };
        accounts.sync_tray(cx);
        accounts
    }

    fn watch_account(entity: &Entity<AppState>, cx: &mut Context<Self>) -> Subscription {
        let mut seen_sign_in_seq = entity.read(cx).sign_in_seq;
        cx.observe(entity, move |this, state, cx| {
            let (gone, new_seq) = {
                let s = state.read(cx);
                (s.secondary && s.unlinked && !s.busy, s.sign_in_seq)
            };
            if new_seq != seen_sign_in_seq {
                seen_sign_in_seq = new_seq;
                let others: Vec<Entity<AppState>> = this
                    .list
                    .iter()
                    .filter(|other| *other != &state)
                    .cloned()
                    .collect();
                for other in others {
                    other.update(cx, |s, cx| s.check_recovered_auth(cx));
                }
            }
            if gone {
                if let Some(index) = this.list.iter().position(|e| e == &state) {
                    this.forget(index, cx);
                }
            }
            this.sync_tray(cx);
        })
    }

    /// Aggregates live status across all accounts so the system tray always shows
    /// active transfers, bulk actions, waits, or alerts even on secondary accounts/libraries.
    fn sync_tray(&self, cx: &gpui_kit::App) {
        if self.list.is_empty() {
            return;
        }
        let multiple = self.list.len() > 1;
        let any_alert = self.list.iter().any(|acc| acc.read(cx).tray_status().1);

        // 1. Prefer any account actively syncing / downloading / freeing / refreshing.
        for acc in &self.list {
            let s = acc.read(cx);
            if let Some(overview) = s.sync_overview() {
                let base = match overview.detail {
                    Some(detail) => format!("{} ({})", overview.title, detail),
                    None => overview.title.to_string(),
                };
                let summary = match s.tray_label().filter(|_| multiple) {
                    Some(label) => format!("{label} — {base}"),
                    None => base,
                };
                self.host.set_menu(&summary, any_alert);
                return;
            }
        }

        // 2. Otherwise surface any account with an error/refusal/wait/expired sign-in.
        for acc in &self.list {
            let s = acc.read(cx);
            let (status, alert) = s.tray_status();
            if alert || s.activity.waiting.is_some() {
                let summary = match s.tray_label().filter(|_| multiple) {
                    Some(label) => format!("{label} — {status}"),
                    None => status,
                };
                self.host.set_menu(&summary, any_alert);
                return;
            }
        }

        // 3. All quiet: fall back to the primary account's calm status.
        let (summary, alert) = self.list[0].read(cx).tray_status();
        self.host.set_menu(&summary, alert || any_alert);
    }

    /// Sample accounts for the demo window.
    pub fn demo(host: Arc<dyn Host>, cx: &mut Context<Self>) -> Self {
        let mut list = vec![cx.new(|_| AppState::demo(host.clone(), false))];
        if std::env::var_os("BD_ACCOUNTS").is_some() {
            list.push(cx.new(|_| AppState::demo(host.clone(), true)));
        }
        Self {
            list,
            current: 0,
            host,
            migration: MigrationOrchestrator::default(),
            adding_links: std::collections::HashSet::new(),
            pending_links: std::collections::VecDeque::new(),
            _watchers: Vec::new(),
        }
    }

    pub fn shown(&self) -> Entity<AppState> {
        self.list[self.current.min(self.list.len() - 1)].clone()
    }

    /// The account the app-wide choices are made with.
    pub fn first(&self) -> Entity<AppState> {
        self.list[0].clone()
    }

    /// Can this system serve one more account?
    pub fn can_add(&self) -> bool {
        self.host.supports_multiple_accounts()
    }

    pub fn show(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.list.len() {
            self.current = index;
            cx.notify();
        }
    }

    /// Makes room for one more account and shows its setup.
    /// Detects remaining unmigrated OneDrive roots and pre-fills `login_hint`
    /// when a single unmigrated account email remains.
    pub fn add(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        // One addition at a time: a non-library secondary account still in setup is shown again.
        if let Some(waiting) = self.list.iter().enumerate().skip(1).find_map(|(idx, state)| {
            let s = state.read(cx);
            (!s.library && !s.settings.onboarded).then_some(idx)
        }) {
            self.current = waiting;
            self.first().update(cx, |s, cx| s.refresh_onedrive(cx));
            cx.notify();
            return Ok(());
        }
        let next_hint = self.next_unmigrated_account_email(cx);
        let root = self.host.data_dir()?;
        let dir = bd_ffi::profiles::add(&root).map_err(|e| e.to_string())?;
        let Some(account) = self.host.for_account(&dir) else {
            if let Err(err) = bd_ffi::profiles::remove(&dir) {
                tracing::warn!(
                    dir = %dir.display(),
                    error = %err,
                    "failed to remove profile directory after host creation failed"
                );
            }
            return Err(rust_i18n::t!("error.not_on_this_system").into_owned());
        };
        let entity = cx.new(|cx| {
            let mut state = AppState::new(account, cx);
            if next_hint.is_some() {
                state.login_hint = next_hint;
            }
            state
        });
        self._watchers.push(Self::watch_account(&entity, cx));
        self.list.push(entity);
        self.current = self.list.len() - 1;
        self.first().update(cx, |s, cx| s.refresh_onedrive(cx));
        self.sync_tray(cx);
        cx.notify();
        Ok(())
    }

    /// Returns the next detected OneDrive email that is not yet signed in on any account.
    fn next_unmigrated_account_email(&self, cx: &gpui_kit::App) -> Option<String> {
        let found = self.list.first()?.read(cx).onedrive.as_ref()?;
        let signed_emails: HashSet<String> = self
            .list
            .iter()
            .filter_map(|e| e.read(cx).account.as_ref().map(|a| a.email.to_lowercase()))
            .filter(|e| !e.is_empty())
            .collect();
        found
            .accounts
            .iter()
            .find(|email| !email.trim().is_empty() && !signed_emails.contains(&email.to_ascii_lowercase()))
            .cloned()
    }

    /// Returns detected drives that are not already served by an active BetterDrive folder.
    pub fn unmigrated_detected_drives(&self, found: &OneDriveFound, cx: &gpui_kit::App) -> Vec<DetectedDrive> {
        let mounted: Vec<PathBuf> = self
            .list
            .iter()
            .filter(|e| e.read(cx).folder_enabled == Some(true))
            .filter_map(|e| e.read(cx).host.folder_path())
            .collect();
        filter_unmigrated_drives(&found.drives, &mounted)
    }

    pub fn is_drive_selected(&self, folder: &Path) -> bool {
        self.migration.is_selected(folder)
    }

    pub fn toggle_detected_drive(&mut self, folder: &Path, cx: &mut Context<Self>) {
        self.migration.toggle(folder);
        cx.notify();
    }

    pub fn set_confirm_stop_with_unselected(&mut self, confirm: bool, cx: &mut Context<Self>) {
        self.migration.confirm_stop_with_unselected = confirm;
        cx.notify();
    }

    pub fn is_email_signed_in(&self, email: &str, cx: &gpui_kit::App) -> bool {
        self.list.iter().any(|e| {
            let s = e.read(cx);
            s.signed_in
                && !s.library
                && s.account
                    .as_ref()
                    .is_some_and(|a| a.email.eq_ignore_ascii_case(email))
        })
    }

    /// Distinct Microsoft account emails required by `selected` drives that are not yet signed in.
    pub fn unsigned_required_emails(&self, selected: &[DetectedDrive], cx: &gpui_kit::App) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for drive in selected {
            if let Some(email) = drive.email.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
                let lower = email.to_ascii_lowercase();
                if seen.insert(lower) && !self.is_email_signed_in(email, cx) {
                    out.push(email.to_owned());
                }
            }
        }
        out
    }

    /// Starts OAuth sign-in for a specific detected account email during multi-drive migration,
    /// reusing an unsigned profile or creating a secondary account profile as needed.
    pub fn sign_in_for_migration(
        &mut self,
        email: Option<String>,
        needs_sharepoint: bool,
        cx: &mut Context<Self>,
    ) {
        let scopes = needs_sharepoint.then_some(bd_ffi::SHAREPOINT_SCOPES);
        // Reuse an existing unsigned non-library account if available.
        let target_idx = self.list.iter().position(|e| {
            let s = e.read(cx);
            !s.signed_in && !s.library
        });
        let idx = if let Some(i) = target_idx {
            i
        } else {
            if !self.can_add() {
                let msg = rust_i18n::t!("error.not_on_this_system").into_owned();
                self.shown().update(cx, |s, cx| s.report(Err(msg), cx));
                return;
            }
            let Ok(root) = self.host.data_dir() else {
                return;
            };
            let Ok(dir) = bd_ffi::profiles::add(&root) else {
                return;
            };
            let Some(account) = self.host.for_account(&dir) else {
                let _ = bd_ffi::profiles::remove(&dir);
                return;
            };
            let entity = cx.new(|cx| AppState::new(account, cx));
            self._watchers.push(Self::watch_account(&entity, cx));
            self.list.push(entity);
            self.list.len() - 1
        };
        let target = self.list[idx].clone();
        target.update(cx, |s, cx| {
            if email.is_some() {
                s.login_hint = email.clone();
            }
            s.sign_in_with_hint(scopes, email.as_deref(), cx);
        });
        cx.notify();
    }

    /// Returns true if any account in this workspace has an active in-place takeover
    /// or if the shared multi-root takeover journal records any taken-over roots.
    pub fn any_takeover_active(&self, cx: &gpui_kit::App) -> bool {
        if self.list.iter().any(|e| e.read(cx).takeover_active) {
            return true;
        }
        self.root()
            .is_some_and(|root| crate::takeover_journal::has_active_takeover(&root))
    }

    /// Orchestrates multi-drive migration across all selected OneDrive accounts and
    /// synced SharePoint document libraries:
    /// - Resolves selected SharePoint libraries via Graph (GUIDs + site-by-URL/name fallback)
    /// - Runs Phase 2 Graph delta enumeration into SQLite sequentially while OneDrive stays active
    /// - Stops OneDrive ONCE (Phase 3) when permitted by the partial-selection guardrail
    /// - Executes Phase 4 in-place batch takeover (Windows/Linux) or parallel mounts (macOS)
    pub fn finish_batch_migration(&mut self, folder_name: Option<String>, cx: &mut Context<Self>) {
        use rust_i18n::t;

        if self.migration.running {
            return;
        }
        let shown = self.shown();
        let primary = self.first();
        let (found_opt, choices, is_secondary, supports_takeover) = {
            let s = shown.read(cx);
            (
                s.onedrive.clone().or_else(|| primary.read(cx).onedrive.clone()),
                s.setup,
                s.secondary,
                s.supports_in_place_takeover,
            )
        };
        let Some(found) = found_opt else {
            shown.update(cx, |s, cx| s.finish_setup(folder_name, cx));
            return;
        };
        let available = self.unmigrated_detected_drives(&found, cx);
        let selected = self.migration.selected_drives(&available);
        let has_sharepoint = selected
            .iter()
            .any(|d| d.kind == Some(DetectedDriveKind::SharePointLibrary));
        // Single non-SharePoint drive: delegate to existing AppState::finish_setup to
        // preserve custom folder name, KFM profile migration, and demo mode behavior.
        if !has_sharepoint && selected.len() <= 1 {
            shown.update(cx, |s, cx| s.finish_setup(folder_name, cx));
            return;
        }

        // Demo mode: mark onboarded cleanly without OS mutations.
        if primary.read(cx).bridge().is_none() {
            let count = selected.len();
            shown.update(cx, |s, cx| {
                s.settings.onboarded = true;
                s.settings.save();
                if choices.take_over_in_place && supports_takeover {
                    s.takeover_active = true;
                    s.onedrive_stopped = true;
                }
                s.tell(Status::info(t!("wizard.batch_done", count = count).into_owned()), cx);
            });
            cx.notify();
            return;
        }

        // Ensure every Microsoft account needed by the selected drives is signed in.
        let unsigned = self.unsigned_required_emails(&selected, cx);
        if let Some(next_email) = unsigned.first().cloned() {
            let needs_sp = selected.iter().any(|d| {
                d.kind == Some(DetectedDriveKind::SharePointLibrary)
                    && d.email
                        .as_deref()
                        .is_some_and(|e| e.eq_ignore_ascii_case(&next_email))
            });
            let msg = t!("wizard.batch_sign_in_required", email = next_email.clone()).into_owned();
            shown.update(cx, |s, cx| s.report(Ok(msg), cx));
            self.sign_in_for_migration(Some(next_email), needs_sp, cx);
            return;
        }

        let Some(root) = self.root() else { return };
        let all_selected = self.migration.all_selected(&available);
        let confirm_stop = self.migration.confirm_stop_with_unselected;
        let want_in_place = choices.folder && choices.take_over_in_place && supports_takeover;
        let allow_stop_onedrive = should_stop_onedrive(
            all_selected,
            confirm_stop,
            want_in_place || choices.stop_onedrive,
        );
        let do_in_place = want_in_place && allow_stop_onedrive;

        // Snapshot signed-in non-library accounts for matching drives & resolving SharePoint libraries.
        struct SignedAccount {
            entity: Entity<AppState>,
            data_dir: PathBuf,
            email: String,
            personal: bool,
            bridge: Arc<bd_ffi::Bridge>,
            host: Arc<dyn Host>,
        }
        let signed_accounts: Vec<SignedAccount> = self
            .list
            .iter()
            .filter_map(|entity| {
                let s = entity.read(cx);
                if !s.signed_in || s.library {
                    return None;
                }
                let bridge = s.bridge()?;
                let data_dir = s.host.data_dir().ok()?;
                let email = s
                    .account
                    .as_ref()
                    .map(|a| a.email.to_string())
                    .unwrap_or_default();
                let personal = s.account.as_ref().is_some_and(|a| a.personal);
                Some(SignedAccount {
                    entity: entity.clone(),
                    data_dir,
                    email,
                    personal,
                    bridge,
                    host: s.host.clone(),
                })
            })
            .collect();

        // Snapshot existing SharePoint library profiles so we don't duplicate them.
        let existing_libraries: Vec<_> = self
            .list
            .iter()
            .filter_map(|entity| {
                let s = entity.read(cx);
                if !s.library {
                    return None;
                }
                let dir = s.host.data_dir().ok()?;
                let bridge = s.bridge()?;
                Some((dir, entity.clone(), bridge, s.host.clone()))
            })
            .collect();

        let primary_host = self.host.clone();
        let primary_prefs = primary.read(cx).prefs.clone();
        let import_found = (!is_secondary && choices.import_settings).then_some(found.clone());
        let set_launch = !is_secondary && choices.launch_at_login;

        self.migration.running = true;
        self.migration.phase_status = Some(t!("wizard.batch_resolving").into_owned());
        shown.update(cx, |s, cx| {
            s.busy = true;
            s.status = Status::info(t!("wizard.batch_resolving"));
            cx.notify();
        });
        cx.notify();

        // Prepare resolution tasks for SharePoint libraries vs direct OneDrive roots.
        let sp_drives: Vec<DetectedDrive> = selected
            .iter()
            .filter(|d| d.kind == Some(DetectedDriveKind::SharePointLibrary))
            .cloned()
            .collect();
        let od_drives: Vec<DetectedDrive> = selected
            .iter()
            .filter(|d| d.kind != Some(DetectedDriveKind::SharePointLibrary))
            .cloned()
            .collect();

        // Build owner lookup data for background resolution.
        let owners_for_bg: Vec<(PathBuf, String, bool, Arc<bd_ffi::Bridge>)> = signed_accounts
            .iter()
            .map(|a| (a.data_dir.clone(), a.email.clone(), a.personal, a.bridge.clone()))
            .collect();

        cx.spawn(async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
            // Step 1: Resolve all selected SharePoint libraries via Microsoft Graph.
            enum ResolveStep {
                NeedsConsent { owner_email: String },
                Resolved(Vec<(DetectedDrive, bd_ffi::library::Library, PathBuf)>),
                Err(String),
            }
            let root_for_resolve = root.clone();
            let resolved_step = cx
                .background_spawn(async move {
                    let mut out = Vec::new();
                    for drive in sp_drives {
                        let owner = drive
                            .email
                            .as_deref()
                            .and_then(|e| {
                                owners_for_bg
                                    .iter()
                                    .find(|(_, em, _, _)| em.eq_ignore_ascii_case(e))
                            })
                            .or_else(|| owners_for_bg.iter().find(|(_, _, personal, _)| !*personal))
                            .or_else(|| owners_for_bg.first());
                        let Some((owner_dir, owner_email, _, bridge)) = owner else {
                            return ResolveStep::Err(
                                t!("library.no_account", account = drive.label.clone()).into_owned(),
                            );
                        };
                        let mut params = serde_json::json!({});
                        if let Some(ref u) = drive.web_url {
                            params["web_url"] = serde_json::json!(u);
                        }
                        if let Some(ref s) = drive.site_id {
                            params["site_id"] = serde_json::json!(s);
                        }
                        if let Some(ref w) = drive.web_id {
                            params["web_id"] = serde_json::json!(w);
                        }
                        if let Some(ref l) = drive.list_id {
                            params["list_id"] = serde_json::json!(l);
                        }
                        if let Some(ref st) = drive.site_title {
                            params["site_title"] = serde_json::json!(st);
                        }
                        if let Some(ref lt) = drive.library_title {
                            params["library_title"] = serde_json::json!(lt);
                        }
                        match crate::state::call_detailed(bridge, "resolve_library", params) {
                            Ok(reply) => {
                                let drive_id = reply["driveId"].as_str().unwrap_or_default().to_owned();
                                if drive_id.is_empty() {
                                    return ResolveStep::Err(t!("library.not_found").into_owned());
                                }
                                let list_id = reply["listId"]
                                    .as_str()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                                    .or_else(|| drive.list_id.clone())
                                    .unwrap_or_else(|| drive_id.clone());
                                let title = reply["title"]
                                    .as_str()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| drive.label.clone());
                                let web_url = reply["webUrl"]
                                    .as_str()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                                    .or_else(|| drive.web_url.clone())
                                    .unwrap_or_default();
                                let lib = bd_ffi::library::Library {
                                    drive_id,
                                    list_id,
                                    title,
                                    web_url,
                                    email: owner_email.clone(),
                                    account_profile: None,
                                };
                                out.push((drive, lib, owner_dir.clone()));
                            }
                            Err((code, _)) if code == "needs_sharepoint_consent" => {
                                return ResolveStep::NeedsConsent {
                                    owner_email: owner_email.clone(),
                                };
                            }
                            Err((_, msg)) => {
                                return ResolveStep::Err(
                                    t!(
                                        "library.no_access",
                                        account = owner_email.clone(),
                                        reason = msg
                                    )
                                    .into_owned(),
                                );
                            }
                        }
                    }
                    let _ = root_for_resolve;
                    ResolveStep::Resolved(out)
                })
                .await;

            // Step 2: On UI thread, handle incremental SharePoint consent or create library profiles.
            struct MigrationTarget {
                entity: Entity<AppState>,
                data_dir: PathBuf,
                bridge: Arc<bd_ffi::Bridge>,
                host: Arc<dyn Host>,
                drive: DetectedDrive,
            }
            let targets_res: Result<Vec<MigrationTarget>, Option<String>> = this
                .update(cx, |this, cx| {
                    let resolved_libs = match resolved_step {
                        ResolveStep::NeedsConsent { owner_email } => {
                            this.migration.running = false;
                            this.migration.phase_status = None;
                            this.shown().update(cx, |s, cx| {
                                s.busy = false;
                                let msg = t!("library.needs_consent", account = owner_email.clone()).into_owned();
                                s.report(Ok(msg), cx);
                            });
                            if let Some(owner_entity) = this.list.iter().find(|e| {
                                let s = e.read(cx);
                                !s.library
                                    && s.account
                                        .as_ref()
                                        .is_some_and(|a| a.email.eq_ignore_ascii_case(&owner_email))
                            }) {
                                owner_entity.update(cx, |s, cx| {
                                    s.sign_in_with_hint(
                                        Some(bd_ffi::SHAREPOINT_SCOPES),
                                        Some(&owner_email),
                                        cx,
                                    );
                                });
                            }
                            cx.notify();
                            return Err(None);
                        }
                        ResolveStep::Err(msg) => {
                            this.migration.running = false;
                            this.migration.phase_status = None;
                            this.shown().update(cx, |s, cx| {
                                s.busy = false;
                                s.report(Err(msg.clone()), cx);
                            });
                            cx.notify();
                            return Err(Some(msg));
                        }
                        ResolveStep::Resolved(v) => v,
                    };

                    let mut targets: Vec<MigrationTarget> = Vec::new();
                    // Match Personal/Business drives to their signed-in accounts.
                    for drive in &od_drives {
                        let matched = drive
                            .email
                            .as_deref()
                            .and_then(|e| signed_accounts.iter().find(|a| a.email.eq_ignore_ascii_case(e)))
                            .or_else(|| {
                                let want_personal = drive.kind == Some(DetectedDriveKind::Personal);
                                signed_accounts.iter().find(|a| a.personal == want_personal)
                            })
                            .or_else(|| signed_accounts.first());
                        if let Some(acc) = matched {
                            if !targets.iter().any(|t| t.data_dir == acc.data_dir) {
                                targets.push(MigrationTarget {
                                    entity: acc.entity.clone(),
                                    data_dir: acc.data_dir.clone(),
                                    bridge: acc.bridge.clone(),
                                    host: acc.host.clone(),
                                    drive: drive.clone(),
                                });
                            }
                        }
                    }

                    // Create or reuse SharePoint library profiles (sharing owning account's token.json).
                    for (drive, lib, owner_dir) in resolved_libs {
                        let existing_dir = bd_ffi::library::find(&root, &lib.list_id);
                        if let Some(dir) = existing_dir {
                            if let Some((_, entity, bridge, host)) =
                                existing_libraries.iter().find(|(d, _, _, _)| d == &dir)
                            {
                                targets.push(MigrationTarget {
                                    entity: entity.clone(),
                                    data_dir: dir,
                                    bridge: bridge.clone(),
                                    host: host.clone(),
                                    drive,
                                });
                                continue;
                            }
                        }
                        let dir = match bd_ffi::library::create(&root, &owner_dir, &lib) {
                            Ok(d) => d,
                            Err(e) => {
                                this.migration.running = false;
                                this.migration.phase_status = None;
                                this.shown().update(cx, |s, cx| {
                                    s.busy = false;
                                    s.report(Err(e.clone()), cx);
                                });
                                cx.notify();
                                return Err(Some(e));
                            }
                        };
                        let Some(lib_host) = this.host.for_account(&dir) else {
                            let _ = bd_ffi::profiles::remove(&dir);
                            let err = t!("error.not_on_this_system").into_owned();
                            this.migration.running = false;
                            this.migration.phase_status = None;
                            this.shown().update(cx, |s, cx| {
                                s.busy = false;
                                s.report(Err(err.clone()), cx);
                            });
                            cx.notify();
                            return Err(Some(err));
                        };
                        let _ = lib_host.set_folder_name(&lib.title);
                        let entity = cx.new(|cx| AppState::new(lib_host.clone(), cx));
                        this._watchers.push(Self::watch_account(&entity, cx));
                        this.list.push(entity.clone());
                        if let Some(bridge) = entity.read(cx).bridge() {
                            targets.push(MigrationTarget {
                                entity,
                                data_dir: dir,
                                bridge,
                                host: lib_host,
                                drive,
                            });
                        }
                    }
                    this.migration.phase_status = Some(t!("wizard.batch_indexing").into_owned());
                    this.shown().update(cx, |s, cx| {
                        s.status = Status::info(t!("wizard.batch_indexing"));
                        cx.notify();
                    });
                    cx.notify();
                    Ok(targets)
                })
                .unwrap_or(Err(None));

            let Ok(targets) = targets_res else {
                return;
            };

            // Step 3 (Phase 2, 3, 4 on background thread):
            // - Phase 2: Sequential Graph delta enumeration into SQLite while OneDrive stays active.
            // - Phase 3: Stop OneDrive ONCE (only after all Phase 2 indexing finishes, and only if permitted).
            // - Phase 4: In-place batch takeover per selected root (Windows/Linux) or parallel mount (macOS).
            let bg_targets: Vec<_> = targets
                .iter()
                .map(|t| (t.data_dir.clone(), t.bridge.clone(), t.host.clone(), t.drive.clone()))
                .collect();
            let primary_bridge = primary.read_with(cx, |s, _| s.bridge());

            let batch_result = cx
                .background_spawn(async move {
                    // Apply primary-only imported settings and launch_at_login.
                    if let (Some(found), Some(bridge)) = (&import_found, &primary_bridge) {
                        let mut prefs = primary_prefs;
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
                        let _ = crate::state::call(bridge, "set_prefs", serde_json::json!({ "prefs": prefs }));
                    }
                    let launch = if set_launch {
                        primary_host.set_launch_at_login(true).unwrap_or(false)
                    } else {
                        primary_host.launch_at_login()
                    };

                    // Phase 2: Sequential delta enumeration across all selected drives while OneDrive stays active.
                    for (_, bridge, _, _) in &bg_targets {
                        crate::state::call(bridge, "refresh", serde_json::json!({}))?;
                    }

                    // Phase 3: Stop OneDrive ONCE if permitted.
                    let mut stopped_onedrive = false;
                    if allow_stop_onedrive {
                        if do_in_place {
                            primary_host.stop_onedrive()?;
                            stopped_onedrive = true;
                        } else if primary_host.stop_onedrive().is_ok() {
                            stopped_onedrive = true;
                        }
                    }

                    // Phase 4: Take over every eligible selected root in-place, or mount side-by-side / macOS parallel.
                    let mut summaries: Vec<TakeoverSummary> = Vec::new();
                    for (data_dir, _, host, drive) in &bg_targets {
                        if do_in_place && stopped_onedrive && drive.can_take_over_in_place && host.supports_in_place_takeover() {
                            let summary =
                                host.take_over_onedrive_folder_without_stopping(&drive.folder, data_dir)?;
                            summaries.push(summary);
                        } else if choices.folder {
                            host.set_folder(true)?;
                        }
                    }
                    if !is_secondary {
                        primary_host.take_sync_links();
                    }

                    let onedrive = primary_host.find_onedrive();
                    let onedrive_stopped = primary_host.onedrive_stopped();
                    Ok::<_, String>((launch, onedrive, onedrive_stopped, summaries))
                })
                .await;

            // Step 4: Update UI state across all accounts.
            let _ = this.update(cx, |this, cx| {
                this.migration.running = false;
                this.migration.phase_status = None;
                match batch_result {
                    Ok((launch, onedrive, onedrive_stopped, summaries)) => {
                        let total_migrated = targets.len();
                        let total_kept_bytes: u64 = summaries.iter().map(|s| s.hydrated_kept_bytes).sum();
                        let total_pins: usize = summaries.iter().map(|s| s.pins_restored).sum();
                        let notice_msg = if !summaries.is_empty() {
                            t!(
                                "wizard.batch_takeover_done",
                                count = summaries.len(),
                                size = crate::state::human_size(total_kept_bytes),
                                pins = total_pins
                            )
                            .into_owned()
                        } else {
                            t!("wizard.batch_done", count = total_migrated).into_owned()
                        };
                        for target in &targets {
                            target.entity.update(cx, |s, cx| {
                                s.busy = false;
                                s.settings.onboarded = true;
                                s.settings.save();
                                s.folder_enabled = s.host.folder_enabled().or(s.folder_enabled);
                                s.folder_name = s.host.folder_name().map(Into::into);
                                s.takeover_active = s.host.takeover_active();
                                s.onedrive_stopped = onedrive_stopped;
                                s.onedrive = onedrive.clone();
                                s.status = Status::info(notice_msg.clone());
                                cx.notify();
                            });
                        }
                        this.first().update(cx, |s, cx| {
                            s.busy = false;
                            s.launch_at_login = launch;
                            s.takeover_active = s.host.takeover_active();
                            s.onedrive_stopped = onedrive_stopped;
                            s.onedrive = onedrive.clone();
                            s.notice = Some(Status::info(notice_msg.clone()));
                            cx.notify();
                        });
                        this.shown().update(cx, |s, cx| {
                            s.busy = false;
                            s.settings.onboarded = true;
                            s.settings.save();
                            s.notice = Some(Status::info(notice_msg.clone()));
                            cx.notify();
                        });
                    }
                    Err(e) => {
                        this.shown().update(cx, |s, cx| {
                            s.busy = false;
                            s.report(Err(e.clone()), cx);
                        });
                    }
                }
                this.sync_tray(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Atomically reverts every taken-over BetterDrive root (primary, secondary, and
    /// SharePoint libraries), clears the shared multi-root journal, restores OneDrive's
    /// registry/autostart entries, and relaunches OneDrive once.
    pub fn revert_all_takeovers(&mut self, cx: &mut Context<Self>) {
        use rust_i18n::t;

        if self.migration.running {
            return;
        }
        let primary = self.first();
        let primary_host = self.host.clone();
        let Some(root) = self.root() else {
            primary.update(cx, |s, cx| s.revert_onedrive_takeover(cx));
            return;
        };

        // Collect every host that currently has an active takeover (both live entities and
        // any entries recorded in the shared multi-root takeover journal).
        let mut hosts_to_revert: Vec<(PathBuf, Arc<dyn Host>)> = Vec::new();
        for entity in &self.list {
            let s = entity.read(cx);
            if s.takeover_active {
                if let Ok(dir) = s.host.data_dir() {
                    hosts_to_revert.push((dir, s.host.clone()));
                }
            }
        }
        let journal = crate::takeover_journal::load_journal(&root);
        for entry in journal.roots {
            if !hosts_to_revert.iter().any(|(d, _)| d == &entry.account_data_dir) {
                if entry.account_data_dir == root {
                    hosts_to_revert.push((root.clone(), primary_host.clone()));
                } else if let Some(h) = primary_host.for_account(&entry.account_data_dir) {
                    hosts_to_revert.push((entry.account_data_dir, h));
                }
            }
        }

        if hosts_to_revert.is_empty() {
            primary.update(cx, |s, cx| s.restore_onedrive(cx));
            return;
        }

        self.migration.running = true;
        primary.update(cx, |s, cx| {
            s.busy = true;
            s.status = Status::info(t!("status.restoring_onedrive"));
            cx.notify();
        });
        cx.notify();

        cx.spawn(async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
            let res = cx
                .background_spawn(async move {
                    // 1. Unregister & clean up every taken-over BetterDrive root without relaunching OneDrive yet.
                    for (_, host) in &hosts_to_revert {
                        host.revert_takeover_root_only()?;
                    }
                    // 2. Clear the shared multi-root takeover journal.
                    crate::takeover_journal::clear_journal(&root);
                    // 3. Restore OneDrive SyncEngines, NavPane, autostart, and relaunch OneDrive ONCE.
                    if primary_host.onedrive_stopped() {
                        primary_host.restore_onedrive()?;
                    }
                    let onedrive = primary_host.find_onedrive();
                    let stopped = primary_host.onedrive_stopped();
                    let migrated = primary_host.migrated_folders();
                    Ok::<_, String>((onedrive, stopped, migrated))
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.migration.running = false;
                match res {
                    Ok((onedrive, stopped, migrated)) => {
                        let msg = t!("status.onedrive_restored").into_owned();
                        for entity in &this.list {
                            entity.update(cx, |s, cx| {
                                s.busy = false;
                                s.onedrive = onedrive.clone();
                                s.onedrive_stopped = stopped;
                                s.takeover_active = s.host.takeover_active();
                                s.folder_enabled = s.host.folder_enabled().or(s.folder_enabled);
                                s.migrated_folders = migrated.clone();
                                s.status = Status::info(msg.clone());
                                cx.notify();
                            });
                        }
                        this.first().update(cx, |s, cx| {
                            s.notice = Some(Status::info(msg.clone()));
                            cx.notify();
                        });
                    }
                    Err(e) => {
                        this.first().update(cx, |s, cx| {
                            s.busy = false;
                            s.report(Err(e.clone()), cx);
                        });
                    }
                }
                this.sync_tray(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// The app's data folder.
    pub fn root(&self) -> Option<std::path::PathBuf> {
        self.host.data_dir().ok()
    }

    /// The "Sync" button of a SharePoint library was pressed: adds the
    /// library, read as the account the link names, with its own folder.
    pub fn open_link(&mut self, raw_link: &str, cx: &mut Context<Self>) {
        use bd_ffi::library;
        use rust_i18n::t;

        let shown = self.shown();
        let Some(link) = library::parse(raw_link) else {
            shown.update(cx, |state, cx| {
                state.report(Err(t!("library.bad_link").into_owned()), cx)
            });
            return;
        };
        let Some(root) = self.root() else { return };
        let dir_of = |state: &Entity<AppState>, cx: &Context<Self>| state.read(cx).host.data_dir().ok();
        // Already here: shown again.
        if let Some(dir) = library::find(&root, &link.list_id) {
            if let Some(index) = self
                .list
                .iter()
                .position(|state| dir_of(state, cx).as_ref() == Some(&dir))
            {
                self.current = index;
                cx.notify();
                let told = t!("library.already", name = link.title()).into_owned();
                self.shown().update(cx, |state, cx| state.report(Ok(told), cx));
                return;
            }
        }
        if !self.adding_links.insert(link.list_id.to_lowercase()) {
            return;
        }
        if !self.can_add() {
            self.adding_links.remove(&link.list_id.to_lowercase());
            shown.update(cx, |state, cx| {
                state.report(Err(t!("error.not_on_this_system").into_owned()), cx)
            });
            return;
        }
        // The account the browser used; failing that, the first one signed in.
        let accounts: Vec<_> = self
            .list
            .iter()
            .enumerate()
            .filter(|(_, state)| state.read(cx).signed_in)
            .filter_map(|(idx, state)| {
                let dir = dir_of(state, cx)?;
                let account = state.read(cx);
                let email = account
                    .account
                    .as_ref()
                    .map(|a| a.email.to_lowercase())
                    .unwrap_or_default();
                let personal = account.account.as_ref().is_some_and(|a| a.personal);
                Some((idx, dir, email, personal, account.bridge()?))
            })
            .filter(|(_, dir, ..)| library::load(dir).is_none())
            .collect();
        let chosen = accounts
            .iter()
            .find(|(_, _, email, ..)| !link.email.is_empty() && *email == link.email)
            .or_else(|| accounts.iter().find(|(_, _, _, personal, _)| !personal))
            .cloned();
        let wanted = if link.email.is_empty() {
            link.host.clone()
        } else {
            link.email.clone()
        };
        let Some((account_idx, source, email, _, bridge)) = chosen else {
            self.adding_links.remove(&link.list_id.to_lowercase());
            let told = t!("library.no_account", account = wanted).into_owned();
            shown.update(cx, |state, cx| state.report(Err(told), cx));
            return;
        };
        self.pending_links.push_back(PendingLibraryLink {
            raw_link: raw_link.to_owned(),
            link,
            root,
            account_idx,
            source,
            account_email: email,
            bridge,
        });
        cx.notify();
    }

    /// The SharePoint library link currently awaiting user confirmation, if any.
    pub fn pending_link(&self) -> Option<&PendingLibraryLink> {
        self.pending_links.front()
    }

    /// Dismisses or declines the current SharePoint library confirmation prompt
    /// and cleans up its pending `adding_links` reservation.
    pub fn cancel_pending_link(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.pending_links.pop_front() {
            self.adding_links.remove(&pending.link.list_id.to_lowercase());
            cx.notify();
        }
    }

    /// Confirms the current SharePoint library prompt and dispatches
    /// `library_drive`, scope upgrade (`sign_in_with_scopes`), and `library::create`.
    pub fn confirm_pending_link(&mut self, cx: &mut Context<Self>) {
        use bd_ffi::library;
        use rust_i18n::t;

        let Some(pending) = self.pending_links.pop_front() else {
            return;
        };
        cx.notify();

        let PendingLibraryLink {
            raw_link,
            link,
            root,
            account_idx,
            source,
            account_email: email,
            bridge,
        } = pending;
        let title = link.title();
        // Re-check for duplicate before dispatching network / scope upgrade work.
        if library::find(&root, &link.list_id).is_some() {
            self.adding_links.remove(&link.list_id.to_lowercase());
            let told = t!("library.already", name = title).into_owned();
            self.shown().update(cx, |state, cx| state.report(Ok(told), cx));
            cx.notify();
            return;
        }
        // Forward the already-validated original link so percent-encoding in `webUrl` is preserved.
        let address = raw_link;
        let consent_bridge = bridge.clone();
        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                let found = cx
                    .background_spawn(async move {
                        crate::state::call_detailed(
                            &bridge,
                            "library_drive",
                            serde_json::json!({ "link": address }),
                        )
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.adding_links.remove(&link.list_id.to_lowercase());
                    // Re-check for duplicate after async network lookup.
                    if library::find(&root, &link.list_id).is_some() {
                        let told = t!("library.already", name = title.clone()).into_owned();
                        this.shown().update(cx, |state, cx| state.report(Ok(told), cx));
                        cx.notify();
                        return;
                    }
                    if let Err((code, _)) = &found {
                        if code == "needs_sharepoint_consent" {
                            if account_idx < this.list.len() {
                                this.current = account_idx;
                            }
                            let told = t!("library.needs_consent", account = email.clone()).into_owned();
                            this.shown().update(cx, |state, cx| {
                                state.report(Ok(told), cx);
                                state.sign_in_with_scopes(Some(bd_ffi::SHAREPOINT_SCOPES), cx);
                            });
                            cx.notify();
                            return;
                        }
                    }
                    let sp_consent_scope = found.as_ref().ok().and_then(|reply| {
                        (reply["needsSharepointRestConsent"].as_bool() == Some(true))
                            .then(|| reply["sharepointScope"].as_str().filter(|s| !s.is_empty()).map(str::to_owned))
                            .flatten()
                    });
                    let drive = found.map_err(|(_, msg)| msg).and_then(|reply| {
                        reply["driveId"]
                            .as_str()
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned)
                            .ok_or_else(|| t!("library.not_found").into_owned())
                    });
                    let added = drive
                        .map_err(|reason| {
                            t!("library.no_access", account = email.clone(), reason = reason).into_owned()
                        })
                        .and_then(|drive_id| {
                            let library = library::Library {
                                drive_id,
                                list_id: link.list_id.clone(),
                                title: title.clone(),
                                web_url: link.web_url.clone(),
                                email: email.clone(),
                                account_profile: None,
                            };
                            let dir = library::create(&root, &source, &library)?;
                            match this.host.for_account(&dir) {
                                Some(host) => Ok(host),
                                None => {
                                    if let Err(err) = bd_ffi::profiles::remove(&dir) {
                                        tracing::warn!(
                                            dir = %dir.display(),
                                            error = %err,
                                            "failed to remove library profile directory after host creation failed"
                                        );
                                    }
                                    Err(t!("error.not_on_this_system").into_owned())
                                }
                            }
                        });
                    match added {
                        Ok(host) => {
                            // Named like the library; the person can change it before syncing.
                            if let Err(err) = host.set_folder_name(&title) {
                                tracing::warn!(
                                    title = %title,
                                    error = %err,
                                    "failed to set library folder name"
                                );
                            }
                            let entity = cx.new(|cx| AppState::new(host, cx));
                            this._watchers.push(Self::watch_account(&entity, cx));
                            this.list.push(entity.clone());
                            this.current = this.list.len() - 1;
                            this.sync_tray(cx);
                            if let Some(scope) = sp_consent_scope {
                                this.request_sharepoint_rest_consent(
                                    consent_bridge.clone(),
                                    entity,
                                    scope,
                                    email.clone(),
                                    cx,
                                );
                            }
                        }
                        Err(e) => this.shown().update(cx, |state, cx| state.report(Err(e), cx)),
                    }
                    cx.notify();
                });
            },
        )
        .detach();
    }

    /// Runs a one-time dynamic browser consent for `https://<tenant>.sharepoint.com/AllSites.Read`
    /// on the owning work account so BetterDrive can proactively sync SharePoint permissions
    /// without requiring a separate Entra app registration. Falls back silently if dismissed.
    fn request_sharepoint_rest_consent(
        &self,
        owner_bridge: Arc<bd_ffi::Bridge>,
        library_entity: Entity<AppState>,
        scope: String,
        login_hint: String,
        cx: &mut Context<Self>,
    ) {
        use rust_i18n::t;

        let client_id = self.host.client_id();
        if client_id.is_empty() {
            return;
        }
        let lib_weak = library_entity.downgrade();
        cx.spawn(async move |_, cx: &mut gpui_kit::AsyncApp| {
            let begin_bridge = owner_bridge.clone();
            let begin = cx
                .background_spawn(async move {
                    crate::state::call(
                        &begin_bridge,
                        "consent_scope_begin",
                        serde_json::json!({
                            "client_id": client_id,
                            "scope": scope,
                            "login_hint": login_hint,
                        }),
                    )
                })
                .await;
            let Ok(reply) = begin else {
                return;
            };
            let uri = reply["uri"].as_str().unwrap_or("").to_owned();
            if uri.is_empty() {
                return;
            }
            let _ = lib_weak.update(cx, |state, cx| {
                cx.open_url(&uri);
                state.show_notice(t!("library.consent_permissions").into_owned(), cx);
            });
            let finish = cx
                .background_spawn(async move {
                    crate::state::call(&owner_bridge, "consent_scope_finish", serde_json::json!({}))
                })
                .await;
            if finish.is_ok() {
                let _ = lib_weak.update(cx, |state, cx| {
                    state.show_notice(t!("library.consent_permissions_done").into_owned(), cx);
                    if state.settings.onboarded && !state.busy {
                        state.refresh(cx);
                    }
                });
            }
        })
        .detach();
    }

    /// Takes a further account out of the window and forgets its data. The
    /// caller has already removed its folder and signed it out.
    pub fn forget(&mut self, index: usize, cx: &mut Context<Self>) {
        if index == 0 || index >= self.list.len() {
            return;
        }
        let state = self.list.remove(index);
        if index < self._watchers.len() {
            drop(self._watchers.remove(index));
        }
        let dir = state.read(cx).host.data_dir().ok();
        let was_enabled = state.read(cx).folder_enabled == Some(true);
        let host = state.read(cx).host.clone();
        state.update(cx, |s, cx| s.cancel_sign_in(cx));
        if was_enabled {
            if let Err(err) = host.set_folder(false) {
                tracing::warn!(error = %err, "failed to disable folder while forgetting account");
            }
        }
        host.stop();
        drop(state);
        if let Some(dir) = dir {
            // Cancel any pending library confirmation targeting the forgotten account.
            let mut kept = std::collections::VecDeque::with_capacity(self.pending_links.len());
            while let Some(pending) = self.pending_links.pop_front() {
                if pending.source == dir {
                    self.adding_links.remove(&pending.link.list_id.to_lowercase());
                } else {
                    kept.push_back(pending);
                }
            }
            self.pending_links = kept;
            // Best effort: what is left is removed at the next start.
            let token_path = dir.join("token.json");
            match std::fs::remove_file(&token_path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    tracing::warn!(
                        path = %token_path.display(),
                        error = %err,
                        "failed to remove token file while forgetting account"
                    );
                }
            }
            if let Err(err) = bd_ffi::profiles::remove(&dir) {
                tracing::warn!(
                    dir = %dir.display(),
                    error = %err,
                    "failed to remove profile directory while forgetting account"
                );
            }
        }
        if self.current >= self.list.len() || self.current == index {
            self.current = 0;
        } else if self.current > index {
            self.current -= 1;
        }
        self.sync_tray(cx);
        cx.notify();
    }

    /// Stops serving every folder: the app quits.
    pub fn stop(&self, cx: &gpui_kit::App) {
        for state in &self.list {
            state.read(cx).host.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_drives() -> Vec<DetectedDrive> {
        vec![
            DetectedDrive {
                kind: Some(DetectedDriveKind::SharePointLibrary),
                label: "Finance - Reports".into(),
                email: Some("alice@contoso.com".into()),
                folder: PathBuf::from("/tmp/Contoso/Finance - Reports"),
                can_take_over_in_place: true,
                ..DetectedDrive::default()
            },
            DetectedDrive {
                kind: Some(DetectedDriveKind::Personal),
                label: "OneDrive - Personal".into(),
                email: Some("me@outlook.com".into()),
                folder: PathBuf::from("/tmp/OneDrive"),
                can_take_over_in_place: true,
                ..DetectedDrive::default()
            },
            DetectedDrive {
                kind: Some(DetectedDriveKind::Business),
                label: "OneDrive - Contoso".into(),
                email: Some("alice@contoso.com".into()),
                folder: PathBuf::from("/tmp/OneDrive - Contoso"),
                can_take_over_in_place: true,
                ..DetectedDrive::default()
            },
            DetectedDrive {
                kind: Some(DetectedDriveKind::SharePointLibrary),
                label: "Engineering - Documents".into(),
                email: Some("alice@contoso.com".into()),
                folder: PathBuf::from("/tmp/Contoso/Engineering - Documents"),
                can_take_over_in_place: true,
                ..DetectedDrive::default()
            },
        ]
    }

    #[test]
    fn groups_detected_drives_by_account_with_root_first() {
        let groups = group_detected_drives(&sample_drives());
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].email.as_deref(), Some("alice@contoso.com"));
        assert_eq!(groups[0].drives.len(), 3);
        assert_eq!(groups[0].drives[0].kind, Some(DetectedDriveKind::Business));
        assert_eq!(groups[0].drives[1].label, "Engineering - Documents");
        assert_eq!(groups[0].drives[2].label, "Finance - Reports");

        assert_eq!(groups[1].email.as_deref(), Some("me@outlook.com"));
        assert_eq!(groups[1].drives.len(), 1);
    }

    #[test]
    fn filters_already_mounted_drives_and_tracks_selection() {
        let drives = sample_drives();
        let remaining = filter_unmigrated_drives(&drives, &[PathBuf::from("/tmp/OneDrive")]);
        assert_eq!(remaining.len(), 3);
        assert!(remaining.iter().all(|d| d.folder != Path::new("/tmp/OneDrive")));

        let mut orch = MigrationOrchestrator::default();
        assert!(orch.all_selected(&drives));
        assert_eq!(orch.selected_drives(&drives).len(), 4);

        orch.toggle(Path::new("/tmp/Contoso/Finance - Reports"));
        assert!(!orch.all_selected(&drives));
        assert_eq!(orch.selected_drives(&drives).len(), 3);
        assert!(!orch.is_selected(Path::new("/tmp/Contoso/Finance - Reports")));

        // Partial-selection guardrail: never stop OneDrive automatically when unselected drives remain.
        assert!(!should_stop_onedrive(false, false, true));
        assert!(should_stop_onedrive(false, true, true));
        assert!(should_stop_onedrive(true, false, true));
        assert!(!should_stop_onedrive(true, true, false));
    }
}
