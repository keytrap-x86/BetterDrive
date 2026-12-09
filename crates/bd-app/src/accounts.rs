//! The accounts of this computer: one [`AppState`] each, and the one the
//! window shows. The first account's state also carries what belongs to the
//! app itself (language, appearance, updates, the tray menu).

use std::sync::Arc;

use gpui_kit::{AppContext, Context, Entity, Subscription};

use crate::host::Host;
use crate::state::AppState;

/// A validated `odopen://` SharePoint library link waiting for explicit user
/// confirmation before escalating OAuth scopes or adding the library.
#[derive(Clone)]
pub struct PendingLibraryLink {
    pub raw_link: String,
    pub link: bd_ffi::library::SyncLink,
    pub root: std::path::PathBuf,
    pub account_idx: usize,
    pub source: std::path::PathBuf,
    pub account_email: String,
    pub bridge: Arc<bd_ffi::Bridge>,
}

pub struct Accounts {
    pub list: Vec<Entity<AppState>>,
    /// Index of the account the window shows.
    pub current: usize,
    /// The first account's host: it makes the hosts of the others.
    host: Arc<dyn Host>,
    /// SharePoint library `list_id`s currently awaiting confirmation or being added
    /// (prevents duplicate rapid clicks).
    adding_links: std::collections::HashSet<String>,
    /// Validated SharePoint links awaiting explicit user confirmation.
    pending_links: std::collections::VecDeque<PendingLibraryLink>,
    /// Watches secondary accounts so unlinking cleans them up even if the user switched away.
    _watchers: Vec<Subscription>,
}

impl Accounts {
    /// The first account, then those found in the data folder. A further
    /// account that never signed in (an addition given up) is forgotten.
    pub fn new(host: Arc<dyn Host>, cx: &mut Context<Self>) -> Self {
        let first = cx.new(|cx| AppState::new(host.clone(), cx));
        let mut watchers = vec![Self::watch_account(&first, cx)];
        let mut list = vec![first];
        if let Ok(root) = host.data_dir() {
            for dir in bd_ffi::profiles::all(&root).into_iter().skip(1) {
                if !bd_ffi::library::token_path(&dir).exists() {
                    if let Err(err) = bd_ffi::profiles::remove(&dir) {
                        tracing::warn!(
                            dir = %dir.display(),
                            error = %err,
                            "failed to remove unauthenticated profile directory"
                        );
                    }
                    continue;
                }
                if let Some(account) = host.for_account(&dir) {
                    // Its folder is served again, as the first one's is.
                    account.clone().ready();
                    let entity = cx.new(|cx| AppState::new(account, cx));
                    watchers.push(Self::watch_account(&entity, cx));
                    list.push(entity);
                }
            }
        }
        let accounts = Self {
            list,
            current: 0,
            host,
            adding_links: std::collections::HashSet::new(),
            pending_links: std::collections::VecDeque::new(),
            _watchers: watchers,
        };
        accounts.sync_tray(cx);
        accounts
    }

    fn watch_account(entity: &Entity<AppState>, cx: &mut Context<Self>) -> Subscription {
        let mut seen_sign_in_seq = entity.read(cx).sign_in_seq;
        cx.observe(entity, move |this, state, cx| {
            let (gone, new_seq) = {
                let s = state.read(cx);
                (s.secondary && s.unlinked && !s.busy, s.sign_in_seq)
            };
            if new_seq != seen_sign_in_seq {
                seen_sign_in_seq = new_seq;
                let others: Vec<Entity<AppState>> = this
                    .list
                    .iter()
                    .filter(|other| *other != &state)
                    .cloned()
                    .collect();
                for other in others {
                    other.update(cx, |s, cx| s.check_recovered_auth(cx));
                }
            }
            if gone {
                if let Some(index) = this.list.iter().position(|e| e == &state) {
                    this.forget(index, cx);
                }
            }
            this.sync_tray(cx);
        })
    }

