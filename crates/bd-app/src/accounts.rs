//! The accounts of this computer: one [`AppState`] each, and the one the
//! window shows. The first account's state also carries what belongs to the
//! app itself (language, appearance, updates, the tray menu).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use bd_ffi::prefs::Prefs;
use gpui_kit::{AppContext, Context, Entity, EntityId, Subscription};

use crate::host::{DetectedDrive, DetectedDriveKind, Host, OneDriveFound, TakeoverSummary};
use crate::state::{
    activity_changed, format_migration_outcome, now, run_migration_pipeline, task_belongs_to_account, AppState,
    EngineClient, MigrationRunConfig, MigrationRunOutcome, MigrationTargetSpec, SharedGlobalSnapshot, Status,
};

/// Attempts once to remove a forgotten profile directory, treating already-missing
/// directories as clean success.
fn try_remove_profile_dir(dir: &Path) -> std::io::Result<()> {
    match bd_ffi::profiles::remove(dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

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

/// Tracks an in-flight (or recently failed) OAuth sign-in or SharePoint consent flow
/// initiated during multi-drive migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveMigrationAuth<E = Entity<AppState>> {
    pub entity: E,
    pub expected_email: Option<String>,
    /// Snapshot of `auth.sign_in_seq` when this OAuth flow started so we can distinguish
    /// a newly completed sign-in/consent from cancellation or failure.
    pub start_sign_in_seq: u64,
}

/// Snapshot of an observed account's OAuth state used to drive [`MigrationOrchestrator`]
/// transitions in `Accounts::watch_account`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthProgressSnapshot {
    pub busy: bool,
    pub signed_in: bool,
    pub sign_in_seq: u64,
    pub account_email: Option<String>,
    pub has_login_prompt: bool,
    pub failed: bool,
}

/// Outcome of evaluating an observed [`ActiveMigrationAuth`] update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MigrationAuthTransition {
    /// Sign-in is still running or waiting for `load_account` to populate `auth.account`.
    Pending,
    /// Sign-in completed for the expected account; resume batch migration if `resume_folder` is `Some`.
    Completed { resume_folder: Option<Option<String>> },
    /// Sign-in failed (`pending_resume` cleared; `active_auth` kept so the error remains visible).
    Failed,
    /// Sign-in was cancelled (`pending_resume` and `active_auth` cleared).
    Cancelled,
    /// Sign-in completed for a different email than requested (`pending_resume` and `active_auth`
    /// cleared immediately to prevent retry loops).
    MismatchedEmail {
        expected: String,
        actual: String,
        had_pending_resume: bool,
    },
}

/// Overall phase of an active multi-drive migration batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MigrationOverallPhase {
    Resolving,
    Indexing,
    StoppingOneDrive,
    TakingOver,
}

/// Per-drive live stage during an active multi-drive migration batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MigrationDriveStage {
    Pending,
    Resolving,
    Indexing {
        items: u64,
        total: u64,
    },
    Indexed,
    TakingOver {
        progress: Option<crate::host::TakeoverStageProgress>,
    },
    Done,
    Failed(String),
}

/// Live UI progress entry for one drive in a running batch migration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationDriveProgress {
    pub label: String,
    pub folder: PathBuf,
    pub is_sharepoint: bool,
    pub stage: MigrationDriveStage,
}

/// Snapshot rendered by the dedicated migration progress screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationProgress {
    pub phase: MigrationOverallPhase,
    pub drives: Vec<MigrationDriveProgress>,
    /// True during Phases 1 & 2 (before OneDrive is stopped), when cancelling is 100% safe.
    pub cancellable: bool,
    pub cancelling: bool,
}

/// Cross-account migration orchestrator state owned by [`Accounts`].
pub struct MigrationOrchestrator<E = Entity<AppState>> {
    /// Normalized folder keys explicitly unchecked by the user in `WizardStep::Detected`.
    /// All detected drives are selected by default.
    deselected_folders: HashSet<String>,
    /// Explicit user confirmation to stop OneDrive even when some detected drives remain unselected.
    pub confirm_stop_with_unselected: bool,
    /// True while a multi-drive batch migration or atomic rollback is running.
    pub running: bool,
    /// Current human-readable phase status during batch execution.
    pub phase_status: Option<String>,
    /// Active (or recently failed) migration OAuth target account and expected email.
    pub active_auth: Option<ActiveMigrationAuth<E>>,
    /// Saved `folder_name` continuation for a paused `finish_batch_migration` call waiting on `active_auth`.
    pub pending_resume: Option<Option<String>>,
    /// Structured per-drive live progress for the active batch migration screen.
    pub progress: Option<MigrationProgress>,
    /// Cooperative cancel signal for in-flight Phase 1/2 batch migration work.
    cancel_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Bridges currently running Phase 2 `refresh`, signalled on cancel.
    cancel_bridges: Vec<Arc<dyn EngineClient>>,
}

impl<E: std::fmt::Debug> std::fmt::Debug for MigrationOrchestrator<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MigrationOrchestrator")
            .field("deselected_folders", &self.deselected_folders)
            .field("confirm_stop_with_unselected", &self.confirm_stop_with_unselected)
            .field("running", &self.running)
            .field("phase_status", &self.phase_status)
            .field("active_auth", &self.active_auth)
            .field("pending_resume", &self.pending_resume)
            .field("progress", &self.progress)
            .finish()
    }
}

impl<E> Default for MigrationOrchestrator<E> {
    fn default() -> Self {
        Self {
            deselected_folders: HashSet::new(),
            confirm_stop_with_unselected: false,
            running: false,
            phase_status: None,
            active_auth: None,
            pending_resume: None,
            progress: None,
            cancel_flag: None,
            cancel_bridges: Vec::new(),
        }
    }
}

impl<E> MigrationOrchestrator<E> {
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
        drives.iter().filter(|d| self.is_selected(&d.folder)).cloned().collect()
    }

    pub fn all_selected(&self, drives: &[DetectedDrive]) -> bool {
        drives.iter().all(|d| self.is_selected(&d.folder))
    }

    /// Evaluates the latest observed state of `active_auth` and updates `active_auth` / `pending_resume`.
    pub(crate) fn evaluate_active_auth(&mut self, snap: &AuthProgressSnapshot) -> MigrationAuthTransition {
        let Some(active) = self.active_auth.as_ref() else {
            return MigrationAuthTransition::Pending;
        };
        if snap.busy || snap.has_login_prompt {
            return MigrationAuthTransition::Pending;
        }
        if snap.failed {
            self.pending_resume = None;
            return MigrationAuthTransition::Failed;
        }
        if snap.sign_in_seq != active.start_sign_in_seq && snap.signed_in {
            let Some(actual_email) = snap.account_email.as_deref() else {
                // Wait for `load_account` to populate `auth.account` before resuming,
                // otherwise `is_email_signed_in` will still see the account as unsigned.
                return MigrationAuthTransition::Pending;
            };
            if let Some(expected) = active.expected_email.as_deref() {
                if !actual_email.eq_ignore_ascii_case(expected) {
                    let expected = expected.to_owned();
                    let actual = actual_email.to_owned();
                    let had_pending_resume = self.pending_resume.take().is_some();
                    self.active_auth = None;
                    return MigrationAuthTransition::MismatchedEmail {
                        expected,
                        actual,
                        had_pending_resume,
                    };
                }
            }
            self.active_auth = None;
            let resume_folder = self.pending_resume.take();
            return MigrationAuthTransition::Completed { resume_folder };
        }
        // Neither busy, prompting, failed, nor newly signed in -> cancelled.
        self.pending_resume = None;
        self.active_auth = None;
        MigrationAuthTransition::Cancelled
    }

    fn reset_active_run(&mut self) {
        self.running = false;
        self.phase_status = None;
        self.progress = None;
        self.cancel_flag = None;
        self.cancel_bridges.clear();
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
    pub bridge: Arc<dyn EngineClient>,
}

/// Returns true if `snapshot` has at least one running task belonging to `data_path`
/// (including untagged tasks whose `account` is empty).
pub(crate) fn account_has_running_tasks(snapshot: &bd_activity::Snapshot, data_path: &str) -> bool {
    snapshot
        .running
        .iter()
        .any(|task| task_belongs_to_account(task, data_path))
}

/// Decision for a single tick of the centralized global poller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PollScheduleDecision {
    pub poll_activity: bool,
    pub poll_logs: bool,
    pub full_snapshot: bool,
}

/// Computes what the single global polling loop should fetch on a given tick.
///
/// When the window is open, ticks fire every 500 ms: logs are checked every 500 ms
/// (via `log_seq`), and full activity + prefs are polled every 1 s (even ticks).
/// When the window is closed in the tray, ticks fire every 2 s and poll only
/// `live_snapshot()` + prefs while skipping logs and activity history.
pub(crate) fn poll_schedule_decision(
    window_open: bool,
    half_tick: u64,
    cur_log_seq: u64,
    seen_log_seq: u64,
) -> PollScheduleDecision {
    let poll_activity = !window_open || half_tick.is_multiple_of(2);
    let poll_logs = window_open && cur_log_seq != seen_log_seq;
    PollScheduleDecision {
        poll_activity,
        poll_logs,
        full_snapshot: window_open,
    }
}

/// Values fetched off the UI thread during one global poll tick.
pub(crate) struct GlobalPollUpdate {
    pub activity: Option<bd_activity::Snapshot>,
    pub prefs: Option<Arc<Prefs>>,
    pub logs: Option<(u64, Vec<bd_activity::LogEntry>)>,
}

/// Mutable view of one account's global-snapshot fields passed to `GlobalPollState::apply_poll_update`.
pub(crate) struct AccountPollState<'a> {
    pub data_path: &'a str,
    pub folder_enabled: Option<bool>,
    pub can_accept_polled_prefs: bool,
    pub activity: &'a mut Arc<bd_activity::Snapshot>,
    pub logs: &'a mut Arc<Vec<bd_activity::LogEntry>>,
    pub log_seq: &'a mut u64,
    pub prefs: &'a mut Arc<Prefs>,
}

/// Summary of what changed during a global poll tick so `Accounts` can dispatch
/// at most one `sync_tray` and one `cx.notify`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct GlobalPollOutcome {
    pub activity_changed: bool,
    pub prefs_changed: bool,
    pub logs_changed: bool,
    pub should_sync_tray: bool,
    pub should_notify: bool,
    pub disk_refresh_count: usize,
}

/// Canonical process-global activity, logs, and preferences owned by [`Accounts`]
/// and distributed to every [`AppState`] via O(1) `Arc::clone`.
pub(crate) struct GlobalPollState<K = EntityId> {
    pub activity: Arc<bd_activity::Snapshot>,
    pub logs: Arc<Vec<bd_activity::LogEntry>>,
    pub log_seq: u64,
    pub prefs: Arc<Prefs>,
    /// Tracks per-account active transfer state for account-scoped `refresh_disk_usage`.
    account_had_running: HashMap<K, bool>,
    /// True when at least one account was skipped during a prefs update (`busy` or `prefs_in_flight > 0`)
    /// so we retry sharing `self.prefs` on subsequent ticks until all accounts converge.
    has_deferred_prefs: bool,
}

impl<K: Copy + Eq + Hash> GlobalPollState<K> {
    pub(crate) fn new_from_process(window_open: bool) -> Self {
        let activity = Arc::new(if window_open {
            bd_activity::snapshot()
        } else {
            bd_activity::live_snapshot()
        });
        let (logs, log_seq) = if window_open {
            (Arc::new(bd_activity::logs()), bd_activity::log_seq())
        } else {
            (Arc::new(Vec::new()), 0)
        };
        let prefs = bd_ffi::prefs::current();
        Self::from_parts(activity, logs, log_seq, prefs)
    }

    pub(crate) fn from_parts(
        activity: Arc<bd_activity::Snapshot>,
        logs: Arc<Vec<bd_activity::LogEntry>>,
        log_seq: u64,
        prefs: Arc<Prefs>,
    ) -> Self {
        Self {
            activity,
            logs,
            log_seq,
            prefs,
            account_had_running: HashMap::new(),
            has_deferred_prefs: false,
        }
    }

    pub(crate) fn shared_snapshot(&self) -> SharedGlobalSnapshot {
        SharedGlobalSnapshot {
            activity: Arc::clone(&self.activity),
            logs: Arc::clone(&self.logs),
            log_seq: self.log_seq,
            prefs: Arc::clone(&self.prefs),
        }
    }

    pub(crate) fn register_account(&mut self, key: K, data_path: &str) {
        let has_running = account_has_running_tasks(&self.activity, data_path);
        self.account_had_running.insert(key, has_running);
    }

    pub(crate) fn unregister_account(&mut self, key: K) {
        self.account_had_running.remove(&key);
    }

