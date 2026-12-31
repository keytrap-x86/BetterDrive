//! Lazy input bindings, state/language synchronization, and navigation helpers.

use std::time::Instant;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{point, px, AppContext as _, Context, Entity, Window};
use rust_i18n::t;

use crate::state::AppState;

use super::components::{login_prompt, text, typed_limit};
use super::{MainView, Page, WizardStep};

impl MainView {
    pub(super) fn ensure_folder_name(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.inputs.folder_name {
            return input.clone();
        }
        let chosen = self
            .state
            .read(cx)
            .sync
            .folder_name
            .clone()
            .unwrap_or_else(|| "BetterDrive".into());
        let input = cx.new(|cx| InputState::new(window, cx).default_value(chosen));
        let sub = cx.subscribe_in(&input, window, |this, input, event: &InputEvent, _, cx| match event {
            InputEvent::Change => cx.notify(),
            InputEvent::PressEnter { .. } => {
                let can_rename = {
                    let s = this.state.read(cx);
                    !s.needs_setup() && s.sync.folder_enabled != Some(true)
                };
                if can_rename {
                    let typed = input.read(cx).value().trim().to_owned();
                    if !typed.is_empty() {
                        this.state.update(cx, |s, cx| s.rename_folder(typed, cx));
                    }
                }
            }
            _ => {}
        });
        self.inputs.folder_name = Some((input.clone(), sub));
        input
    }