    /// Aggregates live status across all accounts so the system tray always shows
    /// active transfers, bulk actions, waits, or alerts even on secondary accounts/libraries.
    fn sync_tray(&self, cx: &gpui_kit::App) {
        if self.list.is_empty() {
            return;
        }
        let multiple = self.list.len() > 1;
        let any_alert = self.list.iter().any(|acc| acc.read(cx).tray_status().1);

        // 1. Prefer any account actively syncing / downloading / freeing / refreshing.
        for acc in &self.list {
            let s = acc.read(cx);
            if let Some(overview) = s.sync_overview() {
                let base = match overview.detail {
                    Some(detail) => format!("{} ({})", overview.title, detail),
                    None => overview.title.to_string(),
                };
                let summary = match s.tray_label().filter(|_| multiple) {
                    Some(label) => format!("{label} — {base}"),
                    None => base,
                };
                self.host.set_menu(&summary, any_alert);
                return;
            }
        }

        // 2. Otherwise surface any account with an error/refusal/wait/expired sign-in.
        for acc in &self.list {
            let s = acc.read(cx);
            let (status, alert) = s.tray_status();
            if alert || s.activity.waiting.is_some() {
                let summary = match s.tray_label().filter(|_| multiple) {
                    Some(label) => format!("{label} — {status}"),
                    None => status,
                };
                self.host.set_menu(&summary, any_alert);
                return;
            }
        }

        // 3. All quiet: fall back to the primary account's calm status.
        let (summary, alert) = self.list[0].read(cx).tray_status();
        self.host.set_menu(&summary, alert || any_alert);
    }

    /// Sample accounts for the demo window.
    pub fn demo(host: Arc<dyn Host>, cx: &mut Context<Self>) -> Self {
        let mut list = vec![cx.new(|_| AppState::demo(host.clone(), false))];
        if std::env::var_os("BD_ACCOUNTS").is_some() {
            list.push(cx.new(|_| AppState::demo(host.clone(), true)));
        }
        Self {
            list,
            current: 0,
            host,
            adding_links: std::collections::HashSet::new(),
            pending_links: std::collections::VecDeque::new(),
            _watchers: Vec::new(),
        }
    }

    pub fn shown(&self) -> Entity<AppState> {
        self.list[self.current.min(self.list.len() - 1)].clone()
    }

    /// The account the app-wide choices are made with.
    pub fn first(&self) -> Entity<AppState> {
        self.list[0].clone()
    }

    /// Can this system serve one more account?
    pub fn can_add(&self) -> bool {
        self.host.supports_multiple_accounts()
    }

    pub fn show(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.list.len() {
            self.current = index;
            cx.notify();
        }
    }

    /// Makes room for one more account and shows its setup.
    pub fn add(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        // One addition at a time: a non-library secondary account still in setup is shown again.
        if let Some(waiting) = self.list.iter().enumerate().skip(1).find_map(|(idx, state)| {
            let s = state.read(cx);
            (!s.library && !s.settings.onboarded).then_some(idx)
        }) {
            self.current = waiting;
            cx.notify();
            return Ok(());
        }
        let root = self.host.data_dir()?;
        let dir = bd_ffi::profiles::add(&root).map_err(|e| e.to_string())?;
        let Some(account) = self.host.for_account(&dir) else {
            if let Err(err) = bd_ffi::profiles::remove(&dir) {
                tracing::warn!(
                    dir = %dir.display(),
                    error = %err,
                    "failed to remove profile directory after host creation failed"
                );
            }
            return Err(rust_i18n::t!("error.not_on_this_system").into_owned());
        };
        let entity = cx.new(|cx| AppState::new(account, cx));
        self._watchers.push(Self::watch_account(&entity, cx));
        self.list.push(entity);
        self.current = self.list.len() - 1;
        self.sync_tray(cx);
        cx.notify();
        Ok(())
    }

    /// The app's data folder.
    pub fn root(&self) -> Option<std::path::PathBuf> {
        self.host.data_dir().ok()
    }