    /// Applies one global poll tick across all registered accounts using O(1) `Arc::clone`
    /// shares and account-scoped transfer completion detection.
    pub(crate) fn apply_poll_update<I, F>(
        &mut self,
        update: GlobalPollUpdate,
        account_keys: I,
        mut visit: F,
    ) -> GlobalPollOutcome
    where
        I: IntoIterator<Item = K>,
        F: FnMut(K, &mut dyn FnMut(AccountPollState<'_>) -> bool),
    {
        let mut outcome = GlobalPollOutcome::default();

        if let Some(new_activity) = update.activity {
            if activity_changed(&new_activity, &self.activity) {
                self.activity = Arc::new(new_activity);
                outcome.activity_changed = true;
            }
        }

        let mut canonical_prefs_changed = false;
        let check_prefs = if let Some(new_prefs) = update.prefs {
            if *new_prefs != *self.prefs {
                self.prefs = new_prefs;
                canonical_prefs_changed = true;
                true
            } else {
                self.has_deferred_prefs
            }
        } else {
            false
        };

        if let Some((seq, new_logs)) = update.logs {
            if seq != self.log_seq {
                self.log_seq = seq;
                self.logs = Arc::new(new_logs);
                outcome.logs_changed = true;
            }
        }

        if outcome.activity_changed || check_prefs || outcome.logs_changed {
            let mut any_deferred_prefs = false;
            for key in account_keys {
                let mut apply_to_account = |acc: AccountPollState<'_>| -> bool {
                    let mut needs_disk_refresh = false;
                    if outcome.activity_changed {
                        let had_running = self.account_had_running.get(&key).copied().unwrap_or(false);
                        let has_running = account_has_running_tasks(&self.activity, acc.data_path);
                        self.account_had_running.insert(key, has_running);
                        let finished_transfers = had_running && !has_running;
                        *acc.activity = Arc::clone(&self.activity);
                        if finished_transfers && acc.folder_enabled == Some(true) {
                            needs_disk_refresh = true;
                            outcome.disk_refresh_count += 1;
                        }
                    }
                    if check_prefs && !Arc::ptr_eq(acc.prefs, &self.prefs) {
                        if acc.can_accept_polled_prefs {
                            if **acc.prefs != *self.prefs {
                                outcome.prefs_changed = true;
                            }
                            *acc.prefs = Arc::clone(&self.prefs);
                        } else {
                            any_deferred_prefs = true;
                        }
                    }
                    if outcome.logs_changed {
                        *acc.logs = Arc::clone(&self.logs);
                        *acc.log_seq = self.log_seq;
                    }
                    needs_disk_refresh
                };
                visit(key, &mut apply_to_account);
            }
            if check_prefs {
                self.has_deferred_prefs = any_deferred_prefs;
            }
        }

        outcome.prefs_changed |= canonical_prefs_changed;
        outcome.should_sync_tray = outcome.activity_changed || outcome.prefs_changed;
        outcome.should_notify = outcome.activity_changed || outcome.prefs_changed || outcome.logs_changed;
        outcome
    }
}

pub struct Accounts {
    pub list: Vec<Entity<AppState>>,
    /// Index of the account the window shows.
    pub current: usize,
    /// The first account's host: it makes the hosts of the others.
    host: Arc<dyn Host>,
    /// Cross-account multi-drive migration orchestrator.
    pub migration: MigrationOrchestrator,
    /// Canonical process-global snapshots shared with every [`AppState`] via `Arc`.
    global: GlobalPollState<EntityId>,
    /// SharePoint library `list_id`s currently awaiting confirmation or being added
    /// (prevents duplicate rapid clicks).
    adding_links: HashSet<String>,
    /// Validated SharePoint links awaiting explicit user confirmation.
    pending_links: std::collections::VecDeque<PendingLibraryLink>,
    /// Selected existing OneDrive / SharePoint folder staged for direct import from `+`.
    pub folder_import: Option<crate::onedrive_folder_import::ImportedFolderCandidate>,
    /// Inline validation or resolution error shown on the folder-import card.
    pub folder_import_error: Option<String>,
    /// Unmigrated folders discovered from local `SyncEngineDatabase.db` files / OneDrive registry.
    pub importable_db_folders: Vec<crate::onedrive_folder_import::ImportedFolderCandidate>,
    /// True while waiting for SharePoint OAuth consent to auto-resume `confirm_folder_import`.
    pending_folder_import_resume: bool,
    /// Watches secondary accounts so unlinking cleans them up even if the user switched away.
    _watchers: Vec<Subscription>,
}

impl Accounts {
    /// The first account, then those found in the data folder. A further
    /// account that never signed in (an addition given up) is forgotten.
    pub fn new(host: Arc<dyn Host>, cx: &mut Context<Self>) -> Self {
        let mut global = GlobalPollState::new_from_process(crate::is_window_open());
        let first_shared = global.shared_snapshot();
        let first = cx.new(|cx| AppState::new(host.clone(), first_shared, cx));
        // Adopt bridge-loaded preferences from the primary account so all secondary
        // accounts share the exact same canonical `Arc<Prefs>` immediately.
        {
            let first_state = first.read(cx);
            global.prefs = Arc::clone(&first_state.transfers.prefs);
            global.register_account(first.entity_id(), first_state.auth.data_path.as_ref());
        }
        let mut watchers = vec![Self::watch_account(&first, cx)];
        let mut list = vec![first];
        if let Ok(root) = host.data_dir() {
            for dir in bd_ffi::profiles::all(&root).into_iter().skip(1) {
                // A missing token must not make a secondary account's Desktop
                // disappear. Keep it available for reauthentication/recovery.
                let keep = cfg!(windows) && bd_ffi::known_folders::needs_recovery(&dir);
                if !keep && !bd_ffi::library::token_path(&dir).exists() {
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
                    let shared = global.shared_snapshot();
                    let entity = cx.new(|cx| AppState::new(account, shared, cx));
                    global.register_account(entity.entity_id(), entity.read(cx).auth.data_path.as_ref());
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
            global,
            adding_links: HashSet::new(),
            pending_links: std::collections::VecDeque::new(),
            folder_import: None,
            folder_import_error: None,
            importable_db_folders: Vec::new(),
            pending_folder_import_resume: false,
            _watchers: watchers,
        };
        accounts.check_startup_takeover_journal(cx);
        accounts.sync_tray(cx);
        Self::spawn_global_poller(cx);
        Self::spawn_telemetry_heartbeat(cx);
        accounts
    }

    /// Inspects `takeover-journal.json` at startup for interrupted `in_progress` /
    /// `rolling_back` batches or roots stuck in `preparing` / `adopted` phases,
    /// surfacing a recovery notice and triggering safe background rollback.
    fn check_startup_takeover_journal(&self, cx: &mut Context<Self>) {
        let Some(root) = self.root() else { return };
        if matches!(
            crate::migration_tx::inspect_startup_journal(&root),
            crate::migration_tx::StartupJournalStatus::Clean
        ) {
            return;
        }
        let primary_host = self.host.clone();
        self.first().update(cx, |s, cx| {
            s.sync.notice = Some(Status::info(rust_i18n::t!("wizard.startup_recovery_in_progress")));
            cx.notify();
        });
        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                let outcome = cx
                    .background_spawn(async move {
                        let res = crate::migration_tx::reconcile_startup_journal(&root, &primary_host);
                        let onedrive = primary_host.find_onedrive_status();
                        let stopped = primary_host.onedrive_stopped();
                        (res, onedrive, stopped)
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    let (res, onedrive, stopped) = outcome;
                    let notice = match res {
                        crate::migration_tx::StartupRecoveryOutcome::Clean => None,
                        crate::migration_tx::StartupRecoveryOutcome::Recovered { notice, .. } => {
                            Some(Status::info(notice))
                        }
                        crate::migration_tx::StartupRecoveryOutcome::NeedsManualRecovery { notice, .. } => {
                            Some(Status::error(notice))
                        }
                    };
                    for entity in &this.list {
                        entity.update(cx, |s, cx| {
                            s.migration.onedrive = onedrive.clone();
                            s.migration.onedrive_stopped = stopped;
                            s.migration.takeover_active = s.host.takeover_active();
                            s.sync.folder_enabled = s.host.folder_enabled().or(s.sync.folder_enabled);
                            cx.notify();
                        });
                    }
                    if let Some(notice) = notice {
                        this.first().update(cx, |s, cx| {
                            s.sync.notice = Some(notice);
                            cx.notify();
                        });
                    }
                    this.sync_tray(cx);
                    cx.notify();
                });
            },
        )
        .detach();
    }

