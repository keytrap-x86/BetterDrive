//! Transfer rules: pause, exclusions, bandwidth limits, and top-level folder selection.

use std::sync::Arc;
use std::time::Duration;

use bd_ffi::prefs::Prefs;
use gpui_kit::{AppContext as _, AsyncApp, Context, WeakEntity};
use rust_i18n::t;
use serde_json::{json, Value};

use super::engine::{call, call_detailed, EngineClient};
use super::{AppState, FolderList, Status, TopFolder, TransferState};

pub(super) fn save_prefs_via_engine(bridge: &dyn EngineClient, wanted: &Prefs) -> Result<Prefs, String> {
    let reply = call_detailed(bridge, "set_prefs", json!({ "prefs": wanted })).map_err(|(code, message)| match code
        .as_str()
    {
        "profile_in_use" => t!("profile.hide").into_owned(),
        "profile_busy" => t!("profile.busy").into_owned(),
        _ => message,
    })?;
    serde_json::from_value::<Prefs>(reply).map_err(|e| e.to_string())
}

impl TransferState {
    /// Applies an optimistic preference mutation and returns its generation token.
    pub(super) fn begin_pref_change(&mut self, change: impl FnOnce(&mut Prefs)) -> u64 {
        change(Arc::make_mut(&mut self.prefs));
        self.prefs_generation = self.prefs_generation.wrapping_add(1);
        self.prefs_generation
    }

    /// Reconciles the outcome of an async preference save against the current generation.
    pub(super) fn finish_pref_save(
        &mut self,
        generation: u64,
        saved: Result<Prefs, String>,
        fallback: impl FnOnce() -> Arc<Prefs>,
    ) -> Result<(), String> {
        self.prefs_in_flight = self.prefs_in_flight.saturating_sub(1);
        match saved {
            Ok(prefs) if self.prefs_generation == generation => {
                self.prefs = Arc::new(prefs);
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) => {
                self.rollback_prefs_with(fallback());
                Err(e)
            }
        }
    }

    /// Rolls back preferences to `actual` and re-synchronizes top-folder visibility flags.
    pub(super) fn rollback_prefs_with(&mut self, actual: Arc<Prefs>) {
        self.prefs = actual;
        if let FolderList::Loaded(folders) = &mut self.top_folders {
            for f in folders.iter_mut() {
                f.shown = !self.prefs.hides(&f.id);
            }
        }
    }
}

impl AppState {
    /// Changes the engine's preferences: shown at once, saved off the main thread.
    fn change_prefs(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Prefs)) {
        let prev_hidden = self.transfers.prefs.hidden_folders.clone();
        let gen = self.transfers.begin_pref_change(change);
        let hidden_changed = prev_hidden != self.transfers.prefs.hidden_folders;
        self.update_menu();
        cx.notify();
        let Some(bridge) = self.bridge.clone() else { return };
        self.transfers.prefs_in_flight += 1;
        let wanted = (*self.transfers.prefs).clone();
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let saved = cx
                .background_spawn(async move {
                    let saved = save_prefs_via_engine(bridge.as_ref(), &wanted);
                    host.signal();
                    saved
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(e) = this.transfers.finish_pref_save(gen, saved, bd_ffi::prefs::current) {
                    this.status = Status::error(e);
                } else if hidden_changed {
                    this.refresh_total_items(cx);
                }
                this.update_menu();
                cx.notify();
            });
        })
        .detach();
    }

    pub fn is_paused(&self) -> bool {
        self.transfers.prefs.paused
    }

    pub fn set_paused(&mut self, paused: bool, cx: &mut Context<Self>) {
        if paused {
            self.migration.profiles.moves.interrupt();
        }
        self.transfers.paused_notice = paused.then(std::time::Instant::now);
        self.change_prefs(cx, |prefs| prefs.paused = paused);
        if !paused {
            self.refresh(cx);
        }
    }

    /// Once a day while paused, so that a pause is not forgotten.
    pub(super) fn remind_paused(&mut self) {
        const EVERY: Duration = Duration::from_secs(24 * 3600);
        if !self.transfers.prefs.paused || !self.settings.notify_paused {
            return;
        }
        match self.transfers.paused_notice {
            Some(at) if at.elapsed() < EVERY => {}
            Some(_) => {
                self.transfers.paused_notice = Some(std::time::Instant::now());
                self.host.notify(&t!("notify.paused_title"), &t!("notify.paused_body"));
            }
            // Paused before this launch: count from now.
            None => self.transfers.paused_notice = Some(std::time::Instant::now()),
        }
    }

    /// Adds names that are never sent to OneDrive. False when nothing usable was typed.
    pub fn add_exclusion(&mut self, typed: &str, cx: &mut Context<Self>) -> bool {
        let patterns: Vec<String> = typed
            .split([',', ';', ' '])
            .filter_map(bd_ffi::prefs::normalize_pattern)
            .filter(|p| !self.transfers.prefs.exclude.contains(p))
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
            self.transfers.top_folders = FolderList::Failed(t!("error.engine_unavailable").into_owned().into());
            cx.notify();
            return;
        };
        self.transfers.top_folders = FolderList::Loading;
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let reply = cx
                .background_spawn(async move { call(bridge.as_ref(), "top_folders", json!({})) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.transfers.top_folders = match reply {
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
        if let FolderList::Loaded(folders) = &mut self.transfers.top_folders {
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
}