    /// The "Sync" button of a SharePoint library was pressed: adds the
    /// library, read as the account the link names, with its own folder.
    pub fn open_link(&mut self, raw_link: &str, cx: &mut Context<Self>) {
        use bd_ffi::library;
        use rust_i18n::t;

        let shown = self.shown();
        let Some(link) = library::parse(raw_link) else {
            shown.update(cx, |state, cx| {
                state.report(Err(t!("library.bad_link").into_owned()), cx)
            });
            return;
        };
        let Some(root) = self.root() else { return };
        let dir_of = |state: &Entity<AppState>, cx: &Context<Self>| state.read(cx).host.data_dir().ok();
        // Already here: shown again.
        if let Some(dir) = library::find(&root, &link.list_id) {
            if let Some(index) = self
                .list
                .iter()
                .position(|state| dir_of(state, cx).as_ref() == Some(&dir))
            {
                self.current = index;
                cx.notify();
                let told = t!("library.already", name = link.title()).into_owned();
                self.shown().update(cx, |state, cx| state.report(Ok(told), cx));
                return;
            }
        }
        if !self.adding_links.insert(link.list_id.to_lowercase()) {
            return;
        }
        if !self.can_add() {
            self.adding_links.remove(&link.list_id.to_lowercase());
            shown.update(cx, |state, cx| {
                state.report(Err(t!("error.not_on_this_system").into_owned()), cx)
            });
            return;
        }
        // The account the browser used; failing that, the first one signed in.
        let accounts: Vec<_> = self
            .list
            .iter()
            .enumerate()
            .filter(|(_, state)| state.read(cx).signed_in)
            .filter_map(|(idx, state)| {
                let dir = dir_of(state, cx)?;
                let account = state.read(cx);
                let email = account
                    .account
                    .as_ref()
                    .map(|a| a.email.to_lowercase())
                    .unwrap_or_default();
                let personal = account.account.as_ref().is_some_and(|a| a.personal);
                Some((idx, dir, email, personal, account.bridge()?))
            })
            .filter(|(_, dir, ..)| library::load(dir).is_none())
            .collect();
        let chosen = accounts
            .iter()
            .find(|(_, _, email, ..)| !link.email.is_empty() && *email == link.email)
            .or_else(|| accounts.iter().find(|(_, _, _, personal, _)| !personal))
            .cloned();
        let wanted = if link.email.is_empty() {
            link.host.clone()
        } else {
            link.email.clone()
        };
        let Some((account_idx, source, email, _, bridge)) = chosen else {
            self.adding_links.remove(&link.list_id.to_lowercase());
            let told = t!("library.no_account", account = wanted).into_owned();
            shown.update(cx, |state, cx| state.report(Err(told), cx));
            return;
        };
        self.pending_links.push_back(PendingLibraryLink {
            raw_link: raw_link.to_owned(),
            link,
            root,
            account_idx,
            source,
            account_email: email,
            bridge,
        });
        cx.notify();
    }

    /// The SharePoint library link currently awaiting user confirmation, if any.
    pub fn pending_link(&self) -> Option<&PendingLibraryLink> {
        self.pending_links.front()
    }

    /// Dismisses or declines the current SharePoint library confirmation prompt
    /// and cleans up its pending `adding_links` reservation.
    pub fn cancel_pending_link(&mut self, cx: &mut Context<Self>) {
        if let Some(pending) = self.pending_links.pop_front() {
            self.adding_links.remove(&pending.link.list_id.to_lowercase());
            cx.notify();
        }
    }