    /// Single process-wide poller for global activity, live logs, and preferences.
    ///
    /// Polls `log_seq` every 500 ms and full activity + prefs every 1 s when the window
    /// is open; throttles to 2 s `live_snapshot()` + prefs (skipping logs/history) when
    /// closed in the system tray / menu bar.
    fn spawn_global_poller(cx: &mut Context<Self>) {
        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                let mut half_tick = 0u64;
                loop {
                    let window_open = crate::is_window_open();
                    let interval = if window_open {
                        Duration::from_millis(500)
                    } else {
                        Duration::from_secs(2)
                    };
                    cx.background_executor().timer(interval).await;
                    let Ok(seen_log_seq) = this.read_with(cx, |this, _| this.global.log_seq) else {
                        break;
                    };
                    let window_open = crate::is_window_open();
                    half_tick = half_tick.wrapping_add(1);
                    let cur_log_seq = if window_open {
                        bd_activity::log_seq()
                    } else {
                        seen_log_seq
                    };
                    let decision = poll_schedule_decision(window_open, half_tick, cur_log_seq, seen_log_seq);
                    if !decision.poll_activity && !decision.poll_logs {
                        continue;
                    }
                    let update = cx
                        .background_spawn(async move {
                            let (activity, prefs) = if decision.poll_activity {
                                let snap = if decision.full_snapshot {
                                    bd_activity::snapshot()
                                } else {
                                    bd_activity::live_snapshot()
                                };
                                (Some(snap), Some(bd_ffi::prefs::current()))
                            } else {
                                (None, None)
                            };
                            let logs = if decision.poll_logs {
                                Some((cur_log_seq, bd_activity::logs()))
                            } else {
                                None
                            };
                            GlobalPollUpdate { activity, prefs, logs }
                        })
                        .await;
                    let seen = this.update(cx, |this, cx| {
                        this.apply_global_poll(update, cx);
                    });
                    if seen.is_err() {
                        break;
                    }
                }
            },
        )
        .detach();
    }

    pub fn debug_account_snapshots(&self, cx: &gpui_kit::App) -> Vec<crate::diagnostics::DebugAccountSnapshot> {
        self.list
            .iter()
            .map(|entity| entity.read(cx).debug_snapshot())
            .collect()
    }

    /// Process-level telemetry heartbeat running every 60 seconds even when the window is closed.
    fn spawn_telemetry_heartbeat(cx: &mut Context<Self>) {
        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                let mut sampler = crate::telemetry::TelemetrySampler::new();
                let mut prev_ram_mb = sampler.last_ram();
                loop {
                    cx.background_executor().timer(Duration::from_secs(60)).await;
                    let Ok(info) = this.read_with(cx, |this, cx| {
                        let accounts = this.list.len();
                        let refusals: usize = this.list.iter().map(|acc| acc.read(cx).sync.refusals.len()).sum();
                        let activity = this.global.activity.recent.clone();
                        let first = this.list.first().cloned();
                        let trace_expired = first.as_ref().is_some_and(|e| {
                            let s = &e.read(cx).settings;
                            s.log_level == crate::settings::LogLevel::Trace
                                && s.effective_log_level(chrono::Utc::now().timestamp())
                                    == crate::settings::LogLevel::Info
                        });
                        (accounts, refusals, activity, first, trace_expired)
                    }) else {
                        break;
                    };
                    let (accounts, refusals, recent, first, trace_expired) = info;
                    if trace_expired && std::env::var_os("BETTERDRIVE_LOG").is_none() {
                        if let Some(first_entity) = first {
                            first_entity.update(cx, |state, cx| {
                                state.set_log_level(crate::settings::LogLevel::Info, cx);
                            });
                        }
                    }
                    sampler.sample(&recent);
                    let ram_mb = sampler.last_ram();
                    let cpu_pct = sampler.last_cpu();
                    let net_kbps = sampler.last_net();
                    let window_open = crate::is_window_open();
                    let live = bd_activity::live_snapshot();
                    let running_tasks = live.running.len();
                    let waiting = live.waiting.map(|(w, secs)| format!("{w:?}:{secs}s"));
                    let ram_delta_mb = ram_mb - prev_ram_mb;
                    prev_ram_mb = ram_mb;

                    if cpu_pct >= 25.0 || ram_delta_mb >= 50.0 {
                        tracing::warn!(
                            target: "bd::telemetry",
                            op = "heartbeat",
                            ram_mb = format_args!("{ram_mb:.1}"),
                            ram_delta_mb = format_args!("{ram_delta_mb:+.1}"),
                            cpu_pct = format_args!("{cpu_pct:.1}"),
                            net_kbps = format_args!("{net_kbps:.1}"),
                            window_open,
                            accounts,
                            running_tasks,
                            waiting = ?waiting,
                            refusals,
                            "process telemetry anomaly spike"
                        );
                    } else {
                        tracing::info!(
                            target: "bd::telemetry",
                            op = "heartbeat",
                            ram_mb = format_args!("{ram_mb:.1}"),
                            cpu_pct = format_args!("{cpu_pct:.1}"),
                            net_kbps = format_args!("{net_kbps:.1}"),
                            window_open,
                            accounts,
                            running_tasks,
                            waiting = ?waiting,
                            refusals,
                            "process telemetry heartbeat"
                        );
                    }
                }
            },
        )
        .detach();
    }

    fn apply_global_poll(&mut self, update: GlobalPollUpdate, cx: &mut Context<Self>) {
        let accounts: Vec<(EntityId, Entity<AppState>)> = self
            .list
            .iter()
            .map(|entity| (entity.entity_id(), entity.clone()))
            .collect();
        let outcome = self
            .global
            .apply_poll_update(update, accounts.iter().map(|(id, _)| *id), |key, apply| {
                if let Some((_, entity)) = accounts.iter().find(|(id, _)| *id == key) {
                    entity.update(cx, |state, cx| {
                        let needs_disk_refresh = apply(AccountPollState {
                            data_path: state.auth.data_path.as_ref(),
                            folder_enabled: state.sync.folder_enabled,
                            can_accept_polled_prefs: state.can_accept_polled_prefs(),
                            activity: &mut state.sync.activity,
                            logs: &mut state.sync.logs,
                            log_seq: &mut state.sync.log_seq,
                            prefs: &mut state.transfers.prefs,
                        });
                        if needs_disk_refresh {
                            state.refresh_disk_usage_throttled(cx);
                        }
                    });
                }
            });
        if outcome.should_sync_tray {
            self.sync_tray(cx);
        }
        if outcome.should_notify {
            cx.notify();
        }
    }

    /// Clears the global activity history and updates all accounts immediately
    /// without waiting for the next poll tick.
    pub fn clear_activity(&mut self, cx: &mut Context<Self>) {
        bd_activity::clear();
        let mut next = (*self.global.activity).clone();
        next.recent.clear();
        self.global.activity = Arc::new(next);
        for acc in &self.list {
            let shared = Arc::clone(&self.global.activity);
            acc.update(cx, |state, _| {
                state.sync.activity = shared;
            });
        }
        cx.notify();
    }

    /// Clears the global live log buffer and updates all accounts immediately
    /// without waiting for the next poll tick (and without touching the tray).
    pub fn clear_logs(&mut self, cx: &mut Context<Self>) {
        bd_activity::clear_logs();
        self.global.log_seq = bd_activity::log_seq();
        self.global.logs = Arc::new(Vec::new());
        for acc in &self.list {
            let shared = Arc::clone(&self.global.logs);
            let seq = self.global.log_seq;
            acc.update(cx, |state, _| {
                state.sync.logs = shared;
                state.sync.log_seq = seq;
            });
        }
        cx.notify();
    }

    /// Drops UI-only buffers (activity history, live logs, per-account caches)
    /// once across all accounts when the main window closes into the tray.
    pub fn trim_for_background(&mut self, cx: &mut Context<Self>) -> Vec<Arc<dyn EngineClient>> {
        self.global.logs = Arc::new(Vec::new());
        self.global.log_seq = 0;
        let mut next = (*self.global.activity).clone();
        next.recent = Vec::new();
        self.global.activity = Arc::new(next);
        let mut bridges = Vec::new();
        for acc in &self.list {
            let activity = Arc::clone(&self.global.activity);
            let logs = Arc::clone(&self.global.logs);
            acc.update(cx, |state, _| {
                state.sync.activity = activity;
                state.sync.logs = logs;
                state.sync.log_seq = 0;
                state.trim_per_account_caches();
                if let Some(b) = state.bridge() {
                    bridges.push(b);
                }
            });
        }
        bridges
    }

    /// Re-hydrates full activity history and live logs once when the main window opens
    /// and shares the `Arc` snapshots with all accounts.
    pub fn on_window_opened(&mut self, cx: &mut Context<Self>) {
        if self.list.iter().all(|s| s.read(cx).bridge().is_none()) {
            // Demo mode: preserve synthetic demo activity/logs.
            return;
        }
        let account_entities = self.list.clone();
        for acc in &account_entities {
            acc.update(cx, |state, cx| {
                if state.auth.signed_in
                    && state.sync.folder_enabled == Some(true)
                    && matches!(state.storage.disk_usage, super::state::DiskUsage::Idle)
                {
                    state.refresh_disk_usage_throttled(cx);
                }
            });
        }
        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                let (activity, log_seq, logs) = cx
                    .background_spawn(
                        async move { (bd_activity::snapshot(), bd_activity::log_seq(), bd_activity::logs()) },
                    )
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.global.activity = Arc::new(activity);
                    this.global.log_seq = log_seq;
                    this.global.logs = Arc::new(logs);
                    for acc in &this.list {
                        let activity = Arc::clone(&this.global.activity);
                        let logs = Arc::clone(&this.global.logs);
                        let seq = this.global.log_seq;
                        let data_path = acc.update(cx, |state, _| {
                            state.sync.activity = activity;
                            state.sync.logs = logs;
                            state.sync.log_seq = seq;
                            state.auth.data_path.clone()
                        });
                        this.global.register_account(acc.entity_id(), data_path.as_ref());
                    }
                    cx.notify();
                });
            },
        )
        .detach();
    }

    fn watch_account(entity: &Entity<AppState>, cx: &mut Context<Self>) -> Subscription {
        let mut seen_sign_in_seq = entity.read(cx).auth.sign_in_seq;
        cx.observe(entity, move |this, state, cx| {
            let (gone, new_seq, snap) = {
                let s = state.read(cx);
                (
                    s.auth.secondary && s.auth.unlinked && !s.busy,
                    s.auth.sign_in_seq,
                    AuthProgressSnapshot {
                        busy: s.busy,
                        signed_in: s.auth.signed_in,
                        sign_in_seq: s.auth.sign_in_seq,
                        account_email: s.auth.account.as_ref().map(|a| a.email.to_string()),
                        has_login_prompt: s.auth.login_code.is_some() || s.auth.login_uri.is_some(),
                        failed: s.status.failed,
                    },
                )
            };
            if new_seq != seen_sign_in_seq {
                seen_sign_in_seq = new_seq;
                let others: Vec<Entity<AppState>> =
                    this.list.iter().filter(|other| *other != &state).cloned().collect();
                for other in others {
                    other.update(cx, |s, cx| s.check_recovered_auth(cx));
                }
            }
            let is_active_auth = this
                .migration
                .active_auth
                .as_ref()
                .is_some_and(|active| active.entity == state);
            if is_active_auth {
                match this.migration.evaluate_active_auth(&snap) {
                    MigrationAuthTransition::Pending => {}
                    MigrationAuthTransition::Failed | MigrationAuthTransition::Cancelled => {
                        this.pending_folder_import_resume = false;
                    }
                    MigrationAuthTransition::Completed { resume_folder } => {
                        if this.pending_folder_import_resume {
                            this.pending_folder_import_resume = false;
                            this.confirm_folder_import(cx);
                        } else if let Some(folder_name) = resume_folder {
                            this.finish_batch_migration(folder_name, cx);
                        }
                    }
                    MigrationAuthTransition::MismatchedEmail {
                        expected,
                        actual,
                        had_pending_resume,
                    } => {
                        this.pending_folder_import_resume = false;
                        tracing::warn!(
                            expected = %expected,
                            actual = %actual,
                            "migration sign-in completed with a different account email; skipping batch resume"
                        );
                        if had_pending_resume {
                            let msg = rust_i18n::t!("wizard.batch_sign_in_required", email = expected).into_owned();
                            this.shown().update(cx, |s, cx| s.report(Err(msg), cx));
                        }
                    }
                }
                cx.notify();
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
        let all_paused = self.list.iter().all(|acc| acc.read(cx).is_paused());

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
                self.host.set_menu(&summary, any_alert, all_paused);
                return;
            }
        }

        // 2. Otherwise surface any account with an error/refusal/wait/expired sign-in.
        for acc in &self.list {
            let s = acc.read(cx);
            let (status, alert) = s.tray_status();
            if alert || s.sync.activity.waiting.is_some() {
                let summary = match s.tray_label().filter(|_| multiple) {
                    Some(label) => format!("{label} — {status}"),
                    None => status,
                };
                self.host.set_menu(&summary, any_alert, all_paused);
                return;
            }
        }

        // 3. All quiet: fall back to the primary account's calm status.
        let (summary, alert) = self.list[0].read(cx).tray_status();
        self.host.set_menu(&summary, alert || any_alert, all_paused);
    }

    /// Sample accounts for the demo window.
    pub fn demo(host: Arc<dyn Host>, cx: &mut Context<Self>) -> Self {
        let first = cx.new(|_| AppState::demo(host.clone(), false));
        let global = {
            let s = first.read(cx);
            GlobalPollState::from_parts(
                Arc::clone(&s.sync.activity),
                Arc::clone(&s.sync.logs),
                s.sync.log_seq,
                Arc::clone(&s.transfers.prefs),
            )
        };
        let mut list = vec![first];
        if std::env::var_os("BD_ACCOUNTS").is_some() {
            list.push(cx.new(|_| AppState::demo(host.clone(), true)));
        }
        Self {
            list,
            current: 0,
            host,
            migration: MigrationOrchestrator::default(),
            global,
            adding_links: HashSet::new(),
            pending_links: std::collections::VecDeque::new(),
            folder_import: None,
            folder_import_error: None,
            importable_db_folders: Vec::new(),
            pending_folder_import_resume: false,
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
            (!s.auth.library && !s.settings.onboarded).then_some(idx)
        }) {
            self.current = waiting;
            self.first().update(cx, |s, cx| s.refresh_onedrive(cx));
            self.refresh_importable_db_folders(cx);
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
        let shared = self.global.shared_snapshot();
        let entity = cx.new(|cx| {
            let mut state = AppState::new(account, shared, cx);
            if next_hint.is_some() {
                state.auth.login_hint = next_hint;
            }
            state
        });
        self.global
            .register_account(entity.entity_id(), entity.read(cx).auth.data_path.as_ref());
        self._watchers.push(Self::watch_account(&entity, cx));
        self.list.push(entity);
        self.current = self.list.len() - 1;
        self.first().update(cx, |s, cx| s.refresh_onedrive(cx));
        self.refresh_importable_db_folders(cx);
        self.sync_tray(cx);
        cx.notify();
        Ok(())
    }

    fn snapshot_import_context(&self, cx: &gpui_kit::App) -> (Vec<DetectedDrive>, Vec<PathBuf>, Vec<String>) {
        let registry_drives = self
            .first()
            .read(cx)
            .migration
            .onedrive
            .as_ref()
            .map(|f| f.drives.clone())
            .unwrap_or_default();
        let mut mounted_folders = Vec::new();
        let mut existing_list_ids = Vec::new();
        for entity in &self.list {
            let s = entity.read(cx);
            if s.sync.folder_enabled == Some(true) {
                if let Some(p) = s.host.folder_path() {
                    mounted_folders.push(p);
                }
            }
            if let Ok(dir) = s.host.data_dir() {
                if let Some(lib) = bd_ffi::library::load(&dir) {
                    existing_list_ids.push(lib.list_id);
                }
            }
        }
        (registry_drives, mounted_folders, existing_list_ids)
    }

    /// Scans OneDrive's `SyncEngineDatabase.db` files and registry drives in the
    /// background to populate unmigrated folder candidates for the Add Account screen.
    pub fn refresh_importable_db_folders(&mut self, cx: &mut Context<Self>) {
        let (registry_drives, mounted_folders, existing_list_ids) = self.snapshot_import_context(cx);
        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                let candidates = cx
                    .background_spawn(async move {
                        let dbs = crate::onedrive_folder_import::discover_candidate_onedrive_dbs();
                        crate::onedrive_folder_import::discover_importable_folders(
                            &dbs,
                            &registry_drives,
                            &mounted_folders,
                            &existing_list_ids,
                        )
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.importable_db_folders = candidates;
                    cx.notify();
                });
            },
        )
        .detach();
    }

    /// Prompts the user to choose an existing local OneDrive / SharePoint folder and
    /// inspects local `SyncEngineDatabase.db` files for matching scope metadata.
    pub fn pick_existing_onedrive_folder(&mut self, cx: &mut Context<Self>) {
        use rust_i18n::t;

        let (registry_drives, _, _) = self.snapshot_import_context(cx);
        let asked = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("import_folder.pick_folder_prompt").into_owned().into()),
        });
        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                let Ok(Ok(Some(paths))) = asked.await else { return };
                let Some(folder) = paths.into_iter().next() else { return };
                let candidate = cx
                    .background_spawn(async move {
                        let dbs = crate::onedrive_folder_import::discover_candidate_onedrive_dbs();
                        crate::onedrive_folder_import::inspect_folder_for_import(&folder, None, &dbs, &registry_drives)
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.folder_import = Some(candidate);
                    this.folder_import_error = None;
                    cx.notify();
                });
            },
        )
        .detach();
    }

    /// Selects a pre-discovered folder candidate for DB-backed import.
    pub fn select_importable_folder(
        &mut self,
        candidate: crate::onedrive_folder_import::ImportedFolderCandidate,
        cx: &mut Context<Self>,
    ) {
        self.folder_import = Some(candidate);
        self.folder_import_error = None;
        cx.notify();
    }

    /// Prompts the user to manually pick an archived or custom `SyncEngineDatabase.db`
    /// file for the currently staged folder.
    pub fn pick_onedrive_db_file(&mut self, cx: &mut Context<Self>) {
        use rust_i18n::t;

        let Some(current) = self.folder_import.clone() else {
            return;
        };
        let (registry_drives, _, _) = self.snapshot_import_context(cx);
        let asked = cx.prompt_for_paths(gpui_kit::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t!("import_folder.pick_db_prompt").into_owned().into()),
        });
        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                let Ok(Ok(Some(paths))) = asked.await else { return };
                let Some(db_path) = paths.into_iter().next() else {
                    return;
                };
                let folder = current.folder.clone();
                let prev_in_place = current.in_place;
                let updated = cx
                    .background_spawn(async move {
                        crate::onedrive_folder_import::inspect_folder_for_import(
                            &folder,
                            Some(&db_path),
                            &[],
                            &registry_drives,
                        )
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if updated.db_path.is_none() {
                        this.folder_import_error = Some(t!("import_folder.db_no_match").into_owned());
                    } else {
                        let mut merged = updated;
                        merged.in_place = prev_in_place;
                        this.folder_import = Some(merged);
                        this.folder_import_error = None;
                    }
                    cx.notify();
                });
            },
        )
        .detach();
    }

    pub fn toggle_folder_import_in_place(&mut self, in_place: bool, cx: &mut Context<Self>) {
        if let Some(ref mut cand) = self.folder_import {
            cand.in_place = in_place;
            cx.notify();
        }
    }

    pub fn cancel_folder_import(&mut self, cx: &mut Context<Self>) {
        self.folder_import = None;
        self.folder_import_error = None;
        self.pending_folder_import_resume = false;
        cx.notify();
    }

    fn spawn_sp_rest_consent(
        client_id: String,
        owner_bridge: Arc<dyn EngineClient>,
        login_hint: String,
        scope: String,
        refresh_bridges: Vec<Arc<dyn EngineClient>>,
        cx: &mut Context<Self>,
    ) {
        if client_id.is_empty() {
            return;
        }
        cx.spawn(async move |_, cx: &mut gpui_kit::AsyncApp| {
            let begin_bridge = owner_bridge.clone();
            let begin = cx
                .background_spawn(async move {
                    crate::state::call(
                        begin_bridge.as_ref(),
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
            cx.update(|cx| cx.open_url(&uri));
            let finish = cx
                .background_spawn(async move {
                    crate::state::call(owner_bridge.as_ref(), "consent_scope_finish", serde_json::json!({}))
                })
                .await;
            if finish.is_ok() {
                let _ = cx
                    .background_spawn(async move {
                        for b in refresh_bridges {
                            let _ = crate::state::call(b.as_ref(), "refresh_reading_total", serde_json::json!({}));
                        }
                    })
                    .await;
            }
        })
        .detach();
    }

    /// Integrates the staged [`Self::folder_import`] using its local `SyncEngineDatabase.db`
    /// scope metadata and connects through SharePoint / Graph.
    pub fn confirm_folder_import(&mut self, cx: &mut Context<Self>) {
        use rust_i18n::t;

        if self.migration.running {
            return;
        }
        let Some(candidate) = self.folder_import.clone() else {
            return;
        };
        self.folder_import_error = None;

        if !candidate.is_sharepoint_library {
            if let Some(ref email) = candidate.email {
                if self.is_email_signed_in(email, cx) {
                    self.folder_import_error =
                        Some(t!("import_folder.already_connected", email = email.as_str()).into_owned());
                    cx.notify();
                    return;
                }
            }
            let shown = self.shown();
            let hint = candidate.email.clone();
            self.folder_import = None;
            shown.update(cx, |s, cx| {
                if hint.is_some() {
                    s.auth.login_hint = hint;
                }
                s.sign_in(cx);
            });
            cx.notify();
            return;
        }

        if !candidate.has_cloud_target() {
            self.folder_import_error = Some(t!("import_folder.no_cloud_target").into_owned());
            cx.notify();
            return;
        }

        // Locate an already-signed-in non-library account to resolve & authenticate this library.
        #[derive(Clone)]
        struct OwnerCandidate {
            entity: Entity<AppState>,
            dir: PathBuf,
            email: String,
            personal: bool,
            bridge: Arc<dyn EngineClient>,
        }
        let owner = {
            let mut candidates: Vec<OwnerCandidate> = Vec::new();
            for entity in &self.list {
                let s = entity.read(cx);
                if !s.auth.signed_in || s.auth.library {
                    continue;
                }
                let Some(bridge) = s.bridge() else { continue };
                let Ok(dir) = s.host.data_dir() else { continue };
                let email = s.auth.account.as_ref().map(|a| a.email.to_string()).unwrap_or_default();
                let personal = s.auth.account.as_ref().is_some_and(|a| a.personal);
                candidates.push(OwnerCandidate {
                    entity: entity.clone(),
                    dir,
                    email,
                    personal,
                    bridge,
                });
            }
            candidate
                .email
                .as_deref()
                .and_then(|e| candidates.iter().find(|c| c.email.eq_ignore_ascii_case(e)).cloned())
                .or_else(|| candidates.iter().find(|c| !c.personal).cloned())
                .or_else(|| candidates.into_iter().next())
        };
        let Some(OwnerCandidate {
            entity: owner_entity,
            dir: owner_dir,
            email: owner_email,
            personal: _,
            bridge: owner_bridge,
        }) = owner
        else {
            self.folder_import_error = Some(t!("import_folder.sign_in_first").into_owned());
            cx.notify();
            return;
        };

        // Check if a library with the same normalized `list_id` is already mounted/added.
        if let Some(wanted_list) = candidate.list_id.as_deref().and_then(bd_model::normalize_guid) {
            let existing_idx = self.list.iter().position(|e| {
                e.read(cx)
                    .host
                    .data_dir()
                    .ok()
                    .and_then(|d| bd_ffi::library::load(&d))
                    .and_then(|l| bd_model::normalize_guid(&l.list_id))
                    .is_some_and(|id| id == wanted_list)
            });
            if let Some(idx) = existing_idx {
                self.current = idx;
                self.folder_import = None;
                self.folder_import_error = None;
                if let Some(setup_idx) = self.list.iter().enumerate().skip(1).find_map(|(i, e)| {
                    let s = e.read(cx);
                    (!s.auth.library && !s.settings.onboarded && !s.auth.signed_in).then_some(i)
                }) {
                    if setup_idx != idx {
                        self.forget(setup_idx, cx);
                    }
                }
                cx.notify();
                return;
            }
        }

        let Some(root) = self.root() else { return };
        let shown = self.shown();
        let primary_host = self.host.clone();
        let found_opt = self.first().read(cx).migration.onedrive.clone();
        let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let drive_for_progress = candidate.to_detected_drive(false);

        self.migration.running = true;
        self.migration.phase_status = Some(t!("wizard.batch_resolving").into_owned());
        self.migration.progress = Some(MigrationProgress {
            phase: MigrationOverallPhase::Resolving,
            drives: vec![MigrationDriveProgress {
                label: drive_for_progress.label.clone(),
                folder: drive_for_progress.folder.clone(),
                is_sharepoint: true,
                stage: MigrationDriveStage::Resolving,
            }],
            cancellable: true,
            cancelling: false,
        });
        self.migration.cancel_flag = Some(cancel_flag.clone());
        self.migration.cancel_bridges.clear();
        shown.update(cx, |s, cx| {
            s.busy = true;
            s.status = Status::info(t!("wizard.batch_resolving"));
            cx.notify();
        });
        cx.notify();

        let existing_libraries: Vec<(PathBuf, Entity<AppState>)> = self
            .list
            .iter()
            .filter_map(|e| {
                let s = e.read(cx);
                s.auth
                    .library
                    .then(|| s.host.data_dir().ok().map(|d| (d, e.clone())))
                    .flatten()
            })
            .collect();

        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                enum ResolveOutcome {
                    NeedsConsent,
                    Cancelled,
                    Err(String),
                    Ready {
                        lib: bd_ffi::library::Library,
                        sp_rest_consent_scope: Option<String>,
                    },
                }

                let resolve_cand = candidate.clone();
                let resolve_bridge = owner_bridge.clone();
                let resolve_email = owner_email.clone();
                let cancel_for_resolve = cancel_flag.clone();
                let resolved = cx
                    .background_spawn(async move {
                        if cancel_for_resolve.load(std::sync::atomic::Ordering::Relaxed) {
                            return ResolveOutcome::Cancelled;
                        }
                        let mut params = serde_json::json!({});
                        if let Some(ref u) = resolve_cand.web_url {
                            params["web_url"] = serde_json::json!(u);
                        }
                        if let Some(ref s) = resolve_cand.site_id {
                            params["site_id"] = serde_json::json!(s);
                        }
                        if let Some(ref w) = resolve_cand.web_id {
                            params["web_id"] = serde_json::json!(w);
                        }
                        if let Some(ref l) = resolve_cand.list_id {
                            params["list_id"] = serde_json::json!(l);
                        }
                        if let Some(ref st) = resolve_cand.site_title {
                            params["site_title"] = serde_json::json!(st);
                        }
                        if let Some(ref lt) = resolve_cand.library_title {
                            params["library_title"] = serde_json::json!(lt);
                        }
                        match crate::state::call_detailed(resolve_bridge.as_ref(), "resolve_library", params) {
                            Ok(reply) => {
                                let drive_id = reply["driveId"].as_str().unwrap_or_default().to_owned();
                                if drive_id.is_empty() {
                                    return ResolveOutcome::Err(t!("library.not_found").into_owned());
                                }
                                let list_id = reply["listId"]
                                    .as_str()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                                    .or_else(|| resolve_cand.list_id.clone())
                                    .unwrap_or_else(|| drive_id.clone());
                                let title = reply["title"]
                                    .as_str()
                                    .map(str::trim)
                                    .filter(|s| {
                                        !s.is_empty()
                                            && (!s.eq_ignore_ascii_case("SharePoint")
                                                || resolve_cand.label.trim().is_empty()
                                                || resolve_cand.label.trim().eq_ignore_ascii_case("SharePoint"))
                                    })
                                    .map(str::to_owned)
                                    .unwrap_or_else(|| resolve_cand.label.clone());
                                let web_url = reply["webUrl"]
                                    .as_str()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                                    .or_else(|| resolve_cand.web_url.clone())
                                    .unwrap_or_default();
                                let sp_rest_consent_scope = (reply["needsSharepointRestConsent"].as_bool()
                                    == Some(true))
                                .then(|| {
                                    reply["sharepointScope"]
                                        .as_str()
                                        .filter(|s| !s.is_empty())
                                        .map(str::to_owned)
                                })
                                .flatten();
                                ResolveOutcome::Ready {
                                    lib: bd_ffi::library::Library {
                                        drive_id,
                                        list_id,
                                        title,
                                        web_url,
                                        email: resolve_email,
                                        account_profile: None,
                                    },
                                    sp_rest_consent_scope,
                                }
                            }
                            Err((code, _)) if code == "needs_sharepoint_consent" => ResolveOutcome::NeedsConsent,
                            Err((_, msg)) => ResolveOutcome::Err(
                                t!("library.no_access", account = resolve_email, reason = msg).into_owned(),
                            ),
                        }
                    })
                    .await;

                struct PreparedImport {
                    dir: PathBuf,
                    created_new_dir: bool,
                    lib_host: Arc<dyn Host>,
                    bridge: Arc<dyn EngineClient>,
                    lib: bd_ffi::library::Library,
                }

                let prep: Result<PreparedImport, Option<String>> = this
                    .update(cx, |this, cx| {
                        let (lib, sp_rest_consent_scope) = match resolved {
                            ResolveOutcome::Cancelled => {
                                this.migration.reset_active_run();
                                this.shown().update(cx, |s, cx| {
                                    s.busy = false;
                                    s.report(Ok(t!("wizard.batch_cancelled").into_owned()), cx);
                                });
                                cx.notify();
                                return Err(None);
                            }
                            ResolveOutcome::NeedsConsent => {
                                this.migration.reset_active_run();
                                this.pending_folder_import_resume = true;
                                this.shown().update(cx, |s, cx| {
                                    s.busy = false;
                                    let msg = t!("library.needs_consent", account = owner_email.clone()).into_owned();
                                    s.report(Ok(msg), cx);
                                });
                                let start_sign_in_seq = owner_entity.read(cx).auth.sign_in_seq;
                                this.migration.active_auth = Some(ActiveMigrationAuth {
                                    entity: owner_entity.clone(),
                                    expected_email: Some(owner_email.clone()),
                                    start_sign_in_seq,
                                });
                                owner_entity.update(cx, |s, cx| {
                                    s.sign_in_with_hint(Some(bd_ffi::SHAREPOINT_SCOPES), Some(&owner_email), cx);
                                });
                                cx.notify();
                                return Err(None);
                            }
                            ResolveOutcome::Err(msg) => {
                                this.migration.reset_active_run();
                                this.folder_import_error = Some(msg.clone());
                                this.shown().update(cx, |s, cx| {
                                    s.busy = false;
                                    s.report(Err(msg), cx);
                                });
                                cx.notify();
                                return Err(None);
                            }
                            ResolveOutcome::Ready {
                                lib,
                                sp_rest_consent_scope,
                            } => (lib, sp_rest_consent_scope),
                        };

                        // Check if this exact library is already live in `this.list`.
                        if let Some(existing_dir) = bd_ffi::library::find(&root, &lib.list_id) {
                            if let Some((_, existing_entity)) =
                                existing_libraries.iter().find(|(d, _)| d == &existing_dir)
                            {
                                if let Some(idx) = this.list.iter().position(|e| e == existing_entity) {
                                    this.current = idx;
                                }
                                this.migration.reset_active_run();
                                this.folder_import = None;
                                this.folder_import_error = None;
                                this.shown().update(cx, |s, cx| {
                                    s.busy = false;
                                    let msg = t!("library.already", name = lib.title.clone()).into_owned();
                                    s.report(Ok(msg), cx);
                                });
                                cx.notify();
                                return Err(None);
                            }
                        }

                        let (dir, created_new_dir) = match bd_ffi::library::find(&root, &lib.list_id) {
                            Some(existing) => (existing, false),
                            None => match bd_ffi::library::create(&root, &owner_dir, &lib) {
                                Ok(d) => (d, true),
                                Err(e) => {
                                    this.migration.reset_active_run();
                                    this.folder_import_error = Some(e.clone());
                                    this.shown().update(cx, |s, cx| {
                                        s.busy = false;
                                        s.report(Err(e), cx);
                                    });
                                    cx.notify();
                                    return Err(None);
                                }
                            },
                        };

                        let Some(lib_host) = this.host.for_account(&dir) else {
                            if created_new_dir {
                                let _ = bd_ffi::profiles::remove(&dir);
                            }
                            let err = t!("error.not_on_this_system").into_owned();
                            this.migration.reset_active_run();
                            this.folder_import_error = Some(err.clone());
                            this.shown().update(cx, |s, cx| {
                                s.busy = false;
                                s.report(Err(err), cx);
                            });
                            cx.notify();
                            return Err(None);
                        };
                        let _ = lib_host.set_folder_name(&lib.title);

                        let bridge: Arc<dyn EngineClient> =
                            match bd_ffi::Bridge::open_with_policy(&dir, lib_host.policy()) {
                                Ok(b) => Arc::new(Arc::new(b)),
                                Err(e) => {
                                    if created_new_dir {
                                        let _ = bd_ffi::profiles::remove(&dir);
                                    }
                                    this.migration.reset_active_run();
                                    this.folder_import_error = Some(e.clone());
                                    this.shown().update(cx, |s, cx| {
                                        s.busy = false;
                                        s.report(Err(e), cx);
                                    });
                                    cx.notify();
                                    return Err(None);
                                }
                            };

                        if let Some(scope) = sp_rest_consent_scope {
                            Self::spawn_sp_rest_consent(
                                this.host.client_id(),
                                owner_bridge.clone(),
                                lib.email.clone(),
                                scope,
                                vec![bridge.clone()],
                                cx,
                            );
                        }

                        this.migration.phase_status = Some(t!("wizard.batch_indexing").into_owned());
                        this.migration.progress = Some(MigrationProgress {
                            phase: MigrationOverallPhase::Indexing,
                            drives: vec![MigrationDriveProgress {
                                label: lib.title.clone(),
                                folder: candidate.folder.clone(),
                                is_sharepoint: true,
                                stage: MigrationDriveStage::Indexing { items: 0, total: 0 },
                            }],
                            cancellable: true,
                            cancelling: cancel_flag.load(std::sync::atomic::Ordering::Relaxed),
                        });
                        this.migration.cancel_bridges = vec![bridge.clone()];
                        this.shown().update(cx, |s, cx| {
                            s.status = Status::info(t!("wizard.batch_indexing"));
                            cx.notify();
                        });
                        cx.notify();

                        Ok(PreparedImport {
                            dir,
                            created_new_dir,
                            lib_host,
                            bridge,
                            lib,
                        })
                    })
                    .unwrap_or(Err(None));

                let Ok(prepared) = prep else {
                    return;
                };

                let shared_progress = Arc::new(std::sync::Mutex::new(MigrationProgress {
                    phase: MigrationOverallPhase::Indexing,
                    drives: vec![MigrationDriveProgress {
                        label: prepared.lib.title.clone(),
                        folder: candidate.folder.clone(),
                        is_sharepoint: true,
                        stage: MigrationDriveStage::Indexing { items: 0, total: 0 },
                    }],
                    cancellable: true,
                    cancelling: cancel_flag.load(std::sync::atomic::Ordering::Relaxed),
                }));
                let poll_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
                {
                    let poll_this = this.clone();
                    let poll_progress = shared_progress.clone();
                    let poll_done_flag = poll_done.clone();
                    let poll_cancel = cancel_flag.clone();
                    let poll_bridge = prepared.bridge.clone();
                    cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| loop {
                        cx.background_executor().timer(Duration::from_millis(350)).await;
                        if poll_done_flag.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        let b = poll_bridge.clone();
                        let (items, total) = cx
                            .background_spawn(async move {
                                crate::state::call(b.as_ref(), "progress", serde_json::json!({}))
                                    .ok()
                                    .map(|r| (r["reading"].as_u64().unwrap_or(0), r["total"].as_u64().unwrap_or(0)))
                                    .unwrap_or((0, 0))
                            })
                            .await;
                        let snapshot = {
                            let mut guard = poll_progress.lock().unwrap_or_else(|p| p.into_inner());
                            guard.cancelling = poll_cancel.load(std::sync::atomic::Ordering::Relaxed);
                            if let Some(d) = guard.drives.get_mut(0) {
                                if matches!(d.stage, MigrationDriveStage::Indexing { .. }) {
                                    d.stage = MigrationDriveStage::Indexing { items, total };
                                }
                            }
                            guard.clone()
                        };
                        let keep = poll_this
                            .update(cx, |this, cx| {
                                if !this.migration.running {
                                    return false;
                                }
                                this.migration.progress = Some(snapshot);
                                cx.notify();
                                true
                            })
                            .unwrap_or(false);
                        if !keep {
                            break;
                        }
                    })
                    .detach();
                }

                let supports_in_place = prepared.lib_host.supports_in_place_takeover();
                let mut drive = candidate.to_detected_drive(supports_in_place);
                drive.list_id = Some(prepared.lib.list_id.clone());
                drive.web_url = Some(prepared.lib.web_url.clone());
                drive.drive_id = Some(prepared.lib.drive_id.clone());
                let do_in_place = candidate.in_place && drive.can_take_over_in_place && supports_in_place;

                let spec = MigrationTargetSpec {
                    bridge: prepared.bridge.clone(),
                    host: prepared.lib_host.clone(),
                    initial_prefs: Prefs::default(),
                    selected_drive: Some(drive.clone()),
                    takeover_drive: do_in_place.then_some(drive),
                    is_library: true,
                    account_email: Some(prepared.lib.email.clone()),
                    account_personal: Some(false),
                    import_settings: false,
                    enable_folder: true,
                    audit_unsynced: false,
                    copy_unsynced_files: false,
                };
                let run_config = MigrationRunConfig {
                    root: Some(root.clone()),
                    primary_host: primary_host.clone(),
                    found: found_opt,
                    set_launch_at_login: false,
                    do_in_place,
                    allow_stop_onedrive: do_in_place,
                    migrate_folders: false,
                    coordinated_batch_takeover: do_in_place,
                    take_sync_links: false,
                    skip_perms_on_refresh: true,
                    parallel_phase2: false,
                    progress: Some(shared_progress.clone()),
                    cancel_flag: Some(cancel_flag.clone()),
                };

                let outcome = cx
                    .background_spawn(async move { run_migration_pipeline(run_config, vec![spec]) })
                    .await;
                poll_done.store(true, std::sync::atomic::Ordering::Relaxed);

                let _ = this.update(cx, |this, cx| {
                    this.migration.reset_active_run();
                    let PreparedImport {
                        dir,
                        created_new_dir,
                        lib_host,
                        bridge,
                        lib: _,
                    } = prepared;
                    match outcome {
                        Ok(MigrationRunOutcome::Completed {
                            targets: mut target_outcomes,
                            primary_host_state,
                            primary_migrated_folders,
                            ..
                        }) => {
                            drop(bridge);
                            let target_outcome = target_outcomes.pop();
                            let shared = this.global.shared_snapshot();
                            let created = cx.new(|cx| AppState::new(lib_host.clone(), shared, cx));
                            this.global
                                .register_account(created.entity_id(), created.read(cx).auth.data_path.as_ref());
                            this._watchers.push(Self::watch_account(&created, cx));
                            this.list.push(created.clone());
                            let new_idx = this.list.len() - 1;
                            let sync_time = now();
                            created.update(cx, |s, cx| {
                                s.busy = false;
                                s.settings.onboarded = true;
                                s.settings.save();
                                if let Some(o) = target_outcome {
                                    if let Some(acc) = o.loaded_account {
                                        s.auth.account = Some(acc);
                                    }
                                    s.transfers.prefs = Arc::new(o.prefs);
                                    s.sync_host_takeover_state(o.host_state);
                                    s.migration.migrated_folders = o.migrated_folders;
                                }
                                s.sync.last_sync = Some(sync_time.clone());
                                s.status = Status::info(t!("wizard.batch_done", count = 1));
                                s.offer_profile_import();
                                s.refresh_total_items(cx);
                                cx.notify();
                            });
                            this.first().update(cx, |s, cx| {
                                s.sync_host_takeover_state(primary_host_state);
                                s.migration.migrated_folders = primary_migrated_folders;
                                cx.notify();
                            });
                            this.folder_import = None;
                            this.folder_import_error = None;
                            this.current = new_idx;
                            // Remove any unused empty secondary setup tab that triggered this import.
                            if let Some(setup_idx) = this.list.iter().enumerate().skip(1).find_map(|(i, e)| {
                                let s = e.read(cx);
                                (i != new_idx && !s.auth.library && !s.settings.onboarded && !s.auth.signed_in)
                                    .then_some(i)
                            }) {
                                this.forget(setup_idx, cx);
                            }
                            this.refresh_importable_db_folders(cx);
                        }
                        Ok(MigrationRunOutcome::TakeoverFailed { error, host_state }) => {
                            drop(bridge);
                            lib_host.stop();
                            if created_new_dir && lib_host.folder_enabled() != Some(true) {
                                Self::remove_profile_dir_with_retry(dir, "failed folder import takeover", cx);
                            }
                            this.folder_import_error = Some(error.clone());
                            this.shown().update(cx, |s, cx| {
                                s.busy = false;
                                s.sync_host_takeover_state(host_state);
                                s.report(Err(error), cx);
                            });
                        }
                        Ok(MigrationRunOutcome::Cancelled) => {
                            drop(bridge);
                            lib_host.stop();
                            if created_new_dir && lib_host.folder_enabled() != Some(true) {
                                Self::remove_profile_dir_with_retry(dir, "cancelled folder import", cx);
                            }
                            this.shown().update(cx, |s, cx| {
                                s.busy = false;
                                s.report(Ok(t!("wizard.batch_cancelled").into_owned()), cx);
                            });
                        }
                        Err(e) => {
                            drop(bridge);
                            lib_host.stop();
                            if created_new_dir && lib_host.folder_enabled() != Some(true) {
                                Self::remove_profile_dir_with_retry(dir, "failed folder import", cx);
                            }
                            this.folder_import_error = Some(e.clone());
                            this.shown().update(cx, |s, cx| {
                                s.busy = false;
                                s.report(Err(e), cx);
                            });
                        }
                    }
                    this.sync_tray(cx);
                    cx.notify();
                });
            },
        )
        .detach();
    }

    /// Returns the next detected OneDrive email that is not yet signed in on any account.
    fn next_unmigrated_account_email(&self, cx: &gpui_kit::App) -> Option<String> {
        let found = self.list.first()?.read(cx).migration.onedrive.as_ref()?;
        let signed_emails: HashSet<String> = self
            .list
            .iter()
            .filter_map(|e| e.read(cx).auth.account.as_ref().map(|a| a.email.to_lowercase()))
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
            .filter(|e| e.read(cx).sync.folder_enabled == Some(true))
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
            s.auth.signed_in
                && !s.auth.library
                && s.auth
                    .account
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
    pub fn sign_in_for_migration(&mut self, email: Option<String>, needs_sharepoint: bool, cx: &mut Context<Self>) {
        let scopes = needs_sharepoint.then_some(bd_ffi::SHAREPOINT_SCOPES);
        // Reuse an existing unsigned non-library account if available.
        let target_idx = self.list.iter().position(|e| {
            let s = e.read(cx);
            !s.auth.signed_in && !s.auth.library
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
            let shared = self.global.shared_snapshot();
            let entity = cx.new(|cx| AppState::new(account, shared, cx));
            self.global
                .register_account(entity.entity_id(), entity.read(cx).auth.data_path.as_ref());
            self._watchers.push(Self::watch_account(&entity, cx));
            self.list.push(entity);
            self.list.len() - 1
        };
        let target = self.list[idx].clone();
        let start_sign_in_seq = target.read(cx).auth.sign_in_seq;
        self.migration.active_auth = Some(ActiveMigrationAuth {
            entity: target.clone(),
            expected_email: email.clone(),
            start_sign_in_seq,
        });
        self.migration.pending_resume = None;
        target.update(cx, |s, cx| {
            if email.is_some() {
                s.auth.login_hint = email.clone();
            }
            s.sign_in_with_hint(scopes, email.as_deref(), cx);
        });
        cx.notify();
    }

    /// Returns true if any account in this workspace has an active in-place takeover
    /// or if the shared multi-root takeover journal records any taken-over roots.
    pub fn any_takeover_active(&self, cx: &gpui_kit::App) -> bool {
        if self.list.iter().any(|e| e.read(cx).migration.takeover_active) {
            return true;
        }
        self.root()
            .is_some_and(|root| crate::takeover_journal::has_active_takeover(&root))
    }

    /// Cancels an in-flight batch migration while it is still in Phase 1 (resolving)
    /// or Phase 2 (indexing), before OneDrive has been stopped or any folder modified.
    /// Already-committed SQLite delta pages stay on disk so retrying resumes where it stopped.
    pub fn cancel_batch_migration(&mut self, cx: &mut Context<Self>) {
        if !self.migration.running {
            return;
        }
        let Some(ref mut progress) = self.migration.progress else {
            return;
        };
        if !progress.cancellable || progress.cancelling {
            return;
        }
        progress.cancelling = true;
        if let Some(flag) = self.migration.cancel_flag.as_ref() {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let bridges = self.migration.cancel_bridges.clone();
        if !bridges.is_empty() {
            cx.background_spawn(async move {
                for bridge in bridges {
                    let _ = crate::state::call(bridge.as_ref(), "cancel_refresh", serde_json::json!({}));
                }
            })
            .detach();
        }
        cx.notify();
    }

    /// Orchestrates multi-drive migration across all selected OneDrive accounts and
    /// synced SharePoint document libraries:
    /// - Resolves selected SharePoint libraries via Graph (GUIDs + site-by-URL/name fallback)
    /// - Runs Phase 2 Graph delta enumeration into SQLite in parallel while OneDrive stays active
    /// - Stops OneDrive ONCE (Phase 3) when permitted by the partial-selection guardrail
    /// - Executes Phase 4 in-place batch takeover (Windows/Linux) or parallel mounts (macOS)
    /// - Adds newly created SharePoint libraries to the workspace only after takeover/mount succeeds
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
                s.migration
                    .onedrive
                    .clone()
                    .or_else(|| primary.read(cx).migration.onedrive.clone()),
                s.migration.setup,
                s.auth.secondary,
                s.migration.supports_in_place_takeover,
            )
        };
        let Some(found) = found_opt else {
            shown.update(cx, |s, cx| s.finish_setup(folder_name, cx));
            return;
        };
        let available = self.unmigrated_detected_drives(&found, cx);
        let selected = self.migration.selected_drives(&available);
        let all_selected = self.migration.all_selected(&available);
        let confirm_stop = self.migration.confirm_stop_with_unselected;
        // Single non-SharePoint drive (or zero selected drives): evaluate partial-selection
        // guardrails first, then delegate to AppState::finish_setup_with_guardrail to preserve
        // custom folder name, KFM profile migration, and demo mode behavior.
        if let Some(guardrail) =
            crate::migration_tx::plan_single_drive_delegation(&selected, all_selected, confirm_stop)
        {
            shown.update(cx, |s, cx| {
                s.finish_setup_with_guardrail(folder_name, Some(guardrail), cx)
            });
            return;
        }

        // Demo mode: mark onboarded cleanly without OS mutations.
        if primary.read(cx).bridge().is_none() {
            let count = selected.len();
            let allow_stop = should_stop_onedrive(all_selected, confirm_stop, choices.take_over_in_place);
            shown.update(cx, |s, cx| {
                s.settings.onboarded = true;
                s.settings.save();
                if choices.take_over_in_place && supports_takeover && allow_stop {
                    s.migration.takeover_active = true;
                    s.migration.onedrive_stopped = true;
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
                    && d.email.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(&next_email))
            });
            let msg = t!("wizard.batch_sign_in_required", email = next_email.clone()).into_owned();
            shown.update(cx, |s, cx| s.report(Ok(msg), cx));
            self.sign_in_for_migration(Some(next_email), needs_sp, cx);
            if self
                .migration
                .active_auth
                .as_ref()
                .is_some_and(|active| active.entity.read(cx).busy)
            {
                self.migration.pending_resume = Some(folder_name);
            }
            return;
        }

        let Some(root) = self.root() else { return };
        let want_in_place = choices.folder && choices.take_over_in_place && supports_takeover;
        let allow_stop_onedrive =
            should_stop_onedrive(all_selected, confirm_stop, want_in_place || choices.stop_onedrive);
        let do_in_place = want_in_place && allow_stop_onedrive;

        // Snapshot signed-in non-library accounts (including full Graph identity metadata)
        // for strict fail-closed matching & SharePoint library resolution.
        #[derive(Clone)]
        struct SignedAccountPayload {
            entity: Entity<AppState>,
            email: String,
            personal: bool,
            bridge: Arc<dyn EngineClient>,
            host: Arc<dyn Host>,
        }
        let signed_accounts: Vec<crate::migration_tx::SignedAccountCandidate<SignedAccountPayload>> = self
            .list
            .iter()
            .filter_map(|entity| {
                let s = entity.read(cx);
                if !s.auth.signed_in || s.auth.library {
                    return None;
                }
                let bridge = s.bridge()?;
                let data_dir = s.host.data_dir().ok()?;
                let account = s.auth.account.clone();
                let email = account.as_ref().map(|a| a.email.to_string()).unwrap_or_default();
                let personal = account.as_ref().is_some_and(|a| a.personal);
                Some(crate::migration_tx::SignedAccountCandidate {
                    data_dir,
                    account,
                    payload: SignedAccountPayload {
                        entity: entity.clone(),
                        email,
                        personal,
                        bridge,
                        host: s.host.clone(),
                    },
                })
            })
            .collect();

        // Snapshot existing SharePoint library profiles so we don't duplicate them.
        let existing_libraries: Vec<_> = self
            .list
            .iter()
            .filter_map(|entity| {
                let s = entity.read(cx);
                if !s.auth.library {
                    return None;
                }
                let dir = s.host.data_dir().ok()?;
                let bridge = s.bridge()?;
                Some((dir, entity.clone(), bridge, s.host.clone()))
            })
            .collect();

        let primary_host = self.host.clone();
        let supports_profile_migration = primary.read(cx).migration.supports_profile_migration;
        let import_settings = !is_secondary && choices.import_settings;
        let set_launch = !is_secondary && choices.launch_at_login;
        let allow_stop_in_pipeline = if do_in_place {
            allow_stop_onedrive
        } else {
            !is_secondary && allow_stop_onedrive && choices.stop_onedrive && (found.running || found.autostart)
        };
        let migrate_folders = !do_in_place
            && !is_secondary
            && choices.migrate_folders
            && choices.folder
            && supports_profile_migration
            && !found.redirected.is_empty();
        let can_audit_unsynced =
            !do_in_place && choices.folder && !is_secondary && !found.drives.is_empty() && !found.needs_folder_access;

        let resume_folder_name = folder_name;
        self.migration.active_auth = None;
        self.migration.pending_resume = None;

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

        // Validate every Personal/Business drive strictly before starting any network or OS mutations.
        let matched_od_targets = match crate::migration_tx::match_and_validate_od_targets(&od_drives, &signed_accounts)
        {
            Ok(targets) => targets,
            Err(err) => {
                shown.update(cx, |s, cx| s.report(Err(err), cx));
                cx.notify();
                return;
            }
        };

        let cancel_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let initial_drives: Vec<MigrationDriveProgress> = selected
            .iter()
            .map(|d| MigrationDriveProgress {
                label: d.label.clone(),
                folder: d.folder.clone(),
                is_sharepoint: d.kind == Some(DetectedDriveKind::SharePointLibrary),
                stage: if d.kind == Some(DetectedDriveKind::SharePointLibrary) {
                    MigrationDriveStage::Resolving
                } else {
                    MigrationDriveStage::Pending
                },
            })
            .collect();
        self.migration.running = true;
        self.migration.phase_status = Some(t!("wizard.batch_resolving").into_owned());
        self.migration.progress = Some(MigrationProgress {
            phase: MigrationOverallPhase::Resolving,
            drives: initial_drives,
            cancellable: true,
            cancelling: false,
        });
        self.migration.cancel_flag = Some(cancel_flag.clone());
        self.migration.cancel_bridges.clear();
        shown.update(cx, |s, cx| {
            s.busy = true;
            s.status = Status::info(t!("wizard.batch_resolving"));
            cx.notify();
        });
        cx.notify();

        // Build owner lookup data for background SharePoint resolution.
        let owners_for_bg: Vec<(PathBuf, String, bool, Arc<dyn EngineClient>)> = signed_accounts
            .iter()
            .map(|a| {
                (
                    a.data_dir.clone(),
                    a.payload.email.clone(),
                    a.payload.personal,
                    a.payload.bridge.clone(),
                )
            })
            .collect();

        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                // Step 1: Resolve all selected SharePoint libraries via Microsoft Graph.
                struct ResolvedSpLib {
                    drive: DetectedDrive,
                    lib: bd_ffi::library::Library,
                    owner_dir: PathBuf,
                    owner_bridge: Arc<dyn EngineClient>,
                    sp_rest_consent_scope: Option<String>,
                }
                enum ResolveStep {
                    NeedsConsent { owner_email: String },
                    Resolved(Vec<ResolvedSpLib>),
                    Cancelled,
                    Err(String),
                }
                let root_for_resolve = root.clone();
                let cancel_for_resolve = cancel_flag.clone();
                let resolved_step = cx
                    .background_spawn(async move {
                        let mut out = Vec::new();
                        for drive in sp_drives {
                            if cancel_for_resolve.load(std::sync::atomic::Ordering::Relaxed) {
                                return ResolveStep::Cancelled;
                            }
                            let owner = drive
                                .email
                                .as_deref()
                                .and_then(|e| owners_for_bg.iter().find(|(_, em, _, _)| em.eq_ignore_ascii_case(e)))
                                .or_else(|| owners_for_bg.iter().find(|(_, _, personal, _)| !*personal))
                                .or_else(|| owners_for_bg.first());
                            let Some((owner_dir, owner_email, _, bridge)) = owner else {
                                return ResolveStep::Err(
                                    t!("library.no_account", account = drive.label.clone()).into_owned(),
                                );
                            };
                            let mut params = serde_json::json!({});
                            if let Some(ref d) = drive.drive_id {
                                params["drive_id"] = serde_json::json!(d);
                            }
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
                            match crate::state::call_detailed(bridge.as_ref(), "resolve_library", params) {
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
                                    let sp_rest_consent_scope = (reply["needsSharepointRestConsent"].as_bool()
                                        == Some(true))
                                    .then(|| {
                                        reply["sharepointScope"]
                                            .as_str()
                                            .filter(|s| !s.is_empty())
                                            .map(str::to_owned)
                                    })
                                    .flatten();
                                    let lib = bd_ffi::library::Library {
                                        drive_id,
                                        list_id,
                                        title,
                                        web_url,
                                        email: owner_email.clone(),
                                        account_profile: None,
                                    };
                                    out.push(ResolvedSpLib {
                                        drive,
                                        lib,
                                        owner_dir: owner_dir.clone(),
                                        owner_bridge: bridge.clone(),
                                        sp_rest_consent_scope,
                                    });
                                }
                                Err((code, _)) if code == "needs_sharepoint_consent" => {
                                    return ResolveStep::NeedsConsent {
                                        owner_email: owner_email.clone(),
                                    };
                                }
                                Err((_, msg)) => {
                                    return ResolveStep::Err(
                                        t!("library.no_access", account = owner_email.clone(), reason = msg)
                                            .into_owned(),
                                    );
                                }
                            }
                        }
                        let _ = root_for_resolve;
                        ResolveStep::Resolved(out)
                    })
                    .await;

                // Step 2: On UI thread, prepare library data dirs and bridges WITHOUT adding
                // un-onboarded library entities to `this.list` yet (prevents half-configured
                // "Add library" tabs from appearing in the sidebar during Phase 2 indexing).
                struct MigrationTarget {
                    /// Existing workspace entity, or `None` for a newly created SharePoint library
                    /// that will be added to `this.list` only once Phase 4 mounts it cleanly.
                    entity: Option<Entity<AppState>>,
                    data_dir: PathBuf,
                    bridge: Arc<dyn EngineClient>,
                    host: Arc<dyn Host>,
                    drive: DetectedDrive,
                }
                let targets_res: Result<Vec<MigrationTarget>, Option<String>> = this
                    .update(cx, |this, cx| {
                        let resolved_libs = match resolved_step {
                            ResolveStep::Cancelled => {
                                this.migration.reset_active_run();
                                this.shown().update(cx, |s, cx| {
                                    s.busy = false;
                                    s.report(Ok(t!("wizard.batch_cancelled").into_owned()), cx);
                                });
                                cx.notify();
                                return Err(None);
                            }
                            ResolveStep::NeedsConsent { owner_email } => {
                                this.migration.reset_active_run();
                                this.shown().update(cx, |s, cx| {
                                    s.busy = false;
                                    let msg = t!("library.needs_consent", account = owner_email.clone()).into_owned();
                                    s.report(Ok(msg), cx);
                                });
                                if let Some(owner_entity) = this
                                    .list
                                    .iter()
                                    .find(|e| {
                                        let s = e.read(cx);
                                        !s.auth.library
                                            && s.auth
                                                .account
                                                .as_ref()
                                                .is_some_and(|a| a.email.eq_ignore_ascii_case(&owner_email))
                                    })
                                    .cloned()
                                {
                                    let start_sign_in_seq = owner_entity.read(cx).auth.sign_in_seq;
                                    this.migration.active_auth = Some(ActiveMigrationAuth {
                                        entity: owner_entity.clone(),
                                        expected_email: Some(owner_email.clone()),
                                        start_sign_in_seq,
                                    });
                                    owner_entity.update(cx, |s, cx| {
                                        s.sign_in_with_hint(Some(bd_ffi::SHAREPOINT_SCOPES), Some(&owner_email), cx);
                                    });
                                    if owner_entity.read(cx).busy {
                                        this.migration.pending_resume = Some(resume_folder_name.clone());
                                    }
                                }
                                cx.notify();
                                return Err(None);
                            }
                            ResolveStep::Err(msg) => {
                                this.migration.reset_active_run();
                                this.shown().update(cx, |s, cx| {
                                    s.busy = false;
                                    s.report(Err(msg.clone()), cx);
                                });
                                cx.notify();
                                return Err(Some(msg));
                            }
                            ResolveStep::Resolved(v) => v,
                        };

                        let mut targets: Vec<MigrationTarget> = matched_od_targets
                            .into_iter()
                            .map(|m| MigrationTarget {
                                entity: Some(m.payload.entity),
                                data_dir: m.data_dir,
                                bridge: m.payload.bridge,
                                host: m.payload.host,
                                drive: m.drive,
                            })
                            .collect();

                        // Create or reuse SharePoint library data dirs & bridges off-list until mounted.
                        let mut pending_sp_consents: Vec<(Arc<dyn EngineClient>, String, String)> = Vec::new();
                        for resolved in resolved_libs {
                            let ResolvedSpLib {
                                drive,
                                lib,
                                owner_dir,
                                owner_bridge,
                                sp_rest_consent_scope,
                            } = resolved;
                            if let Some(scope) = sp_rest_consent_scope {
                                if !pending_sp_consents
                                    .iter()
                                    .any(|(_, _, existing)| existing.eq_ignore_ascii_case(&scope))
                                {
                                    pending_sp_consents.push((owner_bridge, lib.email.clone(), scope));
                                }
                            }
                            let existing_dir = bd_ffi::library::find(&root, &lib.list_id);
                            if let Some(dir) = existing_dir {
                                if let Some((_, entity, bridge, host)) =
                                    existing_libraries.iter().find(|(d, _, _, _)| d == &dir)
                                {
                                    targets.push(MigrationTarget {
                                        entity: Some(entity.clone()),
                                        data_dir: dir,
                                        bridge: bridge.clone(),
                                        host: host.clone(),
                                        drive,
                                    });
                                    continue;
                                }
                                // Library profile dir already exists on disk (e.g. from a cancelled prior
                                // attempt whose SQLite delta progress we can resume!): open its bridge directly.
                                if let Some(lib_host) = this.host.for_account(&dir) {
                                    let _ = lib_host.set_folder_name(&lib.title);
                                    match bd_ffi::Bridge::open_with_policy(&dir, lib_host.policy()) {
                                        Ok(bridge) => {
                                            targets.push(MigrationTarget {
                                                entity: None,
                                                data_dir: dir,
                                                bridge: Arc::new(Arc::new(bridge)),
                                                host: lib_host,
                                                drive,
                                            });
                                            continue;
                                        }
                                        Err(e) => {
                                            this.migration.reset_active_run();
                                            this.shown().update(cx, |s, cx| {
                                                s.busy = false;
                                                s.report(Err(e.clone()), cx);
                                            });
                                            cx.notify();
                                            return Err(Some(e));
                                        }
                                    }
                                }
                            }
                            let dir = match bd_ffi::library::create(&root, &owner_dir, &lib) {
                                Ok(d) => d,
                                Err(e) => {
                                    this.migration.reset_active_run();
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
                                this.migration.reset_active_run();
                                this.shown().update(cx, |s, cx| {
                                    s.busy = false;
                                    s.report(Err(err.clone()), cx);
                                });
                                cx.notify();
                                return Err(Some(err));
                            };
                            let _ = lib_host.set_folder_name(&lib.title);
                            let bridge: Arc<dyn EngineClient> =
                                match bd_ffi::Bridge::open_with_policy(&dir, lib_host.policy()) {
                                    Ok(bridge) => Arc::new(Arc::new(bridge)),
                                    Err(e) => {
                                        let _ = bd_ffi::profiles::remove(&dir);
                                        this.migration.reset_active_run();
                                        this.shown().update(cx, |s, cx| {
                                            s.busy = false;
                                            s.report(Err(e.clone()), cx);
                                        });
                                        cx.notify();
                                        return Err(Some(e));
                                    }
                                };
                            targets.push(MigrationTarget {
                                entity: None,
                                data_dir: dir,
                                bridge,
                                host: lib_host,
                                drive,
                            });
                        }

                        // Mark every existing target entity busy and arm per-drive live progress.
                        for target in &targets {
                            if let Some(ref entity) = target.entity {
                                entity.update(cx, |s, cx| {
                                    s.busy = true;
                                    s.status = Status::info(t!("wizard.batch_indexing"));
                                    cx.notify();
                                });
                            }
                        }
                        if let Err(err) = crate::migration_tx::validate_unique_data_dirs(
                            targets.iter().map(|t| (t.data_dir.as_path(), t.drive.label.as_str())),
                        ) {
                            this.migration.reset_active_run();
                            for target in &targets {
                                if let Some(ref entity) = target.entity {
                                    entity.update(cx, |s, cx| {
                                        s.busy = false;
                                        cx.notify();
                                    });
                                }
                            }
                            this.shown().update(cx, |s, cx| {
                                s.busy = false;
                                s.report(Err(err.clone()), cx);
                            });
                            cx.notify();
                            return Err(Some(err));
                        }
                        let progress_drives: Vec<MigrationDriveProgress> = targets
                            .iter()
                            .map(|t| MigrationDriveProgress {
                                label: t.drive.label.clone(),
                                folder: t.drive.folder.clone(),
                                is_sharepoint: t.drive.kind == Some(DetectedDriveKind::SharePointLibrary),
                                stage: MigrationDriveStage::Indexing { items: 0, total: 0 },
                            })
                            .collect();
                        this.migration.phase_status = Some(t!("wizard.batch_indexing").into_owned());
                        this.migration.progress = Some(MigrationProgress {
                            phase: MigrationOverallPhase::Indexing,
                            drives: progress_drives,
                            cancellable: true,
                            cancelling: cancel_flag.load(std::sync::atomic::Ordering::Relaxed),
                        });
                        this.migration.cancel_bridges = targets.iter().map(|t| t.bridge.clone()).collect();
                        // If SharePoint REST (`AllSites.Read`) has not been consented yet, trigger
                        // the non-blocking one-time browser consent (same as "Add SharePoint") so
                        // `ItemCount` turns the progress bar determinate as soon as consent completes.
                        if !pending_sp_consents.is_empty() {
                            let client_id = this.host.client_id();
                            if !client_id.is_empty() {
                                let sp_bridges: Vec<Arc<dyn EngineClient>> = targets
                                    .iter()
                                    .filter(|t| t.drive.kind == Some(DetectedDriveKind::SharePointLibrary))
                                    .map(|t| t.bridge.clone())
                                    .collect();
                                for (owner_bridge, login_hint, scope) in pending_sp_consents {
                                    Self::spawn_sp_rest_consent(
                                        client_id.clone(),
                                        owner_bridge,
                                        login_hint,
                                        scope,
                                        sp_bridges.clone(),
                                        cx,
                                    );
                                }
                            }
                        }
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

                // Shared live phase + per-drive progress state updated from the background worker
                // and mirrored onto `Accounts::migration.progress` every 350 ms for smooth UI updates.
                let shared_progress = Arc::new(std::sync::Mutex::new(MigrationProgress {
                    phase: MigrationOverallPhase::Indexing,
                    drives: targets
                        .iter()
                        .map(|t| MigrationDriveProgress {
                            label: t.drive.label.clone(),
                            folder: t.drive.folder.clone(),
                            is_sharepoint: t.drive.kind == Some(DetectedDriveKind::SharePointLibrary),
                            stage: MigrationDriveStage::Indexing { items: 0, total: 0 },
                        })
                        .collect(),
                    cancellable: true,
                    cancelling: cancel_flag.load(std::sync::atomic::Ordering::Relaxed),
                }));
                let poll_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
                {
                    let poll_this = this.clone();
                    let poll_progress = shared_progress.clone();
                    let poll_done_flag = poll_done.clone();
                    let poll_cancel = cancel_flag.clone();
                    let poll_bridges: Vec<Arc<dyn EngineClient>> = targets.iter().map(|t| t.bridge.clone()).collect();
                    cx.spawn(async move |cx: &mut gpui_kit::AsyncApp| loop {
                        cx.background_executor().timer(Duration::from_millis(350)).await;
                        if poll_done_flag.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        let bridges_for_tick = poll_bridges.clone();
                        let readings: Vec<(u64, u64)> = cx
                            .background_spawn(async move {
                                bridges_for_tick
                                    .iter()
                                    .map(|b| {
                                        crate::state::call(b.as_ref(), "progress", serde_json::json!({}))
                                            .ok()
                                            .map(|r| {
                                                (r["reading"].as_u64().unwrap_or(0), r["total"].as_u64().unwrap_or(0))
                                            })
                                            .unwrap_or((0, 0))
                                    })
                                    .collect()
                            })
                            .await;
                        let snapshot = {
                            let mut guard = poll_progress.lock().unwrap_or_else(|p| p.into_inner());
                            guard.cancelling = poll_cancel.load(std::sync::atomic::Ordering::Relaxed);
                            for (idx, (items, total)) in readings.into_iter().enumerate() {
                                if let Some(d) = guard.drives.get_mut(idx) {
                                    if matches!(d.stage, MigrationDriveStage::Indexing { .. }) {
                                        d.stage = MigrationDriveStage::Indexing { items, total };
                                    }
                                }
                            }
                            guard.clone()
                        };
                        let keep_going = poll_this
                            .update(cx, |this, cx| {
                                if !this.migration.running {
                                    return false;
                                }
                                this.migration.progress = Some(snapshot);
                                cx.notify();
                                true
                            })
                            .unwrap_or(false);
                        if !keep_going {
                            break;
                        }
                    })
                    .detach();
                }

                // Step 3 (Phase 1, 2, 3, 4 on background thread via shared migration pipeline):
                // - Phase 1 & 2: Per-target settings import, parallel Graph delta enumeration,
                //   Linux sync_list resolution, and account-scoped selective sync exclusions.
                // - Phase 3 & 4: Transactional journaled batch takeover (stop once -> takeover
                //   without stopping, rolling back earlier roots & restoring OneDrive on failure)
                //   or side-by-side (mount -> macOS unsynced copy -> Windows KFM -> gated stop).
                let target_specs: Vec<MigrationTargetSpec> = targets
                    .iter()
                    .map(|t| {
                        let (initial_prefs, is_library, account_email, account_personal) = match &t.entity {
                            Some(entity) => entity.read_with(cx, |s, _| {
                                let email = s
                                    .auth
                                    .account
                                    .as_ref()
                                    .map(|a| a.email.to_string())
                                    .filter(|e| !e.is_empty())
                                    .or_else(|| t.drive.email.clone());
                                let personal = s.auth.account.as_ref().map(|a| a.personal).or(match t.drive.kind {
                                    Some(DetectedDriveKind::Personal) => Some(true),
                                    Some(DetectedDriveKind::Business) => Some(false),
                                    _ => None,
                                });
                                ((*s.transfers.prefs).clone(), s.auth.library, email, personal)
                            }),
                            None => (Prefs::default(), true, t.drive.email.clone(), Some(false)),
                        };
                        let is_sp = is_library || t.drive.kind == Some(DetectedDriveKind::SharePointLibrary);
                        let takeover_drive =
                            (do_in_place && t.drive.can_take_over_in_place && t.host.supports_in_place_takeover())
                                .then(|| t.drive.clone());
                        MigrationTargetSpec {
                            bridge: t.bridge.clone(),
                            host: t.host.clone(),
                            initial_prefs,
                            selected_drive: Some(t.drive.clone()),
                            takeover_drive,
                            is_library: is_sp,
                            account_email,
                            account_personal,
                            import_settings,
                            enable_folder: choices.folder,
                            audit_unsynced: can_audit_unsynced && !is_sp,
                            copy_unsynced_files: choices.copy_unsynced_files && !is_sp,
                        }
                    })
                    .collect();

                let run_config = MigrationRunConfig {
                    root: Some(root.clone()),
                    primary_host: primary_host.clone(),
                    found: Some(found.clone()),
                    set_launch_at_login: set_launch,
                    do_in_place,
                    allow_stop_onedrive: allow_stop_in_pipeline,
                    migrate_folders,
                    coordinated_batch_takeover: true,
                    take_sync_links: !is_secondary,
                    skip_perms_on_refresh: true,
                    parallel_phase2: true,
                    progress: Some(shared_progress.clone()),
                    cancel_flag: Some(cancel_flag.clone()),
                };

                let batch_result = cx
                    .background_spawn(async move { run_migration_pipeline(run_config, target_specs) })
                    .await;
                poll_done.store(true, std::sync::atomic::Ordering::Relaxed);

                // Step 4: Update UI state across all accounts and attach newly mounted SharePoint libraries.
                let _ = this.update(cx, |this, cx| {
                    this.migration.reset_active_run();
                    match batch_result {
                        Ok(MigrationRunOutcome::Completed {
                            launch,
                            targets: target_outcomes,
                            primary_host_state,
                            primary_migrated_folders,
                            migrate_result,
                            unsynced_result,
                            onedrive_err,
                            onedrive_kept_running,
                            total_unsynced_copied,
                        }) => {
                            let total_migrated = targets.len();
                            let summaries: Vec<&TakeoverSummary> = target_outcomes
                                .iter()
                                .filter_map(|o| o.takeover_summary.as_ref())
                                .collect();
                            let total_kept_bytes: u64 = summaries.iter().map(|s| s.hydrated_kept_bytes).sum();
                            let total_pins: usize = summaries.iter().map(|s| s.pins_queued).sum();
                            let migration_outcome = format_migration_outcome(
                                migrate_result.as_ref(),
                                unsynced_result.as_ref(),
                                onedrive_err.as_deref(),
                                onedrive_kept_running,
                            );
                            let base_msg = if !summaries.is_empty() {
                                t!(
                                    "wizard.batch_takeover_done",
                                    count = summaries.len(),
                                    size = crate::state::human_size(total_kept_bytes),
                                    pins = total_pins
                                )
                                .into_owned()
                            } else if total_unsynced_copied > 0 {
                                t!("status.unsynced_copied", count = total_unsynced_copied).into_owned()
                            } else {
                                t!("wizard.batch_done", count = total_migrated).into_owned()
                            };
                            let status_msg = migration_outcome.status.unwrap_or_else(|| base_msg.clone());
                            let notice = match migration_outcome.error {
                                Some(err) => Status::error(err),
                                None => Status::info(base_msg),
                            };
                            let sync_time = now();
                            for (target, outcome) in targets.iter().zip(target_outcomes) {
                                let entity = match &target.entity {
                                    Some(existing) => existing.clone(),
                                    None => {
                                        let shared = this.global.shared_snapshot();
                                        let created = cx.new(|cx| AppState::new(target.host.clone(), shared, cx));
                                        this.global.register_account(
                                            created.entity_id(),
                                            created.read(cx).auth.data_path.as_ref(),
                                        );
                                        this._watchers.push(Self::watch_account(&created, cx));
                                        this.list.push(created.clone());
                                        created
                                    }
                                };
                                entity.update(cx, |s, cx| {
                                    s.busy = false;
                                    s.settings.onboarded = true;
                                    s.settings.save();
                                    if let Some(account) = outcome.loaded_account {
                                        s.auth.account = Some(account);
                                    }
                                    s.transfers.prefs = Arc::new(outcome.prefs);
                                    s.sync_host_takeover_state(outcome.host_state);
                                    s.migration.migrated_folders = outcome.migrated_folders;
                                    s.sync.last_sync = Some(sync_time.clone());
                                    s.status = Status::info(status_msg.clone());
                                    cx.notify();
                                });
                            }
                            this.first().update(cx, |s, cx| {
                                s.busy = false;
                                s.updates.launch_at_login = launch;
                                s.sync_host_takeover_state(primary_host_state);
                                s.migration.migrated_folders = primary_migrated_folders;
                                s.sync.notice = Some(notice.clone());
                                cx.notify();
                            });
                            this.shown().update(cx, |s, cx| {
                                s.busy = false;
                                s.settings.onboarded = true;
                                s.settings.save();
                                s.offer_profile_import();
                                s.sync.notice = Some(notice.clone());
                                cx.notify();
                            });
                        }
                        Ok(MigrationRunOutcome::TakeoverFailed { error, host_state }) => {
                            for target in &targets {
                                if let Some(ref entity) = target.entity {
                                    entity.update(cx, |s, cx| {
                                        s.busy = false;
                                        cx.notify();
                                    });
                                }
                            }
                            this.shown().update(cx, |s, cx| {
                                s.busy = false;
                                s.sync_host_takeover_state(host_state);
                                s.report(Err(error.clone()), cx);
                            });
                        }
                        Ok(MigrationRunOutcome::Cancelled) => {
                            for target in &targets {
                                if let Some(ref entity) = target.entity {
                                    entity.update(cx, |s, cx| {
                                        s.busy = false;
                                        cx.notify();
                                    });
                                }
                            }
                            this.shown().update(cx, |s, cx| {
                                s.busy = false;
                                s.report(Ok(t!("wizard.batch_cancelled").into_owned()), cx);
                            });
                        }
                        Err(e) => {
                            let onedrive = this.host.find_onedrive_status();
                            let stopped = this.host.onedrive_stopped();
                            for entity in &this.list {
                                entity.update(cx, |s, cx| {
                                    s.busy = false;
                                    s.migration.onedrive = onedrive.clone();
                                    s.migration.onedrive_stopped = stopped;
                                    s.migration.takeover_active = s.host.takeover_active();
                                    s.sync.folder_enabled = s.host.folder_enabled().or(s.sync.folder_enabled);
                                    cx.notify();
                                });
                            }
                            this.shown().update(cx, |s, cx| {
                                s.busy = false;
                                s.report(Err(e.clone()), cx);
                            });
                        }
                    }
                    this.sync_tray(cx);
                    cx.notify();
                });
            },
        )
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
            if s.migration.takeover_active {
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

        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                let outcome = cx
                    .background_spawn(async move {
                        let revert = crate::migration_tx::revert_roots_best_effort(
                            &root,
                            &hosts_to_revert,
                            primary_host.as_ref(),
                            true,
                        );
                        let onedrive = primary_host.find_onedrive_status();
                        let stopped = primary_host.onedrive_stopped();
                        let migrated = primary_host.migrated_folders();
                        (revert, onedrive, stopped, migrated)
                    })
                    .await;

                let _ = this.update(cx, |this, cx| {
                    this.migration.running = false;
                    let (revert, onedrive, stopped, migrated) = outcome;
                    for entity in &this.list {
                        entity.update(cx, |s, cx| {
                            s.busy = false;
                            s.migration.onedrive = onedrive.clone();
                            s.migration.onedrive_stopped = stopped;
                            s.migration.takeover_active = s.host.takeover_active();
                            s.sync.folder_enabled = s.host.folder_enabled().or(s.sync.folder_enabled);
                            s.sync.folder_name = s.host.folder_name().map(Into::into);
                            s.sync.folder_place = crate::state::place_of(s.host.as_ref());
                            s.migration.migrated_folders = migrated.clone();
                            cx.notify();
                        });
                    }
                    if revert.is_clean() && !this.any_takeover_active(cx) {
                        let msg = t!("status.onedrive_restored").into_owned();
                        for entity in &this.list {
                            entity.update(cx, |s, cx| {
                                s.status = Status::info(msg.clone());
                                cx.notify();
                            });
                        }
                        this.first().update(cx, |s, cx| {
                            s.sync.notice = Some(Status::info(msg.clone()));
                            cx.notify();
                        });
                    } else {
                        let err = crate::migration_tx::format_partial_revert_error(&revert);
                        this.first().update(cx, |s, cx| {
                            s.report(Err(err.clone()), cx);
                        });
                    }
                    this.sync_tray(cx);
                    cx.notify();
                });
            },
        )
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
            .filter(|(_, state)| state.read(cx).auth.signed_in)
            .filter_map(|(idx, state)| {
                let dir = dir_of(state, cx)?;
                let account = state.read(cx);
                let email = account
                    .auth
                    .account
                    .as_ref()
                    .map(|a| a.email.to_lowercase())
                    .unwrap_or_default();
                let personal = account.auth.account.as_ref().is_some_and(|a| a.personal);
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
                            bridge.as_ref(),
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
                            .then(|| {
                                reply["sharepointScope"]
                                    .as_str()
                                    .filter(|s| !s.is_empty())
                                    .map(str::to_owned)
                            })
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
                            let shared = this.global.shared_snapshot();
                            let entity = cx.new(|cx| AppState::new(host, shared, cx));
                            this.global
                                .register_account(entity.entity_id(), entity.read(cx).auth.data_path.as_ref());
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
        owner_bridge: Arc<dyn EngineClient>,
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
                        begin_bridge.as_ref(),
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
                    crate::state::call(owner_bridge.as_ref(), "consent_scope_finish", serde_json::json!({}))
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

    /// Removes a forgotten profile directory, retrying asynchronously in the background
    /// if a recently-cancelled worker task briefly still holds SQLite handles open on Windows.
    fn remove_profile_dir_with_retry(dir: PathBuf, context: &'static str, cx: &mut Context<Self>) {
        match try_remove_profile_dir(&dir) {
            Ok(()) => {}
            Err(err) => {
                tracing::debug!(
                    dir = %dir.display(),
                    context,
                    error = %err,
                    "retrying profile directory removal in background"
                );
                cx.spawn(async move |_, cx| {
                    const MAX_ATTEMPTS: usize = 20;
                    for attempt in 1..=MAX_ATTEMPTS {
                        cx.background_executor().timer(Duration::from_millis(150)).await;
                        let target = dir.clone();
                        let res = cx
                            .background_spawn(async move { try_remove_profile_dir(&target) })
                            .await;
                        match res {
                            Ok(()) => {
                                tracing::debug!(
                                    dir = %dir.display(),
                                    context,
                                    attempt,
                                    "removed profile directory after retry"
                                );
                                return;
                            }
                            Err(retry_err) if attempt == MAX_ATTEMPTS => {
                                tracing::warn!(
                                    dir = %dir.display(),
                                    context,
                                    attempts = MAX_ATTEMPTS,
                                    error = %retry_err,
                                    "failed to remove profile directory"
                                );
                            }
                            Err(_) => {}
                        }
                    }
                })
                .detach();
            }
        }
    }

    /// Takes a further account out of the window and forgets its data. The
    /// caller has already removed its folder and signed it out.
    pub fn forget(&mut self, index: usize, cx: &mut Context<Self>) {
        if index == 0 || index >= self.list.len() {
            return;
        }
        let account = &self.list[index];
        let host = account.read(cx).host.clone();
        let enabled = account.read(cx).sync.folder_enabled == Some(true);
        if let Err(e) = host
            .ensure_can_disconnect()
            .and_then(|()| if enabled { host.set_folder(false) } else { Ok(()) })
        {
            account.update(cx, |s, cx| s.tell(Status::error(e), cx));
            return;
        }
        let state = self.list.remove(index);
        if self
            .migration
            .active_auth
            .as_ref()
            .is_some_and(|active| active.entity == state)
        {
            self.migration.active_auth = None;
            self.migration.pending_resume = None;
        }
        self.global.unregister_account(state.entity_id());
        if index < self._watchers.len() {
            drop(self._watchers.remove(index));
        }
        let dir = host.data_dir().ok();
        let folder_path = host.folder_path();
        state.update(cx, |s, cx| s.close_for_forget(cx));
        if enabled {
            if let Some(folder) = folder_path {
                let _ = std::fs::remove_dir(&folder);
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
            Self::remove_profile_dir_with_retry(dir, "forgetting account", cx);
        }
        if self.current >= self.list.len() || self.current == index {
            self.current = 0;
        } else if self.current > index {
            self.current -= 1;
        }
        if self.list.len() <= 1 {
            self.folder_import = None;
            self.folder_import_error = None;
            self.pending_folder_import_resume = false;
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
    use std::sync::Arc;

    use bd_activity::{Kind, LogEntry, LogLevel, Outcome, Past, Running, Snapshot};
    use bd_ffi::prefs::Prefs;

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

        let mut orch: MigrationOrchestrator = MigrationOrchestrator::default();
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

    #[test]
    fn migration_auth_waits_for_account_load_then_resumes_and_clears() {
        let mut orch = MigrationOrchestrator::<usize> {
            active_auth: Some(ActiveMigrationAuth {
                entity: 1,
                expected_email: Some("alice@contoso.com".into()),
                start_sign_in_seq: 0,
            }),
            pending_resume: Some(Some("BetterDrive".into())),
            ..Default::default()
        };

        // While OAuth is running or waiting on browser/device-code prompt, stay pending.
        assert_eq!(
            orch.evaluate_active_auth(&AuthProgressSnapshot {
                busy: true,
                signed_in: false,
                sign_in_seq: 0,
                account_email: None,
                has_login_prompt: true,
                failed: false,
            }),
            MigrationAuthTransition::Pending
        );
        assert!(orch.pending_resume.is_some());

        // `sign_in_seq` increments before `busy` clears and before `load_account` populates `auth.account`.
        assert_eq!(
            orch.evaluate_active_auth(&AuthProgressSnapshot {
                busy: true,
                signed_in: true,
                sign_in_seq: 1,
                account_email: None,
                has_login_prompt: false,
                failed: false,
            }),
            MigrationAuthTransition::Pending
        );
        assert_eq!(
            orch.evaluate_active_auth(&AuthProgressSnapshot {
                busy: false,
                signed_in: true,
                sign_in_seq: 1,
                account_email: None,
                has_login_prompt: false,
                failed: false,
            }),
            MigrationAuthTransition::Pending
        );
        assert!(orch.active_auth.is_some());
        assert!(orch.pending_resume.is_some());

        // Once `load_account` finishes with matching email (case-insensitive), resume and clear state.
        assert_eq!(
            orch.evaluate_active_auth(&AuthProgressSnapshot {
                busy: false,
                signed_in: true,
                sign_in_seq: 1,
                account_email: Some("ALICE@contoso.com".into()),
                has_login_prompt: false,
                failed: false,
            }),
            MigrationAuthTransition::Completed {
                resume_folder: Some(Some("BetterDrive".into())),
            }
        );
        assert!(orch.active_auth.is_none());
        assert!(orch.pending_resume.is_none());
    }

    #[test]
    fn migration_auth_clears_resume_on_cancel_and_error() {
        // Cancellation clears both pending_resume and active_auth.
        let mut orch = MigrationOrchestrator::<usize> {
            active_auth: Some(ActiveMigrationAuth {
                entity: 2,
                expected_email: Some("alice@contoso.com".into()),
                start_sign_in_seq: 3,
            }),
            pending_resume: Some(None),
            ..Default::default()
        };

        assert_eq!(
            orch.evaluate_active_auth(&AuthProgressSnapshot {
                busy: false,
                signed_in: false,
                sign_in_seq: 3,
                account_email: None,
                has_login_prompt: false,
                failed: false,
            }),
            MigrationAuthTransition::Cancelled
        );
        assert!(orch.active_auth.is_none());
        assert!(orch.pending_resume.is_none());

        // Sign-in failure clears pending_resume immediately but keeps active_auth so the error stays visible.
        orch.active_auth = Some(ActiveMigrationAuth {
            entity: 2,
            expected_email: Some("alice@contoso.com".into()),
            start_sign_in_seq: 3,
        });
        orch.pending_resume = Some(Some("WorkDrive".into()));

        assert_eq!(
            orch.evaluate_active_auth(&AuthProgressSnapshot {
                busy: false,
                signed_in: false,
                sign_in_seq: 3,
                account_email: None,
                has_login_prompt: false,
                failed: true,
            }),
            MigrationAuthTransition::Failed
        );
        assert!(orch.pending_resume.is_none());
        assert!(orch.active_auth.is_some());
    }

    #[test]
    fn migration_auth_clears_resume_on_mismatched_email_to_prevent_retry_loop() {
        let mut orch = MigrationOrchestrator::<usize> {
            active_auth: Some(ActiveMigrationAuth {
                entity: 4,
                expected_email: Some("alice@contoso.com".into()),
                start_sign_in_seq: 0,
            }),
            pending_resume: Some(None),
            ..Default::default()
        };

        assert_eq!(
            orch.evaluate_active_auth(&AuthProgressSnapshot {
                busy: false,
                signed_in: true,
                sign_in_seq: 1,
                account_email: Some("bob@contoso.com".into()),
                has_login_prompt: false,
                failed: false,
            }),
            MigrationAuthTransition::MismatchedEmail {
                expected: "alice@contoso.com".into(),
                actual: "bob@contoso.com".into(),
                had_pending_resume: true,
            }
        );
        assert!(orch.active_auth.is_none());
        assert!(orch.pending_resume.is_none());
    }

    struct FakeAccount {
        id: usize,
        data_path: String,
        folder_enabled: Option<bool>,
        can_accept_polled_prefs: bool,
        activity: Arc<Snapshot>,
        logs: Arc<Vec<LogEntry>>,
        log_seq: u64,
        prefs: Arc<Prefs>,
        disk_refreshes: usize,
    }

    impl FakeAccount {
        fn new(id: usize, data_path: &str, folder_enabled: Option<bool>, global: &GlobalPollState<usize>) -> Self {
            let shared = global.shared_snapshot();
            Self {
                id,
                data_path: data_path.to_owned(),
                folder_enabled,
                can_accept_polled_prefs: true,
                activity: shared.activity,
                logs: shared.logs,
                log_seq: shared.log_seq,
                prefs: shared.prefs,
                disk_refreshes: 0,
            }
        }
    }

    fn apply_to_fakes(
        global: &mut GlobalPollState<usize>,
        update: GlobalPollUpdate,
        accounts: &mut [FakeAccount],
    ) -> super::GlobalPollOutcome {
        let keys: Vec<usize> = accounts.iter().map(|a| a.id).collect();
        global.apply_poll_update(update, keys, |key, apply| {
            let acc = accounts.iter_mut().find(|a| a.id == key).unwrap();
            let needs_refresh = apply(AccountPollState {
                data_path: &acc.data_path,
                folder_enabled: acc.folder_enabled,
                can_accept_polled_prefs: acc.can_accept_polled_prefs,
                activity: &mut acc.activity,
                logs: &mut acc.logs,
                log_seq: &mut acc.log_seq,
                prefs: &mut acc.prefs,
            });
            if needs_refresh {
                acc.disk_refreshes += 1;
            }
        })
    }

    fn running_task(id: u64, account: &str, what: &str) -> Running {
        Running {
            id,
            account: account.to_owned(),
            kind: Kind::Upload,
            what: what.to_owned(),
            done: 1024,
            total: 4096,
            seconds: 1,
        }
    }

    fn sample_past_entries(count: usize) -> Vec<Past> {
        (0..count)
            .map(|i| Past {
                time: 1_700_000_000 + i as u64,
                account: format!("/acct/{}", i % 5),
                kind: Kind::Upload,
                what: format!("Docs/file_{i}.docx"),
                outcome: Outcome::Done,
                amount: 4096,
                reason: String::new(),
            })
            .collect()
    }

    fn sample_log_entries(count: usize, seq: u64) -> Vec<LogEntry> {
        (0..count)
            .map(|i| LogEntry {
                id: seq * 1000 + i as u64,
                time_ms: 1_700_000_000_000 + i as u64,
                level: LogLevel::Info,
                area: "sync".to_owned(),
                account: format!("/acct/{}", i % 5),
                message: format!("Synced item {i} at seq {seq}"),
            })
            .collect()
    }

    #[test]
    fn account_scoped_transfer_completion_refreshes_only_matching_account() {
        let mut global = GlobalPollState::<usize>::from_parts(
            Arc::new(Snapshot::default()),
            Arc::new(Vec::new()),
            0,
            Arc::new(Prefs::default()),
        );
        let mut accounts = vec![
            FakeAccount::new(0, "/acct/0", Some(true), &global),
            FakeAccount::new(1, "/acct/1", Some(true), &global),
            FakeAccount::new(2, "/acct/2", Some(true), &global),
            FakeAccount::new(3, "/acct/3", Some(true), &global),
            FakeAccount::new(4, "/acct/4", Some(true), &global),
            FakeAccount::new(5, "/acct/disabled", Some(false), &global),
        ];
        for acc in &accounts {
            global.register_account(acc.id, &acc.data_path);
        }

        // Start a transfer on account 0.
        let running_on_0 = Snapshot {
            running: vec![running_task(1, "/acct/0", "report.pdf")],
            ..Snapshot::default()
        };
        assert!(account_has_running_tasks(&running_on_0, "/acct/0"));
        assert!(!account_has_running_tasks(&running_on_0, "/acct/1"));

        let out = apply_to_fakes(
            &mut global,
            GlobalPollUpdate {
                activity: Some(running_on_0),
                prefs: None,
                logs: None,
            },
            &mut accounts,
        );
        assert!(out.activity_changed);
        assert!(out.should_sync_tray);
        assert_eq!(out.disk_refresh_count, 0);

        // Complete the transfer on account 0: ONLY account 0 refreshes disk usage.
        let out = apply_to_fakes(
            &mut global,
            GlobalPollUpdate {
                activity: Some(Snapshot::default()),
                prefs: None,
                logs: None,
            },
            &mut accounts,
        );
        assert!(out.activity_changed);
        assert_eq!(out.disk_refresh_count, 1);
        assert_eq!(
            accounts.iter().map(|a| a.disk_refreshes).collect::<Vec<_>>(),
            vec![1, 0, 0, 0, 0, 0]
        );

        // A transfer on a folder-disabled account never calls refresh_disk_usage.
        let _ = apply_to_fakes(
            &mut global,
            GlobalPollUpdate {
                activity: Some(Snapshot {
                    running: vec![running_task(2, "/acct/disabled", "skip.bin")],
                    ..Snapshot::default()
                }),
                prefs: None,
                logs: None,
            },
            &mut accounts,
        );
        let out = apply_to_fakes(
            &mut global,
            GlobalPollUpdate {
                activity: Some(Snapshot::default()),
                prefs: None,
                logs: None,
            },
            &mut accounts,
        );
        assert_eq!(out.disk_refresh_count, 0);
        assert_eq!(accounts[5].disk_refreshes, 0);

        // An untagged task (`account == ""`) matches all accounts per `sync_overview`,
        // refreshing all 5 enabled accounts and still skipping the disabled account.
        let _ = apply_to_fakes(
            &mut global,
            GlobalPollUpdate {
                activity: Some(Snapshot {
                    running: vec![running_task(3, "", "shared.bin")],
                    ..Snapshot::default()
                }),
                prefs: None,
                logs: None,
            },
            &mut accounts,
        );
        let out = apply_to_fakes(
            &mut global,
            GlobalPollUpdate {
                activity: Some(Snapshot::default()),
                prefs: None,
                logs: None,
            },
            &mut accounts,
        );
        assert_eq!(out.disk_refresh_count, 5);
        assert_eq!(
            accounts.iter().map(|a| a.disk_refreshes).collect::<Vec<_>>(),
            vec![2, 1, 1, 1, 1, 0]
        );
    }

    #[test]
    fn sync_tray_runs_once_per_activity_or_prefs_change_and_skips_log_only_updates() {
        let mut global = GlobalPollState::<usize>::from_parts(
            Arc::new(Snapshot::default()),
            Arc::new(Vec::new()),
            0,
            Arc::new(Prefs::default()),
        );
        let mut accounts: Vec<FakeAccount> = (0..5)
            .map(|i| FakeAccount::new(i, &format!("/acct/{i}"), Some(true), &global))
            .collect();
        for acc in &accounts {
            global.register_account(acc.id, &acc.data_path);
        }

        // 1. Log-only update: 0 sync_tray calls, 1 notify, O(1) Arc sharing across all 5 accounts.
        let log_out = apply_to_fakes(
            &mut global,
            GlobalPollUpdate {
                activity: None,
                prefs: None,
                logs: Some((1, sample_log_entries(500, 1))),
            },
            &mut accounts,
        );
        assert!(log_out.logs_changed);
        assert!(!log_out.activity_changed);
        assert!(!log_out.prefs_changed);
        assert!(!log_out.should_sync_tray);
        assert!(log_out.should_notify);
        for acc in &accounts {
            assert!(Arc::ptr_eq(&acc.logs, &global.logs));
            assert_eq!(acc.log_seq, 1);
        }

        // 2. Activity change: exactly 1 sync_tray dispatch, O(1) Arc sharing across all 5 accounts.
        let act_out = apply_to_fakes(
            &mut global,
            GlobalPollUpdate {
                activity: Some(Snapshot {
                    running: vec![running_task(10, "/acct/2", "deck.pptx")],
                    recent: sample_past_entries(300),
                    waiting: None,
                }),
                prefs: Some(Arc::new(Prefs::default())),
                logs: None,
            },
            &mut accounts,
        );
        assert!(act_out.activity_changed);
        assert!(!act_out.prefs_changed);
        assert!(act_out.should_sync_tray);
        assert!(act_out.should_notify);
        for acc in &accounts {
            assert!(Arc::ptr_eq(&acc.activity, &global.activity));
        }

        // 3. Prefs change: exactly 1 sync_tray dispatch, O(1) Arc sharing across all 5 accounts.
        let next_prefs = Arc::new(Prefs {
            paused: true,
            ..Prefs::default()
        });
        let prefs_out = apply_to_fakes(
            &mut global,
            GlobalPollUpdate {
                activity: None,
                prefs: Some(next_prefs),
                logs: None,
            },
            &mut accounts,
        );
        assert!(prefs_out.prefs_changed);
        assert!(prefs_out.should_sync_tray);
        assert!(prefs_out.should_notify);
        for acc in &accounts {
            assert!(Arc::ptr_eq(&acc.prefs, &global.prefs));
            assert!(acc.prefs.paused);
        }

        // 4. No-op tick: 0 sync_tray, 0 notify, 0 accounts visited.
        let mut visits = 0usize;
        let noop_out = global.apply_poll_update(
            GlobalPollUpdate {
                activity: Some((*global.activity).clone()),
                prefs: Some(Arc::clone(&global.prefs)),
                logs: None,
            },
            0..5,
            |_, _| {
                visits += 1;
            },
        );
        assert!(!noop_out.should_sync_tray);
        assert!(!noop_out.should_notify);
        assert_eq!(visits, 0);
    }

    #[test]
    fn prefs_guard_preserves_optimistic_in_flight_writes_and_converges_when_idle() {
        let mut global = GlobalPollState::<usize>::from_parts(
            Arc::new(Snapshot::default()),
            Arc::new(Vec::new()),
            0,
            Arc::new(Prefs::default()),
        );
        let mut accounts: Vec<FakeAccount> = (0..3)
            .map(|i| FakeAccount::new(i, &format!("/acct/{i}"), Some(true), &global))
            .collect();

        // Account 1 has an optimistic in-flight change (`prefs_in_flight > 0` or `busy`).
        accounts[1].can_accept_polled_prefs = false;
        accounts[1].prefs = Arc::new(Prefs {
            paused: true,
            ..Prefs::default()
        });

        let polled = Arc::new(Prefs {
            paused: false,
            upload_limit_kbps: 512,
            ..Prefs::default()
        });
        let out = apply_to_fakes(
            &mut global,
            GlobalPollUpdate {
                activity: None,
                prefs: Some(Arc::clone(&polled)),
                logs: None,
            },
            &mut accounts,
        );
        assert!(out.prefs_changed);
        assert!(out.should_sync_tray);
        // Idle accounts 0 and 2 adopt the polled prefs; account 1 keeps its optimistic value.
        assert!(Arc::ptr_eq(&accounts[0].prefs, &global.prefs));
        assert!(Arc::ptr_eq(&accounts[2].prefs, &global.prefs));
        assert!(accounts[1].prefs.paused);
        assert_eq!(accounts[1].prefs.upload_limit_kbps, 0);

        // Once account 1 finishes its in-flight save, the next poll tick converges it cleanly.
        accounts[1].can_accept_polled_prefs = true;
        let out2 = apply_to_fakes(
            &mut global,
            GlobalPollUpdate {
                activity: None,
                prefs: Some(polled),
                logs: None,
            },
            &mut accounts,
        );
        assert!(out2.prefs_changed);
        assert!(out2.should_sync_tray);
        assert!(Arc::ptr_eq(&accounts[1].prefs, &global.prefs));
        assert!(!accounts[1].prefs.paused);
        assert_eq!(accounts[1].prefs.upload_limit_kbps, 512);
    }

    #[test]
    fn window_closed_throttling_uses_live_snapshot_and_skips_logs() {
        let closed = poll_schedule_decision(false, 1, 42, 0);
        assert!(closed.poll_activity);
        assert!(!closed.poll_logs);
        assert!(!closed.full_snapshot);

        let open_odd_dirty = poll_schedule_decision(true, 1, 5, 4);
        assert!(!open_odd_dirty.poll_activity);
        assert!(open_odd_dirty.poll_logs);
        assert!(open_odd_dirty.full_snapshot);

        let open_even_clean = poll_schedule_decision(true, 2, 5, 5);
        assert!(open_even_clean.poll_activity);
        assert!(!open_even_clean.poll_logs);
        assert!(open_even_clean.full_snapshot);
    }

    #[test]
    fn multi_account_10s_harness_compares_before_and_after_polling_counts() {
        const ACCOUNT_COUNT: usize = 5;
        const HALF_SECOND_TICKS: u64 = 20; // 10 seconds at 500 ms per tick.

        let base_recent = sample_past_entries(300);
        let mut live_snapshot = Snapshot {
            running: Vec::new(),
            recent: base_recent.clone(),
            waiting: None,
        };
        let mut live_prefs = Arc::new(Prefs::default());
        let mut live_log_seq = 0u64;
        let mut live_logs = Vec::new();

        // --- After (centralized polling in Accounts) ---
        let mut global = GlobalPollState::<usize>::from_parts(
            Arc::new(live_snapshot.clone()),
            Arc::new(Vec::new()),
            0,
            Arc::clone(&live_prefs),
        );
        let mut after_accounts: Vec<FakeAccount> = (0..ACCOUNT_COUNT)
            .map(|i| FakeAccount::new(i, &format!("/acct/{i}"), Some(true), &global))
            .collect();
        for acc in &after_accounts {
            global.register_account(acc.id, &acc.data_path);
        }

        let mut after_snapshot_calls = 0usize;
        let mut after_prefs_calls = 0usize;
        let mut after_logs_calls = 0usize;
        let mut after_sync_tray_calls = 0usize;

        // --- Before (per-account polling baseline) ---
        let mut before_activities: Vec<Snapshot> = vec![live_snapshot.clone(); ACCOUNT_COUNT];
        let mut before_prefs: Vec<Prefs> = vec![(*live_prefs).clone(); ACCOUNT_COUNT];
        let mut before_log_seqs: Vec<u64> = vec![0; ACCOUNT_COUNT];
        let mut before_disk_refreshes: Vec<usize> = vec![0; ACCOUNT_COUNT];

        let mut before_snapshot_calls = 0usize;
        let mut before_prefs_calls = 0usize;
        let mut before_logs_calls = 0usize;
        let mut before_sync_tray_calls = 0usize;

        for tick in 1..=HALF_SECOND_TICKS {
            // Scripted events over the 10-second window:
            // - Odd ticks: log-only updates (500 log entries)
            // - Tick 4 (2.0 s): transfer starts on account 0
            // - Tick 8 (4.0 s): transfer finishes on account 0
            // - Tick 12 (6.0 s): global preference update
            if tick % 2 == 1 {
                live_log_seq += 1;
                live_logs = sample_log_entries(500, live_log_seq);
            }
            if tick == 4 {
                live_snapshot.running = vec![running_task(1, "/acct/0", "quarterly.xlsx")];
            } else if tick == 8 {
                live_snapshot.running.clear();
                live_snapshot.recent.insert(
                    0,
                    Past {
                        time: 1_700_000_999,
                        account: "/acct/0".to_owned(),
                        kind: Kind::Upload,
                        what: "quarterly.xlsx".to_owned(),
                        outcome: Outcome::Done,
                        amount: 4096,
                        reason: String::new(),
                    },
                );
                live_snapshot.recent.truncate(300);
            } else if tick == 12 {
                live_prefs = Arc::new(Prefs {
                    upload_limit_kbps: 1024,
                    ..Prefs::default()
                });
            }

            // Execute AFTER (centralized Accounts poller).
            let decision = poll_schedule_decision(true, tick, live_log_seq, global.log_seq);
            if decision.poll_activity || decision.poll_logs {
                let activity = if decision.poll_activity {
                    after_snapshot_calls += 1;
                    Some(live_snapshot.clone())
                } else {
                    None
                };
                let prefs = if decision.poll_activity {
                    after_prefs_calls += 1;
                    Some(Arc::clone(&live_prefs))
                } else {
                    None
                };
                let logs = if decision.poll_logs {
                    after_logs_calls += 1;
                    Some((live_log_seq, live_logs.clone()))
                } else {
                    None
                };
                let outcome = apply_to_fakes(
                    &mut global,
                    GlobalPollUpdate { activity, prefs, logs },
                    &mut after_accounts,
                );
                if outcome.should_sync_tray {
                    after_sync_tray_calls += 1;
                }
            }

            // Execute BEFORE (A independent per-account pollers + watch_account fanout).
            for idx in 0..ACCOUNT_COUNT {
                let d = poll_schedule_decision(true, tick, live_log_seq, before_log_seqs[idx]);
                if !d.poll_activity && !d.poll_logs {
                    continue;
                }
                let mut changed = false;
                if d.poll_activity {
                    before_snapshot_calls += 1;
                    before_prefs_calls += 1;
                    if crate::state::activity_changed(&live_snapshot, &before_activities[idx]) {
                        let finished = !before_activities[idx].running.is_empty() && live_snapshot.running.is_empty();
                        before_activities[idx] = live_snapshot.clone();
                        if finished {
                            before_disk_refreshes[idx] += 1;
                        }
                        changed = true;
                    }
                    if *live_prefs != before_prefs[idx] {
                        before_prefs[idx] = (*live_prefs).clone();
                        changed = true;
                    }
                }
                if d.poll_logs {
                    before_logs_calls += 1;
                    if live_log_seq != before_log_seqs[idx] {
                        before_log_seqs[idx] = live_log_seq;
                        changed = true;
                    }
                }
                if changed {
                    // Previously each AppState::notify triggered watch_account -> sync_tray.
                    before_sync_tray_calls += 1;
                }
            }
        }

        // 5x reduction in snapshot(), prefs(), and logs() polling calls.
        assert_eq!(after_snapshot_calls, 10);
        assert_eq!(before_snapshot_calls, 50);
        assert_eq!(after_prefs_calls, 10);
        assert_eq!(before_prefs_calls, 50);
        assert_eq!(after_logs_calls, 10);
        assert_eq!(before_logs_calls, 50);

        // Single sync_tray per global activity/prefs change (3 total), 0 on the 10 log-only ticks.
        assert_eq!(after_sync_tray_calls, 3);
        assert_eq!(before_sync_tray_calls, 65);

        // Completing a transfer on account 0 triggers refresh_disk_usage only on account 0.
        let after_disk_refreshes: Vec<usize> = after_accounts.iter().map(|a| a.disk_refreshes).collect();
        assert_eq!(after_disk_refreshes, vec![1, 0, 0, 0, 0]);
        assert_eq!(before_disk_refreshes, vec![1, 1, 1, 1, 1]);

        // O(1) Arc sharing across all 5 accounts (no per-account deep clones of 300 Past / 500 LogEntry).
        assert_eq!(global.activity.recent.len(), 300);
        assert_eq!(global.logs.len(), 500);
        for acc in &after_accounts {
            assert!(Arc::ptr_eq(&acc.activity, &global.activity));
            assert!(Arc::ptr_eq(&acc.logs, &global.logs));
            assert!(Arc::ptr_eq(&acc.prefs, &global.prefs));
        }
    }

    #[test]
    fn regression_app_state_new_does_not_reintroduce_per_account_global_polling() {
        let state_src = include_str!("state/mod.rs");
        let new_start = state_src.find("pub(crate) fn new(").expect("AppState::new must exist");
        let new_end = state_src[new_start..]
            .find("pub fn file_manager(")
            .expect("AppState::file_manager must follow AppState::new");
        let new_body = format!(
            "{}\n{}",
            &state_src[new_start..new_start + new_end],
            include_str!("state/polling.rs")
        );

        assert!(
            !new_body.contains("bd_activity::snapshot("),
            "AppState::new must not poll bd_activity::snapshot() per account"
        );
        assert!(
            !new_body.contains("bd_activity::live_snapshot("),
            "AppState::new must not poll bd_activity::live_snapshot() per account"
        );
        assert!(
            !new_body.contains("bd_activity::logs("),
            "AppState::new must not poll bd_activity::logs() per account"
        );
        assert!(
            !new_body.contains("bd_activity::log_seq("),
            "AppState::new must not poll bd_activity::log_seq() per account"
        );
        assert!(
            !new_body.contains("bd_ffi::prefs::current("),
            "AppState::new must not poll bd_ffi::prefs::current() per account"
        );
        assert!(
            !new_body.contains("finished_transfers"),
            "AppState::new must not run unfiltered finished_transfers checks per account"
        );
    }

    #[test]
    fn try_remove_profile_dir_allows_missing_and_clears_secondary_slot_for_reuse() {
        let root = tempfile::tempdir().unwrap();
        let root_dir = root.path();

        // Missing profile directory is a clean no-op.
        let missing = bd_ffi::profiles::dir_for_number(root_dir, 9);
        assert!(try_remove_profile_dir(&missing).is_ok());

        // Creating and removing a secondary slot allows immediate slot reuse.
        let second = bd_ffi::profiles::add(root_dir).expect("create slot 2");
        assert_eq!(bd_ffi::profiles::number(&second), 2);
        std::fs::write(second.join("state.db"), b"sqlite-placeholder").unwrap();

        try_remove_profile_dir(&second).expect("remove secondary slot");
        assert!(!second.exists());

        let next = bd_ffi::profiles::add(root_dir).expect("reuse slot 2");
        assert_eq!(next, second);
    }
}
