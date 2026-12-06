//! Pont C du moteur, pour les intégrations système. Voir `include/betterdrive.h`.
//!
//! Tout passe par [`Bridge::call`], en JSON : la surface C reste minuscule et
//! le même pont servira à Swift (File Provider) et à Windows (Cloud Files).
//!
//! Opérations :
//! - `root`                          → élément racine
//! - `item`     {id}                 → élément ou null
//! - `children` {parent, cursor?, limit?} → {items, next}
//! - `anchor`                        → numéro du dernier changement connu
//! - `changes`  {anchor, limit?}     → {updated, deleted, anchor, more}
//! - `status`                        → {signedIn, ready}
//! - `login_begin` {client_id}       → {uri, code, expiresIn} : code à saisir dans le navigateur
//! - `login_finish`                  → attend la validation (réseau, jusqu'à 15 min) ; {owner, kind}
//! - `refresh`  {min_interval?}      → lit le flux delta (réseau) ; {pages, upserted, deleted, anchor},
//!   ou {skipped: true} si une relecture date de moins de `min_interval` secondes
//! - `fetch`    {id, dest}           → télécharge le contenu dans le fichier `dest` (réseau)
//!
//!
//! Écritures (voir `write.rs`) : refusées hors du dossier d'écriture, et
//! refusées partout tant qu'aucun dossier d'écriture n'est choisi.
//! - `write_scope`                   → {id, path} ou null
//! - `set_write_scope` {path?}       → choisit le dossier d'écriture par son chemin ; sans chemin, lecture seule
//! - `create_folder` {parent, name}  → élément créé
//! - `create_file`   {parent, name, src} → élément créé (n'écrase jamais)
//! - `replace`       {id, src, base?}    → nouveau contenu, si la version `base` est toujours la bonne
//! - `move`          {id, parent, name}  → renomme ou déplace
//! - `delete`        {id}                → supprime (corbeille OneDrive)
//! - `refusals`                      → les 50 dernières écritures refusées [{when, action, what, code, reason}]
//! - `clear_refusals`                → vide ce journal

mod write;