    pub(super) fn ensure_exclusion(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.inputs.exclusion {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(text(t!("exclude.placeholder"))));
        let sub = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
            InputEvent::PressEnter { .. } => this.add_exclusion(window, cx),
            InputEvent::Change => cx.notify(),
            _ => {}
        });
        self.inputs.exclusion = Some((input.clone(), sub));
        input
    }

    pub(super) fn ensure_download_limit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.inputs.download_limit {
            return input.clone();
        }
        let limit = self.state.read(cx).transfers.prefs.download_limit_kbps;
        let initial = if limit > 0 {
            limit.to_string()
        } else {
            "1000".to_owned()
        };
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("1–10000000")
                .default_value(initial)
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let valid = typed_limit(&input.read(cx).value()).is_some();
                    if this.inputs.download_limit_invalid == valid {
                        this.inputs.download_limit_invalid = !valid;
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    let typed = typed_limit(&input.read(cx).value());
                    let active = this.state.read(cx).transfers.prefs.download_limit_kbps;
                    if active > 0 {
                        match typed {
                            Some(limit) => {
                                this.inputs.download_limit_invalid = false;
                                this.inputs.synced_download_limit = limit;
                                this.state.update(cx, |s, cx| s.set_limits(Some(limit), None, cx));
                            }
                            None => {
                                this.inputs.download_limit_invalid = false;
                                input.update(cx, |i, cx| i.set_value(active.to_string(), window, cx));
                                cx.notify();
                            }
                        }
                    }
                }
                _ => {}
            },
        );
        self.inputs.download_limit = Some((input.clone(), sub));
        input
    }

    pub(super) fn ensure_upload_limit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.inputs.upload_limit {
            return input.clone();
        }
        let limit = self.state.read(cx).transfers.prefs.upload_limit_kbps;
        let initial = if limit > 0 {
            limit.to_string()
        } else {
            "1000".to_owned()
        };
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("1–10000000")
                .default_value(initial)
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let valid = typed_limit(&input.read(cx).value()).is_some();
                    if this.inputs.upload_limit_invalid == valid {
                        this.inputs.upload_limit_invalid = !valid;
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. } | InputEvent::Blur => {
                    let typed = typed_limit(&input.read(cx).value());
                    let active = this.state.read(cx).transfers.prefs.upload_limit_kbps;
                    if active > 0 {
                        match typed {
                            Some(limit) => {
                                this.inputs.upload_limit_invalid = false;
                                this.inputs.synced_upload_limit = limit;
                                this.state.update(cx, |s, cx| s.set_limits(None, Some(limit), cx));
                            }
                            None => {
                                this.inputs.upload_limit_invalid = false;
                                input.update(cx, |i, cx| i.set_value(active.to_string(), window, cx));
                                cx.notify();
                            }
                        }
                    }
                }
                _ => {}
            },
        );
        self.inputs.upload_limit = Some((input.clone(), sub));
        input
    }

    pub(super) fn ensure_activity_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.inputs.activity_search {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(text(t!("activity.search_placeholder"))));
        let sub = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.activity_ui.recent_scroll.set_offset(point(px(0.), px(0.)));
                cx.notify();
            }
        });
        self.inputs.activity_search = Some((input.clone(), sub));
        input
    }

    pub(super) fn ensure_logs_search(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some((input, _)) = &self.inputs.logs_search {
            return input.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(text(t!("logs.search_placeholder"))));
        let sub = cx.subscribe_in(&input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.logs_ui.scroll.set_offset(point(px(0.), px(0.)));
                cx.notify();
            }
        });
        self.inputs.logs_search = Some((input.clone(), sub));
        input
    }

    pub(super) fn sync_language(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let language = self.app.read(cx).settings.language;
        if language != self.inputs.placeholder_language {
            self.inputs.placeholder_language = language;
            if let Some((input, _)) = &self.inputs.exclusion {
                input.update(cx, |input, cx| {
                    input.set_placeholder(text(t!("exclude.placeholder")), window, cx)
                });
            }
            if let Some((input, _)) = &self.inputs.activity_search {
                input.update(cx, |input, cx| {
                    input.set_placeholder(text(t!("activity.search_placeholder")), window, cx)
                });
            }
            if let Some((input, _)) = &self.inputs.logs_search {
                input.update(cx, |input, cx| {
                    input.set_placeholder(text(t!("logs.search_placeholder")), window, cx)
                });
            }
        }
    }

    pub(super) fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (folder_name, dl, ul) = {
            let s = self.state.read(cx);
            (
                s.sync.folder_name.clone(),
                s.transfers.prefs.download_limit_kbps,
                s.transfers.prefs.upload_limit_kbps,
            )
        };
        if folder_name != self.inputs.synced_folder_name {
            self.inputs.synced_folder_name = folder_name.clone();
            if let Some((input, _)) = &self.inputs.folder_name {
                let value = folder_name.unwrap_or_default();
                input.update(cx, |input, cx| input.set_value(value, window, cx));
            }
        }
        if dl != self.inputs.synced_download_limit {
            self.inputs.synced_download_limit = dl;
            if dl > 0 {
                if let Some((input, _)) = &self.inputs.download_limit {
                    input.update(cx, |input, cx| input.set_value(dl.to_string(), window, cx));
                }
            }
        }
        if ul != self.inputs.synced_upload_limit {
            self.inputs.synced_upload_limit = ul;
            if ul > 0 {
                if let Some((input, _)) = &self.inputs.upload_limit {
                    input.update(cx, |input, cx| input.set_value(ul.to_string(), window, cx));
                }
            }
        }
    }

    pub(super) fn sync_state_caches(&mut self, cx: &Context<Self>) {
        let s = self.state.read(cx);
        if let Some(notice) = &s.sync.notice {
            self.motion.last_notice = Some(notice.clone());
        }
        if let Some(prompt) = login_prompt(s) {
            self.motion.last_login_prompt = Some(prompt);
        }
    }

    pub(super) fn sync_app_caches(&mut self, cx: &Context<Self>) {
        if let Some(notice) = &self.app.read(cx).sync.notice {
            self.motion.last_notice = Some(notice.clone());
        }
    }

    pub(super) fn clear_notices(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| {
            s.sync.notice = None;
            cx.notify();
        });
        if self.app != self.state {
            self.app.update(cx, |a, cx| {
                a.sync.notice = None;
                cx.notify();
            });
        }
        let others: Vec<Entity<AppState>> = self.accounts.read(cx).list.clone();
        for acc in others {
            if acc.read(cx).sync.notice.is_some() {
                acc.update(cx, |s, cx| {
                    s.sync.notice = None;
                    cx.notify();
                });
            }
        }
    }

    pub(super) fn add_exclusion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((exclusion, _)) = &self.inputs.exclusion else {
            return;
        };
        let typed = exclusion.read(cx).value().to_string();
        if self.state.update(cx, |s, cx| s.add_exclusion(&typed, cx)) {
            if let Some((exclusion, _)) = &self.inputs.exclusion {
                exclusion.update(cx, |input, cx| input.set_value("", window, cx));
            }
        }
    }

    pub(super) fn commit_limits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (active_dl, active_ul) = {
            let p = &self.state.read(cx).transfers.prefs;
            (p.download_limit_kbps, p.upload_limit_kbps)
        };
        let mut next_dl = None;
        let mut next_ul = None;
        if active_dl > 0 {
            if let Some((download_limit, _)) = &self.inputs.download_limit {
                match typed_limit(&download_limit.read(cx).value()) {
                    Some(limit) if limit != active_dl => {
                        self.inputs.synced_download_limit = limit;
                        next_dl = Some(limit);
                    }
                    None => {
                        download_limit.update(cx, |i, cx| i.set_value(active_dl.to_string(), window, cx));
                    }
                    _ => {}
                }
            }
        }
        if active_ul > 0 {
            if let Some((upload_limit, _)) = &self.inputs.upload_limit {
                match typed_limit(&upload_limit.read(cx).value()) {
                    Some(limit) if limit != active_ul => {
                        self.inputs.synced_upload_limit = limit;
                        next_ul = Some(limit);
                    }
                    None => {
                        upload_limit.update(cx, |i, cx| i.set_value(active_ul.to_string(), window, cx));
                    }
                    _ => {}
                }
            }
        }
        if next_dl.is_some() || next_ul.is_some() {
            self.state.update(cx, |s, cx| s.set_limits(next_dl, next_ul, cx));
        }
    }

    /// Keeps the window on the account that is shown: after a switch, an
    /// addition, or the removal of the account it was on.
    pub(super) fn follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A further account that was unlinked leaves the list.
        let gone = {
            let accounts = self.accounts.read(cx);
            let shown = accounts.shown().read(cx);
            (shown.auth.secondary && shown.auth.unlinked && !shown.busy).then_some(accounts.current)
        };
        if let Some(index) = gone {
            self.accounts.update(cx, |accounts, cx| accounts.forget(index, cx));
        }
        let shown = self.accounts.read(cx).shown();
        if shown == self.state {
            return;
        }
        self.subscriptions.shown = cx.observe_in(&shown, window, |this, _, window, cx| {
            this.follow(window, cx);
            this.sync_inputs(window, cx);
            this.sync_state_caches(cx);
            cx.notify();
        });
        self.state = shown;
        self.sync_ui.confirming_unlink = false;
        self.sync_ui.confirming_remove = false;
        self.sync_ui.confirming_download_all = false;
        self.sync_ui.confirming_free_space = false;
        self.sync_ui.choosing_folders = false;
        self.sync_ui.editing_exclusions = false;
        self.sync_ui.editing_limits = false;
        self.inputs.download_limit_invalid = false;
        self.inputs.upload_limit_invalid = false;
        let (name, dl, ul, notice, login_prompt_now, next_signed_in, next_first_run, next_has_drives) = {
            let s = self.state.read(cx);
            let first_run = !s.auth.secondary && !s.auth.library;
            (
                s.sync.folder_name.clone(),
                s.transfers.prefs.download_limit_kbps,
                s.transfers.prefs.upload_limit_kbps,
                s.sync.notice.clone(),
                login_prompt(s),
                s.auth.signed_in,
                first_run,
                first_run && s.migration.onedrive.as_ref().is_some_and(|f| !f.drives.is_empty()),
            )
        };
        self.motion.wizard_last_signed_in = next_signed_in;
        self.motion.wizard_step = if !next_signed_in {
            if next_first_run {
                WizardStep::Welcome
            } else {
                WizardStep::SignIn
            }
        } else if next_has_drives {
            WizardStep::Detected
        } else {
            WizardStep::Mode
        };
        if notice.is_some() {
            self.motion.last_notice = notice;
        }
        self.motion.last_login_prompt = login_prompt_now;
        self.activity_ui.recent_scroll.set_offset(point(px(0.), px(0.)));
        self.sync_ui.folders_scroll.set_offset(point(px(0.), px(0.)));
        self.inputs.synced_folder_name = name;
        self.inputs.synced_download_limit = dl;
        self.inputs.synced_upload_limit = ul;
        // Drop per-account lazy inputs so they re-initialize cleanly if opened on the new account.
        self.inputs.folder_name = None;
        self.inputs.exclusion = None;
        self.inputs.download_limit = None;
        self.inputs.upload_limit = None;
        if matches!(self.motion.page, Page::Sync | Page::Settings)
            && self.app.read(cx).settings.onboarded
            && !self.accounts.read(cx).migration.running
        {
            self.app.update(cx, |s, cx| s.refresh_onedrive(cx));
        }
    }

    pub(super) fn profile_migration_target(
        &self,
        redirected_owners: &[String],
        cx: &Context<Self>,
    ) -> Option<(std::path::PathBuf, std::path::PathBuf, Option<String>)> {
        let found = self.app.read(cx).migration.onedrive.as_ref()?;
        let accounts = self.accounts.read(cx);
        let mut fallback_target = None;
        let mut skipped_target = false;
        for entity in &accounts.list {
            let s = entity.read(cx);
            if s.auth.library || s.sync.folder_enabled != Some(true) {
                continue;
            }
            let (Ok(data_dir), Some(path)) = (s.host.data_dir(), s.host.folder_path()) else {
                continue;
            };
            // After excluding an adopted root, require an owner match so the remaining
            // folders cannot fall back to an unrelated account.
            if found.blocks_profile_target(&path) {
                skipped_target = true;
                continue;
            }
            let email = s
                .auth
                .account
                .as_ref()
                .map(|a| a.email.to_string())
                .filter(|e| !e.is_empty());
            if let Some(em) = &email {
                if redirected_owners.iter().any(|owner| owner.eq_ignore_ascii_case(em)) {
                    return Some((data_dir, path, email));
                }
            }
            if fallback_target.is_none() {
                fallback_target = Some((data_dir, path, email));
            }
        }
        fallback_target.filter(|_| !skipped_target)
    }

    pub(super) fn page_index(page: Page) -> usize {
        match page {
            Page::Sync => 0,
            Page::Activity => 1,
            Page::Settings => 2,
        }
    }

    pub(super) fn show(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.motion.page != page {
            self.motion.page_dir = if Self::page_index(page) >= Self::page_index(self.motion.page) {
                1.0
            } else {
                -1.0
            };
            self.motion.page_enter_at = Instant::now();
            if self.motion.page == Page::Activity && page != Page::Activity {
                self.inputs.activity_search = None;
                self.inputs.logs_search = None;
                self.logs_ui.paused = false;
                self.logs_ui.frozen.clear();
            }
        }
        self.motion.page = page;
        self.sync_ui.confirming_unlink = false;
        self.sync_ui.confirming_remove = false;
        self.sync_ui.confirming_download_all = false;
        self.sync_ui.confirming_free_space = false;
        if matches!(page, Page::Sync | Page::Settings)
            && self.app.read(cx).settings.onboarded
            && !self.accounts.read(cx).migration.running
        {
            self.app.update(cx, |s, cx| s.refresh_onedrive(cx));
        }
        cx.notify();
    }
}
