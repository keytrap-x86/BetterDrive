//! The accounts of this computer: one [`AppState`] each, and the one the
//! window shows. The first account's state also carries what belongs to the
//! app itself (language, appearance, updates, the tray menu).

use std::sync::Arc;

use gpui_kit::{AppContext, Context, Entity};

use crate::host::Host;
use crate::state::AppState;

pub struct Accounts {
    pub list: Vec<Entity<AppState>>,
    /// Index of the account the window shows.
    pub current: usize,
    /// The first account's host: it makes the hosts of the others.
    host: Arc<dyn Host>,
}

impl Accounts {
    /// The first account, then those found in the data folder. A further
    /// account that never signed in (an addition given up) is forgotten.
    pub fn new(host: Arc<dyn Host>, cx: &mut Context<Self>) -> Self {
        let first = cx.new(|cx| AppState::new(host.clone(), cx));
        let mut list = vec![first];
        if let Ok(root) = host.data_dir() {
            for dir in bd_ffi::profiles::all(&root).into_iter().skip(1) {
                if !dir.join("token.json").exists() {
                    let _ = bd_ffi::profiles::remove(&dir);
                    continue;
                }
                if let Some(account) = host.for_account(&dir) {
                    // Its folder is served again, as the first one's is.
                    account.clone().ready();
                    list.push(cx.new(|cx| AppState::new(account, cx)));
                }
            }
        }
        Self { list, current: 0, host }
    }

    /// Sample accounts for the demo window.
    pub fn demo(host: Arc<dyn Host>, cx: &mut Context<Self>) -> Self {
        let mut list = vec![cx.new(|_| AppState::demo(host.clone(), false))];
        if std::env::var_os("BD_ACCOUNTS").is_some() {
            list.push(cx.new(|_| AppState::demo(host.clone(), true)));
        }
        Self { list, current: 0, host }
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
        self.host
            .data_dir()
            .ok()
            .and_then(|root| {
                self.host
                    .for_account(&root.join(bd_ffi::profiles::ACCOUNTS_DIR).join("0"))
            })
            .is_some()
    }

    pub fn show(&mut self, index: usize, cx: &mut Context<Self>) {
        if index < self.list.len() {
            self.current = index;
            cx.notify();
        }
    }

    /// Makes room for one more account and shows its setup.
    pub fn add(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        // One addition at a time: an account still in its setup is shown again.
        if let Some(waiting) = self.list.iter().position(|state| !state.read(cx).signed_in) {
            if waiting > 0 {
                self.current = waiting;
                cx.notify();
                return Ok(());
            }
        }
        let root = self.host.data_dir()?;
        let dir = bd_ffi::profiles::add(&root).map_err(|e| e.to_string())?;
        let Some(account) = self.host.for_account(&dir) else {
            let _ = bd_ffi::profiles::remove(&dir);
            return Err(rust_i18n::t!("error.not_on_this_system").into_owned());
        };
        self.list.push(cx.new(|cx| AppState::new(account, cx)));
        self.current = self.list.len() - 1;
        cx.notify();
        Ok(())
    }

    /// Takes a further account out of the window and forgets its data. The
    /// caller has already removed its folder and signed it out.
    pub fn forget(&mut self, index: usize, cx: &mut Context<Self>) {
        if index == 0 || index >= self.list.len() {
            return;
        }
        let state = self.list.remove(index);
        let dir = state.read(cx).host.data_dir().ok();
        state.read(cx).host.stop();
        drop(state);
        if let Some(dir) = dir {
            // Best effort: what is left is removed at the next start.
            let _ = std::fs::remove_file(dir.join("token.json"));
            let _ = bd_ffi::profiles::remove(&dir);
        }
        self.current = 0;
        cx.notify();
    }

    /// Stops serving every folder: the app quits.
    pub fn stop(&self, cx: &gpui_kit::App) {
        for state in &self.list {
            state.read(cx).host.stop();
        }
    }
}