use std::cell::RefCell;
use std::ffi::{c_char, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bd_auth::{Authenticator, DeviceCode, DEFAULT_SCOPES};
use bd_graph::{GraphClient, RemoteDrive};
use bd_provider::{Item, Provider, ProviderError};
use bd_store::Store;
use serde::Deserialize;
use serde_json::{json, Value};

pub struct Bridge {
    inner: Mutex<Inner>,
    runtime: tokio::runtime::Runtime,
    /// Un seul pour tout le pont : le jeton d'accès est gardé en mémoire et
    /// partagé entre les transferts, au lieu d'être redemandé à chaque appel.
    auth: Arc<Authenticator>,
    /// Fichier qui retient l'identifiant du dossier d'écriture ; absent = lecture seule.
    scope_path: PathBuf,
    /// Journal des écritures refusées, que l'app montre à la personne.
    refusals_path: PathBuf,
    /// Connexion en cours : identifiant de l'application et code émis par Microsoft.
    pending_login: Mutex<Option<(String, DeviceCode)>>,
}

/// La base est ouverte ; le compte, lui, peut ne pas encore être connu.
enum Inner {
    NoAccount(Store),
    Ready { provider: Provider, drive: i64 },
    /// État de passage pendant qu'on change d'état ; jamais observé.
    Moving,
}

impl Inner {
    fn provider(&self) -> Result<&Provider, Failure> {
        match self {
            Inner::Ready { provider, .. } => Ok(provider),
            _ => Err(Failure::new("not_signed_in", "aucun compte connecté")),
        }
    }

    fn drive(&self) -> Result<i64, Failure> {
        match self {
            Inner::Ready { drive, .. } => Ok(*drive),
            _ => Err(Failure::new("not_signed_in", "aucun compte connecté")),
        }
    }

    /// Un autre processus (l'app) a pu enregistrer le compte depuis l'ouverture.
    fn adopt_account(&mut self) {
        let Inner::NoAccount(store) = self else { return };
        let Some(drive) = store.list_drives().ok().and_then(|d| d.first().map(|d| d.drive_id)) else { return };
        if let Inner::NoAccount(store) = std::mem::replace(self, Inner::Moving) {
            *self = Inner::Ready { provider: Provider::new(store, drive), drive };
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Request {
    Root,
    Item { id: String },
    Children { parent: String, cursor: Option<i64>, limit: Option<u32> },
    Anchor,
    Changes { anchor: i64, limit: Option<u32> },
    Status,
    #[serde(rename = "login_begin")]
    LoginBegin { client_id: String },
    #[serde(rename = "login_finish")]
    LoginFinish,
    Refresh {
        /// Ne rien faire si une relecture (de ce processus ou d'un autre) date de moins de tant de secondes.
        min_interval: Option<u64>,
    },
    Fetch { id: String, dest: PathBuf },
    #[serde(rename = "write_scope")]
    WriteScope,
    #[serde(rename = "set_write_scope")]
    SetWriteScope { path: Option<String> },
    #[serde(rename = "create_folder")]
    CreateFolder { parent: String, name: String },
    #[serde(rename = "create_file")]
    CreateFile { parent: String, name: String, src: PathBuf },
    Replace { id: String, src: PathBuf, base: Option<String> },
    Move { id: String, parent: String, name: String },
    Delete { id: String },
    Refusals,
    #[serde(rename = "clear_refusals")]
    ClearRefusals,
}


struct Failure {
    code: &'static str,
    message: String,
}

impl Failure {
    fn new(code: &'static str, e: impl std::fmt::Display) -> Self {
        Self { code, message: e.to_string() }
    }
}

type Reply = Result<Value, Failure>;

impl Bridge {
    /// `data_dir` contient `state.db` et `token.json`, comme pour la ligne de commande.
    pub fn open(data_dir: &Path) -> Result<Self, String> {
        let store = Store::open(&data_dir.join("state.db")).map_err(|e| e.to_string())?;
        let drive = store.list_drives().map_err(|e| e.to_string())?.first().map(|d| d.drive_id);
        // Plusieurs fils appellent le pont (dont une connexion qui attend longtemps).
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let inner = match drive {
            Some(drive) => Inner::Ready { provider: Provider::new(store, drive), drive },
            None => Inner::NoAccount(store),
        };
        Ok(Self {
            inner: Mutex::new(inner),
            runtime,
            auth: Arc::new(Authenticator::new(&data_dir.join("token.json"))),
            scope_path: data_dir.join("write-scope"),
            refusals_path: data_dir.join("refusals.jsonl"),
            pending_login: Mutex::new(None),
        })
    }

    pub fn call(&self, request: &str) -> String {
        let reply = match serde_json::from_str::<Request>(request) {
            Ok(req) => self.dispatch(req),
            Err(e) => Err(Failure::new("bad_request", e)),
        };
        match reply {
            Ok(v) => json!({ "ok": v }),
            Err(f) => json!({ "error": f.message, "code": f.code }),
        }
        .to_string()
    }

    fn dispatch(&self, req: Request) -> Reply {
        // Les deux étapes de la connexion ne tiennent pas le verrou de la base :
        // la seconde peut attendre plusieurs minutes.
        // Les écritures ne tiennent le verrou de la base que pour vérifier puis
        // enregistrer : pendant l'envoi lui-même, d'autres appels passent.
        let req = match req {
            Request::CreateFolder { parent, name } => return self.write(write::Op::CreateFolder { parent, name }),
            Request::CreateFile { parent, name, src } => return self.write(write::Op::CreateFile { parent, name, src }),
            Request::Replace { id, src, base } => return self.write(write::Op::Replace { id, src, base }),
            Request::Move { id, parent, name } => return self.write(write::Op::Move { id, parent, name }),
            Request::Delete { id } => return self.write(write::Op::Delete { id }),
            other => other,
        };
        match req {
            Request::Refusals => return Ok(self.refusals()),
            Request::ClearRefusals => {
                let _ = std::fs::remove_file(&self.refusals_path);
                return Ok(Value::Null);
            }
            Request::LoginBegin { client_id } => return self.login_begin(client_id),
            Request::LoginFinish => return self.login_finish(),
            _ => {}
        }
        let mut inner = self.inner.lock().map_err(|_| Failure::new("internal", "verrou empoisonné"))?;
        inner.adopt_account();
        match req {
            Request::LoginBegin { .. } | Request::LoginFinish | Request::Refusals | Request::ClearRefusals => {
                unreachable!("traité plus haut")
            }
            Request::Status => Ok(json!({
                "signedIn": self.auth.is_logged_in(),
                "ready": matches!(*inner, Inner::Ready { .. }),
            })),
            Request::Root => Ok(self.rights(&inner)?.json(&inner.provider()?.root().map_err(provider_failure)?)),
            Request::Item { id } => {
                let rights = self.rights(&inner)?;
                Ok(inner.provider()?.item(&id).map_err(provider_failure)?.as_ref().map(|i| rights.json(i)).unwrap_or(Value::Null))
            }
            Request::Children { parent, cursor, limit } => {
                let page =
                    inner.provider()?.children(&parent, cursor, limit.unwrap_or(500)).map_err(provider_failure)?;
                let rights = self.rights(&inner)?;
                Ok(json!({ "items": page.items.iter().map(|i| rights.json(i)).collect::<Vec<_>>(), "next": page.next }))
            }
            Request::Anchor => Ok(json!(inner.provider()?.anchor().map_err(provider_failure)?)),
            Request::Changes { anchor, limit } => {
                let c = inner.provider()?.changes_since(anchor, limit.unwrap_or(500)).map_err(provider_failure)?;
                let rights = self.rights(&inner)?;
                Ok(json!({
                    "updated": c.updated.iter().map(|i| rights.json(i)).collect::<Vec<_>>(),
                    "deleted": c.deleted,
                    "anchor": c.anchor,
                    "more": c.more,
                }))
            }
            Request::Refresh { min_interval } => {
                // L'app et l'extension relisent toutes deux OneDrive : un témoin
                // partagé évite qu'elles le fassent coup sur coup.
                let stamp = self.scope_path.with_file_name("refresh.stamp");
                if let Some(min) = min_interval {
                    let recent = std::fs::metadata(&stamp)
                        .and_then(|m| m.modified())
                        .ok()
                        .and_then(|t| t.elapsed().ok())
                        .is_some_and(|age| age.as_secs() < min);
                    if recent {
                        return Ok(json!({ "skipped": true, "pages": 0, "upserted": 0, "deleted": 0 }));
                    }
                }
                let _ = std::fs::write(&stamp, b"");
                let mut graph = self.graph()?;
                self.attach_account(&mut inner, &graph)?;
                let Inner::Ready { provider, drive } = &mut *inner else {
                    return Err(Failure::new("not_signed_in", "aucun compte connecté"));
                };
                let scan = self
                    .runtime
                    .block_on(bd_sync::observe_remote(&mut graph, provider.store_mut(), *drive, |_| {}))
                    .map_err(|e| Failure::new("network", e))?;
                let anchor = provider.anchor().map_err(provider_failure)?;
                Ok(json!({ "pages": scan.pages, "upserted": scan.upserted, "deleted": scan.deleted, "anchor": anchor }))
            }
            Request::WriteScope => {
                let provider = inner.provider()?;
                Ok(match self.scope() {
                    Some(id) => match provider.store().remote_get(inner.drive()?, &id).map_err(internal)? {
                        Some(r) if !r.deleted => {
                            let path = provider.store().path_of(inner.drive()?, &id).map_err(internal)?;
                            json!({ "id": id, "path": path })
                        }
                        _ => Value::Null,
                    },
                    None => Value::Null,
                })
            }
            Request::SetWriteScope { path } => {
                let path = path.unwrap_or_default();
                let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
                let previous = self.scope();
                if let (Some(old), Ok(provider), Ok(drive)) = (&previous, inner.provider(), inner.drive()) {
                    // Les droits de l'ancien dossier changent : le système doit les relire.
                    provider.store().remote_touch_subtree(drive, old).map_err(internal)?;
                }
                if parts.is_empty() {
                    // La racine entière n'est jamais un dossier d'écriture : on repasse en lecture seule.
                    match std::fs::remove_file(&self.scope_path) {
                        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(internal(e)),
                        _ => return Ok(Value::Null),
                    }
                }
                let provider = inner.provider()?;
                let drive = inner.drive()?;
                let mut cur = provider.root().map_err(provider_failure)?.id;
                for part in &parts {
                    let child = provider.store().remote_child(drive, &cur, part).map_err(internal)?;
                    match child {
                        Some(c) if c.is_folder && !c.package => cur = c.id,
                        _ => return Err(Failure::new("not_found", format!("dossier introuvable sur OneDrive : {path}"))),
                    }
                }
                std::fs::write(&self.scope_path, &cur).map_err(internal)?;
                provider.store().remote_touch_subtree(drive, &cur).map_err(internal)?;
                Ok(json!({ "id": cur, "path": parts.join("/") }))
            }
            Request::CreateFolder { .. }
            | Request::CreateFile { .. }
            | Request::Replace { .. }
            | Request::Move { .. }
            | Request::Delete { .. } => unreachable!("traité plus haut"),
            Request::Fetch { id, dest } => {
                if inner.provider()?.item(&id).map_err(provider_failure)?.is_none() {
                    return Err(Failure::new("not_found", format!("élément inconnu : {id}")));
                }
                // Le téléchargement ne touche pas la base : on rend le verrou pendant le réseau.
                drop(inner);
                let mut graph = self.graph()?;
                self.runtime.block_on(graph.download(&id, &dest)).map_err(|e| match e {
                    bd_graph::GraphError::NotFound => Failure::new("not_found", e),
                    other => Failure::new("network", other),
                })?;
                Ok(json!({ "dest": dest }))
            }
        }
    }

    /// Identifiant du dossier d'écriture, relu à chaque fois : l'app et
    /// l'extension sont deux processus et partagent ce réglage par ce fichier.
    fn scope(&self) -> Option<String> {
        let id = std::fs::read_to_string(&self.scope_path).ok()?;
        let id = id.trim();
        (!id.is_empty()).then(|| id.to_owned())
    }

    fn rights<'a>(&self, inner: &'a Inner) -> Result<Rights<'a>, Failure> {
        Ok(Rights {
            store: inner.provider()?.store(),
            drive: inner.drive()?,
            scope: self.scope(),
            seen: RefCell::new(std::collections::HashMap::new()),
        })
    }

    fn locked(&self) -> Result<std::sync::MutexGuard<'_, Inner>, Failure> {
        let mut inner = self.inner.lock().map_err(|_| Failure::new("internal", "verrou empoisonné"))?;
        inner.adopt_account();
        Ok(inner)
    }

    fn write(&self, op: write::Op) -> Reply {
        let scope = self.scope();
        // Ce que la personne a tenté, pour le lui dire si c'est refusé.
        let (action, what) = {
            let inner = self.locked()?;
            let (provider, drive) = (inner.provider()?, inner.drive()?);
            let named = |id: &str| {
                provider.store().remote_get(drive, id).ok().flatten().map(|r| r.name).unwrap_or_else(|| id.to_owned())
            };
            match &op {
                write::Op::CreateFolder { name, .. } => ("create_folder", name.clone()),
                write::Op::CreateFile { name, .. } => ("create_file", name.clone()),
                write::Op::Replace { id, .. } => ("replace", named(id)),
                write::Op::Move { id, name, .. } => ("move", format!("{} → {name}", named(id))),
                write::Op::Delete { id } => ("delete", named(id)),
            }
        };
        let done = self.write_inner(scope.as_deref(), op);
        if let Err(e) = &done {
            // Les fichiers ignorés (.DS_Store…) ne méritent pas d'alerte.
            if !matches!(e, write::WriteError::Ignored(_)) {
                self.note_refusal(action, &what, write_code(e), &e.to_string());
            }
        }
        match done.map_err(write_failure)? {
            Some(item) => {
                let inner = self.locked()?;
                let rights = self.rights(&inner)?;
                let fresh = inner.provider()?.item(&item.id).map_err(provider_failure)?;
                Ok(fresh.as_ref().map(|i| rights.json(i)).unwrap_or(Value::Null))
            }
            None => Ok(Value::Null),
        }
    }

    fn write_inner(&self, scope: Option<&str>, op: write::Op) -> Result<Option<bd_model::RemoteItem>, write::WriteError> {
        use write::WriteError as W;
        let lock = || self.locked().map_err(|f| W::NotSignedIn(f.message));
        // 1. Vérifier, verrou tenu. Aucun appel réseau avant que cela réussisse.
        let (plan, drive) = {
            let inner = lock()?;
            let provider = inner.provider().map_err(|f| W::NotSignedIn(f.message))?;
            let drive = inner.drive().map_err(|f| W::NotSignedIn(f.message))?;
            (write::Guard { store: provider.store(), drive, scope }.check(op)?, drive)
        };
        // 2. Envoyer, sans verrou.
        let mut graph = self.graph().map_err(|f| W::NotSignedIn(f.message))?;
        let done = self.runtime.block_on(plan.run(&mut graph))?;
        // 3. Enregistrer, verrou tenu.
        let inner = lock()?;
        let provider = inner.provider().map_err(|f| W::NotSignedIn(f.message))?;
        write::Guard { store: provider.store(), drive, scope }.record(done)
    }

    /// Ajoute un refus au journal que l'app affiche. Ne doit jamais faire échouer l'appel.
    /// `action` and `code` are stable identifiers the app translates; `reason` is the
    /// engine's own message, kept as a fallback.
    fn note_refusal(&self, action: &str, what: &str, code: &str, reason: &str) {
        use std::io::Write;
        let when = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let line = json!({ "when": when, "action": action, "what": what, "code": code, "reason": reason }).to_string();
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.refusals_path) {
            let _ = writeln!(f, "{line}");
        }
    }

    /// Les derniers refus, du plus récent au plus ancien.
    fn refusals(&self) -> Value {
        let text = std::fs::read_to_string(&self.refusals_path).unwrap_or_default();
        let lines: Vec<Value> = text.lines().rev().take(50).filter_map(|l| serde_json::from_str(l).ok()).collect();
        json!(lines)
    }

    fn login_begin(&self, client_id: String) -> Reply {
        let auth = &self.auth;
        let code = self
            .runtime
            .block_on(auth.begin_device_login(&client_id, DEFAULT_SCOPES))
            .map_err(|e| Failure::new("network", e))?;
        let reply = json!({ "uri": code.verification_uri, "code": code.user_code, "expiresIn": code.expires_in });
        *self.pending_login.lock().map_err(|_| Failure::new("internal", "verrou empoisonné"))? =
            Some((client_id, code));
        Ok(reply)
    }

    fn login_finish(&self) -> Reply {
        let pending = self.pending_login.lock().map_err(|_| Failure::new("internal", "verrou empoisonné"))?.take();
        let Some((client_id, code)) = pending else {
            return Err(Failure::new("bad_request", "aucune connexion en cours : appeler login_begin d'abord"));
        };
        let auth = &self.auth;
        self.runtime
            .block_on(auth.finish_device_login(&client_id, &code))
            .map_err(|e| Failure::new("sign_in_failed", e))?;
        // Le jeton d'accès gardé en mémoire appartenait peut-être à un autre compte.
        self.runtime.block_on(bd_auth::TokenSource::invalidate(&*self.auth));
        let graph = self.graph()?;
        let mut inner = self.inner.lock().map_err(|_| Failure::new("internal", "verrou empoisonné"))?;
        let (owner, kind) = self.attach_account(&mut inner, &graph)?;
        Ok(json!({ "owner": owner, "kind": kind }))
    }

    /// Enregistre le compte et son drive dans la base s'ils n'y sont pas encore.
    /// Renvoie le propriétaire et le type de compte quand il vient de les lire.
    fn attach_account(&self, inner: &mut Inner, graph: &GraphClient) -> Result<(Option<String>, Option<&'static str>), Failure> {
        if matches!(inner, Inner::Ready { .. }) {
            return Ok((None, None));
        }
        let info = self.runtime.block_on(graph.drive_info()).map_err(|e| Failure::new("network", e))?;
        let Inner::NoAccount(store) = std::mem::replace(inner, Inner::Moving) else {
            return Err(Failure::new("internal", "état inattendu"));
        };
        let attached = store
            .upsert_account(info.kind, None, &info.owner)
            .and_then(|acc| store.upsert_drive(acc, &info.id));
        match attached {
            Ok(drive) => {
                *inner = Inner::Ready { provider: Provider::new(store, drive), drive };
                Ok((Some(info.owner), Some(info.kind.as_str())))
            }
            Err(e) => {
                *inner = Inner::NoAccount(store);
                Err(Failure::new("internal", e))
            }
        }
    }

    fn graph(&self) -> Result<GraphClient, Failure> {
        if !self.auth.is_logged_in() {
            return Err(Failure::new("not_signed_in", "aucun jeton : lancer `betterdrive login`"));
        }
        GraphClient::new(self.auth.clone()).map_err(|e| Failure::new("internal", e))
    }
}

