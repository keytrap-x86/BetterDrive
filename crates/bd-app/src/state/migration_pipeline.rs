//! Shared per-target migration pipeline invoked by both single-drive
//! (`AppState::finish_setup`) and multi-drive/SharePoint (`Accounts::finish_batch_migration`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use bd_ffi::prefs::Prefs;
use rust_i18n::t;
use serde_json::json;

use crate::accounts::{MigrationDriveStage, MigrationOverallPhase, MigrationProgress};
use crate::host::{
    DetectedDrive, DetectedDriveKind, Host, MigrationReport, OneDriveFound, ProfileFolder, TakeoverSummary,
};
use crate::takeover_journal::{self, BatchTransactionState};

use super::engine::{call, call_detailed, EngineClient};
use super::migration::{collect_hydrated_parent_dirs, run_unsynced_migration, should_stop_onedrive};
use super::migration_match::{
    apply_selective_sync_exclusions, apply_setup_folder, match_takeover_drive, HostTakeoverSnapshot,
    UnsyncedMigrationResult,
};
use super::Account;

/// Per-target inputs for a single-drive or batch migration run.
pub(crate) struct MigrationTargetSpec {
    pub bridge: Arc<dyn EngineClient>,
    pub host: Arc<dyn Host>,
    pub initial_prefs: Prefs,
    pub selected_drive: Option<DetectedDrive>,
    pub takeover_drive: Option<DetectedDrive>,
    pub is_library: bool,
    pub account_email: Option<String>,
    pub account_personal: Option<bool>,
    pub import_settings: bool,
    pub enable_folder: bool,
    pub audit_unsynced: bool,
    pub copy_unsynced_files: bool,
}

/// Run-level configuration shared across all targets in a migration run.
pub(crate) struct MigrationRunConfig {
    /// Root BetterDrive data directory for transactional batch takeover journaling (`None` in single-drive/tests).
    pub root: Option<PathBuf>,
    pub primary_host: Arc<dyn Host>,
    pub found: Option<OneDriveFound>,
    pub set_launch_at_login: bool,
    pub do_in_place: bool,
    /// Whether stopping OneDrive is permitted by user choice and the partial-selection guardrail.
    pub allow_stop_onedrive: bool,
    /// Whether Windows Known Folder Move was requested and is eligible for this run.
    pub migrate_folders: bool,
    /// When true (multi-drive / SharePoint batch), Phase 3 stops OneDrive once before Phase 4
    /// calls `take_over_onedrive_folder_without_stopping` on each eligible target.
    /// When false (single-drive `finish_setup`), `apply_setup_folder` runs `take_over_onedrive_folder`
    /// with strict Graph identity verification and surfaces `TakeoverFailed` on verified failure.
    pub coordinated_batch_takeover: bool,
    /// Whether to claim `odopen://` sync links on `primary_host` at the end of the run.
    pub take_sync_links: bool,
    /// Whether to pass `skip_perms: true` to `refresh` during Phase 2 indexing
    /// (avoids blocking batch migration on inline SharePoint REST permission checks).
    pub skip_perms_on_refresh: bool,
    /// Whether to run Phase 2 indexing in parallel across targets using `std::thread::scope`.
    pub parallel_phase2: bool,
    /// Optional shared live progress snapshot updated as each phase and drive advances.
    pub progress: Option<Arc<Mutex<MigrationProgress>>>,
    /// Optional cooperative cancel signal checked during Phases 1 & 2 (before OneDrive stops).
    pub cancel_flag: Option<Arc<AtomicBool>>,
}

/// Per-target results captured after migration finishes so each `AppState` matches disk state.
pub(crate) struct TargetMigrationOutcome {
    pub loaded_account: Option<Account>,
    pub prefs: Prefs,
    pub host_state: HostTakeoverSnapshot,
    pub migrated_folders: Vec<String>,
    pub takeover_summary: Option<TakeoverSummary>,
    pub takeover_notice: Option<String>,
    pub synced_items: u64,
}

/// Combined result of executing [`run_migration_pipeline`].
#[allow(clippy::large_enum_variant)]
pub(crate) enum MigrationRunOutcome {
    Completed {
        launch: bool,
        targets: Vec<TargetMigrationOutcome>,
        primary_host_state: HostTakeoverSnapshot,
        primary_migrated_folders: Vec<String>,
        migrate_result: Option<Result<MigrationReport, String>>,
        unsynced_result: Option<UnsyncedMigrationResult>,
        onedrive_err: Option<String>,
        onedrive_kept_running: bool,
        total_unsynced_copied: u64,
    },
    TakeoverFailed {
        error: String,
        host_state: HostTakeoverSnapshot,
    },
    Cancelled,
}

