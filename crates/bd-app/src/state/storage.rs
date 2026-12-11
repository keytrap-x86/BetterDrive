//! Local storage usage, pre-flight download estimates, Download all, and Free up space.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{AppContext as _, AsyncApp, Context, WeakEntity};
use rust_i18n::t;
use serde_json::json;

use crate::host::{TaskProgress, TaskProgressSnapshot};

use super::engine::call;
use super::types::human_size;
use super::{AppState, DiskUsage, DownloadCheck, DownloadEstimate, Status};

const DISK_USAGE_AUTO_COOLDOWN: Duration = Duration::from_secs(30);

pub(super) fn should_auto_refresh_disk_usage(
    window_open: bool,
    in_flight: bool,
    last_completed: Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    if !window_open || in_flight {
        return false;
    }
    last_completed.is_none_or(|at| now.saturating_duration_since(at) >= DISK_USAGE_AUTO_COOLDOWN)
}

impl AppState {
    pub fn refresh_disk_usage_throttled(&mut self, cx: &mut Context<Self>) {
        if !should_auto_refresh_disk_usage(
            crate::is_window_open(),
            self.storage.disk_usage_in_flight,
            self.storage.last_disk_usage_at,
            std::time::Instant::now(),
        ) {
            return;
        }
        self.refresh_disk_usage(cx);
    }

