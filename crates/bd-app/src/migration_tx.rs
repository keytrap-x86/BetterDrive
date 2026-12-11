//! Unified transactional migration coordinator for single-drive and multi-drive
//! OneDrive / SharePoint onboarding, reverse-order Phase 4 rollback, best-effort
//! multi-root revert, and crash-safe startup journal recovery.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rust_i18n::t;

use crate::accounts::{should_stop_onedrive, MigrationDriveStage, MigrationOverallPhase, MigrationProgress};
use crate::host::{DetectedDrive, DetectedDriveKind, Host, OneDriveFound, TakeoverSummary};
use crate::state::{drive_matches_account, Account, EngineClient};
use crate::takeover_journal::{self, BatchTransactionState, MultiRootTakeoverJournal};

/// Explicit partial-selection guardrail flags passed from `Accounts::finish_batch_migration`
/// into `AppState::finish_setup` when delegating a single-drive or zero-drive selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SingleDriveGuardrail {
    /// Whether `finish_setup` is permitted to stop the official OneDrive client.
    pub allow_stop_onedrive: bool,
    /// Whether `finish_setup` is permitted to take over a detected OneDrive folder in-place.
    pub allow_in_place_takeover: bool,
    /// The sole selected detected drive, if any.
    pub selected_drive: Option<DetectedDrive>,
}

/// Evaluates whether a migration selection should delegate to `AppState::finish_setup`
/// (single non-SharePoint drive or zero selected drives) and computes the exact
/// partial-selection guardrail flags to enforce.
///
/// Returns `None` when the selection must run through the multi-drive / SharePoint
/// batch pipeline instead.
pub(crate) fn plan_single_drive_delegation(
    selected: &[DetectedDrive],
    all_selected: bool,
    confirm_stop_with_unselected: bool,
) -> Option<SingleDriveGuardrail> {
    let has_sharepoint = selected
        .iter()
        .any(|d| d.kind == Some(DetectedDriveKind::SharePointLibrary));
    if has_sharepoint || selected.len() > 1 {
        return None;
    }
    let allow_stop_onedrive = should_stop_onedrive(all_selected, confirm_stop_with_unselected, true);
    let allow_in_place_takeover = !selected.is_empty() && allow_stop_onedrive;
    Some(SingleDriveGuardrail {
        allow_stop_onedrive,
        allow_in_place_takeover,
        selected_drive: selected.first().cloned(),
    })
}

/// A signed-in non-library BetterDrive account candidate for strict identity matching.
#[derive(Clone)]
pub(crate) struct SignedAccountCandidate<T> {
    pub data_dir: PathBuf,
    pub account: Option<Account>,
    pub payload: T,
}

/// A selected OneDrive root paired with its strictly verified BetterDrive account.
#[derive(Clone)]
pub(crate) struct MatchedTarget<T> {
    pub data_dir: PathBuf,
    pub drive: DetectedDrive,
    pub payload: T,
}

/// Matches every Personal and Business drive against signed-in accounts using strict
/// fail-closed [`drive_matches_account`] verification.
///
/// Rejects before Phase 3 stops OneDrive if any drive matches zero accounts, matches
/// multiple accounts, or collides on `data_dir` with another selected target.
pub(crate) fn match_and_validate_od_targets<T: Clone>(
    od_drives: &[DetectedDrive],
    signed_accounts: &[SignedAccountCandidate<T>],
) -> Result<Vec<MatchedTarget<T>>, String> {
    let mut targets = Vec::with_capacity(od_drives.len());
    let mut used_data_dirs: HashSet<PathBuf> = HashSet::new();

    for drive in od_drives {
        let matches: Vec<&SignedAccountCandidate<T>> = signed_accounts
            .iter()
            .filter(|acc| {
                acc.account
                    .as_ref()
                    .is_some_and(|account| drive_matches_account(drive, account))
            })
            .collect();

        match matches.as_slice() {
            [] => {
                return Err(t!("wizard.batch_identity_unverified", folder = drive.label).into_owned());
            }
            [only] => {
                if !used_data_dirs.insert(only.data_dir.clone()) {
                    return Err(t!("wizard.batch_data_dir_collision", folder = drive.label).into_owned());
                }
                targets.push(MatchedTarget {
                    data_dir: only.data_dir.clone(),
                    drive: drive.clone(),
                    payload: only.payload.clone(),
                });
            }
            _ => {
                return Err(t!("wizard.batch_identity_ambiguous", folder = drive.label).into_owned());
            }
        }
    }

    Ok(targets)
}

/// Validates that no two targets in a batch share the same BetterDrive `data_dir`.
pub(crate) fn validate_unique_data_dirs<'a>(
    targets: impl IntoIterator<Item = (&'a Path, &'a str)>,
) -> Result<(), String> {
    let mut seen: HashSet<&'a Path> = HashSet::new();
    for (dir, label) in targets {
        if !seen.insert(dir) {
            return Err(t!("wizard.batch_data_dir_collision", folder = label).into_owned());
        }
    }
    Ok(())
}

/// One validated target executed by [`execute_batch_phases`].
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone)]
pub(crate) struct BatchTarget {
    pub data_dir: PathBuf,
    pub bridge: Arc<dyn EngineClient>,
    pub host: Arc<dyn Host>,
    pub drive: DetectedDrive,
}