/// Applies imported OneDrive settings to `prefs` for a single target.
///
/// Reads Linux per-profile settings (`confdir`, `rate_limit`, `skip_file`, `skip_dir`)
/// from `selected_drive` when present, falling back to top-level `OneDriveFound` settings.
pub(crate) fn apply_imported_settings_to_prefs(
    prefs: &mut Prefs,
    found: &OneDriveFound,
    selected_drive: Option<&DetectedDrive>,
) {
    if let Some(profile) = selected_drive.filter(|d| d.confdir.is_some()) {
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
}

/// Audits materialized OneDrive files against `state.db` on parallel-domain hosts (macOS)
/// and copies confirmed unsynced files for matching non-library targets without altering sources.
fn merge_unsynced_results(results: Vec<UnsyncedMigrationResult>) -> Option<UnsyncedMigrationResult> {
    if results.is_empty() {
        return None;
    }
    let mut copied = 0u64;
    let mut conflict_copies = 0u64;
    for res in results {
        match res {
            UnsyncedMigrationResult::Completed {
                copied: c,
                conflict_copies: cc,
            } => {
                copied += c;
                conflict_copies += cc;
            }
            failure => return Some(failure),
        }
    }
    Some(UnsyncedMigrationResult::Completed {
        copied,
        conflict_copies,
    })
}

/// Selects which prepared target indices should run Windows Known Folder Move.
///
/// Prefers non-library targets whose email matches an owner in `redirected_folders` so
/// multi-account batches migrate redirected folders into the owning account. Falls back
/// to the first eligible non-library target when redirected folders are unattributed.
fn select_kfm_target_indices(targets: &[PreparedTarget], redirected_folders: &[ProfileFolder]) -> Vec<usize> {
    let eligible: Vec<usize> = targets
        .iter()
        .enumerate()
        .filter(|(_, t)| !t.is_sharepoint && t.spec.enable_folder && t.spec.host.supports_profile_migration())
        .map(|(idx, _)| idx)
        .collect();
    if eligible.is_empty() {
        return Vec::new();
    }
    let matched: Vec<usize> = eligible
        .iter()
        .copied()
        .filter(|&idx| {
            let Some(email) = targets[idx]
                .effective_email
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty())
            else {
                return false;
            };
            redirected_folders.iter().any(|pf| {
                pf.account
                    .as_deref()
                    .is_some_and(|owner| owner.eq_ignore_ascii_case(email))
            })
        })
        .collect();
    if !matched.is_empty() {
        matched
    } else {
        vec![eligible[0]]
    }
}

fn merge_migration_results(results: Vec<Result<MigrationReport, String>>) -> Option<Result<MigrationReport, String>> {
    if results.is_empty() {
        return None;
    }
    let mut merged = MigrationReport::default();
    let mut errors = Vec::new();
    for res in results {
        match res {
            Ok(report) => {
                for folder in report.migrated {
                    if !merged.migrated.contains(&folder) {
                        merged.migrated.push(folder);
                    }
                }
                merged.copied_files += report.copied_files;
                merged.skipped.extend(report.skipped);
                merged.failed_files.extend(report.failed_files);
            }
            Err(err) => errors.push(err),
        }
    }
    if !errors.is_empty() {
        Some(Err(errors.join(" · ")))
    } else {
        Some(Ok(merged))
    }
}

fn patch_audited_counts(onedrive: &mut Option<OneDriveFound>, audited_counts: &[(PathBuf, u64)]) {
    if audited_counts.is_empty() {
        return;
    }
    if let Some(ref mut od) = onedrive {
        for (folder, count) in audited_counts {
            if let Some(drive) = od.drives.iter_mut().find(|d| d.folder == *folder) {
                drive.modified_local_count = *count;
            }
        }
    }
}

struct PreparedTarget {
    spec: MigrationTargetSpec,
    prefs: Prefs,
    loaded_account: Option<Account>,
    effective_email: Option<String>,
    is_sharepoint: bool,
    synced_items: u64,
    takeover_summary: Option<TakeoverSummary>,
    takeover_notice: Option<String>,
}