fn internal(e: impl std::fmt::Display) -> Failure {
    Failure::new("internal", e)
}

fn write_failure(e: write::WriteError) -> Failure {
    Failure::new(write_code(&e), e)
}

/// Stable code of a write failure, for callers that translate or react to it.
fn write_code(e: &write::WriteError) -> &'static str {
    use write::WriteError as W;
    match e {
        W::ReadOnly => "read_only",
        W::OutOfScope(_) => "out_of_scope",
        W::BadName(_) => "bad_name",
        W::NotFound(_) => "not_found",
        W::NameTaken => "name_taken",
        W::Changed => "changed",
        W::NotAFolder(_) | W::Cycle => "bad_request",
        W::Ignored(_) => "ignored",
        W::NotSignedIn(_) => "not_signed_in",
        // Injoignable : réessayer plus tard a un sens. Refus du serveur : non.
        W::Remote(bd_graph::GraphError::Http(_) | bd_graph::GraphError::Throttled { .. }) => "network",
        W::Remote(bd_graph::GraphError::Auth(_)) => "not_signed_in",
        W::Remote(_) => "rejected",
        W::Store(_) => "internal",
    }
}

fn provider_failure(e: ProviderError) -> Failure {
    match e {
        ProviderError::NotEnumerated => Failure::new("not_enumerated", e),
        other => Failure::new("internal", other),
    }
}