/// Execution parameters for a multi-drive migration transaction.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct BatchExecutionConfig {
    pub root: PathBuf,
    pub primary_host: Arc<dyn Host>,
    pub allow_stop_onedrive: bool,
    pub do_in_place: bool,
    pub enable_folder: bool,
    pub is_secondary: bool,
}

/// Result of a committed multi-drive migration batch.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) struct BatchExecutionOutcome {
    pub onedrive: Option<OneDriveFound>,
    pub onedrive_stopped: bool,
    pub summaries: Vec<TakeoverSummary>,
}

/// Summary of a best-effort multi-root revert operation.
#[derive(Debug, Default)]
pub(crate) struct RevertOutcome {
    pub reverted: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, String)>,
    pub onedrive_restored: bool,
    pub restore_error: Option<String>,
}

impl RevertOutcome {
    pub(crate) fn is_clean(&self) -> bool {
        self.failed.is_empty() && self.restore_error.is_none()
    }
}

/// Formats a user-facing error combining a Phase 4 failure with any rollback errors.
pub(crate) fn format_rollback_error(cause: &str, revert: &RevertOutcome) -> String {
    let mut details = Vec::new();
    for (dir, err) in &revert.failed {
        details.push(format!("{}: {err}", dir.display()));
    }
    if let Some(ref restore_err) = revert.restore_error {
        details.push(format!("failed to restore OneDrive: {restore_err}"));
    }
    if details.is_empty() {
        cause.to_owned()
    } else {
        format!("{cause} (rollback incomplete: {})", details.join("; "))
    }
}

/// Result of running a cancellable multi-drive migration batch with live progress reporting.
#[derive(Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) enum BatchRunResult {
    Committed(Box<BatchExecutionOutcome>),
    Cancelled,
    Err(String),
}

/// Executes Phases 2, 3, and 4 of a validated migration batch transactionally:
/// - Phase 2: Parallel Graph delta `refresh` into SQLite while OneDrive stays untouched.
/// - Phase 3: Stop OneDrive ONCE (after marking the journal `in_progress` for in-place batches).
/// - Phase 4: Take over each eligible root in-place (or mount side-by-side). On any failure
///   on root N, reverts root N and all previously mounted roots in reverse order, restoring
///   OneDrive at most once and ONLY when every root reverted cleanly.
#[cfg(test)]
pub(crate) fn execute_batch_phases(
    config: &BatchExecutionConfig,
    targets: &[BatchTarget],
) -> Result<BatchExecutionOutcome, String> {
    match execute_batch_phases_with_progress(config, targets, None, None) {
        BatchRunResult::Committed(outcome) => Ok(*outcome),
        BatchRunResult::Cancelled => Err("cancelled".to_owned()),
        BatchRunResult::Err(err) => Err(err),
    }
}

