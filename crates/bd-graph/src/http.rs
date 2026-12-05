use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bd_auth::TokenSource;
use bd_model::{AccountKind, DeltaPage};
use reqwest::{header, StatusCode};
use serde::Deserialize;

use std::path::Path;

use bd_model::RemoteItem;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::wire::{parse_delta_page, parse_item};
use crate::{DeltaSource, GraphError, RemoteDrive, Result};

/// Au-delà, on passe par une session d'envoi (recommandation Microsoft : 10 Mio par fragment).
const SIMPLE_UPLOAD_MAX: u64 = 4 * 1024 * 1024;
/// Taille des fragments : 10 Mio, multiple de 320 Kio comme l'exige Graph.
const CHUNK_SIZE: usize = 10 * 1024 * 1024;

pub const GRAPH_BASE: &str = "https://graph.microsoft.com/v1.0";

/// Trafic « décoré » : Microsoft traite en priorité basse le trafic sans User-Agent ISV.
const USER_AGENT: &str = concat!("ISV|BetterDrive|BetterDrive/", env!("CARGO_PKG_VERSION"));

const MAX_ATTEMPTS: u32 = 8;
const MAX_BACKOFF: Duration = Duration::from_secs(300);

const DELTA_SELECT: &str =
    "id,name,size,eTag,cTag,lastModifiedDateTime,parentReference,folder,file,package,deleted,root";

#[derive(Debug, Clone)]
pub struct DriveInfo {
    pub id: String,
    pub kind: AccountKind,
    pub owner: String,
}

#[derive(Clone)]
pub struct GraphClient {
    http: reqwest::Client,
    tokens: Arc<dyn TokenSource>,
    base: String,
    drive_id: Option<String>,
    simple_upload_max: u64,
    chunk_size: usize,
    delta_top: Option<u32>,
}

impl GraphClient {
    pub fn new(tokens: Arc<dyn TokenSource>) -> Result<Self> {
        Self::with_base(tokens, GRAPH_BASE)
    }

    pub fn with_base(tokens: Arc<dyn TokenSource>, base: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .pool_max_idle_per_host(4)
            .connect_timeout(Duration::from_secs(30))
            .timeout(Duration::from_secs(120))
            .build()?;
        Ok(Self {
            http,
            tokens,
            base: base.trim_end_matches('/').to_owned(),
            drive_id: None,
            simple_upload_max: SIMPLE_UPLOAD_MAX,
            chunk_size: CHUNK_SIZE,
            // Mesuré sur un compte personnel de 67 000 fichiers : 1 000 par page
            // divise par deux la première lecture (177 s -> 80 s) ; au-delà, Graph
            // plafonne à 1 000 sans erreur.
            delta_top: Some(1000),
        })
    }

    /// Cible un drive précis (bibliothèque SharePoint) au lieu de `/me/drive`.
    pub fn for_drive(mut self, drive_id: impl Into<String>) -> Self {
        self.drive_id = Some(drive_id.into());
        self
    }

    /// Taille de page demandée au flux delta (`$top`). Graph l'accepte sans
    /// documenter de maximum ; sans elle, un compte personnel sert environ
    /// 200 éléments par page.
    pub fn with_delta_page_size(mut self, top: Option<u32>) -> Self {
        self.delta_top = top;
        self
    }

    /// Seuils d'envoi réduits, pour tester les sessions sans gros fichiers.
    /// `chunk_size` doit rester un multiple de 320 Kio contre le vrai Graph.
    pub fn with_upload_limits(mut self, simple_upload_max: u64, chunk_size: usize) -> Self {
        self.simple_upload_max = simple_upload_max;
        self.chunk_size = chunk_size.max(1);
        self
    }

    fn drive_path(&self) -> String {
        match &self.drive_id {
            Some(id) => format!("{}/drives/{}", self.base, id),
            None => format!("{}/me/drive", self.base),
        }
    }

    pub async fn drive_info(&self) -> Result<DriveInfo> {
        #[derive(Deserialize)]
        struct Wire {
            id: String,
            #[serde(rename = "driveType", default)]
            drive_type: String,
            owner: Option<Owner>,
        }
        #[derive(Deserialize)]
        struct Owner {
            user: Option<User>,
        }
        #[derive(Deserialize)]
        struct User {
            email: Option<String>,
            #[serde(rename = "displayName")]
            display_name: Option<String>,
        }
        let url = format!("{}?$select=id,driveType,owner", self.drive_path());
        let body = self.get(&url).await?;
        let w: Wire = serde_json::from_slice(&body)?;
        let user = w.owner.and_then(|o| o.user);
        Ok(DriveInfo {
            kind: if w.drive_type == "personal" { AccountKind::Personal } else { AccountKind::Business },
            owner: user
                .and_then(|u| u.email.or(u.display_name))
                .unwrap_or_else(|| w.id.clone()),
            id: w.id,
        })
    }

    async fn get(&self, url: &str) -> Result<Vec<u8>> {
        let resp = self.send(true, || self.http.get(url)).await?;
        Ok(resp.bytes().await?.to_vec())
    }

