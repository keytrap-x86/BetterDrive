//! App state and its actions. The engine is called off the main thread: its
//! calls can wait on the network.

use std::sync::Arc;
use std::time::Duration;

use bd_ffi::Bridge;
use gpui_kit::{AppContext as _, AsyncApp, ClipboardItem, Context, SharedString, WeakEntity};
use rust_i18n::t;
use serde_json::{json, Value};

use crate::host::{Host, MenuLabels};
use crate::i18n::{self, Language};
use crate::settings::{Appearance, Settings};

/// A write the engine refused. Kept as codes so it follows the language.
#[derive(Clone)]
pub struct Refusal {
    pub key: SharedString,
    pub time: SharedString,
    action: String,
    what: String,
    code: String,
    reason: String,
}

impl Refusal {
    /// The line shown to the person, in the current language.
    pub fn text(&self) -> SharedString {
        let action = translated("action", &self.action).unwrap_or_else(|| self.action.clone());
        let reason = translated("reason", &self.code).unwrap_or_else(|| self.reason.clone());
        t!(
            "refusals.line",
            action = action,
            what = self.what,
            reason = reason
        )
        .into_owned()
        .into()
    }
}

/// Translation of `group.code`, or `None` when the code is not a known key.
fn translated(group: &str, code: &str) -> Option<String> {
    if code.is_empty() {
        return None;
    }
    let key = format!("{group}.{code}");
    let text = t!(key.as_str()).into_owned();
    (text != key).then_some(text)
}

/// The status line: what the app is doing, or the last error.
#[derive(Clone)]
pub struct Status {
    pub text: SharedString,
    pub failed: bool,
}

impl Status {
    fn info(text: impl Into<String>) -> Self {
        Self {
            text: text.into().into(),
            failed: false,
        }
    }
    fn error(message: impl std::fmt::Display) -> Self {
        Self {
            text: t!("error.prefix", message = message.to_string())
                .into_owned()
                .into(),
            failed: true,
        }
    }
}

pub struct AppState {
    host: Arc<dyn Host>,
    bridge: Option<Arc<Bridge>>,
    pub settings: Settings,
    pub status: Status,
    pub busy: bool,
    pub signed_in: bool,
    /// Code to type on the Microsoft page during sign-in.
    pub login_code: Option<SharedString>,
    /// Time of the last automatic read of OneDrive.
    pub last_sync: Option<SharedString>,
    /// Folder where writes are allowed (`None`: read-only everywhere).
    pub write_scope: Option<SharedString>,
    pub refusals: Vec<Refusal>,
    pub folder_enabled: Option<bool>,
    pub launch_at_login: bool,
    pub updates_available: bool,
    pub version: SharedString,
    pub data_path: SharedString,
    pub file_manager: &'static str,
}

/// Calls the engine and returns the value of `ok`.
fn call(bridge: &Bridge, op: &str, mut params: Value) -> Result<Value, String> {
    params["op"] = json!(op);
    let reply: Value =
        serde_json::from_str(&bridge.call(&params.to_string())).map_err(|e| e.to_string())?;
    match reply.get("error").and_then(Value::as_str) {
        Some(message) => Err(message.to_string()),
        None => Ok(reply.get("ok").cloned().unwrap_or(Value::Null)),
    }
}

fn engine(bridge: Option<Arc<Bridge>>) -> Result<Arc<Bridge>, String> {
    bridge.ok_or_else(|| t!("error.engine_unavailable").into_owned())
}

fn now() -> SharedString {
    chrono::Local::now().format("%H:%M:%S").to_string().into()
}

/// Reads OneDrive again and returns (items, deletions).
fn read_remote(bridge: &Bridge, host: &dyn Host) -> Result<(u64, u64), String> {
    let reply = call(bridge, "refresh", json!({}))?;
    host.signal();
    Ok((
        reply["upserted"].as_u64().unwrap_or(0),
        reply["deleted"].as_u64().unwrap_or(0),
    ))
}

fn read_summary((items, deleted): (u64, u64)) -> String {
    t!("status.read", items = items, deleted = deleted).into_owned()
}

