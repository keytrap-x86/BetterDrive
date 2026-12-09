//! Sync engine: remote delta observer and three-tree local/remote reconciliation.

mod checks;
mod engine;
mod exec;
mod fs;
mod planner;
mod preview;
mod scan;
pub use engine::{Engine, Kind, Plan, SyncReport, Tally};

use bd_graph::{DeltaSource, GraphError};
use bd_store::Store;

#[derive(Debug, thiserror::Error)]
pub enum SyncError {
    #[error(transparent)]
    Graph(#[from] GraphError),
    #[error(transparent)]
    Store(#[from] bd_store::StoreError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("“{path}” is unreadable ({why}); {count} unreadable location(s), sync cancelled before any action")]
    Unreadable { path: String, why: String, count: usize },
    #[error("reconciliation does not converge after {0} passes")]
    NoConvergence(u32),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RemoteScan {
    pub pages: u64,
    pub upserted: u64,
    pub deleted: u64,
    /// True if a 410 Gone forced a full re-enumeration.
    pub resynced: bool,
}

/// Replays a drive's delta feed up to the next `deltaLink`.
///
/// Each page is written with its cursor in one transaction, then released:
/// memory use does not depend on the size of the drive, and a hard stop
/// resumes at the next page. `on_page` is called after each page written.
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
                // The cursor is lost. Start from scratch; existing rows stay in the
                // database during re-enumeration and any item absent when the final
                // page commits is marked deleted via `remote_epoch`.
                tracing::warn!(drive_id, "delta token expired, full re-enumeration");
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
                    body: "delta page with neither nextLink nor deltaLink".into(),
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
        let acc = store
            .upsert_account(AccountKind::Business, Some("t"), "u@example.com")
            .unwrap();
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

        // Replay the deltaLink: a single request, nothing new.
        let before = fake.requests;
        let scan = observe_remote(&mut fake, &mut store, d, |_| {}).await.unwrap();
        assert_eq!((scan.pages, scan.upserted), (1, 0));
        assert_eq!(fake.requests, before + 1);
    }

    #[tokio::test]
    async fn interrupted_enumeration_resumes_at_next_page() {
        let (mut store, d) = setup();
        // First run interrupted after 3 pages (simulated by a 410 that is not
        // retried: we stop by returning an error from a failing source).
        struct Failing(FakeDrive, u64);
        #[async_trait::async_trait]
        impl DeltaSource for Failing {
            async fn delta_page(&mut self, link: Option<&str>) -> bd_graph::Result<bd_model::DeltaPage> {
                if self.0.requests >= self.1 {
                    return Err(GraphError::Status {
                        status: 500,
                        body: "coupure".into(),
                    });
                }
                self.0.delta_page(link).await
            }
        }
        let mut failing = Failing(FakeDrive::new(1_000).page_size(100), 3);
        assert!(observe_remote(&mut failing, &mut store, d, |_| {}).await.is_err());
        assert_eq!(store.next_delta_request(d).unwrap().as_deref(), Some("fake:next:300"));

        let mut fake = FakeDrive::new(1_000).page_size(100);
        let scan = observe_remote(&mut fake, &mut store, d, |_| {}).await.unwrap();
        assert_eq!(scan.pages, 7, "only the 7 remaining pages are requested");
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
        assert_eq!(scan.pages, 5);
        assert_eq!(scan.upserted, 0, "unchanged items during re-enumeration do not bump upserted");
        let c = store.counts(d).unwrap();
        assert_eq!(c.files + c.folders, 500, "no duplicate after re-enumeration");
    }
}