    /// Envoie une requête, avec reprise sur 401 (une fois), 429 et 5xx (en
    /// respectant `Retry-After`), et traduit les statuts d'erreur utiles au moteur.
    /// `build` est rappelé à chaque tentative ; `auth` vaut `false` pour les URL
    /// pré-authentifiées (sessions d'envoi), qui ne doivent pas recevoir le jeton.
    async fn send(&self, auth: bool, build: impl Fn() -> reqwest::RequestBuilder) -> Result<reqwest::Response> {
        let mut refreshed = false;
        let mut backoff = Duration::from_secs(2);
        for attempt in 1..=MAX_ATTEMPTS {
            let mut req = build();
            if auth {
                req = req.bearer_auth(self.tokens.access_token().await?);
            }
            let resp = match req.send().await {
                Ok(r) => r,
                Err(e) if attempt < MAX_ATTEMPTS && (e.is_timeout() || e.is_connect()) => {
                    tracing::warn!(attempt, error = %e, "erreur réseau, nouvelle tentative");
                    tokio::time::sleep(backoff).await;
                    backoff = (backoff * 2).min(MAX_BACKOFF);
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            let status = resp.status();
            if status.is_success() {
                return Ok(resp);
            }
            match status {
                StatusCode::GONE => return Err(GraphError::DeltaTokenExpired),
                StatusCode::NOT_FOUND => return Err(GraphError::NotFound),
                StatusCode::CONFLICT => return Err(GraphError::NameConflict),
                StatusCode::PRECONDITION_FAILED => return Err(GraphError::PreconditionFailed),
                StatusCode::UNAUTHORIZED if auth && !refreshed => {
                    refreshed = true;
                    self.tokens.invalidate().await;
                    continue;
                }
                _ => {}
            }
            let retryable = matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::GATEWAY_TIMEOUT
            );
            if retryable && attempt < MAX_ATTEMPTS {
                // Retry-After est respecté à la lettre : les requêtes refusées
                // comptent quand même dans le quota.
                let wait = resp
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<u64>().ok())
                    .map(Duration::from_secs)
                    .unwrap_or(backoff);
                tracing::warn!(attempt, status = status.as_u16(), wait_s = wait.as_secs(), "Graph demande d'attendre");
                tokio::time::sleep(wait).await;
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
            if retryable {
                return Err(GraphError::Throttled { attempts: MAX_ATTEMPTS });
            }
            let body = resp.text().await.unwrap_or_default();
            return Err(GraphError::Status { status: status.as_u16(), body: body.chars().take(500).collect() });
        }
        Err(GraphError::Throttled { attempts: MAX_ATTEMPTS })
    }

    /// Diagnostic en lecture seule : la description brute d'un élément désigné
    /// par son chemin, et celle de ses premiers enfants, limitées aux champs qui
    /// disent ce qu'il est (dossier, fichier, paquet OneNote, raccourci…).
    pub async fn inspect_path(&self, path: &str) -> Result<(serde_json::Value, serde_json::Value)> {
        const FIELDS: &str = "id,name,size,folder,file,package,bundle,remoteItem,specialFolder";
        let encoded: Vec<String> = path.split('/').filter(|p| !p.is_empty()).map(encode).collect();
        let base = if encoded.is_empty() {
            format!("{}/root", self.drive_path())
        } else {
            format!("{}/root:/{}:", self.drive_path(), encoded.join("/"))
        };
        let item = serde_json::from_slice(&self.get(&format!("{base}?$select={FIELDS}")).await?)?;
        let children = match self.get(&format!("{base}/children?$select={FIELDS}&$top=10")).await {
            Ok(body) => serde_json::from_slice(&body)?,
            Err(e) => serde_json::json!({ "erreur": e.to_string() }),
        };
        Ok((item, children))
    }

    fn item_url(&self, id: &str) -> String {
        format!("{}/items/{}", self.drive_path(), encode(id))
    }

    /// Adresse d'un enfant par son nom : `/items/{parent}:/{nom}:`.
    fn child_url(&self, parent_id: &str, name: &str) -> String {
        format!("{}/items/{}:/{}:", self.drive_path(), encode(parent_id), encode(name))
    }

    async fn item_from(resp: reqwest::Response) -> Result<RemoteItem> {
        Ok(parse_item(&resp.bytes().await?)?)
    }

    /// Envoi par session, en fragments : reprise possible et mémoire bornée à un fragment.
    async fn upload_session(
        &self,
        create_url: String,
        if_match: Option<&str>,
        conflict: &str,
        src: &Path,
        size: u64,
    ) -> Result<RemoteItem> {
        #[derive(Deserialize)]
        struct Session {
            #[serde(rename = "uploadUrl")]
            upload_url: String,
        }
        let body = serde_json::json!({ "item": { "@microsoft.graph.conflictBehavior": conflict } });
        let resp = self
            .send(true, || {
                let req = self.http.post(&create_url).json(&body);
                match if_match {
                    Some(etag) => req.header(header::IF_MATCH, etag),
                    None => req,
                }
            })
            .await?;
        let session: Session = serde_json::from_slice(&resp.bytes().await?)?;

        let mut file = tokio::fs::File::open(src).await?;
        let mut offset = 0u64;
        let mut buf = vec![0u8; self.chunk_size];
        loop {
            let want = (size - offset).min(self.chunk_size as u64) as usize;
            file.read_exact(&mut buf[..want]).await?;
            let range = format!("bytes {}-{}/{}", offset, offset + want as u64 - 1, size);
            let chunk = bytes::Bytes::copy_from_slice(&buf[..want]);
            let resp = self
                .send(false, || {
                    self.http
                        .put(&session.upload_url)
                        .header(header::CONTENT_RANGE, &range)
                        .header(header::CONTENT_LENGTH, want)
                        .body(chunk.clone())
                })
                .await;
            let resp = match resp {
                Ok(r) => r,
                Err(e) => {
                    // On libère la session côté serveur ; l'envoi sera repris de zéro.
                    let _ = self.http.delete(&session.upload_url).send().await;
                    return Err(e);
                }
            };
            offset += want as u64;
            if offset >= size {
                return Self::item_from(resp).await;
            }
        }
    }
}

fn encode(segment: &str) -> String {
    percent_encoding::utf8_percent_encode(segment, percent_encoding::NON_ALPHANUMERIC).to_string()
}

#[async_trait]
impl RemoteDrive for GraphClient {
    async fn download(&mut self, id: &str, dest: &Path) -> Result<()> {
        // Graph répond par une redirection vers une URL pré-authentifiée ; reqwest
        // la suit sans y renvoyer le jeton. Le contenu va au disque bloc par bloc.
        let url = format!("{}/content", self.item_url(id));
        let mut resp = self.send(true, || self.http.get(&url)).await?;
        let mut file = tokio::fs::File::create(dest).await?;
        while let Some(chunk) = resp.chunk().await? {
            file.write_all(&chunk).await?;
        }
        file.sync_all().await?;
        Ok(())
    }