impl AppState {
    pub fn new(host: Arc<dyn Host>, cx: &mut Context<Self>) -> Self {
        let data_dir = host.data_dir();
        let settings = data_dir
            .as_deref()
            .map(Settings::load)
            .unwrap_or_default()
            .with_overrides();
        i18n::apply(settings.language);
        let (bridge, data_path, open_error) = match data_dir {
            Ok(dir) => match Bridge::open(&dir) {
                Ok(bridge) => (Some(Arc::new(bridge)), dir.display().to_string(), None),
                Err(e) => (None, dir.display().to_string(), Some(e)),
            },
            Err(e) => (None, String::new(), Some(e)),
        };
        let mut this = Self {
            bridge,
            settings,
            status: Status::info(t!("status.ready")),
            busy: false,
            signed_in: false,
            login_code: None,
            last_sync: None,
            write_scope: None,
            refusals: Vec::new(),
            folder_enabled: host.folder_enabled(),
            launch_at_login: host.launch_at_login(),
            updates_available: host.updates_available(),
            version: host.version().into(),
            data_path: data_path.into(),
            file_manager: host.file_manager(),
            host,
        };
        match open_error {
            Some(e) => this.status = Status::error(e),
            None => this.load_status(),
        }
        this.load_refusals();
        this.update_menu_labels();
        this.update_menu();

        // Automatic read of OneDrive every 10 seconds, window open or not.
        cx.spawn(
            async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
                cx.background_executor()
                    .timer(Duration::from_secs(10))
                    .await;
                let Ok(job) = this.update(cx, |this, _| this.auto_refresh_job()) else {
                    break;
                };
                let Some((bridge, host)) = job else { continue };
                let done = cx
                    .background_spawn(async move {
                        let reply = call(&bridge, "refresh", json!({ "min_interval": 8 })).ok()?;
                        let changed = reply["upserted"].as_u64().unwrap_or(0)
                            + reply["deleted"].as_u64().unwrap_or(0)
                            > 0;
                        if changed {
                            host.signal();
                        }
                        Some(())
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if done.is_some() {
                        this.last_sync = Some(now());
                        this.update_menu();
                        cx.notify();
                    }
                });
            },
        )
        .detach();

