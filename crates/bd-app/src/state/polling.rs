//! Background polling loops started when [`super::AppState`] is created.

use std::time::Duration;

use gpui_kit::{AppContext as _, AsyncApp, Context, WeakEntity};
use rust_i18n::t;
use serde_json::{json, Value};

use crate::host::OneDriveDiscovery;

use super::engine::call;
use super::types::{parse_refusals, refusal_sig};
use super::{now, AppState, DiskUsage, Status};

/// Decides which OneDrive discovery probe to run at startup:
/// - secondary accounts skip discovery entirely (`None`),
/// - first-run primary onboarding runs the full drive audit (`WithDriveAudit`),
/// - onboarded accounts and SharePoint libraries run the lightweight probe (`StatusOnly`).
pub(super) fn startup_discovery_scope(secondary: bool, library: bool, onboarded: bool) -> Option<OneDriveDiscovery> {
    if secondary {
        None
    } else if !library && !onboarded {
        Some(OneDriveDiscovery::WithDriveAudit)
    } else {
        Some(OneDriveDiscovery::StatusOnly)
    }
}

pub(super) fn should_refresh_total_items(changed: bool, current_total: Option<u64>) -> bool {
    changed || current_total.is_none()
}

enum AutoRefreshOutcome {
    Refreshed { changed: bool },
    SignedOut,
}

