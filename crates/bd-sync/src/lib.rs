//! Moteur de synchro. Pour l'instant : l'observateur distant seulement, qui
//! tient l'arbre distant à jour dans SQLite à partir du flux delta.

mod engine;
pub use engine::{Engine, Kind, Plan, SyncReport, Tally};

use bd_graph::{DeltaSource, GraphError};
use bd_store::Store;

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error(transparent)]
    Graph(#[from] GraphError),
    #[error(transparent)]
    Store(#[from] bd_store::StoreError),
    #[error("io : {0}")]
    Io(#[from] std::io::Error),
    #[error("« {path} » est illisible ({why}) ; {count} emplacement(s) illisible(s), synchronisation annulée avant toute action")]
    Unreadable { path: String, why: String, count: usize },
    #[error("la réconciliation ne converge pas après {0} passes")]
    NoConvergence(u32),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RemoteScan {
    pub pages: u64,
    pub upserted: u64,
    pub deleted: u64,
    /// Vrai si un 410 Gone a forcé une réénumération complète.
    pub resynced: bool,
}

/// Rejoue le flux delta d'un drive jusqu'au prochain `deltaLink`.
///
/// Chaque page est écrite avec son curseur dans une transaction, puis libérée :
/// la mémoire utilisée ne dépend pas de la taille du drive, et un arrêt brutal
/// reprend à la page suivante. `on_page` est appelé après chaque page écrite.
pub async fn observe_remote(
    source: &mut dyn DeltaSource,
    store: &mut Store,
    drive_id: i64,
    mut on_page: impl FnMut(&RemoteScan),
) -> Result<RemoteScan, SyncError> {
    let mut scan = RemoteScan::default();
    let mut link = store.next_delta_request(drive_id)?;
    loop {
        let page = match source.delta_page(link.as_deref()).await {
            Ok(p) => p,
            Err(GraphError::DeltaTokenExpired) if !scan.resynced => {
                // Le curseur est perdu. On repart de zéro ; les lignes existantes
                // restent en base et seront réécrites par la réénumération.
                // TODO(bd-sync) : détecter les éléments disparus pendant la coupure
                // (arbre fantôme), sans rien supprimer localement entre-temps.
                tracing::warn!(drive_id, "jeton delta expiré, réénumération complète");
                store.reset_delta(drive_id)?;
                scan.resynced = true;
                link = None;
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let stats = store.apply_delta_page(
            drive_id,
            &page.changes,
            page.next_link.as_deref(),
            page.delta_link.as_deref(),
        )?;
        scan.pages += 1;
        scan.upserted += stats.upserted;
        scan.deleted += stats.deleted;
        on_page(&scan);
        match (page.next_link, page.delta_link) {
            (_, Some(_)) => return Ok(scan),
            (Some(next), None) => link = Some(next),
            (None, None) => {
                return Err(GraphError::Status {
                    status: 200,
                    body: "page delta sans nextLink ni deltaLink".into(),
                }
                .into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bd_graph::FakeDrive;
    use bd_model::AccountKind;

    fn setup() -> (Store, i64) {
        let store = Store::open_in_memory().unwrap();
        let acc = store.upsert_account(AccountKind::Business, Some("t"), "u@example.com").unwrap();
        let d = store.upsert_drive(acc, "drive").unwrap();
        (store, d)
    }

    #[tokio::test]
    async fn full_enumeration_then_idle_replay() {
        let (mut store, d) = setup();
        let mut fake = FakeDrive::new(1_000).page_size(128);
        let scan = observe_remote(&mut fake, &mut store, d, |_| {}).await.unwrap();
        assert_eq!(scan.upserted, 1_000);
        assert_eq!(scan.pages, 8);
        let c = store.counts(d).unwrap();
        assert_eq!(c.files + c.folders, 1_000);

        // Rejouer le deltaLink : une seule requête, rien de neuf.
        let before = fake.requests;
        let scan = observe_remote(&mut fake, &mut store, d, |_| {}).await.unwrap();
        assert_eq!((scan.pages, scan.upserted), (1, 0));
        assert_eq!(fake.requests, before + 1);
    }

    #[tokio::test]
    async fn interrupted_enumeration_resumes_at_next_page() {
        let (mut store, d) = setup();
        // Première exécution interrompue après 3 pages (simulée par un 410 non repris :
        // on arrête en renvoyant une erreur depuis une source qui tombe).
        struct Failing(FakeDrive, u64);
        #[async_trait::async_trait]
        impl DeltaSource for Failing {
            async fn delta_page(&mut self, link: Option<&str>) -> bd_graph::Result<bd_model::DeltaPage> {
                if self.0.requests >= self.1 {
                    return Err(GraphError::Status { status: 500, body: "coupure".into() });
                }
                self.0.delta_page(link).await
            }
        }
        let mut failing = Failing(FakeDrive::new(1_000).page_size(100), 3);
        assert!(observe_remote(&mut failing, &mut store, d, |_| {}).await.is_err());
        assert_eq!(store.next_delta_request(d).unwrap().as_deref(), Some("fake:next:300"));

        let mut fake = FakeDrive::new(1_000).page_size(100);
        let scan = observe_remote(&mut fake, &mut store, d, |_| {}).await.unwrap();
        assert_eq!(scan.pages, 7, "seules les 7 pages restantes sont demandées");
        let c = store.counts(d).unwrap();
        assert_eq!(c.files + c.folders, 1_000);
    }

    #[tokio::test]
    async fn gone_triggers_one_full_resync() {
        let (mut store, d) = setup();
        let mut fake = FakeDrive::new(500).page_size(100);
        observe_remote(&mut fake, &mut store, d, |_| {}).await.unwrap();

        let mut fake = FakeDrive::new(500).page_size(100).gone_once_at("fake:delta:1");
        let scan = observe_remote(&mut fake, &mut store, d, |_| {}).await.unwrap();
        assert!(scan.resynced);
        assert_eq!(scan.upserted, 500);
        let c = store.counts(d).unwrap();
        assert_eq!(c.files + c.folders, 500, "pas de doublon après réénumération");
    }
}
