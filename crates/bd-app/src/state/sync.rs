//! Sync status, live progress overview, manual refresh, refusals, and item actions.

use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{AppContext as _, AsyncApp, ClipboardItem, Context, SharedString, WeakEntity};
use rust_i18n::t;
use serde_json::{json, Value};

use crate::host::Host;

use super::engine::{call, engine, EngineClient};
use super::types::{group_thousands, human_size, parse_refusals, read_summary};
use super::{now, AppState, DiskUsage, Status, SyncOverview};

/// Reads OneDrive again and returns (items, deletions).
pub(super) fn read_remote(bridge: &dyn EngineClient, host: &dyn Host) -> Result<(u64, u64), String> {
    let reply = call(bridge, "refresh", json!({}))?;
    host.signal();
    Ok((
        reply["upserted"].as_u64().unwrap_or(0),
        reply["deleted"].as_u64().unwrap_or(0),
    ))
}

/// Computes total visible items (files + subfolders, excluding the synthetic root folder row).
pub(crate) fn visible_total_items(files: u64, folders: u64) -> u64 {
    files.saturating_add(folders.saturating_sub(1))
}

fn read_total_items_via_bridge(bridge: &dyn EngineClient) -> Option<u64> {
    let reply = call(bridge, "drive_stats", json!({})).ok()?;
    let files = reply["files"].as_u64()?;
    let folders = reply["folders"].as_u64()?;
    Some(visible_total_items(files, folders))
}

impl AppState {
    pub fn folder_path_display(&self) -> Option<SharedString> {
        self.host.folder_path().map(|p| p.display().to_string().into())
    }

    pub fn tray_status(&self) -> (String, bool) {
        let has_refusals = !self.sync.refusals.is_empty();
        let has_error = self.status.failed;
        if let Some(overview) = self.sync_overview() {
            let line = match overview.detail {
                Some(detail) => format!("{} ({})", overview.title, detail),
                None => overview.title.to_string(),
            };
            return (line, has_refusals || has_error);
        }
        if let Some((why, seconds)) = self.sync.activity.waiting {
            return match why {
                bd_activity::Wait::Throttled => (
                    t!("menu.throttled", seconds = seconds).into_owned(),
                    has_refusals || has_error,
                ),
                bd_activity::Wait::Network => (t!("menu.network", seconds = seconds).into_owned(), true),
            };
        }
        if !self.auth.signed_in {
            return (t!("menu.not_connected").into_owned(), self.settings.onboarded);
        }
        if has_error {
            return (self.status.text.to_string(), true);
        }
        if has_refusals {
            return (
                t!("refusals.title", count = self.sync.refusals.len()).into_owned(),
                true,
            );
        }
        if self.transfers.prefs.paused {
            return (t!("menu.paused").into_owned(), false);
        }
        let line = match &self.sync.last_sync {
            Some(at) => t!("menu.up_to_date", time = &at[..at.len().min(5)]).into_owned(),
            None => t!("menu.connected").into_owned(),
        };
        (line, false)
    }

    /// Short display label for this account when disambiguating multi-account tray summaries.
    pub fn tray_label(&self) -> Option<String> {
        if let Some(folder) = self.sync.folder_name.as_deref().filter(|s| !s.is_empty()) {
            return Some(folder.to_owned());
        }
        self.auth
            .account
            .as_ref()
            .map(|a| {
                if a.email.is_empty() {
                    a.name.as_ref()
                } else {
                    a.email.as_ref()
                }
            })
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    }

    pub fn is_idle(&self) -> bool {
        !self.busy && !self.status.failed && self.status.text == self.idle_status().text
    }

    pub(super) fn idle_status(&self) -> Status {
        Status::info(if self.auth.signed_in {
            t!("status.connected")
        } else {
            t!("status.not_connected")
        })
    }