/// Same transactional Phase 2–4 execution as [`execute_batch_phases`], with optional live
/// UI progress updates and cooperative Phase 2 cancellation support.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn execute_batch_phases_with_progress(
    config: &BatchExecutionConfig,
    targets: &[BatchTarget],
    progress: Option<&Arc<Mutex<MigrationProgress>>>,
    cancel_flag: Option<&Arc<AtomicBool>>,
) -> BatchRunResult {
    if let Err(err) = validate_unique_data_dirs(targets.iter().map(|t| (t.data_dir.as_path(), t.drive.label.as_str())))
    {
        return BatchRunResult::Err(err);
    }

    // Phase 2: Parallel initial bootstrap across all selected drives while OneDrive stays active.
    // - `skip_perms: true` avoids blocking migration on inline SharePoint REST permission checks.
    // - `lazy` + `preload_dirs` lets huge SharePoint / Business drives bootstrap in seconds
    //   (pre-loading ONLY folder chains containing locally hydrated files for exact takeover
    //   hash matching) while `bd-mount` fills remaining folders in parallel after mount.
    let phase2_results: Vec<Result<(), (String, String)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = targets
            .iter()
            .enumerate()
            .map(|(idx, target)| {
                let bridge = target.bridge.clone();
                let drive = target.drive.clone();
                scope.spawn(move || {
                    if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed)) {
                        return Err(("cancelled".to_owned(), "cancelled".to_owned()));
                    }
                    let prefer_lazy = matches!(
                        drive.kind,
                        Some(
                            crate::host::DetectedDriveKind::SharePointLibrary
                                | crate::host::DetectedDriveKind::Business
                        )
                    );
                    let preload_dirs = if drive.folder.is_dir() {
                        crate::state::collect_hydrated_parent_dirs(&drive.folder)
                    } else {
                        Vec::new()
                    };
                    let res = crate::state::call_detailed(
                        bridge.as_ref(),
                        "refresh",
                        serde_json::json!({
                            "skip_perms": true,
                            "lazy": prefer_lazy,
                            "preload_dirs": preload_dirs,
                            "onedrive_db": drive.onedrive_db,
                            "onedrive_folder": drive.folder,
                            "onedrive_list_id": drive.list_id,
                            "onedrive_web_url": drive.web_url,
                        }),
                    );
                    if let Some(progress) = progress {
                        let mut guard = progress.lock().unwrap_or_else(|p| p.into_inner());
                        if let Some(d) = guard.drives.get_mut(idx) {
                            match &res {
                                Ok(_) => d.stage = MigrationDriveStage::Indexed,
                                Err((code, _)) if code == "cancelled" => {}
                                Err((_, msg)) => d.stage = MigrationDriveStage::Failed(msg.clone()),
                            }
                        }
                    }
                    res.map(|_| ())
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(("internal".to_owned(), "indexing thread panicked".to_owned())))
            })
            .collect()
    });
    if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed))
        || phase2_results
            .iter()
            .any(|r| matches!(r, Err((code, _)) if code == "cancelled"))
    {
        return BatchRunResult::Cancelled;
    }
    for res in phase2_results {
        if let Err((_, msg)) = res {
            return BatchRunResult::Err(msg);
        }
    }

    let any_in_place = config.do_in_place
        && config.allow_stop_onedrive
        && targets
            .iter()
            .any(|t| t.drive.can_take_over_in_place && t.host.supports_in_place_takeover());

    if any_in_place {
        if let Err(err) = takeover_journal::set_batch_state(&config.root, Some(BatchTransactionState::InProgress)) {
            return BatchRunResult::Err(err);
        }
    }

    // Phase 3: Stop OneDrive ONCE if permitted (no longer cancellable once takeover starts).
    if let Some(progress) = progress {
        let mut guard = progress.lock().unwrap_or_else(|p| p.into_inner());
        guard.phase = MigrationOverallPhase::StoppingOneDrive;
        guard.cancellable = false;
    }
    let mut stopped_onedrive = false;
    if config.allow_stop_onedrive {
        if config.do_in_place {
            if let Err(err) = config.primary_host.stop_onedrive() {
                if !takeover_journal::has_active_takeover(&config.root) {
                    takeover_journal::clear_journal(&config.root);
                }
                return BatchRunResult::Err(err);
            }
            stopped_onedrive = true;
        } else if config.primary_host.stop_onedrive().is_ok() {
            stopped_onedrive = true;
        }
    }

    // Phase 4: Take over every eligible selected root in-place, or mount side-by-side / macOS parallel.
    if let Some(progress) = progress {
        let mut guard = progress.lock().unwrap_or_else(|p| p.into_inner());
        guard.phase = MigrationOverallPhase::TakingOver;
    }
    let mut summaries: Vec<TakeoverSummary> = Vec::new();
    let mut mounted_in_place: Vec<(PathBuf, Arc<dyn Host>)> = Vec::new();

    for (idx, target) in targets.iter().enumerate() {
        if let Some(progress) = progress {
            let mut guard = progress.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(d) = guard.drives.get_mut(idx) {
                d.stage = MigrationDriveStage::TakingOver { progress: None };
            }
        }
        if config.do_in_place
            && stopped_onedrive
            && target.drive.can_take_over_in_place
            && target.host.supports_in_place_takeover()
        {
            match target
                .host
                .take_over_onedrive_folder_with_progress(&target.drive.folder, &target.data_dir, &|p| {
                    if let Some(progress) = progress {
                        let mut guard = progress.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(d) = guard.drives.get_mut(idx) {
                            d.stage = MigrationDriveStage::TakingOver { progress: Some(p) };
                        }
                    }
                }) {
                Ok(summary) => {
                    mounted_in_place.push((target.data_dir.clone(), target.host.clone()));
                    summaries.push(summary);
                }
                Err(err) => {
                    if let Some(progress) = progress {
                        let mut guard = progress.lock().unwrap_or_else(|p| p.into_inner());
                        if let Some(d) = guard.drives.get_mut(idx) {
                            d.stage = MigrationDriveStage::Failed(err.clone());
                        }
                    }
                    // Revert the failing root first, then all previously mounted roots in reverse order.
                    let mut rollback_order: Vec<(PathBuf, Arc<dyn Host>)> =
                        Vec::with_capacity(mounted_in_place.len() + 1);
                    rollback_order.push((target.data_dir.clone(), target.host.clone()));
                    rollback_order.extend(mounted_in_place.into_iter().rev());
                    let revert = revert_roots_best_effort(
                        &config.root,
                        &rollback_order,
                        config.primary_host.as_ref(),
                        stopped_onedrive,
                    );
                    return BatchRunResult::Err(format_rollback_error(&err, &revert));
                }
            }
        } else if config.enable_folder {
            if let Err(err) = target.host.set_folder(true) {
                if let Some(progress) = progress {
                    let mut guard = progress.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(d) = guard.drives.get_mut(idx) {
                        d.stage = MigrationDriveStage::Failed(err.clone());
                    }
                }
                if !mounted_in_place.is_empty() || (stopped_onedrive && any_in_place) {
                    let rollback_order: Vec<(PathBuf, Arc<dyn Host>)> = mounted_in_place.into_iter().rev().collect();
                    let revert = revert_roots_best_effort(
                        &config.root,
                        &rollback_order,
                        config.primary_host.as_ref(),
                        stopped_onedrive,
                    );
                    return BatchRunResult::Err(format_rollback_error(&err, &revert));
                }
                return BatchRunResult::Err(err);
            }
        }
        if let Some(progress) = progress {
            let mut guard = progress.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(d) = guard.drives.get_mut(idx) {
                d.stage = MigrationDriveStage::Done;
            }
        }
    }

    if !config.is_secondary {
        config.primary_host.take_sync_links();
    }

    // If Windows COM-activated OneDrive during Phase 4 while unregistering sync
    // roots or refreshing Explorer, sweep it once now that all OneDrive sync roots
    // and SyncEngines keys have been detached.
    if stopped_onedrive
        && config
            .primary_host
            .find_onedrive_status()
            .is_some_and(|f| f.running || f.autostart)
    {
        let _ = config.primary_host.stop_onedrive();
    }

    if any_in_place {
        if takeover_journal::has_active_takeover(&config.root) {
            let _ = takeover_journal::set_batch_state(&config.root, Some(BatchTransactionState::Committed));
        } else {
            takeover_journal::clear_journal(&config.root);
        }
    }

    // Use lightweight status probe (never re-walk the whole disk after takeover).
    let onedrive = config.primary_host.find_onedrive_status();
    let onedrive_stopped = config.primary_host.onedrive_stopped();
    BatchRunResult::Committed(Box::new(BatchExecutionOutcome {
        onedrive,
        onedrive_stopped,
        summaries,
    }))
}