/// Droits d'écriture d'un élément : `can_write` (le renommer, le déplacer, le
/// supprimer, changer son contenu) et `can_add` (y créer des éléments).
struct Rights<'a> {
    store: &'a Store,
    drive: i64,
    scope: Option<String>,
    /// Ce dossier est-il le dossier d'écriture ou dedans ?
    seen: RefCell<std::collections::HashMap<String, bool>>,
}

impl Rights<'_> {
    fn within(&self, id: &str) -> bool {
        let Some(scope) = self.scope.as_deref() else { return false };
        let mut chain = Vec::new();
        let mut cur = Some(id.to_owned());
        let mut found = false;
        while let Some(c) = cur {
            if c == scope {
                found = true;
                break;
            }
            if let Some(&known) = self.seen.borrow().get(&c) {
                found = known;
                break;
            }
            if chain.len() > 4096 {
                break;
            }
            cur = self.store.remote_get(self.drive, &c).ok().flatten().filter(|r| !r.deleted).and_then(|r| r.parent_id);
            chain.push(c);
        }
        self.seen.borrow_mut().extend(chain.into_iter().map(|c| (c, found)));
        found
    }

    fn json(&self, i: &Item) -> Value {
        let parent_in = i.parent_id.as_deref().is_some_and(|p| self.within(p));
        json!({
            "id": i.id,
            "parent": i.parent_id,
            "name": i.name,
            "folder": i.is_folder,
            "size": i.size,
            "modified": i.modified,
            "version": i.version,
            "contentVersion": i.content_version,
            "canWrite": parent_in,
            "canAdd": i.is_folder && (parent_in || self.scope.as_deref() == Some(i.id.as_str())),
        })
    }
}

