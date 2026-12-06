//! État de l'app et ses actions. Le moteur est appelé hors du fil principal :
//! ses appels peuvent attendre le réseau.

use std::sync::Arc;
use std::time::Duration;

use bd_ffi::Bridge;
use gpui_kit::{AppContext as _, AsyncApp, ClipboardItem, Context, SharedString, WeakEntity};
use serde_json::{json, Value};

use crate::host::Host;

/// Une écriture que le moteur a refusée, à montrer telle quelle.
#[derive(Clone)]
pub struct Refusal {
    pub key: SharedString,
    pub text: SharedString,
}

pub struct AppState {
    host: Arc<dyn Host>,
    bridge: Option<Arc<Bridge>>,
    pub status: SharedString,
    pub failed: bool,
    pub busy: bool,
    pub signed_in: bool,
    /// Code à saisir sur la page Microsoft pendant une connexion.
    pub login_code: Option<SharedString>,
    /// Heure de la dernière relecture automatique de OneDrive.
    pub last_sync: Option<SharedString>,
    /// Dossier où l'écriture est autorisée (`None` : lecture seule partout).
    pub write_scope: Option<SharedString>,
    pub refusals: Vec<Refusal>,
    pub folder_enabled: Option<bool>,
    pub launch_at_login: bool,
    pub updates_available: bool,
    pub version: SharedString,
    pub data_path: SharedString,
}

/// Appelle le moteur et renvoie la valeur de `ok`.
fn call(bridge: &Bridge, op: &str, mut params: Value) -> Result<Value, String> {
    params["op"] = json!(op);
    let reply: Value = serde_json::from_str(&bridge.call(&params.to_string())).map_err(|e| e.to_string())?;
    match reply.get("error").and_then(Value::as_str) {
        Some(message) => Err(message.to_string()),
        None => Ok(reply.get("ok").cloned().unwrap_or(Value::Null)),
    }
}

fn now() -> SharedString {
    chrono::Local::now().format("%H:%M:%S").to_string().into()
}

/// Relit OneDrive et renvoie une phrase de résumé.
fn read_remote(bridge: &Bridge, host: &dyn Host) -> Result<String, String> {
    let reply = call(bridge, "refresh", json!({}))?;
    host.signal();
    Ok(format!(
        "Lu : {} éléments, {} suppressions.",
        reply["upserted"].as_u64().unwrap_or(0),
        reply["deleted"].as_u64().unwrap_or(0)
    ))
}

