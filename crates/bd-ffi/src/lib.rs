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
//! - `refresh`                       → lit le flux delta (réseau) ; {pages, upserted, deleted, anchor}
//! - `fetch`    {id, dest}           → télécharge le contenu dans le fichier `dest` (réseau)
//!
//! Aucune opération n'écrit sur OneDrive.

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
    token_path: PathBuf,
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
    Refresh,
    Fetch { id: String, dest: PathBuf },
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
            token_path: data_dir.join("token.json"),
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
        match req {
            Request::LoginBegin { client_id } => return self.login_begin(client_id),
            Request::LoginFinish => return self.login_finish(),
            _ => {}
        }
        let mut inner = self.inner.lock().map_err(|_| Failure::new("internal", "verrou empoisonné"))?;
        inner.adopt_account();
        match req {
            Request::LoginBegin { .. } | Request::LoginFinish => unreachable!("traité plus haut"),
            Request::Status => Ok(json!({
                "signedIn": Authenticator::new(&self.token_path).is_logged_in(),
                "ready": matches!(*inner, Inner::Ready { .. }),
            })),
            Request::Root => Ok(item_json(&inner.provider()?.root().map_err(provider_failure)?)),
            Request::Item { id } => {
                Ok(inner.provider()?.item(&id).map_err(provider_failure)?.as_ref().map(item_json).unwrap_or(Value::Null))
            }
            Request::Children { parent, cursor, limit } => {
                let page =
                    inner.provider()?.children(&parent, cursor, limit.unwrap_or(500)).map_err(provider_failure)?;
                Ok(json!({ "items": page.items.iter().map(item_json).collect::<Vec<_>>(), "next": page.next }))
            }
            Request::Anchor => Ok(json!(inner.provider()?.anchor().map_err(provider_failure)?)),
            Request::Changes { anchor, limit } => {
                let c = inner.provider()?.changes_since(anchor, limit.unwrap_or(500)).map_err(provider_failure)?;
                Ok(json!({
                    "updated": c.updated.iter().map(item_json).collect::<Vec<_>>(),
                    "deleted": c.deleted,
                    "anchor": c.anchor,
                    "more": c.more,
                }))
            }
            Request::Refresh => {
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

    fn login_begin(&self, client_id: String) -> Reply {
        let auth = Authenticator::new(&self.token_path);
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
        let auth = Authenticator::new(&self.token_path);
        self.runtime
            .block_on(auth.finish_device_login(&client_id, &code))
            .map_err(|e| Failure::new("sign_in_failed", e))?;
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
        let auth = Authenticator::new(&self.token_path);
        if !auth.is_logged_in() {
            return Err(Failure::new("not_signed_in", "aucun jeton : lancer `betterdrive login`"));
        }
        GraphClient::new(Arc::new(auth)).map_err(|e| Failure::new("internal", e))
    }
}

fn provider_failure(e: ProviderError) -> Failure {
    match e {
        ProviderError::NotEnumerated => Failure::new("not_enumerated", e),
        other => Failure::new("internal", other),
    }
}

fn item_json(i: &Item) -> Value {
    json!({
        "id": i.id,
        "parent": i.parent_id,
        "name": i.name,
        "folder": i.is_folder,
        "size": i.size,
        "modified": i.modified,
        "version": i.version,
        "contentVersion": i.content_version,
    })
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
        assert_eq!(ask(&b, json!({"op": "fetch", "id": "nope", "dest": "/tmp/x"}))["code"], "not_found");
        // Sans compte : le pont s'ouvre quand même, pour pouvoir se connecter.
        let empty = tempfile::tempdir().unwrap();
        let b = Bridge::open(empty.path()).unwrap();
        assert_eq!(ask(&b, json!({"op": "status"}))["ok"], json!({"signedIn": false, "ready": false}));
        assert_eq!(ask(&b, json!({"op": "root"}))["code"], "not_signed_in");
        assert_eq!(ask(&b, json!({"op": "login_finish"}))["code"], "bad_request");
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
