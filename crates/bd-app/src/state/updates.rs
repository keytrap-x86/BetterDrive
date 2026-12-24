//! App update checking and installation.

use std::time::Duration;

use gpui_kit::{AppContext as _, AsyncApp, Context, WeakEntity};
use rust_i18n::t;
use serde_json::json;

use super::engine::call;
use super::{AppState, Status};

impl AppState {
    pub fn is_checking_updates(&self) -> bool {
        self.updates.checking_updates
    }

    pub fn can_expedite_update(&self) -> bool {
        self.updates.updating && !self.updates.update_asked
    }

    pub fn is_installing_update(&self) -> bool {
        self.updates.updating && self.updates.update_asked
    }

    pub fn check_updates(&mut self, cx: &mut Context<Self>) {
        if self.host.updates_available() {
            self.host.check_updates();
        } else if self.host.manual_updates() {
            if self.updates.updating {
                // Expedite an already-downloaded update that is waiting for idle transfers.
                self.updates.update_asked = true;
                cx.notify();
            } else {
                self.look_for_update(true, cx);
            }
        }
    }

    /// Looks at the project's releases for a newer version. `asked`: the
    /// person clicked, so the answer is shown either way and the page opens.
    pub(super) fn look_for_update(&mut self, asked: bool, cx: &mut Context<Self>) {
        let Some(bridge) = self.bridge.clone() else { return };
        if self.updates.checking_updates {
            if asked {
                self.updates.update_asked = true;
            }
            return;
        }
        self.updates.checking_updates = true;
        if asked {
            // A download already under way is installed without waiting.
            self.updates.update_asked = true;
            if !self.updates.updating {
                self.updates.update_note = Some(Status::info(t!("status.update_checking")));
            }
            cx.notify();
        }
        // `BD_VERSION=0.1.0` makes this copy take itself for an older one,
        // to try an update without waiting for the next release.
        let current = std::env::var("BD_VERSION").unwrap_or_else(|_| self.updates.version.to_string());
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let reply = cx
                .background_spawn(async move {
                    call(bridge.as_ref(), "latest_release", json!({ "repo": crate::REPOSITORY }))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.updates.checking_updates = false;
                match reply {
                    Ok(release) => {
                        let version = release["version"].as_str().unwrap_or_default().to_string();
                        if bd_ffi::is_newer(&version, &current) {
                            let line = t!("status.update_available", version = version).into_owned();
                            // The file this copy can install by itself, with
                            // the checksum and detached Ed25519 signature its
                            // release publishes. If the release lacks a `.sig`
                            // asset, skip automatic installation and fall back
                            // to manual notification.
                            let file = this
                                .host
                                .update_file()
                                .and_then(|ending| select_update_asset(&release, ending));
                            this.updates.new_version = Some(version.clone().into());
                            match file {
                                Some(file) => this.install_update(version, file, asked, cx),
                                None => {
                                    if asked {
                                        if let Some(page) =
                                            release["page"].as_str().filter(|u| super::is_safe_https_url(u))
                                        {
                                            cx.open_url(page);
                                        }
                                    } else {
                                        this.host.notify("BetterDrive", &line);
                                    }
                                    this.updates.update_note = Some(Status::info(line.clone()));
                                    if !this.busy {
                                        this.status = Status::info(line);
                                    }
                                }
                            }
                        } else if asked {
                            let note = t!("status.up_to_date").into_owned();
                            if !crate::is_window_open() {
                                this.host.notify("BetterDrive", &note);
                            }
                            this.updates.update_note = Some(Status::info(note));
                        }
                    }
                    Err(e) if asked => {
                        if !crate::is_window_open() {
                            this.host.notify("BetterDrive", &e);
                        }
                        this.updates.update_note = Some(Status::error(e));
                    }
                    Err(_) => {}
                }
                if !this.updates.updating {
                    this.updates.update_asked = false;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Downloads the new version, checks it, then installs it and restarts
    /// the app. Not asked for by a click: waits until nothing is in progress.
    fn install_update(&mut self, version: String, asset: UpdateAsset, asked: bool, cx: &mut Context<Self>) {
        let Some(bridge) = self.bridge.clone() else { return };
        if self.updates.updating {
            return;
        }
        self.updates.updating = true;
        self.updates.update_asked |= asked;
        self.updates.update_note = Some(Status::info(t!("status.update_downloading", version = version.clone())));
        cx.notify();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let request = json!({
                "repo": crate::REPOSITORY,
                "name": asset.name,
                "url": asset.url,
                "digest": asset.digest,
                "sig_url": asset.sig_url,
            });
            let downloaded = cx
                .background_spawn(async move { call(bridge.as_ref(), "download_update", request) })
                .await
                .and_then(|reply| {
                    reply["path"]
                        .as_str()
                        .map(std::path::PathBuf::from)
                        .ok_or_else(|| t!("error.engine_unavailable").into_owned())
                });
            // Transfers in progress are left to finish, for up to an hour.
            // Never force-quit mid-transfer if the user did not explicitly ask to install now.
            if downloaded.is_ok() {
                let mut ready_to_install = false;
                for _ in 0..360 {
                    let quiet = bd_activity::snapshot().running.is_empty();
                    let go = this
                        .update(cx, |this, cx| {
                            if this.updates.update_asked || (quiet && !this.busy) {
                                return true;
                            }
                            let waiting = t!("status.update_waiting", version = version.clone());
                            this.updates.update_note = Some(Status::info(waiting));
                            cx.notify();
                            false
                        })
                        .unwrap_or(false);
                    if go {
                        ready_to_install = true;
                        break;
                    }
                    cx.background_executor().timer(Duration::from_secs(10)).await;
                }
                if !ready_to_install {
                    let _ = this.update(cx, |this, cx| {
                        this.updates.updating = false;
                        this.updates.update_asked = false;
                        this.updates.update_note =
                            Some(Status::info(t!("status.update_ready_manual", version = version)));
                        cx.notify();
                    });
                    return;
                }
            }
            let host = this.update(cx, |this, _| this.host.clone()).ok();
            let installed = match (downloaded, host) {
                (Ok(file), Some(host)) => cx.background_spawn(async move { host.install_update(&file) }).await,
                (Err(e), _) => Err(e),
                (Ok(_), None) => return,
            };
            let _ = this.update(cx, |this, cx| match installed {
                Ok(()) => {
                    let line = t!("status.update_installing", version = version).into_owned();
                    this.host.notify("BetterDrive", &line);
                    this.updates.update_note = Some(Status::info(line.clone()));
                    this.status = Status::info(line);
                    cx.notify();
                    cx.quit();
                }
                Err(e) => {
                    this.updates.updating = false;
                    this.updates.update_asked = false;
                    this.updates.update_note = Some(Status::error(e));
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UpdateAsset {
    pub(super) name: String,
    pub(super) url: String,
    pub(super) digest: String,
    pub(super) sig_url: String,
}

/// Finds the release asset matching `ending` together with its detached
/// `<name>.sig` Ed25519 signature asset. Returns `None` if either asset or
/// required metadata is missing so callers fall back to manual notification.
pub(super) fn select_update_asset(release: &serde_json::Value, ending: &str) -> Option<UpdateAsset> {
    let assets = release["assets"].as_array()?;
    let asset = assets.iter().find(|a| {
        a["name"]
            .as_str()
            .is_some_and(|name| name.to_lowercase().ends_with(ending))
    })?;
    let name = asset["name"].as_str().filter(|s| !s.is_empty())?;
    let url = asset["url"].as_str().filter(|s| !s.is_empty())?;
    let digest = asset["digest"].as_str().filter(|s| !s.is_empty())?;
    let sig_name = format!("{name}.sig");
    let sig_asset = assets
        .iter()
        .find(|a| a["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(&sig_name)))?;
    let sig_url = sig_asset["url"].as_str().filter(|s| !s.is_empty())?;
    Some(UpdateAsset {
        name: name.to_owned(),
        url: url.to_owned(),
        digest: digest.to_owned(),
        sig_url: sig_url.to_owned(),
    })
}