    /// Confirms the current SharePoint library prompt and dispatches
    /// `library_drive`, scope upgrade (`sign_in_with_scopes`), and `library::create`.
    pub fn confirm_pending_link(&mut self, cx: &mut Context<Self>) {
        use bd_ffi::library;
        use rust_i18n::t;

        let Some(pending) = self.pending_links.pop_front() else {
            return;
        };
        cx.notify();

        let PendingLibraryLink {
            raw_link,
            link,
            root,
            account_idx,
            source,
            account_email: email,
            bridge,
        } = pending;
        let title = link.title();
        // Re-check for duplicate before dispatching network / scope upgrade work.
        if library::find(&root, &link.list_id).is_some() {
            self.adding_links.remove(&link.list_id.to_lowercase());
            let told = t!("library.already", name = title).into_owned();
            self.shown().update(cx, |state, cx| state.report(Ok(told), cx));
            cx.notify();
            return;
        }
        // Forward the already-validated original link so percent-encoding in `webUrl` is preserved.
        let address = raw_link;
        let consent_bridge = bridge.clone();
        cx.spawn(
            async move |this: gpui_kit::WeakEntity<Self>, cx: &mut gpui_kit::AsyncApp| {
                let found = cx
                    .background_spawn(async move {
                        crate::state::call_detailed(
                            &bridge,
                            "library_drive",
                            serde_json::json!({ "link": address }),
                        )
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.adding_links.remove(&link.list_id.to_lowercase());
                    // Re-check for duplicate after async network lookup.
                    if let Some(dir) = library::find(&root, &link.list_id) {
                        if let Some(index) = this
                            .list
                            .iter()
                            .position(|state| state.read(cx).host.data_dir().ok().as_ref() == Some(&dir))
                        {
                            this.current = index;
                        }
                        let told = t!("library.already", name = title.clone()).into_owned();
                        this.shown().update(cx, |state, cx| state.report(Ok(told), cx));
                        cx.notify();
                        return;
                    }
                    if let Err((code, _)) = &found {
                        if code == "needs_sharepoint_consent" {
                            if account_idx < this.list.len() {
                                this.current = account_idx;
                            }
                            let told = t!("library.needs_consent", account = email.clone()).into_owned();
                            this.shown().update(cx, |state, cx| {
                                state.report(Ok(told), cx);
                                state.sign_in_with_scopes(Some(bd_ffi::SHAREPOINT_SCOPES), cx);
                            });
                            cx.notify();
                            return;
                        }
                    }
                    let sp_consent_scope = found.as_ref().ok().and_then(|reply| {
                        (reply["needsSharepointRestConsent"].as_bool() == Some(true))
                            .then(|| reply["sharepointScope"].as_str().filter(|s| !s.is_empty()).map(str::to_owned))
                            .flatten()
                    });
                    let drive = found.map_err(|(_, msg)| msg).and_then(|reply| {
                        reply["driveId"]
                            .as_str()
                            .filter(|id| !id.is_empty())
                            .map(str::to_owned)
                            .ok_or_else(|| t!("library.not_found").into_owned())
                    });
                    let added = drive
                        .map_err(|reason| {
                            t!("library.no_access", account = email.clone(), reason = reason).into_owned()
                        })
                        .and_then(|drive_id| {
                            let library = library::Library {
                                drive_id,
                                list_id: link.list_id.clone(),
                                title: title.clone(),
                                web_url: link.web_url.clone(),
                                email: email.clone(),
                                account_profile: None,
                            };
                            let dir = library::create(&root, &source, &library)?;
                            match this.host.for_account(&dir) {
                                Some(host) => Ok(host),
                                None => {
                                    if let Err(err) = bd_ffi::profiles::remove(&dir) {
                                        tracing::warn!(
                                            dir = %dir.display(),
                                            error = %err,
                                            "failed to remove library profile directory after host creation failed"
                                        );
                                    }
                                    Err(t!("error.not_on_this_system").into_owned())
                                }
                            }
                        });
                    match added {
                        Ok(host) => {
                            // Named like the library; the person can change it before syncing.
                            if let Err(err) = host.set_folder_name(&title) {
                                tracing::warn!(
                                    title = %title,
                                    error = %err,
                                    "failed to set library folder name"
                                );
                            }
                            let entity = cx.new(|cx| AppState::new(host, cx));
                            this._watchers.push(Self::watch_account(&entity, cx));
                            this.list.push(entity.clone());
                            this.current = this.list.len() - 1;
                            this.sync_tray(cx);
                            if let Some(scope) = sp_consent_scope {
                                this.request_sharepoint_rest_consent(
                                    consent_bridge.clone(),
                                    entity,
                                    scope,
                                    email.clone(),
                                    cx,
                                );
                            }
                        }
                        Err(e) => this.shown().update(cx, |state, cx| state.report(Err(e), cx)),
                    }
                    cx.notify();
                });
            },
        )
        .detach();
    }

