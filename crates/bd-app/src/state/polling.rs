//! Background polling loops started when [`super::AppState`] is created.

use std::time::Duration;

use gpui_kit::{AppContext as _, AsyncApp, Context, WeakEntity};
use rust_i18n::t;
use serde_json::{json, Value};

use super::engine::call;
use super::types::{activity_changed, parse_refusals, refusal_sig};
use super::{now, AppState, DiskUsage, Status};

pub(super) fn spawn_initial_loops(state: &AppState, cx: &mut Context<AppState>) {
    let secondary = state.auth.secondary;
    let initial_log_seq = state.sync.log_seq;
    let host = state.host.clone();
    let manual_updates = state.host.manual_updates();
        // Detect the official OneDrive app and migrated profile folders off the UI thread.
        if !secondary {
            let host = host.clone();
            cx.spawn(async move |this: WeakEntity<AppState>, cx: &mut AsyncApp| {
                let (found, stopped, migrated) = cx
                    .background_spawn(async move {
                        (
                            host.find_onedrive(),
                            host.onedrive_stopped(),
                            host.migrated_folders(),
                        )
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.migration.onedrive = found;
                    this.migration.onedrive_stopped = stopped;
                    this.migration.migrated_folders = migrated;
                    cx.notify();
                });
            })
            .detach();
        }
        // Where the host does not update the app itself: look at start,
        // then every six hours.
        if manual_updates && !secondary {
            cx.spawn(async move |this: WeakEntity<AppState>, cx: &mut AsyncApp| loop {
                cx.background_executor().timer(Duration::from_secs(60)).await;
                if this.update(cx, |this, cx| this.look_for_update(false, cx)).is_err() {
                    break;
                }
                cx.background_executor().timer(Duration::from_secs(6 * 3600)).await;
            })
            .detach();
        }

        // What the engine is doing, as it happens (sampled off the UI thread).
        // When the window is closed in the system tray / menu bar, skip cloning
        // 300-entry activity history and 500-entry logs — poll only live tasks/waits.
        
        cx.spawn(async move |this: WeakEntity<AppState>, cx: &mut AsyncApp| {
            let mut half_tick = 0u64;
            let mut seen_log_seq = initial_log_seq;
            loop {
                let window_open = crate::is_window_open();
                let interval = if window_open {
                    Duration::from_millis(500)
                } else {
                    Duration::from_secs(2)
                };
                cx.background_executor().timer(interval).await;
                let window_open = crate::is_window_open();
                half_tick = half_tick.wrapping_add(1);
                let poll_activity = !window_open || half_tick.is_multiple_of(2);
                let cur_log_seq = if window_open { bd_activity::log_seq() } else { seen_log_seq };
                let logs_dirty = window_open && cur_log_seq != seen_log_seq;
                if !poll_activity && !logs_dirty {
                    continue;
                }
                let (activity_and_prefs, next_logs) = cx
                    .background_spawn(async move {
                        let ap = if poll_activity {
                            let snap = if window_open {
                                bd_activity::reload();
                                bd_activity::snapshot()
                            } else {
                                bd_activity::live_snapshot()
                            };
                            Some((snap, bd_ffi::prefs::current()))
                        } else {
                            None
                        };
                        let logs = if logs_dirty { Some((cur_log_seq, bd_activity::logs())) } else { None };
                        (ap, logs)
                    })
                    .await;
                if let Some((seq, _)) = &next_logs {
                    seen_log_seq = *seq;
                }
                let seen = this.update(cx, |this, cx| {
                    let mut changed = false;
                    if let Some((activity, prefs)) = activity_and_prefs {
                        if activity_changed(&activity, &this.sync.activity) {
                            let finished_transfers =
                                !this.sync.activity.running.is_empty() && activity.running.is_empty();
                            this.sync.activity = activity;
                            if finished_transfers && this.sync.folder_enabled == Some(true) {
                                this.refresh_disk_usage(cx);
                            }
                            this.update_menu();
                            changed = true;
                        }
                        // Pause, limits and exclusions are the app's: another account
                        // may have changed them. Ignore while our own save is in flight.
                        if !this.busy && this.transfers.prefs_in_flight == 0 && *prefs != this.transfers.prefs {
                            this.transfers.prefs = (*prefs).clone();
                            this.update_menu();
                            changed = true;
                        }
                    }
                    if let Some((seq, logs)) = next_logs {
                        if seq != this.sync.log_seq {
                            this.sync.log_seq = seq;
                            this.sync.logs = logs;
                            changed = true;
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                });
                if seen.is_err() {
                    break;
                }
            }
        })
        .detach();

        // Automatic read of OneDrive every 10 seconds, window open or not.
        cx.spawn(async move |this: WeakEntity<AppState>, cx: &mut AsyncApp| loop {
            cx.background_executor().timer(Duration::from_secs(10)).await;
            let Ok(job) = this.update(cx, |this, _| this.auto_refresh_job()) else {
                break;
            };
            let Some((bridge, host)) = job else { continue };
            // `Some(true)`: read. `Some(false)`: the sign-in is no longer valid.
            let done = cx
                .background_spawn(async move {
                    match call(bridge.as_ref(), "refresh", json!({ "min_interval": 8 })) {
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
                            let status = call(bridge.as_ref(), "status", json!({})).ok()?;
                            (status["signedIn"].as_bool() == Some(false)).then_some(false)
                        }
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| match done {
                Some(true) => {
                    this.sync.last_sync = Some(now());
                    if !this.busy {
                        this.status = this.idle_status();
                    }
                    this.update_menu();
                    cx.notify();
                }
                Some(false) if this.auth.signed_in => {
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
            let Ok((bridge, host)) = this.update(cx, |this, _| (this.bridge.clone(), this.host.clone())) else {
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
                if this.auth.signed_in
                    && this.sync.folder_enabled == Some(true)
                    && matches!(this.storage.disk_usage, DiskUsage::Idle)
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
}