// ----- Surface C -----

pub struct BdHandle(Bridge);

thread_local! {
    static LAST_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
}

fn to_c(s: String) -> *mut c_char {
    // Un octet nul au milieu est impossible dans notre JSON ; par prudence on le retire.
    CString::new(s.replace('\0', "")).map(CString::into_raw).unwrap_or(std::ptr::null_mut())
}

/// # Safety
/// `data_dir` doit être une chaîne C valide, terminée par un octet nul.
#[no_mangle]
pub unsafe extern "C" fn bd_open(data_dir: *const c_char) -> *mut BdHandle {
    if data_dir.is_null() {
        LAST_ERROR.with(|e| *e.borrow_mut() = Some("data_dir nul".into()));
        return std::ptr::null_mut();
    }
    let dir = CStr::from_ptr(data_dir).to_string_lossy().into_owned();
    match Bridge::open(Path::new(&dir)) {
        Ok(b) => Box::into_raw(Box::new(BdHandle(b))),
        Err(msg) => {
            LAST_ERROR.with(|e| *e.borrow_mut() = Some(msg));
            std::ptr::null_mut()
        }
    }
}

/// # Safety
/// `handle` doit venir de `bd_open` et ne plus être utilisé ensuite.
#[no_mangle]
pub unsafe extern "C" fn bd_close(handle: *mut BdHandle) {
    if !handle.is_null() {
        drop(Box::from_raw(handle));
    }
}