        // The extension logs its refusals in a shared file: read it regularly.
        cx.spawn(
            async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
                cx.background_executor().timer(Duration::from_secs(4)).await;
                let updated = this.update(cx, |this, cx| {
                    let before = this.refusals.len();
                    this.load_refusals();
                    this.folder_enabled = this.host.folder_enabled().or(this.folder_enabled);
                    if this.refusals.len() != before {
                        this.update_menu();
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            },
        )
        .detach();
        this
    }

    /// Sample state with no engine behind it: shows the window filled in.
    pub fn demo(host: Arc<dyn Host>) -> Self {
        let settings = Settings::default().with_overrides();
        i18n::apply(settings.language);
        let refusal = |key: &str, time: &str, action: &str, what: &str, code: &str| Refusal {
            key: key.to_string().into(),
            time: time.to_string().into(),
            action: action.into(),
            what: what.into(),
            code: code.into(),
            reason: String::new(),
        };
        Self {
            bridge: None,
            settings,
            status: Status::info(read_summary((66_923, 0))),
            busy: false,
            signed_in: true,
            login_code: None,
            last_sync: Some("01:23:45".into()),
            write_scope: Some("BetterDrive-Test".into()),
            refusals: vec![
                refusal("2", "01:20:11", "create_file", "report?.txt", "bad_name"),
                refusal("1", "01:19:02", "move", "Notes", "out_of_scope"),
            ],
            folder_enabled: Some(true),
            launch_at_login: false,
            updates_available: true,
            version: host.version().into(),
            data_path: "~/Library/Group Containers/…/BetterDrive".into(),
            file_manager: host.file_manager(),
            host,
        }
    }

    pub fn menu_summary(&self) -> String {
        if !self.signed_in {
            return t!("menu.not_connected").into_owned();
        }
        match &self.last_sync {
            Some(at) => t!("menu.up_to_date", time = &at[..at.len().min(5)]).into_owned(),
            None => t!("menu.connected").into_owned(),
        }
    }

    fn update_menu(&self) {
        self.host
            .set_menu(&self.menu_summary(), !self.refusals.is_empty());
    }

    fn update_menu_labels(&self) {
        self.host.set_menu_labels(&MenuLabels {
            show: t!("menu.show").into_owned(),
            refresh: t!("menu.refresh").into_owned(),
            updates: t!("menu.updates").into_owned(),
            quit: t!("menu.quit").into_owned(),
        });
    }

    /// True when the status line only repeats whether the account is connected.
    pub fn is_idle(&self) -> bool {
        !self.busy && !self.status.failed && self.status.text == self.idle_status().text
    }

    fn idle_status(&self) -> Status {
        Status::info(if self.signed_in {
            t!("status.connected")
        } else {
            t!("status.not_connected")
        })
    }

    fn load_status(&mut self) {
        let Some(bridge) = self.bridge.clone() else {
            return;
        };
        match call(&bridge, "status", json!({})) {
            Ok(reply) => {
                self.signed_in = reply["signedIn"].as_bool().unwrap_or(false)
                    && reply["ready"].as_bool().unwrap_or(false);
                self.status = self.idle_status();
                if self.signed_in {
                    self.write_scope = call(&bridge, "write_scope", json!({})).ok().and_then(|v| {
                        v["path"]
                            .as_str()
                            .map(|s| SharedString::from(s.to_string()))
                    });
                }
            }
            Err(e) => self.status = Status::error(e),
        }
    }

    /// Reads the journal of refused writes (a small file, no network).
    fn load_refusals(&mut self) {
        let Some(bridge) = self.bridge.clone() else {
            return;
        };
        let Ok(Value::Array(list)) = call(&bridge, "refusals", json!({})) else {
            return;
        };
        let count = list.len();
        let field =
            |entry: &Value, name: &str| entry[name].as_str().unwrap_or_default().to_string();
        self.refusals = list
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let time = chrono::DateTime::from_timestamp(
                    entry["when"].as_f64().unwrap_or(0.0) as i64,
                    0,
                )
                .map(|t| {
                    t.with_timezone(&chrono::Local)
                        .format("%H:%M:%S")
                        .to_string()
                })
                .unwrap_or_default();
                Refusal {
                    key: format!("{}-{}", count - index, time).into(),
                    time: time.into(),
                    action: field(entry, "action"),
                    what: field(entry, "what"),
                    code: field(entry, "code"),
                    reason: field(entry, "reason"),
                }
            })
            .collect();
    }

    fn auto_refresh_job(&self) -> Option<(Arc<Bridge>, Arc<dyn Host>)> {
        if !self.signed_in || self.busy {
            return None;
        }
        Some((self.bridge.clone()?, self.host.clone()))
    }

    /// Runs work off the main thread, then applies its result.
    fn run<T: Send + 'static>(
        &mut self,
        label: String,
        cx: &mut Context<Self>,
        work: impl FnOnce(Option<Arc<Bridge>>, Arc<dyn Host>) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&mut Self, T) -> String + 'static,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.status = Status::info(label);
        cx.notify();
        let bridge = self.bridge.clone();
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = cx.background_spawn(async move { work(bridge, host) }).await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.status = match result {
                    Ok(value) => Status::info(done(this, value)),
                    Err(e) => Status::error(e),
                };
                this.update_menu();
                cx.notify();
            });
        })
        .detach();
    }

    /// Device-code sign-in: the Microsoft page opens and the person types the code shown.
    pub fn sign_in(&mut self, cx: &mut Context<Self>) {
        let client_id = self.host.client_id();
        let Some(bridge) = self.bridge.clone() else {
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
        self.busy = true;
        self.status = Status::info(t!("status.requesting_code"));
        cx.notify();
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let engine = bridge.clone();
            let begin = cx
                .background_spawn(async move {
                    call(&engine, "login_begin", json!({ "client_id": client_id }))
                })
                .await;
            let outcome: Result<(u64, u64), String> = match begin {
                Err(e) => Err(e),
                Ok(begin) => {
                    let code = begin["code"].as_str().unwrap_or("").to_string();
                    let uri = begin["uri"].as_str().unwrap_or("").to_string();
                    let _ = this.update(cx, |this, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(code.clone()));
                        if !uri.is_empty() {
                            cx.open_url(&uri);
                        }
                        this.login_code = Some(code.clone().into());
                        this.status = Status::info(t!("status.enter_code", code = code));
                        cx.notify();
                    });
                    let engine = bridge.clone();
                    let finish = cx
                        .background_spawn(async move { call(&engine, "login_finish", json!({})) })
                        .await;
                    match finish {
                        Err(e) => Err(e),
                        Ok(_) => {
                            let _ = this.update(cx, |this, cx| {
                                this.login_code = None;
                                this.signed_in = true;
                                this.status = Status::info(t!("status.first_read"));
                                cx.notify();
                            });
                            let engine = bridge.clone();
                            cx.background_spawn(async move { read_remote(&engine, host.as_ref()) })
                                .await
                        }
                    }
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.login_code = None;
                this.status = match outcome {
                    Ok(read) => Status::info(t!("status.signed_in", summary = read_summary(read))),
                    Err(e) => Status::error(e),
                };
                this.update_menu();
                cx.notify();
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
            move |_, host| host.set_folder(enabled),
            move |this, ()| {
                this.folder_enabled = this.host.folder_enabled().or(Some(enabled));
                match (enabled, cfg!(target_os = "macos")) {
                    (true, true) => t!("status.enabled_macos"),
                    (true, false) => t!("status.enabled"),
                    (false, _) => t!("status.removed"),
                }
                .into_owned()
            },
        );
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.run(
            t!("status.reading").into_owned(),
            cx,
            |bridge, host| read_remote(engine(bridge)?.as_ref(), host.as_ref()),
            |this, read| {
                this.last_sync = Some(now());
                read_summary(read)
            },
        );
    }

    /// Allows writes in one OneDrive folder; everywhere else stays read-only.
    pub fn allow_writes(&mut self, folder: &str, cx: &mut Context<Self>) {
        let path = folder.trim_matches(|c| c == '/' || c == ' ').to_string();
        if path.is_empty() {
            self.status = Status::error(t!("error.no_folder_path"));
            cx.notify();
            return;
        }
        self.run(
            t!("status.searching").into_owned(),
            cx,
            move |bridge, host| {
                let bridge = engine(bridge)?;
                // Read OneDrive first: the folder may have just been created.
                call(&bridge, "refresh", json!({}))?;
                let reply = call(&bridge, "set_write_scope", json!({ "path": path }))?;
                host.signal();
                Ok(reply["path"].as_str().unwrap_or(&path).to_string())
            },
            |this, found| {
                this.write_scope = Some(found.clone().into());
                t!("status.write_allowed", path = found).into_owned()
            },
        );
    }

    pub fn forbid_writes(&mut self, cx: &mut Context<Self>) {
        self.run(
            t!("status.switching_read_only").into_owned(),
            cx,
            |bridge, host| {
                call(engine(bridge)?.as_ref(), "set_write_scope", json!({}))?;
                host.signal();
                Ok(())
            },
            |this, ()| {
                this.write_scope = None;
                t!("status.read_only").into_owned()
            },
        );
    }

    pub fn clear_refusals(&mut self, cx: &mut Context<Self>) {
        if let Some(bridge) = &self.bridge {
            let _ = call(bridge, "clear_refusals", json!({}));
        }
        self.refusals.clear();
        self.update_menu();
        cx.notify();
    }

    pub fn set_launch_at_login(&mut self, wanted: bool, cx: &mut Context<Self>) {
        match self.host.set_launch_at_login(wanted) {
            Ok(state) => self.launch_at_login = state,
            Err(e) => self.status = Status::error(e),
        }
        cx.notify();
    }

    pub fn check_updates(&self, _: &mut Context<Self>) {
        self.host.check_updates();
    }

    /// Records the appearance choice. Applying it to the windows is the caller's job.
    pub fn set_appearance(&mut self, appearance: Appearance, cx: &mut Context<Self>) {
        self.settings.appearance = appearance;
        self.settings.save();
        cx.notify();
    }

    pub fn set_language(&mut self, language: Language, cx: &mut Context<Self>) {
        self.settings.language = language;
        self.settings.save();
        i18n::apply(language);
        if !self.busy {
            self.status = self.idle_status();
        }
        self.update_menu_labels();
        self.update_menu();
        cx.refresh_windows();
        cx.notify();
    }
}