    pub(super) fn load_status(&mut self) {
        let Some(bridge) = self.bridge.clone() else {
            return;
        };
        match call(bridge.as_ref(), "status", json!({})) {
            Ok(reply) => {
                self.auth.signed_in =
                    reply["signedIn"].as_bool().unwrap_or(false) && reply["ready"].as_bool().unwrap_or(false);
                self.status = self.idle_status();
            }
            Err(e) => self.status = Status::error(e),
        }
    }

    pub(super) fn load_refusals(&mut self) {
        let Some(bridge) = self.bridge.clone() else {
            return;
        };
        let Ok(Value::Array(list)) = call(bridge.as_ref(), "refusals", json!({})) else {
            return;
        };
        self.sync.refusals = parse_refusals(&list);
    }

    pub(super) fn auto_refresh_job(&self) -> Option<(Arc<dyn EngineClient>, Arc<dyn Host>)> {
        // Nothing is read before the person starts the first sync or while the folder is disabled.
        if self.closed
            || !self.auth.signed_in
            || self.busy
            || self.transfers.prefs.paused
            || !self.settings.onboarded
            || self.sync.folder_enabled == Some(false)
        {
            return None;
        }
        Some((self.bridge.clone()?, self.host.clone()))
    }

    pub(super) fn watch_read(&self, first: bool, cx: &mut Context<Self>) {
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
                        call(engine.as_ref(), "progress", json!({}))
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
                        this.sync.reading_items = items;
                        this.sync.reading_total = total;
                        if items > 0 {
                            let formatted = group_thousands(items);
                            this.status = Status::info(if total > 0 {
                                let shown_total = total.max(items);
                                let pct = ((items as f64 / shown_total as f64) * 100.0).clamp(1.0, 99.0).round() as u64;
                                let formatted_total = group_thousands(shown_total);
                                if first {
                                    t!(
                                        "status.first_read_progress_total",
                                        items = formatted,
                                        total = formatted_total,
                                        pct = pct
                                    )
                                } else {
                                    t!(
                                        "status.reading_progress_total",
                                        items = formatted,
                                        total = formatted_total,
                                        pct = pct
                                    )
                                }
                            } else if first {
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
                if this.sync.reading_items > 0 || this.sync.reading_total > 0 {
                    this.sync.reading_items = 0;
                    this.sync.reading_total = 0;
                    cx.notify();
                }
            });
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
                let usage = if enabled { host.local_disk_usage() } else { Some((0, 0)) };
                Ok(usage)
            },
            move |this, usage| {
                this.sync.folder_enabled = this.host.folder_enabled().or(Some(enabled));
                if enabled && matches!(this.migration.profiles.step, super::profiles::Step::Inactive) {
                    this.migration.profiles.step = super::profiles::Step::Open;
                }
                this.storage.disk_usage = match usage {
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

    /// Unified progress view for any active sync operation on this account
    /// (bulk Download all, Free up space, file transfers, file-list read, or other busy task).
    pub fn sync_overview(&self) -> Option<SyncOverview> {
        use bd_activity::Kind;
        let account_tasks: Vec<&bd_activity::Running> = self
            .sync
            .activity
            .running
            .iter()
            .filter(|task| super::types::task_belongs_to_account(task, self.auth.data_path.as_ref()))
            .collect();
        let file_tasks: Vec<&bd_activity::Running> =
            account_tasks.iter().copied().filter(|t| t.kind != Kind::Read).collect();
        let read_task = account_tasks.iter().copied().find(|t| t.kind == Kind::Read);

        if self.storage.downloading_all {
            let snap = &self.storage.op_progress;
            let pct = snap.percent();
            let base_title = if self.storage.cancelling_download_all {
                t!("status.cancelling_download_all")
            } else {
                t!("status.downloading_all")
            };
            let title: SharedString = if !self.storage.cancelling_download_all && !snap.current_name.is_empty() {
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
            let sidebar_label: SharedString = if self.storage.cancelling_download_all {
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

        if self.storage.freeing_space {
            let snap = &self.storage.op_progress;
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
            let pct =
                (total_bytes > 0).then(|| ((done_bytes as f64 / total_bytes as f64) * 100.0).clamp(0.0, 100.0) as f32);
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
                (1, Some(p)) => t!("sync.sidebar_one_pct", pct = format!("{p:.0}%")).into_owned().into(),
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

        let read_items = read_task.map(|r| r.done).unwrap_or(self.sync.reading_items);
        let read_total = read_task
            .map(|r| r.total)
            .filter(|&t| t > 0)
            .or_else(|| (self.sync.reading_total > 0).then_some(self.sync.reading_total))
            .unwrap_or(0);
        if read_task.is_some() || self.sync.reading_items > 0 {
            let shown_total = read_total.max(read_items);
            let pct = (read_total > 0 && read_items > 0)
                .then(|| ((read_items as f64 / shown_total as f64) * 100.0).clamp(1.0, 99.0) as f32);
            let title: SharedString = match (self.auth.library, read_items > 0) {
                (true, true) => t!("sync.progress_reading_sharepoint", items = group_thousands(read_items))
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
            let sidebar_label: SharedString = match (pct, read_items > 0) {
                (Some(p), _) => t!("sync.sidebar_reading_pct", pct = format!("{p:.0}%"))
                    .into_owned()
                    .into(),
                (None, true) => t!("sync.sidebar_reading_items", items = group_thousands(read_items))
                    .into_owned()
                    .into(),
                (None, false) => t!("sync.sidebar_reading").into_owned().into(),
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

    pub fn local_path(&self, what: &str) -> Option<std::path::PathBuf> {
        resolve_local_path(self.host.folder_path(), what)
    }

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
                .background_spawn(async move { call(bridge.as_ref(), "web_url", json!({ "path": req_path })) })
                .await;
            let _ = this.update(cx, |this, cx| match reply {
                Ok(reply) => match reply["url"].as_str().filter(|u| super::is_safe_https_url(u)) {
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
                .background_spawn(async move { call(bridge.as_ref(), op, json!({ "path": path })) })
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
            if super::is_safe_https_url(&url) {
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

    pub fn open_folder(&mut self, cx: &mut Context<Self>) {
        if self.host.open_folder() {
            return;
        }
        if let Some(folder) = self.host.folder_path() {
            cx.open_with_system(&folder);
        }
    }

    /// Refreshes the cached visible total item count (`files + subfolders`) off the UI thread.
    pub fn refresh_total_items(&mut self, cx: &mut Context<Self>) {
        if self.closed || !self.auth.signed_in || self.sync.total_items_in_flight {
            return;
        }
        let Some(bridge) = self.bridge.clone() else {
            return;
        };
        self.sync.total_items_in_flight = true;
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let total = cx
                .background_spawn(async move { read_total_items_via_bridge(bridge.as_ref()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.sync.total_items_in_flight = false;
                if let Some(count) = total {
                    if this.sync.total_items != Some(count) {
                        this.sync.total_items = Some(count);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if !self.auth.signed_in || !self.settings.onboarded || self.transfers.prefs.paused || self.busy {
            return;
        }
        self.watch_read(false, cx);
        self.run(
            t!("status.reading").into_owned(),
            cx,
            |bridge, host| {
                let engine = engine(bridge)?;
                let read = read_remote(engine.as_ref(), host.as_ref())?;
                let total = read_total_items_via_bridge(engine.as_ref());
                Ok((read, total))
            },
            |this, (read, total)| {
                this.sync.last_sync = Some(now());
                if let Some(count) = total {
                    this.sync.total_items = Some(count);
                }
                read_summary(read)
            },
        );
    }

    pub fn clear_refusals(&mut self, cx: &mut Context<Self>) {
        if let Some(bridge) = &self.bridge {
            let _ = call(bridge.as_ref(), "clear_refusals", json!({}));
        }
        self.sync.refusals.clear();
        self.sync.last_refusal_sig = None;
        self.update_menu();
        cx.notify();
    }
}

pub(super) fn resolve_local_path(base: Option<std::path::PathBuf>, what: &str) -> Option<std::path::PathBuf> {
    let base = base?;
    bd_model::names::safe_join(&base, what)
}