    /// Runs a one-time dynamic browser consent for `https://<tenant>.sharepoint.com/AllSites.Read`
    /// on the owning work account so BetterDrive can proactively sync SharePoint permissions
    /// without requiring a separate Entra app registration. Falls back silently if dismissed.
    fn request_sharepoint_rest_consent(
        &self,
        owner_bridge: Arc<bd_ffi::Bridge>,
        library_entity: Entity<AppState>,
        scope: String,
        login_hint: String,
        cx: &mut Context<Self>,
    ) {
        use rust_i18n::t;

        let client_id = self.host.client_id();
        if client_id.is_empty() {
            return;
        }
        let lib_weak = library_entity.downgrade();
        cx.spawn(async move |_, cx: &mut gpui_kit::AsyncApp| {
            let begin_bridge = owner_bridge.clone();
            let begin = cx
                .background_spawn(async move {
                    crate::state::call(
                        &begin_bridge,
                        "consent_scope_begin",
                        serde_json::json!({
                            "client_id": client_id,
                            "scope": scope,
                            "login_hint": login_hint,
                        }),
                    )
                })
                .await;
            let Ok(reply) = begin else {
                return;
            };
            let uri = reply["uri"].as_str().unwrap_or("").to_owned();
            if uri.is_empty() {
                return;
            }
            let _ = lib_weak.update(cx, |state, cx| {
                cx.open_url(&uri);
                state.show_notice(t!("library.consent_permissions").into_owned(), cx);
            });
            let finish = cx
                .background_spawn(async move {
                    crate::state::call(&owner_bridge, "consent_scope_finish", serde_json::json!({}))
                })
                .await;
            if finish.is_ok() {
                let _ = lib_weak.update(cx, |state, cx| {
                    state.show_notice(t!("library.consent_permissions_done").into_owned(), cx);
                    if state.settings.onboarded && !state.busy {
                        state.refresh(cx);
                    }
                });
            }
        })
        .detach();
    }

    /// Takes a further account out of the window and forgets its data. The
    /// caller has already removed its folder and signed it out.
    pub fn forget(&mut self, index: usize, cx: &mut Context<Self>) {
        if index == 0 || index >= self.list.len() {
            return;
        }
        let state = self.list.remove(index);
        if index < self._watchers.len() {
            drop(self._watchers.remove(index));
        }
        let dir = state.read(cx).host.data_dir().ok();
        let was_enabled = state.read(cx).folder_enabled == Some(true);
        let host = state.read(cx).host.clone();
        state.update(cx, |s, cx| s.cancel_sign_in(cx));
        if was_enabled {
            if let Err(err) = host.set_folder(false) {
                tracing::warn!(error = %err, "failed to disable folder while forgetting account");
            }
        }
        host.stop();
        drop(state);
        if let Some(dir) = dir {
            // Cancel any pending library confirmation targeting the forgotten account.
            let mut kept = std::collections::VecDeque::with_capacity(self.pending_links.len());
            while let Some(pending) = self.pending_links.pop_front() {
                if pending.source == dir {
                    self.adding_links.remove(&pending.link.list_id.to_lowercase());
                } else {
                    kept.push_back(pending);
                }
            }
            self.pending_links = kept;
            // Best effort: what is left is removed at the next start.
            let token_path = dir.join("token.json");
            match std::fs::remove_file(&token_path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    tracing::warn!(
                        path = %token_path.display(),
                        error = %err,
                        "failed to remove token file while forgetting account"
                    );
                }
            }
            if let Err(err) = bd_ffi::profiles::remove(&dir) {
                tracing::warn!(
                    dir = %dir.display(),
                    error = %err,
                    "failed to remove profile directory while forgetting account"
                );
            }
        }
        if self.current >= self.list.len() || self.current == index {
            self.current = 0;
        } else if self.current > index {
            self.current -= 1;
        }
        self.sync_tray(cx);
        cx.notify();
    }

    /// Stops serving every folder: the app quits.
    pub fn stop(&self, cx: &gpui_kit::App) {
        for state in &self.list {
            state.read(cx).host.stop();
        }
    }
}