fn set_progress_phase(
    progress: Option<&Arc<Mutex<MigrationProgress>>>,
    phase: MigrationOverallPhase,
    cancellable: bool,
) {
    if let Some(progress) = progress {
        let mut guard = progress.lock().unwrap_or_else(|p| p.into_inner());
        guard.phase = phase;
        guard.cancellable = cancellable;
    }
}

fn set_drive_stage(progress: Option<&Arc<Mutex<MigrationProgress>>>, idx: usize, stage: MigrationDriveStage) {
    if let Some(progress) = progress {
        let mut guard = progress.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(d) = guard.drives.get_mut(idx) {
            d.stage = stage;
        }
    }
}

fn prepare_target(
    idx: usize,
    spec: MigrationTargetSpec,
    found: Option<&OneDriveFound>,
    skip_perms_on_refresh: bool,
    progress: Option<&Arc<Mutex<MigrationProgress>>>,
    cancel_flag: Option<&Arc<AtomicBool>>,
) -> Result<PreparedTarget, (String, String)> {
    if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(("cancelled".to_owned(), "cancelled".to_owned()));
    }

    let mut prefs = spec.initial_prefs.clone();
    if spec.import_settings {
        if let Some(found) = found {
            apply_imported_settings_to_prefs(&mut prefs, found, spec.selected_drive.as_ref());
            call_detailed(spec.bridge.as_ref(), "set_prefs", json!({ "prefs": prefs }))?;
        }
    }

    if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(("cancelled".to_owned(), "cancelled".to_owned()));
    }

    // Phase 2: enumerate the remote tree into SQLite while OneDrive is still untouched.
    // SharePoint libraries and Business/large drives use instant lazy bootstrap
    // (capturing `delta?token=latest` + root + hydrated parent chains) while bd-mount
    // finishes indexing remaining folders in parallel right after mount.
    let drive_for_lazy = spec.takeover_drive.as_ref().or(spec.selected_drive.as_ref());
    let preload_dirs = drive_for_lazy
        .filter(|d| d.folder.is_dir())
        .map(|d| collect_hydrated_parent_dirs(&d.folder))
        .unwrap_or_default();
    let prefer_lazy = spec.is_library
        || drive_for_lazy.is_some_and(|d| {
            matches!(
                d.kind,
                Some(DetectedDriveKind::SharePointLibrary | DetectedDriveKind::Business)
            )
        });
    let refresh_params = if skip_perms_on_refresh {
        json!({
            "skip_perms": true,
            "lazy": prefer_lazy,
            "preload_dirs": preload_dirs,
            "onedrive_db": drive_for_lazy.and_then(|d| d.onedrive_db.as_ref()),
            "onedrive_folder": drive_for_lazy.map(|d| &d.folder),
            "onedrive_list_id": drive_for_lazy.and_then(|d| d.list_id.as_deref()),
            "onedrive_web_url": drive_for_lazy.and_then(|d| d.web_url.as_deref()),
        })
    } else {
        json!({
            "lazy": prefer_lazy,
            "preload_dirs": preload_dirs,
            "onedrive_db": drive_for_lazy.and_then(|d| d.onedrive_db.as_ref()),
            "onedrive_folder": drive_for_lazy.map(|d| &d.folder),
            "onedrive_list_id": drive_for_lazy.and_then(|d| d.list_id.as_deref()),
            "onedrive_web_url": drive_for_lazy.and_then(|d| d.web_url.as_deref()),
        })
    };
    let refresh_res = call_detailed(spec.bridge.as_ref(), "refresh", refresh_params);
    if let Some(progress) = progress {
        let mut guard = progress.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(d) = guard.drives.get_mut(idx) {
            match &refresh_res {
                Ok(_) => d.stage = MigrationDriveStage::Indexed,
                Err((code, _)) if code == "cancelled" => {}
                Err((_, msg)) => d.stage = MigrationDriveStage::Failed(msg.clone()),
            }
        }
    }
    let first_read = refresh_res?;

    let mut synced_items = first_read["upserted"].as_u64().unwrap_or(0);
    if synced_items == 0 {
        if let Ok(stats) = call(spec.bridge.as_ref(), "drive_stats", json!({})) {
            synced_items = stats["files"].as_u64().unwrap_or(0) + stats["folders"].as_u64().unwrap_or(0);
        }
    }

    let loaded_account = call(spec.bridge.as_ref(), "account", json!({}))
        .ok()
        .and_then(|v| Account::from_json(&v));
    let effective_email = loaded_account
        .as_ref()
        .map(|a| a.email.to_string())
        .filter(|e| !e.is_empty())
        .or_else(|| spec.account_email.clone());
    let effective_personal = loaded_account.as_ref().map(|a| a.personal).or(spec.account_personal);
    let is_sharepoint = spec.is_library
        || spec
            .selected_drive
            .as_ref()
            .is_some_and(|d| d.kind == Some(DetectedDriveKind::SharePointLibrary));

    if cancel_flag.is_some_and(|c| c.load(Ordering::Relaxed)) {
        return Err(("cancelled".to_owned(), "cancelled".to_owned()));
    }

    if spec.import_settings && !is_sharepoint {
        #[cfg(target_os = "linux")]
        if let (Some(sync_list_path), Some(raw_bridge)) = (
            spec.selected_drive.as_ref().and_then(|d| d.sync_list.as_ref()),
            spec.bridge.as_bridge(),
        ) {
            let account_label = effective_email.as_deref().unwrap_or("linux");
            let hidden_ids =
                crate::onedrive_linux::resolve_sync_list_from_file(raw_bridge, sync_list_path, account_label);
            let mut changed = false;
            for id in hidden_ids {
                if !prefs.hidden_folders.contains(&id) {
                    prefs.hidden_folders.push(id);
                    changed = true;
                }
            }
            if changed {
                call_detailed(spec.bridge.as_ref(), "set_prefs", json!({ "prefs": prefs }))?;
            }
        }

        if let Some(found) = found {
            apply_selective_sync_exclusions(
                spec.bridge.as_ref(),
                &mut prefs,
                found,
                effective_email.as_deref(),
                effective_personal,
            );
        }
    }

    Ok(PreparedTarget {
        spec,
        prefs,
        loaded_account,
        effective_email,
        is_sharepoint,
        synced_items,
        takeover_summary: None,
        takeover_notice: None,
    })
}