/// Attempts `revert_takeover_root_only()` on every target in `targets` without stopping on
/// the first error. Removes each successfully reverted root from `takeover-journal.json`,
/// preserves any failed root in the journal under `rolling_back`, and calls
/// `primary_host.restore_onedrive()` at most once and ONLY when zero roots remain.
pub(crate) fn revert_roots_best_effort(
    root: &Path,
    targets: &[(PathBuf, Arc<dyn Host>)],
    primary_host: &dyn Host,
    should_restore_onedrive: bool,
) -> RevertOutcome {
    if takeover_journal::has_active_takeover(root) {
        let _ = takeover_journal::set_batch_state(root, Some(BatchTransactionState::RollingBack));
    }

    let mut outcome = RevertOutcome::default();
    for (account_data_dir, host) in targets {
        match host.revert_takeover_root_only() {
            Ok(()) => {
                let _ = takeover_journal::remove_root(root, account_data_dir);
                outcome.reverted.push(account_data_dir.clone());
            }
            Err(err) => {
                outcome.failed.push((account_data_dir.clone(), err));
            }
        }
    }

    let remaining = takeover_journal::load_journal(root).roots;
    if outcome.failed.is_empty() && remaining.is_empty() {
        takeover_journal::clear_journal(root);
        if should_restore_onedrive && primary_host.onedrive_stopped() {
            match primary_host.restore_onedrive() {
                Ok(()) => outcome.onedrive_restored = true,
                Err(err) => outcome.restore_error = Some(err),
            }
        }
    } else if !remaining.is_empty() {
        let _ = takeover_journal::set_batch_state(root, Some(BatchTransactionState::RollingBack));
    }

    outcome
}

/// Result of inspecting `takeover-journal.json` at application startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StartupJournalStatus {
    Clean,
    Interrupted(MultiRootTakeoverJournal),
}

/// Inspects `takeover-journal.json` for interrupted `in_progress` / `rolling_back` batches
/// or roots stuck in `preparing` / `adopted` phases.
pub(crate) fn inspect_startup_journal(root: &Path) -> StartupJournalStatus {
    let journal = takeover_journal::load_journal(root);
    if takeover_journal::has_interrupted_takeover(&journal) {
        StartupJournalStatus::Interrupted(journal)
    } else {
        StartupJournalStatus::Clean
    }
}

/// Result of reconciling an interrupted takeover journal during startup.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StartupRecoveryOutcome {
    Clean,
    Recovered {
        reverted_count: usize,
        restored_onedrive: bool,
        notice: String,
    },
    NeedsManualRecovery {
        failed: Vec<(PathBuf, String)>,
        notice: String,
    },
}

/// Reconciles an interrupted takeover journal found at startup by reverting recorded roots
/// in reverse order and restoring OneDrive only when zero roots remain.
pub(crate) fn reconcile_startup_journal(root: &Path, primary_host: &Arc<dyn Host>) -> StartupRecoveryOutcome {
    let StartupJournalStatus::Interrupted(journal) = inspect_startup_journal(root) else {
        return StartupRecoveryOutcome::Clean;
    };

    let mut targets: Vec<(PathBuf, Arc<dyn Host>)> = Vec::with_capacity(journal.roots.len());
    let mut unresolvable: Vec<(PathBuf, String)> = Vec::new();

    for entry in journal.roots.iter().rev() {
        if entry.account_data_dir == root {
            targets.push((entry.account_data_dir.clone(), Arc::clone(primary_host)));
        } else if let Some(host) = primary_host.for_account(&entry.account_data_dir) {
            targets.push((entry.account_data_dir.clone(), host));
        } else {
            unresolvable.push((entry.folder.clone(), t!("error.not_on_this_system").into_owned()));
        }
    }

    let revert = revert_roots_best_effort(root, &targets, primary_host.as_ref(), unresolvable.is_empty());

    let mut all_failed = revert.failed;
    all_failed.extend(unresolvable);
    if let Some(restore_err) = revert.restore_error {
        all_failed.push((root.to_path_buf(), restore_err));
    }

    if all_failed.is_empty() && !takeover_journal::has_active_takeover(root) {
        StartupRecoveryOutcome::Recovered {
            reverted_count: revert.reverted.len(),
            restored_onedrive: revert.onedrive_restored,
            notice: t!("wizard.startup_recovery_done", count = revert.reverted.len()).into_owned(),
        }
    } else {
        let folders = all_failed
            .iter()
            .map(|(p, e)| format!("{}: {e}", p.display()))
            .collect::<Vec<_>>()
            .join("; ");
        StartupRecoveryOutcome::NeedsManualRecovery {
            failed: all_failed,
            notice: t!("wizard.startup_recovery_manual", folders = folders).into_owned(),
        }
    }
}

