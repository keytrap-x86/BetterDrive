//! Authentication, sign-in/sign-out, and account metadata loading.

use gpui_kit::{AppContext as _, AsyncApp, ClipboardItem, Context, WeakEntity};
use rust_i18n::t;
use serde_json::{json, Value};

use super::engine::{call, call_detailed, engine, EngineClient};
use super::sync::read_remote;
use super::types::read_summary;
use super::{Account, AppState, FolderList, Status};

/// After a sign-in: if another account of this computer is the same one,
/// signs out again and says so.
fn refuse_duplicate(bridge: &dyn EngineClient) -> Result<(), String> {
    let Some(own) = bridge.data_dir().map(std::path::Path::to_path_buf) else {
        return Ok(());
    };
    // A SharePoint library intentionally shares its Microsoft account with its owning OneDrive profile.
    if bd_ffi::library::load(&own).is_some() {
        return Ok(());
    }
    let Ok(account) = call(bridge, "account", json!({})) else {
        return Ok(());
    };
    let email = account["email"].as_str().unwrap_or_default().to_lowercase();
    let known = |dir: &std::path::PathBuf| {
        std::fs::read(dir.join("account.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|other| other["email"].as_str().unwrap_or_default().to_lowercase() == email)
            && dir.join("token.json").exists()
            && bd_ffi::library::load(dir).is_none()
    };
    let twice = !email.is_empty()
        && bd_ffi::profiles::all(&bd_ffi::profiles::shared_dir(&own))
            .iter()
            .any(|dir| *dir != own && known(dir));
    if twice {
        let _ = call(bridge, "sign_out", json!({}));
        return Err(t!("error.account_twice", account = email).into_owned());
    }
    Ok(())
}

impl AppState {
    pub(crate) fn check_recovered_auth(&mut self, cx: &mut Context<Self>) {
        if self.auth.signed_in || self.busy || self.auth.unlinked || !self.settings.onboarded {
            return;
        }
        let Some(bridge) = self.bridge.clone() else {
            return;
        };
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let recovered = cx
                .background_spawn(async move {
                    call(bridge.as_ref(), "status", json!({})).ok().is_some_and(|reply| {
                        reply["signedIn"].as_bool().unwrap_or(false) && reply["ready"].as_bool().unwrap_or(false)
                    })
                })
                .await;
            if recovered {
                let _ = this.update(cx, |this, cx| {
                    if !this.auth.signed_in && !this.auth.unlinked {
                        this.auth.signed_in = true;
                        this.status = this.idle_status();
                        this.update_menu();
                        this.load_account(cx);
                        this.refresh_total_items(cx);
                        if !this.transfers.prefs.paused && !this.busy {
                            this.refresh(cx);
                        }
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub fn cancel_sign_in(&mut self, cx: &mut Context<Self>) {
        if self.auth.login_code.is_none() && self.auth.login_uri.is_none() && !self.busy {
            return;
        }
        self.auth.login_gen = self.auth.login_gen.wrapping_add(1);
        self.busy = false;
        self.auth.login_code = None;
        self.auth.login_uri = None;
        self.status = self.idle_status();
        self.update_menu();
        if let Some(bridge) = self.bridge.clone() {
            cx.background_spawn(async move {
                let _ = call(bridge.as_ref(), "login_cancel", json!({}));
            })
            .detach();
        }
        cx.notify();
    }

    /// Synchronously cancels any active sign-in and drops the engine bridge so
    /// SQLite handles close before the account profile directory is deleted.
    pub(crate) fn close_for_forget(&mut self, cx: &mut Context<Self>) {
        self.closed = true;
        let had_login = self.auth.login_code.is_some() || self.auth.login_uri.is_some() || self.busy;
        self.auth.login_gen = self.auth.login_gen.wrapping_add(1);
        self.busy = false;
        self.auth.login_code = None;
        self.auth.login_uri = None;
        self.status = self.idle_status();
        self.update_menu();
        if let Some(bridge) = self.bridge.take() {
            if had_login {
                let _ = call(bridge.as_ref(), "login_cancel", json!({}));
            }
            drop(bridge);
        }
        cx.notify();
    }

    pub fn copy_login_code(&mut self, cx: &mut Context<Self>) {
        if let Some(code) = &self.auth.login_code {
            cx.write_to_clipboard(ClipboardItem::new_string(code.to_string()));
            self.tell(Status::info(t!("account.code_copied")), cx);
        }
    }

    pub fn open_login_page(&self, cx: &mut Context<Self>) {
        let uri = self
            .auth
            .login_uri
            .as_deref()
            .filter(|u| !u.is_empty())
            .unwrap_or("https://microsoft.com/devicelogin");
        cx.open_url(uri);
    }

    /// Best human-readable identifier of the Microsoft account expected for this space.
    fn sign_in_account_label(&self) -> Option<String> {
        if let Some(email) = self
            .auth
            .account
            .as_ref()
            .map(|a| a.email.trim())
            .filter(|e| !e.is_empty())
        {
            return Some(email.to_owned());
        }
        if let Ok(dir) = self.host.data_dir() {
            if let Some(lib) = bd_ffi::library::load(&dir) {
                if !lib.email.trim().is_empty() {
                    return Some(lib.email);
                }
            }
        }
        self.auth
            .account
            .as_ref()
            .map(|a| a.name.trim())
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
    }

    /// Returns the preferred OAuth `login_hint` for this account (explicit hint,
    /// signed-in account email, or single detected OneDrive account email).
    pub fn preferred_login_hint(&self) -> Option<String> {
        if let Some(hint) = self.auth.login_hint.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(hint.to_owned());
        }
        if let Some(email) = self
            .auth
            .account
            .as_ref()
            .map(|a| a.email.trim())
            .filter(|e| !e.is_empty())
        {
            return Some(email.to_owned());
        }
        if let Some(found) = &self.migration.onedrive {
            if found.accounts.len() == 1 && !found.accounts[0].trim().is_empty() {
                return Some(found.accounts[0].trim().to_owned());
            }
        }
        None
    }

    /// Browser PKCE sign-in (falling back to device code if loopback binding is unavailable),
    /// pre-filling `login_hint` when a detected OneDrive account email is known.
    pub fn sign_in(&mut self, cx: &mut Context<Self>) {
        let hint = self.preferred_login_hint();
        self.sign_in_with_options(None, None, hint.as_deref(), cx);
    }

    /// Browser PKCE sign-in forcing `prompt=select_account` (no `login_hint`) so the user
    /// can choose a different Microsoft account.
    pub fn sign_in_different_account(&mut self, cx: &mut Context<Self>) {
        self.sign_in_with_options(None, None, None, cx);
    }

    /// Explicit device-code sign-in fallback for restricted networks or locked-down browsers.
    pub fn sign_in_with_device_code(&mut self, cx: &mut Context<Self>) {
        let hint = self.preferred_login_hint();
        self.sign_in_with_options(None, Some("device_code"), hint.as_deref(), cx);
    }

    /// Sign-in requesting optional custom OAuth scopes (e.g. incremental SharePoint consent).
    pub fn sign_in_with_scopes(&mut self, scopes: Option<&str>, cx: &mut Context<Self>) {
        let hint = self.preferred_login_hint();
        self.sign_in_with_options(scopes, None, hint.as_deref(), cx);
    }

    /// Sign-in requesting optional custom OAuth scopes and optional `login_hint`.
    pub fn sign_in_with_hint(&mut self, scopes: Option<&str>, login_hint: Option<&str>, cx: &mut Context<Self>) {
        self.sign_in_with_options(scopes, None, login_hint, cx);
    }

    fn sign_in_with_options(
        &mut self,
        scopes: Option<&str>,
        mode: Option<&str>,
        login_hint: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let client_id = self.host.client_id();
        let Some(bridge) = self.bridge.clone() else {
            // Demo mode: advance immediately into the guided wizard without network I/O.
            self.auth.signed_in = true;
            self.status = Status::info(t!("status.connected"));
            cx.notify();
            return;
        };
        if client_id.is_empty() {
            self.status = Status::error(t!("error.no_client_id"));
            cx.notify();
            return;
        }
        if self.busy {
            return;
        }
        self.auth.login_gen = self.auth.login_gen.wrapping_add(1);
        let gen = self.auth.login_gen;
        self.busy = true;
        self.auth.login_code = None;
        self.auth.login_uri = None;
        self.status = Status::info(t!("status.requesting_code"));
        cx.notify();
        let host = self.host.clone();
        let scopes = scopes.map(str::to_owned);
        let login_hint = login_hint.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let mode = mode.map(str::to_owned);
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let engine = bridge.clone();
            let mut params = json!({ "client_id": client_id });
            if let Some(s) = scopes {
                params["scopes"] = json!(s);
            }
            if let Some(h) = login_hint {
                params["login_hint"] = json!(h);
            }
            if let Some(m) = mode {
                params["mode"] = json!(m);
            }
            let begin = cx
                .background_spawn(async move {
                    call_detailed(engine.as_ref(), "login_begin", params)
                        .map_err(|(code, message)| format_sign_in_error(&code, &message))
                })
                .await;
            let mut restore_after_error = false;
            let outcome: Result<Option<(u64, u64)>, String> = match begin {
                Err(e) => Err(e),
                Ok(begin) => {
                    let code = begin["code"].as_str().unwrap_or("").to_string();
                    let uri = begin["uri"].as_str().unwrap_or("").to_string();
                    let reconnect_notice = this
                        .update(cx, |this, cx| {
                            if this.auth.login_gen != gen {
                                return None;
                            }
                            if !code.is_empty() {
                                cx.write_to_clipboard(ClipboardItem::new_string(code.clone()));
                            }
                            if !uri.is_empty() {
                                cx.open_url(&uri);
                            }
                            this.auth.login_uri = (!uri.is_empty()).then(|| uri.into());
                            if !code.is_empty() {
                                this.auth.login_code = Some(code.clone().into());
                                this.status = Status::info(t!("status.enter_code", code = code));
                            } else {
                                this.auth.login_code = None;
                                this.status = Status::info(t!("status.waiting_browser"));
                            }
                            let toast = if this.settings.onboarded && this.auth.login_uri.is_some() {
                                let title = t!("notify.reconnect_title").into_owned();
                                let body = match (this.sign_in_account_label(), code.is_empty()) {
                                    (Some(account), true) => {
                                        t!("notify.reconnect_body_account", account = account).into_owned()
                                    }
                                    (Some(account), false) => {
                                        t!("notify.reconnect_body_code", account = account, code = code).into_owned()
                                    }
                                    (None, _) => t!("notify.reconnect_body").into_owned(),
                                };
                                Some((title, body))
                            } else {
                                None
                            };
                            cx.notify();
                            Some(toast)
                        })
                        .ok()
                        .flatten();
                    let Some(reconnect_notice) = reconnect_notice else {
                        return;
                    };
                    if let Some((title, body)) = reconnect_notice {
                        let notify_host = host.clone();
                        cx.background_spawn(async move {
                            notify_host.notify(&title, &body);
                        })
                        .detach();
                    }
                    let engine = bridge.clone();
                    let finish = cx
                        .background_spawn(async move {
                            call_detailed(engine.as_ref(), "login_finish", json!({}))
                                .map_err(|(code, message)| format_sign_in_error(&code, &message))
                        })
                        .await;
                    let still_active = this.update(cx, |this, _| this.auth.login_gen == gen).unwrap_or(false);
                    if !still_active {
                        return;
                    }
                    let browser_completed = finish.is_ok();
                    // The same account twice would be one folder served twice.
                    let finish = match finish {
                        Ok(reply) => {
                            let engine = bridge.clone();
                            cx.background_spawn(async move { refuse_duplicate(engine.as_ref()).map(|()| reply) })
                                .await
                        }
                        failed => failed,
                    };
                    match finish {
                        Err(e) => {
                            restore_after_error = browser_completed;
                            Err(e)
                        }
                        Ok(_) => {
                            // During the first-run setup nothing is read yet:
                            // the person starts the first sync themselves.
                            let read_now = this
                                .update(cx, |this, cx| {
                                    if this.auth.login_gen != gen {
                                        return None;
                                    }
                                    this.auth.login_code = None;
                                    this.auth.login_uri = None;
                                    this.auth.signed_in = true;
                                    this.auth.sign_in_seq = this.auth.sign_in_seq.wrapping_add(1);
                                    let read_now = this.settings.onboarded;
                                    if read_now {
                                        this.status = Status::info(t!("status.first_read"));
                                        this.watch_read(true, cx);
                                    }
                                    cx.notify();
                                    Some(read_now)
                                })
                                .ok()
                                .flatten();
                            let Some(read_now) = read_now else { return };
                            cx.update(crate::show_window);
                            if read_now {
                                let engine = bridge.clone();
                                cx.background_spawn(
                                    async move { read_remote(engine.as_ref(), host.as_ref()).map(Some) },
                                )
                                .await
                            } else {
                                Ok(None)
                            }
                        }
                    }
                }
            };
            let updated = this
                .update(cx, |this, cx| {
                    if this.auth.login_gen != gen {
                        return false;
                    }
                    this.busy = false;
                    this.auth.login_code = None;
                    this.auth.login_uri = None;
                    this.status = match outcome {
                        Ok(Some(read)) => Status::info(t!("status.signed_in", summary = read_summary(read))),
                        Ok(None) => Status::info(t!("status.connected")),
                        Err(e) => Status::error(e),
                    };
                    this.load_account(cx);
                    if this.auth.signed_in {
                        this.refresh_total_items(cx);
                    }
                    this.update_menu();
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if updated && restore_after_error {
                cx.update(crate::show_window);
            }
        })
        .detach();
    }

    pub fn load_account(&mut self, cx: &mut Context<Self>) {
        let Some(bridge) = self.bridge.clone() else { return };
        if !self.auth.signed_in {
            return;
        }
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let reply = cx
                .background_spawn(async move { call(bridge.as_ref(), "account", json!({})) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(account) = reply.ok().as_ref().and_then(Account::from_json) {
                    this.auth.account = Some(account);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn sign_out(&mut self, cx: &mut Context<Self>) {
        if self.bridge.is_none() {
            self.auth.signed_in = false;
            self.settings.onboarded = false;
            cx.notify();
            return;
        }
        let had_folder = self.sync.folder_enabled == Some(true);
        self.run(
            t!("status.unlinking").into_owned(),
            cx,
            move |bridge, host| {
                host.ensure_can_disconnect()?;
                // Propagate an error when an active folder could not be removed;
                // when no folder was enabled, nothing needs to be removed.
                if had_folder {
                    host.set_folder(false)?;
                } else {
                    let _ = host.set_folder(false);
                }
                call(engine(bridge)?.as_ref(), "sign_out", json!({})).map(|_| ())
            },
            |this, ()| {
                this.auth.signed_in = false;
                this.auth.account = None;
                this.transfers.top_folders = FolderList::Idle;
                this.sync.last_sync = None;
                this.sync.total_items = None;
                this.sync.refusals.clear();
                this.sync.last_refusal_sig = None;
                this.sync.folder_enabled = this.host.folder_enabled().or(Some(false));
                let was_onboarded = this.settings.onboarded;
                this.settings.onboarded = false;
                this.settings.save();
                this.auth.unlinked = was_onboarded;
                t!("status.not_connected").into_owned()
            },
        );
    }
}

/// Maps structured `bd-ffi` / Entra ID rejection codes into actionable, localized
/// guidance in English or French instead of raw OAuth error payloads.
pub(crate) fn format_sign_in_error(code: &str, raw_message: &str) -> String {
    let locale = rust_i18n::locale();
    format_sign_in_error_in_locale(code, raw_message, &locale)
}

pub(super) fn format_sign_in_error_in_locale(code: &str, raw_message: &str, locale: &str) -> String {
    match code {
        "profile_account" => t!("profile.wrong_drive", locale = locale).into_owned(),
        "profile_busy" => t!("profile.busy", locale = locale).into_owned(),
        "auth_admin_consent" => t!("error.auth_admin_consent", locale = locale).into_owned(),
        "auth_conditional_access" => t!("error.auth_conditional_access", locale = locale).into_owned(),
        "auth_unauthorized_client" => t!("error.auth_unauthorized_client", locale = locale).into_owned(),
        "auth_access_denied" => t!("error.auth_access_denied", locale = locale).into_owned(),
        "auth_expired" => t!("error.auth_expired", locale = locale).into_owned(),
        "auth_rejected" => t!("error.auth_rejected", locale = locale, detail = raw_message).into_owned(),
        _ => match bd_auth::classify_rejection(code, raw_message) {
            bd_auth::AuthRejectionKind::AdminConsentRequired => {
                t!("error.auth_admin_consent", locale = locale).into_owned()
            }
            bd_auth::AuthRejectionKind::ConditionalAccess => {
                t!("error.auth_conditional_access", locale = locale).into_owned()
            }
            bd_auth::AuthRejectionKind::UnauthorizedClient => {
                t!("error.auth_unauthorized_client", locale = locale).into_owned()
            }
            bd_auth::AuthRejectionKind::AccessDenied => t!("error.auth_access_denied", locale = locale).into_owned(),
            bd_auth::AuthRejectionKind::Expired => t!("error.auth_expired", locale = locale).into_owned(),
            bd_auth::AuthRejectionKind::Other => raw_message.to_owned(),
        },
    }
}