/// Runs the shared migration pipeline across one target (single-drive `finish_setup`)
/// or multiple targets (batch / SharePoint `finish_batch_migration`).
pub(crate) fn run_migration_pipeline(
    config: MigrationRunConfig,
    specs: Vec<MigrationTargetSpec>,
) -> Result<MigrationRunOutcome, String> {
    let started = std::time::Instant::now();
    let target_count = specs.len();
    if config.do_in_place {
        for target in &specs {
            if target.takeover_drive.is_some() {
                target.host.ensure_can_disconnect()?;
            }
        }
    }
    tracing::info!(
        target: "bd::migration",
        targets = target_count,
        do_in_place = config.do_in_place,
        coordinated = config.coordinated_batch_takeover,
        migrate_folders = config.migrate_folders,
        "starting migration pipeline"
    );
    let launch = if config.set_launch_at_login {
        config.primary_host.set_launch_at_login(true).unwrap_or(false)
    } else {
        config.primary_host.launch_at_login()
    };

    // Phase 1 & 2: Import per-target settings, index each remote tree into SQLite while
    // OneDrive stays untouched, re-fetch account identity, and apply Linux sync_list +
    // selective sync exclusions before any folder registration or takeover.
    let phase2_results: Vec<Result<PreparedTarget, (String, String)>> = if config.parallel_phase2 && specs.len() > 1 {
        let found_ref = config.found.as_ref();
        let skip_perms = config.skip_perms_on_refresh;
        let progress_ref = config.progress.as_ref();
        let cancel_ref = config.cancel_flag.as_ref();
        std::thread::scope(|scope| {
            let handles: Vec<_> = specs
                .into_iter()
                .enumerate()
                .map(|(idx, spec)| {
                    scope.spawn(move || prepare_target(idx, spec, found_ref, skip_perms, progress_ref, cancel_ref))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(("internal".to_owned(), "indexing thread panicked".to_owned())))
                })
                .collect()
        })
    } else {
        specs
            .into_iter()
            .enumerate()
            .map(|(idx, spec)| {
                prepare_target(
                    idx,
                    spec,
                    config.found.as_ref(),
                    config.skip_perms_on_refresh,
                    config.progress.as_ref(),
                    config.cancel_flag.as_ref(),
                )
            })
            .collect()
    };

    if config.cancel_flag.as_ref().is_some_and(|c| c.load(Ordering::Relaxed))
        || phase2_results
            .iter()
            .any(|r| matches!(r, Err((code, _)) if code == "cancelled"))
    {
        tracing::info!(
            target: "bd::migration",
            duration_ms = started.elapsed().as_millis() as u64,
            "migration pipeline cancelled"
        );
        return Ok(MigrationRunOutcome::Cancelled);
    }

    let mut prepared = Vec::with_capacity(phase2_results.len());
    for res in phase2_results {
        match res {
            Ok(target) => prepared.push(target),
            Err((_, msg)) => {
                tracing::warn!(
                    target: "bd::migration",
                    duration_ms = started.elapsed().as_millis() as u64,
                    err = %msg,
                    "migration pipeline prepare phase failed"
                );
                return Err(msg);
            }
        }
    }

    // Phase 3 & 4: Mode-specific ordering.
    let mut all_audited_counts: Vec<(PathBuf, u64)> = Vec::new();
    let mut total_unsynced_copied = 0u64;
    let mut unsynced_results: Vec<UnsyncedMigrationResult> = Vec::new();
    let mut migrate_result: Option<Result<MigrationReport, String>> = None;
    let mut onedrive_err: Option<String> = None;
    let mut onedrive_kept_running = false;
    let mut stopped_onedrive = false;

    if config.do_in_place {
        if config.coordinated_batch_takeover {
            let any_in_place = config.allow_stop_onedrive
                && prepared.iter().any(|t| {
                    t.spec.host.supports_in_place_takeover()
                        && t.spec.takeover_drive.as_ref().is_some_and(|d| d.can_take_over_in_place)
                });
            if any_in_place {
                if let Some(root) = config.root.as_deref() {
                    takeover_journal::set_batch_state(root, Some(BatchTransactionState::InProgress))?;
                }
            }
            // Batch in-place takeover: stop OneDrive ONCE in Phase 3 before taking over any root.
            set_progress_phase(config.progress.as_ref(), MigrationOverallPhase::StoppingOneDrive, false);
            if config.allow_stop_onedrive {
                if let Err(err) = config.primary_host.stop_onedrive() {
                    if let Some(root) = config.root.as_deref() {
                        if !takeover_journal::has_active_takeover(root) {
                            takeover_journal::clear_journal(root);
                        }
                    }
                    return Err(err);
                }
                stopped_onedrive = true;
            }
            set_progress_phase(config.progress.as_ref(), MigrationOverallPhase::TakingOver, false);
            let mut mounted_in_place: Vec<(PathBuf, Arc<dyn Host>)> = Vec::new();
            for idx in 0..prepared.len() {
                set_drive_stage(
                    config.progress.as_ref(),
                    idx,
                    MigrationDriveStage::TakingOver { progress: None },
                );
                let mut took_over_in_place = false;
                let step_res: Result<(), String> = {
                    let target = &mut prepared[idx];
                    if stopped_onedrive
                        && target.spec.host.supports_in_place_takeover()
                        && target
                            .spec
                            .takeover_drive
                            .as_ref()
                            .is_some_and(|d| d.can_take_over_in_place)
                    {
                        took_over_in_place = true;
                        let drive = target.spec.takeover_drive.as_ref().expect("checked above");
                        match target.spec.host.data_dir().and_then(|data_dir| {
                            target
                                .spec
                                .host
                                .take_over_onedrive_folder_with_progress(&drive.folder, &data_dir, &|p| {
                                    set_drive_stage(
                                        config.progress.as_ref(),
                                        idx,
                                        MigrationDriveStage::TakingOver { progress: Some(p) },
                                    );
                                })
                                .map(|summary| (data_dir, summary))
                        }) {
                            Ok((data_dir, summary)) => {
                                mounted_in_place.push((data_dir, target.spec.host.clone()));
                                target.takeover_summary = Some(summary);
                                Ok(())
                            }
                            Err(e) => Err(e),
                        }
                    } else if target.spec.enable_folder {
                        target.spec.host.set_folder(true)
                    } else {
                        Ok(())
                    }
                };
                if let Err(e) = step_res {
                    tracing::warn!(
                        target: "bd::migration",
                        target_idx = idx,
                        err = %e,
                        "coordinated batch takeover step failed; rolling back"
                    );
                    set_drive_stage(config.progress.as_ref(), idx, MigrationDriveStage::Failed(e.clone()));
                    // Roll back any earlier roots taken over in this batch in reverse order and
                    // restore OneDrive when a journal root is configured.
                    if let Some(root) = config.root.as_deref() {
                        if took_over_in_place || !mounted_in_place.is_empty() || (stopped_onedrive && any_in_place) {
                            let mut rollback_order: Vec<(PathBuf, Arc<dyn Host>)> =
                                Vec::with_capacity(mounted_in_place.len() + 1);
                            if took_over_in_place {
                                if let Ok(data_dir) = prepared[idx].spec.host.data_dir() {
                                    rollback_order.push((data_dir, prepared[idx].spec.host.clone()));
                                }
                            }
                            rollback_order.extend(mounted_in_place.into_iter().rev());
                            let revert = crate::migration_tx::revert_roots_best_effort(
                                root,
                                &rollback_order,
                                config.primary_host.as_ref(),
                                stopped_onedrive,
                            );
                            return Err(crate::migration_tx::format_rollback_error(&e, &revert));
                        }
                    } else {
                        for prev in prepared[..idx].iter().rev() {
                            let _ = prev.spec.host.revert_takeover_root_only();
                        }
                    }
                    return Err(e);
                }
                set_drive_stage(config.progress.as_ref(), idx, MigrationDriveStage::Done);
            }
            if any_in_place {
                if let Some(root) = config.root.as_deref() {
                    if takeover_journal::has_active_takeover(root) {
                        let _ = takeover_journal::set_batch_state(root, Some(BatchTransactionState::Committed));
                    } else {
                        takeover_journal::clear_journal(root);
                    }
                }
            }
        } else {
            // Single-drive in-place takeover: preserve strict Graph/SharePoint identity verification
            // and `TakeoverFailed` host snapshot recovery.
            for target in &mut prepared {
                let library_meta = target
                    .spec
                    .is_library
                    .then(|| target.spec.host.data_dir().ok().and_then(|d| bd_ffi::library::load(&d)))
                    .flatten();
                let takeover_verified = target.spec.takeover_drive.as_ref().is_some_and(|drive| {
                    match_takeover_drive(
                        std::slice::from_ref(drive),
                        target.loaded_account.as_ref(),
                        target.spec.is_library,
                        library_meta.as_ref(),
                    )
                    .is_some()
                });
                match apply_setup_folder(
                    target.spec.host.as_ref(),
                    target.spec.enable_folder,
                    target.spec.takeover_drive.as_ref(),
                    target.loaded_account.as_ref(),
                    target.spec.is_library,
                    library_meta.as_ref(),
                ) {
                    Ok(notice) => target.takeover_notice = notice,
                    Err(error) if takeover_verified => {
                        tracing::warn!(
                            target: "bd::migration",
                            duration_ms = started.elapsed().as_millis() as u64,
                            err = %error,
                            "single-drive takeover failed (TakeoverFailed)"
                        );
                        return Ok(MigrationRunOutcome::TakeoverFailed {
                            error,
                            host_state: HostTakeoverSnapshot::capture(target.spec.host.as_ref()),
                        });
                    }
                    Err(error) => {
                        tracing::warn!(
                            target: "bd::migration",
                            duration_ms = started.elapsed().as_millis() as u64,
                            err = %error,
                            "single-drive setup failed"
                        );
                        return Err(error);
                    }
                }
            }
        }
    } else {
        // Side-by-side / parallel-domain mode:
        // 1. Mount targets first.
        set_progress_phase(config.progress.as_ref(), MigrationOverallPhase::TakingOver, false);
        for (idx, target) in prepared.iter().enumerate() {
            set_drive_stage(
                config.progress.as_ref(),
                idx,
                MigrationDriveStage::TakingOver { progress: None },
            );
            if target.spec.enable_folder {
                if let Err(e) = target.spec.host.set_folder(true) {
                    set_drive_stage(config.progress.as_ref(), idx, MigrationDriveStage::Failed(e.clone()));
                    return Err(e);
                }
            }
            set_drive_stage(config.progress.as_ref(), idx, MigrationDriveStage::Done);
        }

        // 2. macOS parallel-domain unsynced file audit and copy (non-library targets only).
        if let Some(found) = config.found.as_ref() {
            for target in &mut prepared {
                if !target.spec.audit_unsynced || target.is_sharepoint {
                    continue;
                }
                let (counts, res) = run_unsynced_migration(
                    target.spec.host.as_ref(),
                    Some(found),
                    target.spec.selected_drive.as_ref(),
                    target.loaded_account.as_ref(),
                    target.spec.copy_unsynced_files,
                    target.is_sharepoint,
                );
                all_audited_counts.extend(counts);
                if let Some(res) = res {
                    if let UnsyncedMigrationResult::Completed {
                        copied,
                        conflict_copies,
                    } = &res
                    {
                        total_unsynced_copied += *copied;
                        if *copied > 0 && target.takeover_notice.is_none() {
                            target.takeover_notice = Some(if *conflict_copies > 0 {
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
                    unsynced_results.push(res);
                }
            }
        }

        // 3. Windows Known Folder Move AFTER targets are mounted and BEFORE stopping OneDrive.
        if config.migrate_folders {
            let redirected_folders = config
                .found
                .as_ref()
                .map(|f| f.redirected_folders.as_slice())
                .unwrap_or(&[]);
            let kfm_indices = select_kfm_target_indices(&prepared, redirected_folders);
            let mut results = Vec::with_capacity(kfm_indices.len());
            for idx in kfm_indices {
                let target = &prepared[idx];
                let res = match (target.spec.host.data_dir(), target.spec.host.folder_path()) {
                    (Ok(account_data_dir), Some(folder)) => target.spec.host.migrate_profile_folders(
                        &account_data_dir,
                        &folder,
                        target.effective_email.as_deref(),
                    ),
                    _ => Err(t!("error.folder_unavailable").into_owned()),
                };
                results.push(res);
            }
            migrate_result = merge_migration_results(results);
        }

        // 4. Stop OneDrive at most once, only if permitted by partial-selection, KFM, and unsynced-copy gating.
        let unsynced_result = merge_unsynced_results(unsynced_results);
        let stop_allowed = should_stop_onedrive(
            config.allow_stop_onedrive,
            migrate_result.as_ref(),
            unsynced_result.as_ref(),
        );
        onedrive_kept_running = config.allow_stop_onedrive && !stop_allowed;
        if stop_allowed {
            set_progress_phase(config.progress.as_ref(), MigrationOverallPhase::StoppingOneDrive, false);
            onedrive_err = config.primary_host.stop_onedrive().err();
        }
        unsynced_results = unsynced_result.into_iter().collect();
    }

    if config.take_sync_links {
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

    // Post-migration snapshot capture for every target and the primary host.
    let mut primary_host_state = HostTakeoverSnapshot::capture(config.primary_host.as_ref());
    patch_audited_counts(&mut primary_host_state.onedrive, &all_audited_counts);
    let primary_migrated_folders = config.primary_host.migrated_folders();

    let mut targets_out = Vec::with_capacity(prepared.len());
    for target in prepared {
        let saved = call(target.spec.bridge.as_ref(), "prefs", json!({}))?;
        let prefs = serde_json::from_value::<Prefs>(saved).unwrap_or(target.prefs);
        let host_state = HostTakeoverSnapshot {
            onedrive: primary_host_state.onedrive.clone(),
            onedrive_stopped: primary_host_state.onedrive_stopped,
            takeover_active: target.spec.host.takeover_active(),
        };
        let migrated_folders = target.spec.host.migrated_folders();
        targets_out.push(TargetMigrationOutcome {
            loaded_account: target.loaded_account,
            prefs,
            host_state,
            migrated_folders,
            takeover_summary: target.takeover_summary,
            takeover_notice: target.takeover_notice,
            synced_items: target.synced_items,
        });
    }

    tracing::info!(
        target: "bd::migration",
        targets = targets_out.len(),
        unsynced_copied = total_unsynced_copied,
        onedrive_kept_running,
        onedrive_err = onedrive_err.is_some(),
        duration_ms = started.elapsed().as_millis() as u64,
        "migration pipeline completed"
    );
    Ok(MigrationRunOutcome::Completed {
        launch,
        targets: targets_out,
        primary_host_state,
        primary_migrated_folders,
        migrate_result,
        unsynced_result: unsynced_results.into_iter().next(),
        onedrive_err,
        onedrive_kept_running,
        total_unsynced_copied,
    })
}