/// Formats a user-facing error for a partial `revert_all_takeovers` failure.
pub(crate) fn format_partial_revert_error(revert: &RevertOutcome) -> String {
    let mut parts: Vec<String> = revert
        .failed
        .iter()
        .map(|(dir, err)| format!("{}: {err}", dir.display()))
        .collect();
    if let Some(ref restore_err) = revert.restore_error {
        parts.push(restore_err.clone());
    }
    t!("wizard.batch_revert_partial", folders = parts.join("; ")).into_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::takeover_journal::{load_journal, upsert_root, TakenOverRoot};

    fn unique_temp_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("bd-migration-tx-{label}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct OkRefreshBridge;

    impl EngineClient for OkRefreshBridge {
        fn call_raw(&self, request: &str) -> String {
            if request.contains("\"refresh\"") {
                r#"{"ok":true,"data":{"upserted":5}}"#.to_owned()
            } else {
                r#"{"ok":true,"data":{}}"#.to_owned()
            }
        }
    }

    #[derive(Default)]
    struct MockBatchLog {
        events: Mutex<Vec<String>>,
        stop_calls: AtomicUsize,
        restore_calls: AtomicUsize,
        onedrive_stopped: AtomicBool,
        fail_takeover_for: Mutex<HashMap<PathBuf, String>>,
        fail_revert_for: Mutex<HashMap<PathBuf, String>>,
    }

    impl MockBatchLog {
        fn push(&self, event: impl Into<String>) {
            self.events.lock().unwrap().push(event.into());
        }

        fn events(&self) -> Vec<String> {
            self.events.lock().unwrap().clone()
        }
    }

    struct MockTxHost {
        root_dir: PathBuf,
        data_dir: PathBuf,
        name: String,
        primary: bool,
        log: Arc<MockBatchLog>,
        children: Mutex<HashMap<PathBuf, Arc<dyn Host>>>,
    }

    impl MockTxHost {
        fn new(root_dir: PathBuf, data_dir: PathBuf, name: &str, primary: bool, log: Arc<MockBatchLog>) -> Arc<Self> {
            Arc::new(Self {
                root_dir,
                data_dir,
                name: name.to_owned(),
                primary,
                log,
                children: Mutex::new(HashMap::new()),
            })
        }

        fn register_child(&self, dir: PathBuf, child: Arc<dyn Host>) {
            self.children.lock().unwrap().insert(dir, child);
        }
    }

    impl Host for MockTxHost {
        fn data_dir(&self) -> Result<PathBuf, String> {
            Ok(self.data_dir.clone())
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
        fn supports_multiple_accounts(&self) -> bool {
            true
        }
        fn for_account(&self, data_dir: &Path) -> Option<Arc<dyn Host>> {
            self.children.lock().unwrap().get(data_dir).cloned()
        }
        fn is_primary(&self) -> bool {
            self.primary
        }
        fn folder_enabled(&self) -> Option<bool> {
            Some(true)
        }
        fn set_folder(&self, enabled: bool) -> Result<(), String> {
            self.log.push(format!("set_folder:{}:{enabled}", self.name));
            Ok(())
        }
        fn signal(&self) {}
        fn stop_onedrive(&self) -> Result<(), String> {
            self.log.stop_calls.fetch_add(1, Ordering::SeqCst);
            self.log.onedrive_stopped.store(true, Ordering::SeqCst);
            self.log.push("stop_onedrive");
            Ok(())
        }
        fn restore_onedrive(&self) -> Result<(), String> {
            self.log.restore_calls.fetch_add(1, Ordering::SeqCst);
            self.log.onedrive_stopped.store(false, Ordering::SeqCst);
            self.log.push("restore_onedrive");
            Ok(())
        }
        fn onedrive_stopped(&self) -> bool {
            self.log.onedrive_stopped.load(Ordering::SeqCst)
        }
        fn supports_in_place_takeover(&self) -> bool {
            true
        }
        fn takeover_active(&self) -> bool {
            load_journal(&self.root_dir)
                .roots
                .iter()
                .any(|r| r.account_data_dir == self.data_dir)
        }
        fn take_over_onedrive_folder_without_stopping(
            &self,
            onedrive_folder: &Path,
            _account_data_dir: &Path,
        ) -> Result<TakeoverSummary, String> {
            self.log.push(format!("takeover:{}", self.name));
            let _ = upsert_root(
                &self.root_dir,
                TakenOverRoot {
                    account_data_dir: self.data_dir.clone(),
                    folder: onedrive_folder.to_path_buf(),
                    backup: None,
                    kind: None,
                    phase: "preparing".into(),
                },
            );
            if let Some(err) = self.log.fail_takeover_for.lock().unwrap().get(&self.data_dir).cloned() {
                return Err(err);
            }
            let _ = upsert_root(
                &self.root_dir,
                TakenOverRoot {
                    account_data_dir: self.data_dir.clone(),
                    folder: onedrive_folder.to_path_buf(),
                    backup: None,
                    kind: None,
                    phase: "mounted".into(),
                },
            );
            Ok(TakeoverSummary {
                folder: onedrive_folder.to_path_buf(),
                ..TakeoverSummary::default()
            })
        }
        fn revert_takeover_root_only(&self) -> Result<(), String> {
            self.log.push(format!("revert:{}", self.name));
            if let Some(err) = self.log.fail_revert_for.lock().unwrap().get(&self.data_dir).cloned() {
                return Err(err);
            }
            let _ = takeover_journal::remove_root(&self.root_dir, &self.data_dir);
            Ok(())
        }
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
        fn set_menu(&self, _summary: &str, _alert: bool, _paused: bool) {}
    }

    fn personal_account(email: &str, drive_id: &str) -> Account {
        Account {
            email: email.into(),
            personal: true,
            drive_id: Some(drive_id.into()),
            web_url: Some(format!("https://d.docs.live.net/{drive_id}")),
            ..Account::default()
        }
    }

    fn business_account(email: &str, drive_id: &str, tenant_id: &str, web_url: &str) -> Account {
        Account {
            email: email.into(),
            personal: false,
            drive_id: Some(drive_id.into()),
            tenant_id: Some(tenant_id.into()),
            web_url: Some(web_url.into()),
            ..Account::default()
        }
    }

    #[test]
    fn batch_identity_matching_rejects_absent_or_conflicting_metadata_and_collisions() {
        let p_acc = SignedAccountCandidate {
            data_dir: PathBuf::from("/data/personal"),
            account: Some(personal_account("alice@outlook.com", "0123456789abcdef")),
            payload: "personal",
        };
        let b_acc = SignedAccountCandidate {
            data_dir: PathBuf::from("/data/business"),
            account: Some(business_account(
                "alice@contoso.com",
                "b!drive-1",
                "11111111-1111-1111-1111-111111111111",
                "https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents",
            )),
            payload: "business",
        };
        let accounts = vec![p_acc.clone(), b_acc.clone()];

        // 1. Personal drive with absent metadata fails closed.
        let absent_personal = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive - Personal".into(),
            folder: PathBuf::from("/home/alice/OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(match_and_validate_od_targets(&[absent_personal], &accounts).is_err());

        // 2. Personal drive with conflicting CID even when email matches is rejected.
        let bad_cid = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive - Personal".into(),
            email: Some("alice@outlook.com".into()),
            cid: Some("fedcba9876543210".into()),
            folder: PathBuf::from("/home/alice/OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(match_and_validate_od_targets(&[bad_cid], &accounts).is_err());

        // 3. Personal drive with conflicting drive_id is rejected.
        let bad_drive_id = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive - Personal".into(),
            email: Some("alice@outlook.com".into()),
            drive_id: Some("9999999999999999".into()),
            folder: PathBuf::from("/home/alice/OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(match_and_validate_od_targets(&[bad_drive_id], &accounts).is_err());

        // 4. Business drive with conflicting tenant_id is rejected.
        let bad_tenant = DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive - Contoso".into(),
            email: Some("alice@contoso.com".into()),
            tenant_id: Some("22222222-2222-2222-2222-222222222222".into()),
            web_url: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents".into()),
            folder: PathBuf::from("/home/alice/OneDrive - Contoso"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(match_and_validate_od_targets(&[bad_tenant], &accounts).is_err());

        // 5. Business drive with conflicting web_url is rejected.
        let bad_web_url = DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive - Contoso".into(),
            email: Some("alice@contoso.com".into()),
            tenant_id: Some("11111111-1111-1111-1111-111111111111".into()),
            web_url: Some("https://contoso-my.sharepoint.com/personal/bob_contoso_com/Documents".into()),
            folder: PathBuf::from("/home/alice/OneDrive - Contoso"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(match_and_validate_od_targets(&[bad_web_url], &accounts).is_err());

        // 6. Business drive with conflicting email and no web_url is rejected.
        let bad_email = DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive - Contoso".into(),
            email: Some("bob@contoso.com".into()),
            tenant_id: Some("11111111-1111-1111-1111-111111111111".into()),
            folder: PathBuf::from("/home/alice/OneDrive - Contoso"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(match_and_validate_od_targets(&[bad_email], &accounts).is_err());

        // 7. Ambiguous match (two signed-in accounts matching the same drive) is rejected.
        let dup_personal = SignedAccountCandidate {
            data_dir: PathBuf::from("/data/personal-dup"),
            account: Some(personal_account("alice@outlook.com", "0123456789abcdef")),
            payload: "personal-dup",
        };
        let valid_personal = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive - Personal".into(),
            email: Some("alice@outlook.com".into()),
            cid: Some("0123456789abcdef".into()),
            folder: PathBuf::from("/home/alice/OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        assert!(
            match_and_validate_od_targets(std::slice::from_ref(&valid_personal), &[p_acc.clone(), dup_personal])
                .is_err()
        );

        // 8. Data-dir collision (two selected drives matching the same account) is rejected.
        let valid_personal_second = DetectedDrive {
            folder: PathBuf::from("/home/alice/OneDrive-Copy"),
            ..valid_personal.clone()
        };
        assert!(match_and_validate_od_targets(&[valid_personal.clone(), valid_personal_second], &accounts).is_err());

        // 9. Distinct valid Personal + Business drives pass and bind to their exact accounts.
        let valid_business = DetectedDrive {
            kind: Some(DetectedDriveKind::Business),
            label: "OneDrive - Contoso".into(),
            email: Some("alice@contoso.com".into()),
            drive_id: Some("b!drive-1".into()),
            tenant_id: Some("11111111-1111-1111-1111-111111111111".into()),
            web_url: Some("https://contoso-my.sharepoint.com/personal/alice_contoso_com/Documents".into()),
            folder: PathBuf::from("/home/alice/OneDrive - Contoso"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };
        let matched = match_and_validate_od_targets(&[valid_personal, valid_business], &accounts).unwrap();
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].data_dir, PathBuf::from("/data/personal"));
        assert_eq!(matched[1].data_dir, PathBuf::from("/data/business"));
    }

    #[test]
    fn single_drive_delegation_enforces_partial_selection_guardrail() {
        let d1 = DetectedDrive {
            kind: Some(DetectedDriveKind::Personal),
            label: "OneDrive".into(),
            folder: PathBuf::from("/tmp/OneDrive"),
            can_take_over_in_place: true,
            ..DetectedDrive::default()
        };

        // 0 of N selected without confirm_stop_with_unselected -> never stop or take over.
        let zero_partial = plan_single_drive_delegation(&[], false, false).unwrap();
        assert!(!zero_partial.allow_stop_onedrive);
        assert!(!zero_partial.allow_in_place_takeover);
        assert!(zero_partial.selected_drive.is_none());

        // 1 of N selected without confirm_stop_with_unselected -> never stop or take over.
        let one_partial = plan_single_drive_delegation(std::slice::from_ref(&d1), false, false).unwrap();
        assert!(!one_partial.allow_stop_onedrive);
        assert!(!one_partial.allow_in_place_takeover);
        assert_eq!(one_partial.selected_drive.as_ref(), Some(&d1));

        // 1 of N selected WITH confirm_stop_with_unselected -> permitted.
        let one_confirmed = plan_single_drive_delegation(std::slice::from_ref(&d1), false, true).unwrap();
        assert!(one_confirmed.allow_stop_onedrive);
        assert!(one_confirmed.allow_in_place_takeover);

        // 1 of 1 (all selected) -> permitted.
        let all_one = plan_single_drive_delegation(&[d1], true, false).unwrap();
        assert!(all_one.allow_stop_onedrive);
        assert!(all_one.allow_in_place_takeover);
    }

    #[test]
    fn phase4_failure_on_root2_reverts_in_reverse_order_and_restores_onedrive_once() {
        let root = unique_temp_dir("phase4-rollback");
        let acc2 = root.join("accounts/2");
        std::fs::create_dir_all(&acc2).unwrap();

        let log = Arc::new(MockBatchLog::default());
        log.fail_takeover_for
            .lock()
            .unwrap()
            .insert(acc2.clone(), "locked file on root 2".into());

        let host1 = MockTxHost::new(root.clone(), root.clone(), "root1", true, log.clone());
        let host2 = MockTxHost::new(root.clone(), acc2.clone(), "root2", false, log.clone());
        let bridge: Arc<dyn EngineClient> = Arc::new(OkRefreshBridge);

        let targets = vec![
            BatchTarget {
                data_dir: root.clone(),
                bridge: bridge.clone(),
                host: host1.clone(),
                drive: DetectedDrive {
                    label: "OneDrive - Personal".into(),
                    folder: PathBuf::from("/tmp/OneDrive-Personal"),
                    can_take_over_in_place: true,
                    ..DetectedDrive::default()
                },
            },
            BatchTarget {
                data_dir: acc2.clone(),
                bridge,
                host: host2.clone(),
                drive: DetectedDrive {
                    label: "OneDrive - Contoso".into(),
                    folder: PathBuf::from("/tmp/OneDrive-Contoso"),
                    can_take_over_in_place: true,
                    ..DetectedDrive::default()
                },
            },
        ];

        let cfg = BatchExecutionConfig {
            root: root.clone(),
            primary_host: host1.clone(),
            allow_stop_onedrive: true,
            do_in_place: true,
            enable_folder: true,
            is_secondary: false,
        };

        let err = execute_batch_phases(&cfg, &targets).unwrap_err();
        assert!(err.contains("locked file on root 2"));
        assert_eq!(log.stop_calls.load(Ordering::SeqCst), 1);
        assert_eq!(log.restore_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            log.events(),
            vec![
                "stop_onedrive",
                "takeover:root1",
                "takeover:root2",
                "revert:root2",
                "revert:root1",
                "restore_onedrive",
            ]
        );
        assert!(!takeover_journal::has_active_takeover(&root));
        assert!(!host1.onedrive_stopped());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn revert_all_continues_past_busy_root1_retains_it_and_skips_restore_until_retry() {
        let root = unique_temp_dir("revert-busy");
        let acc2 = root.join("accounts/2");
        std::fs::create_dir_all(&acc2).unwrap();

        let log = Arc::new(MockBatchLog::default());
        log.onedrive_stopped.store(true, Ordering::SeqCst);
        log.fail_revert_for
            .lock()
            .unwrap()
            .insert(root.clone(), "mountpoint busy".into());

        let host1 = MockTxHost::new(root.clone(), root.clone(), "root1", true, log.clone());
        let host2 = MockTxHost::new(root.clone(), acc2.clone(), "root2", false, log.clone());

        upsert_root(
            &root,
            TakenOverRoot {
                account_data_dir: root.clone(),
                folder: PathBuf::from("/tmp/OneDrive-Personal"),
                backup: Some(PathBuf::from("/tmp/OneDrive-Personal.onedrive-backup")),
                kind: Some("personal".into()),
                phase: "mounted".into(),
            },
        )
        .unwrap();
        upsert_root(
            &root,
            TakenOverRoot {
                account_data_dir: acc2.clone(),
                folder: PathBuf::from("/tmp/OneDrive-Contoso"),
                backup: Some(PathBuf::from("/tmp/OneDrive-Contoso.onedrive-backup")),
                kind: Some("business".into()),
                phase: "mounted".into(),
            },
        )
        .unwrap();

        let targets: Vec<(PathBuf, Arc<dyn Host>)> = vec![(root.clone(), host1.clone()), (acc2.clone(), host2.clone())];
        let first = revert_roots_best_effort(&root, &targets, host1.as_ref(), true);

        // Root 1 failed (busy), but root 2 still reverted cleanly and was removed from the journal.
        assert_eq!(first.reverted, vec![acc2.clone()]);
        assert_eq!(first.failed.len(), 1);
        assert_eq!(first.failed[0].0, root);
        assert!(!first.onedrive_restored);
        assert_eq!(log.restore_calls.load(Ordering::SeqCst), 0);

        let j = load_journal(&root);
        assert_eq!(j.state, Some(BatchTransactionState::RollingBack));
        assert_eq!(j.roots.len(), 1);
        assert_eq!(j.roots[0].account_data_dir, root);

        // Once root 1 is no longer busy, retrying reverts root 1, clears the journal, and restores OneDrive once.
        log.fail_revert_for.lock().unwrap().remove(&root);
        let retry_targets: Vec<(PathBuf, Arc<dyn Host>)> = vec![(root.clone(), host1.clone())];
        let second = revert_roots_best_effort(&root, &retry_targets, host1.as_ref(), true);
        assert!(second.is_clean());
        assert_eq!(second.reverted, vec![root.clone()]);
        assert!(second.onedrive_restored);
        assert_eq!(log.restore_calls.load(Ordering::SeqCst), 1);
        assert!(!takeover_journal::has_active_takeover(&root));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn startup_recovery_detects_preparing_and_adopted_entries_and_reconciles_cleanly() {
        let root = unique_temp_dir("startup-recovery");
        let acc2 = root.join("accounts/2");
        std::fs::create_dir_all(&acc2).unwrap();

        let log = Arc::new(MockBatchLog::default());
        log.onedrive_stopped.store(true, Ordering::SeqCst);

        let primary_impl = MockTxHost::new(root.clone(), root.clone(), "root1", true, log.clone());
        let host2 = MockTxHost::new(root.clone(), acc2.clone(), "root2", false, log.clone());
        primary_impl.register_child(acc2.clone(), host2.clone());
        let primary_host: Arc<dyn Host> = primary_impl.clone();

        upsert_root(
            &root,
            TakenOverRoot {
                account_data_dir: root.clone(),
                folder: PathBuf::from("/tmp/OneDrive-Personal"),
                backup: None,
                kind: Some("personal".into()),
                phase: "adopted".into(),
            },
        )
        .unwrap();
        upsert_root(
            &root,
            TakenOverRoot {
                account_data_dir: acc2.clone(),
                folder: PathBuf::from("/tmp/OneDrive-Contoso"),
                backup: None,
                kind: Some("business".into()),
                phase: "preparing".into(),
            },
        )
        .unwrap();

        assert!(matches!(
            inspect_startup_journal(&root),
            StartupJournalStatus::Interrupted(_)
        ));

        let outcome = reconcile_startup_journal(&root, &primary_host);
        match outcome {
            StartupRecoveryOutcome::Recovered {
                reverted_count,
                restored_onedrive,
                notice,
            } => {
                assert_eq!(reverted_count, 2);
                assert!(restored_onedrive);
                assert!(!notice.is_empty());
            }
            other => panic!("expected Recovered, got {other:?}"),
        }
        assert_eq!(log.events(), vec!["revert:root2", "revert:root1", "restore_onedrive"]);
        assert!(!takeover_journal::has_active_takeover(&root));
        assert!(matches!(inspect_startup_journal(&root), StartupJournalStatus::Clean));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn startup_recovery_surfaces_manual_recovery_when_root_remains_busy() {
        let root = unique_temp_dir("startup-manual");
        let log = Arc::new(MockBatchLog::default());
        log.onedrive_stopped.store(true, Ordering::SeqCst);
        log.fail_revert_for
            .lock()
            .unwrap()
            .insert(root.clone(), "mountpoint still busy".into());

        let primary_host: Arc<dyn Host> = MockTxHost::new(root.clone(), root.clone(), "root1", true, log.clone());
        upsert_root(
            &root,
            TakenOverRoot {
                account_data_dir: root.clone(),
                folder: PathBuf::from("/tmp/OneDrive-Personal"),
                backup: None,
                kind: Some("personal".into()),
                phase: "preparing".into(),
            },
        )
        .unwrap();

        let outcome = reconcile_startup_journal(&root, &primary_host);
        match outcome {
            StartupRecoveryOutcome::NeedsManualRecovery { failed, notice } => {
                assert_eq!(failed.len(), 1);
                assert!(notice.contains("mountpoint still busy"));
            }
            other => panic!("expected NeedsManualRecovery, got {other:?}"),
        }
        assert_eq!(log.restore_calls.load(Ordering::SeqCst), 0);
        assert!(takeover_journal::has_active_takeover(&root));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn accounts_new_wires_startup_journal_check() {
        let accounts_src = include_str!("accounts.rs");
        let new_start = accounts_src.find("pub fn new(").expect("Accounts::new must exist");
        let new_end = accounts_src[new_start..]
            .find("fn check_startup_takeover_journal(")
            .expect("check_startup_takeover_journal must follow Accounts::new");
        let new_body = &accounts_src[new_start..new_start + new_end];
        assert!(
            new_body.contains("accounts.check_startup_takeover_journal(cx)"),
            "Accounts::new must invoke check_startup_takeover_journal"
        );
    }
}