/// # Safety
/// `handle` doit venir de `bd_open` ; `request_json` doit être une chaîne C valide.
#[no_mangle]
pub unsafe extern "C" fn bd_call(handle: *mut BdHandle, request_json: *const c_char) -> *mut c_char {
    if handle.is_null() || request_json.is_null() {
        return to_c(json!({ "error": "argument nul", "code": "bad_request" }).to_string());
    }
    let request = CStr::from_ptr(request_json).to_string_lossy();
    // Une panique ne doit jamais traverser la frontière C.
    let bridge = &(*handle).0;
    let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| bridge.call(&request)))
        .unwrap_or_else(|_| json!({ "error": "panique dans le moteur", "code": "internal" }).to_string());
    to_c(reply)
}

/// # Safety
/// `s` doit venir de `bd_call` ou `bd_last_error`, et n'être rendu qu'une fois.
#[no_mangle]
pub unsafe extern "C" fn bd_string_free(s: *mut c_char) {
    if !s.is_null() {
        drop(CString::from_raw(s));
    }
}

#[no_mangle]
pub extern "C" fn bd_last_error() -> *mut c_char {
    to_c(LAST_ERROR.with(|e| e.borrow().clone()).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bd_model::{AccountKind, RemoteChange, RemoteItem};

    fn item(id: &str, parent: Option<&str>, name: &str, folder: bool) -> RemoteChange {
        RemoteChange::Upsert(RemoteItem {
            id: id.into(),
            parent_id: parent.map(Into::into),
            name: name.into(),
            is_folder: folder,
            size: 7,
            etag: Some(format!("e-{id}")),
            ctag: None,
            quick_xor_hash: None,
            modified: None,
            package: false,
        })
    }

    fn data_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("state.db")).unwrap();
        let acc = store.upsert_account(AccountKind::Personal, None, "test@example.invalid").unwrap();
        let drive = store.upsert_drive(acc, "d").unwrap();
        store
            .apply_delta_page(
                drive,
                &[item("R", None, "root", true), item("D", Some("R"), "Docs", true), item("A", Some("D"), "a.txt", false)],
                None,
                Some("fin"),
            )
            .unwrap();
        dir
    }

    fn ask(b: &Bridge, req: Value) -> Value {
        serde_json::from_str(&b.call(&req.to_string())).unwrap()
    }

    #[test]
    fn answers_listing_requests_in_json() {
        let dir = data_dir();
        let b = Bridge::open(dir.path()).unwrap();
        assert_eq!(ask(&b, json!({"op": "root"}))["ok"]["id"], "R");
        let page = ask(&b, json!({"op": "children", "parent": "D"}));
        assert_eq!(page["ok"]["items"][0]["name"], "a.txt");
        assert_eq!(page["ok"]["items"][0]["folder"], false);
        assert!(page["ok"]["next"].is_null());
        assert!(ask(&b, json!({"op": "item", "id": "inconnu"}))["ok"].is_null());
        let anchor = ask(&b, json!({"op": "anchor"}))["ok"].as_i64().unwrap();
        assert_eq!(anchor, 3);
        let changes = ask(&b, json!({"op": "changes", "anchor": 1}));
        assert_eq!(changes["ok"]["updated"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn errors_are_reported_not_thrown() {
        let dir = data_dir();
        let b = Bridge::open(dir.path()).unwrap();
        assert_eq!(ask(&b, json!({"op": "inexistant"}))["code"], "bad_request");
        assert_eq!(ask(&b, json!({"op": "refresh"}))["code"], "not_signed_in");
        // Une relecture toute récente (même ratée) : la suivante est sautée si on le demande.
        assert_eq!(ask(&b, json!({"op": "refresh", "min_interval": 60}))["ok"]["skipped"], true);
        assert_eq!(ask(&b, json!({"op": "fetch", "id": "nope", "dest": "/tmp/x"}))["code"], "not_found");
        // Sans compte : le pont s'ouvre quand même, pour pouvoir se connecter.
        let empty = tempfile::tempdir().unwrap();
        let b = Bridge::open(empty.path()).unwrap();
        assert_eq!(ask(&b, json!({"op": "status"}))["ok"], json!({"signedIn": false, "ready": false}));
        assert_eq!(ask(&b, json!({"op": "root"}))["code"], "not_signed_in");
        assert_eq!(ask(&b, json!({"op": "login_finish"}))["code"], "bad_request");
    }

    #[test]
    fn writes_are_refused_before_any_network_without_a_write_folder() {
        let dir = data_dir();
        let b = Bridge::open(dir.path()).unwrap();
        assert!(ask(&b, json!({"op": "write_scope"}))["ok"].is_null());
        // Pas de jeton dans ce dossier : un refus "read_only" prouve qu'on n'a rien tenté.
        assert_eq!(ask(&b, json!({"op": "delete", "id": "F"}))["code"], "read_only");
        assert_eq!(ask(&b, json!({"op": "create_folder", "parent": "D", "name": "x"}))["code"], "read_only");
        assert_eq!(ask(&b, json!({"op": "set_write_scope", "path": "Inconnu"}))["code"], "not_found");
        assert_eq!(ask(&b, json!({"op": "set_write_scope", "path": "Docs"}))["ok"]["id"], "D");
        assert_eq!(ask(&b, json!({"op": "write_scope"}))["ok"]["id"], "D");
        // Droits : on peut créer dans le dossier d'écriture, pas le renommer ; son contenu est modifiable.
        let docs = ask(&b, json!({"op": "item", "id": "D"}))["ok"].clone();
        assert_eq!((docs["canAdd"].clone(), docs["canWrite"].clone()), (json!(true), json!(false)));
        assert_eq!(ask(&b, json!({"op": "item", "id": "A"}))["ok"]["canWrite"], true);
        assert_eq!(ask(&b, json!({"op": "root"}))["ok"]["canAdd"], false);
        // Le changement de droits est annoncé au système.
        let changes = ask(&b, json!({"op": "changes", "anchor": 3}));
        assert_eq!(changes["ok"]["updated"].as_array().unwrap().len(), 2);
        // Le réglage est partagé par le fichier : un autre pont (l'extension) le voit.
        let other = Bridge::open(dir.path()).unwrap();
        assert_eq!(ask(&other, json!({"op": "write_scope"}))["ok"]["id"], "D");
        assert!(ask(&b, json!({"op": "set_write_scope"}))["ok"].is_null());
        assert_eq!(ask(&other, json!({"op": "delete", "id": "F"}))["code"], "read_only");
        // Les refus sont notés pour être montrés à la personne.
        let refused = ask(&b, json!({"op": "refusals"}))["ok"].clone();
        assert_eq!(refused.as_array().unwrap().len(), 3);
        assert_eq!(refused[2]["action"], "delete");
        ask(&b, json!({"op": "clear_refusals"}));
        assert_eq!(ask(&other, json!({"op": "refusals"}))["ok"], json!([]));
    }

    #[test]
    fn c_surface_round_trips() {
        let dir = data_dir();
        let path = CString::new(dir.path().to_str().unwrap()).unwrap();
        unsafe {
            let h = bd_open(path.as_ptr());
            assert!(!h.is_null());
            let req = CString::new(r#"{"op":"root"}"#).unwrap();
            let out = bd_call(h, req.as_ptr());
            let text = CStr::from_ptr(out).to_str().unwrap().to_owned();
            bd_string_free(out);
            bd_close(h);
            assert!(text.contains(r#""id":"R""#), "{text}");
        }
    }
}