    async fn upload_new(&mut self, parent_id: &str, name: &str, src: &Path) -> Result<RemoteItem> {
        let size = tokio::fs::metadata(src).await?.len();
        let base = self.child_url(parent_id, name);
        if size > self.simple_upload_max {
            return self.upload_session(format!("{base}/createUploadSession"), None, "fail", src, size).await;
        }
        let content = bytes::Bytes::from(tokio::fs::read(src).await?);
        let url = format!("{base}/content?@microsoft.graph.conflictBehavior=fail");
        let resp = self
            .send(true, || {
                self.http.put(&url).header(header::CONTENT_TYPE, "application/octet-stream").body(content.clone())
            })
            .await?;
        Self::item_from(resp).await
    }

    async fn upload_replace(&mut self, id: &str, if_match: &str, src: &Path) -> Result<RemoteItem> {
        let size = tokio::fs::metadata(src).await?.len();
        let base = self.item_url(id);
        if size > self.simple_upload_max {
            return self
                .upload_session(format!("{base}/createUploadSession"), Some(if_match), "replace", src, size)
                .await;
        }
        let content = bytes::Bytes::from(tokio::fs::read(src).await?);
        let url = format!("{base}/content");
        let resp = self
            .send(true, || {
                self.http
                    .put(&url)
                    .header(header::IF_MATCH, if_match)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .body(content.clone())
            })
            .await?;
        Self::item_from(resp).await
    }

    async fn create_folder(&mut self, parent_id: &str, name: &str) -> Result<RemoteItem> {
        let url = format!("{}/children", self.item_url(parent_id));
        let body = serde_json::json!({
            "name": name,
            "folder": {},
            "@microsoft.graph.conflictBehavior": "fail",
        });
        let resp = self.send(true, || self.http.post(&url).json(&body)).await?;
        Self::item_from(resp).await
    }

    async fn move_item(&mut self, id: &str, new_parent_id: &str, new_name: &str) -> Result<RemoteItem> {
        let url = self.item_url(id);
        let body = serde_json::json!({
            "name": new_name,
            "parentReference": { "id": new_parent_id },
        });
        // Pas de conflictBehavior ici : pour un déplacement, Graph refuse déjà par
        // défaut (409 nameAlreadyExists) si le nom est pris à la destination.
        let resp = self.send(true, || self.http.patch(&url).json(&body)).await?;
        Self::item_from(resp).await
    }

    async fn delete(&mut self, id: &str, if_match: Option<&str>) -> Result<()> {
        let url = self.item_url(id);
        self.send(true, || {
            let req = self.http.delete(&url);
            match if_match {
                Some(etag) => req.header(header::IF_MATCH, etag),
                None => req,
            }
        })
        .await?;
        Ok(())
    }
}

#[async_trait]
impl DeltaSource for GraphClient {
    async fn delta_page(&mut self, link: Option<&str>) -> Result<DeltaPage> {
        let mut first;
        let url = match link {
            Some(l) => l,
            None => {
                first = format!("{}/root/delta?$select={}", self.drive_path(), DELTA_SELECT);
                if let Some(top) = self.delta_top {
                    first.push_str(&format!("&$top={top}"));
                }
                &first
            }
        };
        let body = self.get(url).await?;
        Ok(parse_delta_page(&body)?)
    }
}