impl AppState {
    pub fn new(host: Arc<dyn Host>, cx: &mut Context<Self>) -> Self {
        let (bridge, data_path, open_error) = match host.data_dir() {
            Ok(dir) => match Bridge::open(&dir) {
                Ok(bridge) => (Some(Arc::new(bridge)), dir.display().to_string(), None),
                Err(e) => (None, dir.display().to_string(), Some(e)),
            },
            Err(e) => (None, "(introuvable)".to_string(), Some(e)),
        };
        let mut this = Self {
            bridge,
            status: "Prêt.".into(),
            failed: false,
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
            host,
        };
        match open_error {
            Some(e) => this.fail(e),
            None => this.load_status(),
        }
        this.load_refusals();
        this.update_menu();

        // Relecture automatique de OneDrive toutes les 10 secondes, fenêtre ouverte ou non.
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
            cx.background_executor().timer(Duration::from_secs(10)).await;
            let Ok(job) = this.update(cx, |this, _| this.auto_refresh_job()) else { break };
            let Some((bridge, host)) = job else { continue };
            let done = cx
                .background_spawn(async move {
                    let reply = call(&bridge, "refresh", json!({ "min_interval": 8 })).ok()?;
                    let changed = reply["upserted"].as_u64().unwrap_or(0) + reply["deleted"].as_u64().unwrap_or(0) > 0;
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
        })
        .detach();

        // L'extension note ses refus dans un fichier partagé : on le relit régulièrement.
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| loop {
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
        })
        .detach();
        this
    }

    /// État de démonstration, sans moteur : pour voir la fenêtre remplie.
    pub fn demo(host: Arc<dyn Host>) -> Self {
        Self {
            bridge: None,
            status: "Connecté. Lu : 66 923 éléments, 0 suppressions.".into(),
            failed: false,
            busy: false,
            signed_in: true,
            login_code: None,
            last_sync: Some("01:23:45".into()),
            write_scope: Some("BetterDrive-Test".into()),
            refusals: vec![
                Refusal { key: "2".into(), text: "01:20:11  Impossible de créer « rapport?.txt » : nom refusé par OneDrive".into() },
                Refusal { key: "1".into(), text: "01:19:02  Impossible de déplacer « Notes » : hors du dossier autorisé".into() },
            ],
            folder_enabled: Some(true),
            launch_at_login: false,
            updates_available: true,
            version: host.version().into(),
            data_path: "~/Library/Group Containers/…/BetterDrive".into(),
            host,
        }
    }

    pub fn menu_summary(&self) -> String {
        if !self.signed_in {
            return "Pas connecté à OneDrive".into();
        }
        match &self.last_sync {
            Some(at) => format!("À jour à {}", &at[..at.len().min(5)]),
            None => "Connecté à OneDrive".into(),
        }
    }

    fn update_menu(&self) {
        self.host.set_menu(&self.menu_summary(), !self.refusals.is_empty());
    }

    fn fail(&mut self, message: impl std::fmt::Display) {
        self.status = format!("Erreur : {message}").into();
        self.failed = true;
    }

    fn load_status(&mut self) {
        let Some(bridge) = self.bridge.clone() else { return };
        match call(&bridge, "status", json!({})) {
            Ok(reply) => {
                self.signed_in = reply["signedIn"].as_bool().unwrap_or(false) && reply["ready"].as_bool().unwrap_or(false);
                self.status = if self.signed_in { "Connecté à OneDrive." } else { "Pas encore connecté à OneDrive." }.into();
                if self.signed_in {
                    self.write_scope = call(&bridge, "write_scope", json!({}))
                        .ok()
                        .and_then(|v| v["path"].as_str().map(|s| SharedString::from(s.to_string())));
                }
            }
            Err(e) => self.fail(e),
        }
    }

    /// Relit le journal des écritures refusées (petit fichier, sans réseau).
    fn load_refusals(&mut self) {
        let Some(bridge) = self.bridge.clone() else { return };
        let Ok(Value::Array(list)) = call(&bridge, "refusals", json!({})) else { return };
        let count = list.len();
        self.refusals = list
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                let when = chrono::DateTime::from_timestamp(entry["when"].as_f64().unwrap_or(0.0) as i64, 0)
                    .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
                    .unwrap_or_default();
                Refusal {
                    key: format!("{}-{}", count - index, when).into(),
                    text: format!(
                        "{when}  Impossible de {} « {} » : {}",
                        entry["action"].as_str().unwrap_or(""),
                        entry["what"].as_str().unwrap_or(""),
                        entry["reason"].as_str().unwrap_or("")
                    )
                    .into(),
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

    /// Lance un travail hors du fil principal, puis applique son résultat.
    fn run<T: Send + 'static>(
        &mut self,
        label: &str,
        cx: &mut Context<Self>,
        work: impl FnOnce(Option<Arc<Bridge>>, Arc<dyn Host>) -> Result<T, String> + Send + 'static,
        done: impl FnOnce(&mut Self, T) -> String + 'static,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.failed = false;
        self.status = label.to_string().into();
        cx.notify();
        let bridge = self.bridge.clone();
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let result = cx.background_spawn(async move { work(bridge, host) }).await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(value) => this.status = done(this, value).into(),
                    Err(e) => this.fail(e),
                }
                this.update_menu();
                cx.notify();
            });
        })
        .detach();
    }

    /// Connexion par code : la page Microsoft s'ouvre, on y saisit le code affiché.
    pub fn sign_in(&mut self, cx: &mut Context<Self>) {
        let client_id = self.host.client_id();
        let Some(bridge) = self.bridge.clone() else { return };
        if client_id.is_empty() {
            self.fail("identifiant d'application manquant (BD_CLIENT_ID).");
            cx.notify();
            return;
        }
        if self.busy {
            return;
        }
        self.busy = true;
        self.failed = false;
        self.status = "Demande d'un code de connexion…".into();
        cx.notify();
        let host = self.host.clone();
        cx.spawn(async move |this: WeakEntity<Self>, cx: &mut AsyncApp| {
            let engine = bridge.clone();
            let begin = cx
                .background_spawn(async move { call(&engine, "login_begin", json!({ "client_id": client_id })) })
                .await;
            let outcome: Result<String, String> = match begin {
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
                        this.status =
                            format!("Saisis le code {code} sur la page Microsoft qui vient de s'ouvrir (il est déjà copié).").into();
                        cx.notify();
                    });
                    let engine = bridge.clone();
                    let finish = cx.background_spawn(async move { call(&engine, "login_finish", json!({})) }).await;
                    match finish {
                        Err(e) => Err(e),
                        Ok(_) => {
                            let _ = this.update(cx, |this, cx| {
                                this.login_code = None;
                                this.signed_in = true;
                                this.status = "Connecté. Première lecture du OneDrive…".into();
                                cx.notify();
                            });
                            let engine = bridge.clone();
                            cx.background_spawn(async move { read_remote(&engine, host.as_ref()) }).await
                        }
                    }
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.login_code = None;
                match outcome {
                    Ok(summary) => this.status = format!("Connecté. {summary} Tu peux activer le dossier.").into(),
                    Err(e) => this.fail(e),
                }
                this.update_menu();
                cx.notify();
            });
        })
        .detach();
    }

    pub fn set_folder(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let label = if enabled { "Activation du dossier…" } else { "Retrait du dossier…" };
        self.run(label, cx, move |_, host| host.set_folder(enabled), move |this, ()| {
            this.folder_enabled = this.host.folder_enabled().or(Some(enabled));
            if enabled {
                "Dossier activé. S'il reste vide, autorise BetterDrive dans Réglages Système > Général > Ouverture et extensions > Fournisseurs de fichiers.".into()
            } else {
                "Dossier retiré. Rien n'a été supprimé sur OneDrive.".into()
            }
        });
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.run(
            "Lecture du OneDrive…",
            cx,
            |bridge, host| read_remote(bridge.ok_or("moteur indisponible")?.as_ref(), host.as_ref()),
            |this, summary| {
                this.last_sync = Some(now());
                summary
            },
        );
    }

    /// Autorise les écritures dans un seul dossier du OneDrive ; partout ailleurs, lecture seule.
    pub fn allow_writes(&mut self, folder: &str, cx: &mut Context<Self>) {
        let path = folder.trim_matches(|c| c == '/' || c == ' ').to_string();
        if path.is_empty() {
            self.fail("indique le chemin du dossier de test dans OneDrive.");
            cx.notify();
            return;
        }
        self.run(
            "Recherche du dossier…",
            cx,
            move |bridge, host| {
                let bridge = bridge.ok_or("moteur indisponible")?;
                // Relit d'abord OneDrive : le dossier vient peut-être d'être créé.
                call(&bridge, "refresh", json!({}))?;
                let reply = call(&bridge, "set_write_scope", json!({ "path": path }))?;
                host.signal();
                Ok(reply["path"].as_str().unwrap_or(&path).to_string())
            },
            |this, found| {
                this.write_scope = Some(found.clone().into());
                format!("Écriture autorisée dans « {found} » seulement. Le reste du OneDrive reste en lecture seule.")
            },
        );
    }

    pub fn forbid_writes(&mut self, cx: &mut Context<Self>) {
        self.run(
            "Retour en lecture seule…",
            cx,
            |bridge, host| {
                call(bridge.ok_or("moteur indisponible")?.as_ref(), "set_write_scope", json!({}))?;
                host.signal();
                Ok(())
            },
            |this, ()| {
                this.write_scope = None;
                "Lecture seule partout.".into()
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
            Err(e) => self.fail(e),
        }
        cx.notify();
    }

    pub fn check_updates(&self, _: &mut Context<Self>) {
        self.host.check_updates();
    }
}
