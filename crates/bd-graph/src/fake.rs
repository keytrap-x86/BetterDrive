use async_trait::async_trait;
use bd_model::{DeltaPage, RemoteChange, RemoteItem};

use crate::{DeltaSource, GraphError, Result};

/// Faux drive déterministe : `total` éléments servis par pages, sans jamais
/// tenir l'arbre en mémoire. Sert aux tests et à la mesure du pic de RAM.
///
/// Arborescence : un dossier tous les `files_per_folder + 1` éléments, les
/// dossiers étant eux-mêmes imbriqués par groupes de 50.
pub struct FakeDrive {
    total: u64,
    page_size: u64,
    files_per_folder: u64,
    /// Si défini, la requête portant ce lien échoue une fois avec 410 Gone.
    gone_once_at: Option<String>,
    pub requests: u64,
}

impl FakeDrive {
    pub fn new(total: u64) -> Self {
        Self { total, page_size: 200, files_per_folder: 40, gone_once_at: None, requests: 0 }
    }

    pub fn page_size(mut self, n: u64) -> Self {
        self.page_size = n.max(1);
        self
    }

    pub fn gone_once_at(mut self, link: &str) -> Self {
        self.gone_once_at = Some(link.to_owned());
        self
    }

    fn item(&self, n: u64) -> RemoteItem {
        if n == 0 {
            return RemoteItem {
                id: "root".into(),
                parent_id: None,
                name: "root".into(),
                is_folder: true,
                size: 0,
                etag: None,
                ctag: None,
                quick_xor_hash: None,
                modified: None,
                package: false,
            };
        }
        let group = self.files_per_folder + 1;
        let folder_index = (n - 1) / group;
        let is_folder = (n - 1) % group == 0;
        let folder_n = folder_index * group + 1;
        let id = format!("01FAKE{n:012X}");
        if is_folder {
            // Un dossier sur 50 est à la racine, les autres sous le précédent « chef de groupe ».
            let parent = if folder_index % 50 == 0 {
                "root".to_owned()
            } else {
                format!("01FAKE{:012X}", (folder_index - folder_index % 50) * group + 1)
            };
            RemoteItem {
                id,
                parent_id: Some(parent),
                name: format!("Dossier {folder_index:06}"),
                is_folder: true,
                size: 0,
                etag: Some(format!("\"{{{n:032X}}},1\"")),
                ctag: Some(format!("\"c:{{{n:032X}}},0\"")),
                quick_xor_hash: None,
                modified: Some("2026-11-30T08:15:00Z".into()),
                package: false,
            }
        } else {
            RemoteItem {
                id,
                parent_id: Some(format!("01FAKE{folder_n:012X}")),
                name: format!("Document de travail {n:08}.docx"),
                is_folder: false,
                size: 10_000 + (n * 7919) % 5_000_000,
                etag: Some(format!("\"{{{n:032X}}},3\"")),
                ctag: Some(format!("\"c:{{{n:032X}}},2\"")),
                quick_xor_hash: Some(format!("{:027X}=", n.wrapping_mul(0x9E37_79B9_7F4A_7C15))),
                modified: Some("2026-11-30T08:15:00Z".into()),
                package: false,
            }
        }
    }
}

#[async_trait]
impl DeltaSource for FakeDrive {
    async fn delta_page(&mut self, link: Option<&str>) -> Result<DeltaPage> {
        self.requests += 1;
        if let (Some(gone), Some(l)) = (&self.gone_once_at, link) {
            if gone == l {
                self.gone_once_at = None;
                return Err(GraphError::DeltaTokenExpired);
            }
        }
        let start = match link {
            None => 0,
            Some(l) if l.starts_with("fake:delta") => {
                // Rien de neuf depuis la dernière énumération.
                return Ok(DeltaPage { delta_link: Some(l.to_owned()), ..Default::default() });
            }
            Some(l) => l
                .strip_prefix("fake:next:")
                .and_then(|n| n.parse::<u64>().ok())
                .ok_or_else(|| GraphError::Status { status: 400, body: format!("lien inconnu {l}") })?,
        };
        let end = (start + self.page_size).min(self.total);
        let changes = (start..end).map(|n| RemoteChange::Upsert(self.item(n))).collect();
        Ok(if end >= self.total {
            DeltaPage { changes, next_link: None, delta_link: Some("fake:delta:1".into()) }
        } else {
            DeltaPage { changes, next_link: Some(format!("fake:next:{end}")), delta_link: None }
        })
    }
}