    pub fn refresh_disk_usage(&mut self, cx: &mut Context<Self>) {
        if self.bridge.is_none() || self.storage.disk_usage_in_flight {
            return;
        }
        self.storage.disk_usage_gen = self.storage.disk_usage_gen.wrapping_add(1);
        let gen = self.storage.disk_usage_gen;
        if self.sync.folder_enabled == Some(false) {
            self.storage.disk_usage = DiskUsage::Ready { files: 0, bytes: 0 };
            self.storage.last_disk_usage_at = Some(std::time::Instant::now());
            cx.notify();
            return;
        }
        self.storage.disk_usage_in_flight = true;
        if matches!(self.storage.disk_usage, DiskUsage::Idle | DiskUsage::Unavailable) {
            self.storage.disk_usage = DiskUsage::Loading;
            cx.notify();
        }
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let measured = cx.background_spawn(async move { host.local_disk_usage() }).await;
            let _ = this.update(cx, |this, cx| {
                this.storage.disk_usage_in_flight = false;
                this.storage.last_disk_usage_at = Some(std::time::Instant::now());
                if this.storage.disk_usage_gen == gen {
                    this.storage.disk_usage = match measured {
                        Some((files, bytes)) => DiskUsage::Ready { files, bytes },
                        None => DiskUsage::Unavailable,
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn free_space(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (total_files, total_bytes) = match self.storage.disk_usage {
            DiskUsage::Ready { files, bytes } => (files, bytes),
            _ => (0, 0),
        };
        let progress = Arc::new(TaskProgress::with_totals(total_files, total_bytes));
        self.busy = true;
        self.storage.freeing_space = true;
        self.storage.op_progress = progress.snapshot();
        self.status = Status::info(t!("status.freeing"));
        cx.notify();

        let host = self.host.clone();
        let progress_poll = progress.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
            cx.background_executor().timer(Duration::from_millis(180)).await;
            let snap = progress_poll.snapshot();
            let keep_going = this
                .update(cx, |this, cx| {
                    if !this.storage.freeing_space {
                        return false;
                    }
                    if this.storage.op_progress != snap {
                        this.storage.op_progress = snap;
                        this.update_menu();
                        cx.notify();
                    }
                    true
                })
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        })
        .detach();

        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = cx
                .background_spawn(async move {
                    let bytes = host.free_space(&progress);
                    let usage = host.local_disk_usage();
                    (bytes, usage)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.storage.freeing_space = false;
                this.storage.op_progress = TaskProgressSnapshot::default();
                let (res, usage) = result;
                if let Some((files, used)) = usage {
                    this.storage.disk_usage = DiskUsage::Ready { files, bytes: used };
                }
                this.status = match res {
                    Ok(bytes) => Status::info(t!("status.freed", size = human_size(bytes))),
                    Err(e) => Status::error(e),
                };
                this.update_menu();
                cx.notify();
            });
        })
        .detach();
    }

    /// Checks total drive file size (respecting hidden folders) against available disk space
    /// before the user confirms "Download all".
    pub fn check_download_all(&mut self, cx: &mut Context<Self>) {
        self.storage.download_check_gen = self.storage.download_check_gen.wrapping_add(1);
        let gen = self.storage.download_check_gen;
        self.storage.download_check = DownloadCheck::Loading;
        cx.notify();
        let bridge = self.bridge.clone();
        let host = self.host.clone();
        let quota_fallback = self.auth.account.as_ref().map(|a| a.quota_used).unwrap_or(0);
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let estimate = cx
                .background_spawn(async move {
                    let (mut file_count, mut total_bytes) = bridge
                        .as_ref()
                        .and_then(|b| call(b.as_ref(), "drive_stats", json!({})).ok())
                        .map(|reply| {
                            (
                                reply["files"].as_u64().unwrap_or(0),
                                reply["bytes"].as_u64().unwrap_or(0),
                            )
                        })
                        .unwrap_or((0, 0));
                    if total_bytes == 0 && file_count == 0 && quota_fallback > 0 {
                        total_bytes = quota_fallback;
                        file_count = 0;
                    }
                    let disk_free = host.available_disk_space();
                    DownloadEstimate {
                        total_bytes,
                        file_count,
                        disk_free,
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.storage.download_check_gen == gen {
                    this.storage.download_check = DownloadCheck::Ready(estimate);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn clear_download_check(&mut self, cx: &mut Context<Self>) {
        self.storage.download_check_gen = self.storage.download_check_gen.wrapping_add(1);
        if self.storage.download_check != DownloadCheck::Idle {
            self.storage.download_check = DownloadCheck::Idle;
            cx.notify();
        }
    }

    pub fn download_all(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (init_files, init_bytes) = match &self.storage.download_check {
            DownloadCheck::Ready(est) => (est.file_count, est.total_bytes),
            _ => (0, self.auth.account.as_ref().map(|a| a.quota_used).unwrap_or(0)),
        };
        self.storage.download_check_gen = self.storage.download_check_gen.wrapping_add(1);
        self.storage.download_check = DownloadCheck::Idle;
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(TaskProgress::with_totals(init_files, init_bytes));
        self.busy = true;
        self.storage.downloading_all = true;
        self.storage.cancelling_download_all = false;
        self.storage.download_all_cancel = Some(cancel.clone());
        self.storage.op_progress = progress.snapshot();
        self.status = Status::info(t!("status.downloading_all"));
        cx.notify();

        let progress_poll = progress.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
            cx.background_executor().timer(Duration::from_millis(180)).await;
            let snap = progress_poll.snapshot();
            let keep_going = this
                .update(cx, |this, cx| {
                    if !this.storage.downloading_all {
                        return false;
                    }
                    if this.storage.op_progress != snap {
                        this.storage.op_progress = snap;
                        this.update_menu();
                        cx.notify();
                    }
                    true
                })
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        })
        .detach();

        let host = self.host.clone();
        let bridge = self.bridge.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let cancel_bg = cancel.clone();
            let result = cx
                .background_spawn(async move {
                    if init_files == 0 && init_bytes == 0 {
                        if let Some(reply) = bridge
                            .as_ref()
                            .and_then(|b| call(b.as_ref(), "drive_stats", json!({})).ok())
                        {
                            progress.set_totals(
                                reply["files"].as_u64().unwrap_or(0),
                                reply["bytes"].as_u64().unwrap_or(0),
                            );
                        }
                    }
                    let res = host.download_all(&cancel_bg, &progress);
                    let usage = host.local_disk_usage();
                    (res, usage)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let cancelled = cancel.load(Ordering::Relaxed);
                this.busy = false;
                this.storage.downloading_all = false;
                this.storage.cancelling_download_all = false;
                this.storage.download_all_cancel = None;
                this.storage.op_progress = TaskProgressSnapshot::default();
                let (res, usage) = result;
                if let Some((files, used)) = usage {
                    this.storage.disk_usage = DiskUsage::Ready { files, bytes: used };
                }
                this.status = if cancelled {
                    Status::info(t!("status.download_all_cancelled"))
                } else {
                    match res {
                        Ok(bytes) => Status::info(t!("status.downloaded_all", size = human_size(bytes))),
                        Err(e) => Status::error(e),
                    }
                };
                this.update_menu();
                cx.notify();
            });
        })
        .detach();
    }

    /// Cancels an active "Download all" task promptly.
    pub fn cancel_download_all(&mut self, cx: &mut Context<Self>) {
        if let Some(cancel) = &self.storage.download_all_cancel {
            cancel.store(true, Ordering::Relaxed);
            self.storage.cancelling_download_all = true;
            self.status = Status::info(t!("status.cancelling_download_all"));
            self.update_menu();
            cx.notify();
        }
    }

    pub fn manage_storage(&self, cx: &mut Context<Self>) {
        cx.open_url("https://onedrive.live.com/?v=managestorage");
    }
}