pub(super) fn update_check_delay(base: Duration, max_jitter: Duration) -> Duration {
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

pub(super) fn spawn_initial_loops(state: &mut AppState, cx: &mut Context<AppState>) {
    state.resume_profile_moves(cx);
    let secondary = state.auth.secondary;
    let host = state.host.clone();
    let manual_updates = state.host.manual_updates();
    // Detect the official OneDrive app and migrated profile folders off the UI thread.
    // Only run the full per-drive folder audit during first-run onboarding (including
    // secondary accounts so secondary onboarding can offer takeover of remaining roots);
    // onboarded accounts and SharePoint libraries use the lightweight status probe.
    let discovery_scope = startup_discovery_scope(secondary, state.auth.library, state.settings.onboarded)
        .or_else(|| (!state.auth.library && !state.settings.onboarded).then_some(OneDriveDiscovery::WithDriveAudit));
    if let Some(scope) = discovery_scope {
        if let Some(token) = state.migration.onedrive_refresh.try_begin() {
            let host = host.clone();
            cx.spawn(async move |this: WeakEntity<AppState>, cx: &mut AsyncApp| {
                // Phase 1 (fast): for onboarding audits, publish registry/sync-root inventory
                // immediately so the wizard shows detected OneDrive & SharePoint folders in
                // milliseconds instead of waiting for a full recursive folder audit.
                if scope == OneDriveDiscovery::WithDriveAudit {
                    let quick_host = host.clone();
                    let (quick_found, stopped, migrated) = cx
                        .background_spawn(async move {
                            let found = quick_host.find_onedrive_quick();
                            if found.is_some() {
                                (found, quick_host.onedrive_stopped(), quick_host.migrated_folders())
                            } else {
                                (None, false, Vec::new())
                            }
                        })
                        .await;
                    if let Some(quick_found) = quick_found {
                        let _ = this.update(cx, |this, cx| {
                            if this.migration.onedrive_refresh.is_current(token) {
                                if this.auth.login_hint.is_none() && quick_found.accounts.len() == 1 {
                                    this.auth.login_hint = Some(quick_found.accounts[0].clone());
                                }
                                this.migration.onedrive = Some(quick_found);
                                this.migration.onedrive_stopped = stopped;
                                this.migration.migrated_folders = migrated;
                                cx.notify();
                            }
                        });
                    }
                }
                // Phase 2: run the full probe (or StatusOnly) and replace/enrich the inventory.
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
                    if this.migration.onedrive_refresh.finish(token) {
                        if this.auth.login_hint.is_none() {
                            if let Some(ref f) = found {
                                if f.accounts.len() == 1 {
                                    this.auth.login_hint = Some(f.accounts[0].clone());
                                }
                            }
                        }
                        this.migration.onedrive = found;
                        this.migration.onedrive_stopped = stopped;
                        this.migration.migrated_folders = migrated;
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
    if manual_updates && !secondary {
        cx.spawn(async move |this: WeakEntity<AppState>, cx: &mut AsyncApp| {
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
    cx.spawn(async move |this: WeakEntity<AppState>, cx: &mut AsyncApp| loop {
        let Ok(Some(job)) = this.update(cx, |this, _| (!this.closed).then(|| this.auto_refresh_job())) else {
            break;
        };
        let Some((bridge, _)) = job else {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            continue;
        };
        let wait_bridge = bridge.clone();
        let outcome = cx
            .background_spawn(async move {
                wait_bridge.wait_push(bd_ffi::SAFETY_POLL_INTERVAL, bd_ffi::FALLBACK_POLL_INTERVAL)
            })
            .await;
        tracing::debug!(
            target: "bd_app::poll",
            op = "wait_push",
            outcome = ?outcome,
            "push wait woke"
        );
        if outcome == bd_ffi::WaitOutcome::Stopped {
            cx.background_executor().timer(Duration::from_secs(5)).await;
            continue;
        }
        let Ok(Some(job)) = this.update(cx, |this, _| (!this.closed).then(|| this.auto_refresh_job())) else {
            break;
        };
        let Some((bridge, host)) = job else { continue };
        let min_interval = if outcome == bd_ffi::WaitOutcome::Push { 1 } else { 8 };
        let done = cx
            .background_spawn(async move {
                match call(bridge.as_ref(), "refresh", json!({ "min_interval": min_interval })) {
                    Ok(reply) => {
                        if reply["skipped"].as_bool() == Some(true) {
                            return None;
                        }
                        let upserted = reply["upserted"].as_u64().unwrap_or(0);
                        let deleted = reply["deleted"].as_u64().unwrap_or(0);
                        let perms_updated = reply["permsUpdated"].as_u64().unwrap_or(0);
                        let changed = upserted + deleted + perms_updated > 0;
                        if changed {
                            tracing::info!(
                                target: "bd_app::poll",
                                op = "auto_refresh",
                                upserted,
                                deleted,
                                perms_updated,
                                "background refresh applied changes"
                            );
                            host.signal();
                        }
                        Some(AutoRefreshOutcome::Refreshed { changed })
                    }
                    Err(err) => {
                        tracing::warn!(
                            target: "bd_app::poll",
                            op = "auto_refresh",
                            err_msg = %err,
                            "background auto-refresh failed"
                        );
                        let status = call(bridge.as_ref(), "status", json!({})).ok()?;
                        (status["signedIn"].as_bool() == Some(false)).then_some(AutoRefreshOutcome::SignedOut)
                    }
                }
            })
            .await;
        let _ = this.update(cx, |this, cx| match done {
            Some(AutoRefreshOutcome::Refreshed { changed }) => {
                this.sync.last_sync = Some(now());
                if !this.closed && should_refresh_total_items(changed, this.sync.total_items) {
                    this.refresh_total_items(cx);
                }
                if !this.busy {
                    this.status = this.idle_status();
                }
                this.update_menu();
                cx.notify();
            }
            Some(AutoRefreshOutcome::SignedOut) if this.auth.signed_in => {
                this.auth.signed_in = false;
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
    cx.spawn(async move |this: WeakEntity<AppState>, cx: &mut AsyncApp| loop {
        cx.background_executor().timer(Duration::from_secs(4)).await;
        let Ok(Some((bridge, host))) = this.update(cx, |this, _| {
            (!this.closed).then(|| (this.bridge.clone(), this.host.clone()))
        }) else {
            break;
        };
        let (fetched_refusals, enabled, trouble) = cx
            .background_spawn(async move {
                let refusals = bridge
                    .as_ref()
                    .and_then(|b| call(b.as_ref(), "refusals", json!({})).ok())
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
                let had_new_refusal = new_sig.is_some() && new_sig != this.sync.last_refusal_sig;
                let list_changed = refusals.len() != this.sync.refusals.len() || new_sig != this.sync.last_refusal_sig;
                if list_changed {
                    this.sync.refusals = refusals;
                    this.sync.last_refusal_sig = new_sig;
                    this.update_menu();
                    changed = true;
                }
                if had_new_refusal && this.notification_settings().notify_refused {
                    if let Some(latest) = this.sync.refusals.first() {
                        this.host.notify(&t!("notify.refused_title"), latest.text().as_ref());
                    }
                }
            }
            if !this.auth.secondary {
                this.remind_paused();
            }
            let next_enabled = enabled.or(this.sync.folder_enabled);
            if next_enabled != this.sync.folder_enabled {
                this.sync.folder_enabled = next_enabled;
                if next_enabled == Some(false) {
                    this.storage.disk_usage = DiskUsage::Ready { files: 0, bytes: 0 };
                }
                changed = true;
            }
            if crate::is_window_open()
                && this.auth.signed_in
                && this.sync.folder_enabled == Some(true)
                && matches!(this.storage.disk_usage, DiskUsage::Idle)
            {
                this.refresh_disk_usage_throttled(cx);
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
}
