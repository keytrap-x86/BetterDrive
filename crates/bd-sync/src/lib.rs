//! Sync engine: remote delta observer and three-tree local/remote reconciliation.

mod checks;
mod engine;
mod exec;
mod fs;
mod planner;
mod preview;
pub mod push;
mod scan;
mod ws;
pub use engine::{Engine, Kind, Plan, SyncReport, Tally};

use std::collections::{HashSet, VecDeque};

use bd_graph::{DeltaSource, GraphError};
use bd_model::{RemoteChange, RemoteItem};
use bd_store::{mount_item_id, MountSyncMode, SharedMountRow, Store};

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
    #[error("sync cancelled")]
    Cancelled,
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
    on_page: impl FnMut(&RemoteScan),
) -> Result<RemoteScan, SyncError> {
    observe_remote_cancellable(source, store, drive_id, None, on_page).await
}

/// Like [`observe_remote`], checking `cancel` before each delta page fetch so an
/// in-flight initial enumeration can abort cleanly without losing already-committed pages.
pub async fn observe_remote_cancellable(
    source: &mut dyn DeltaSource,
    store: &mut Store,
    drive_id: i64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    mut on_page: impl FnMut(&RemoteScan),
) -> Result<RemoteScan, SyncError> {
    let mut scan = RemoteScan::default();
    let mut link = store.next_delta_request(drive_id)?;
    loop {
        if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
            return Err(SyncError::Cancelled);
        }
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

/// Discovers shared folders from `/me/drive/sharedWithMe` and mounts any that are not
/// already present via a shortcut or existing mount.
pub async fn discover_and_mount_shared_with_me(
    source: &mut dyn DeltaSource,
    store: &mut Store,
    drive_id: i64,
) -> Result<usize, SyncError> {
    let shared = source.shared_with_me().await?;
    let mut mounted = 0usize;
    for item in shared {
        if !item.is_folder || item.package {
            continue;
        }
        let (Some(rd), Some(ri)) = (item.remote_drive_id.as_deref(), item.remote_item_id.as_deref()) else {
            continue;
        };
        if rd.is_empty() || ri.is_empty() {
            continue;
        }
        if store
            .mount_shared_with_me_folder(drive_id, rd, ri, &item.name)?
            .is_some()
        {
            mounted += 1;
        }
    }
    Ok(mounted)
}

/// Replays delta feeds (or paged-children refreshes for Personal OneDrive) for every active
/// mounted shared folder on `drive_id`.
///
/// - Detects and skips recursive shortcut cycles before enumerating children.
/// - Falls back from item-scoped delta to paged-children refresh on HTTP 400/405/501.
/// - Marks revoked shares (HTTP 403/404) inaccessible without crashing or deleting local data.
pub async fn observe_mounts(
    source: &mut dyn DeltaSource,
    store: &mut Store,
    drive_id: i64,
    mut on_page: impl FnMut(&RemoteScan),
) -> Result<RemoteScan, SyncError> {
    let mut scan = RemoteScan::default();
    let mounts = store.list_active_mounts(drive_id)?;
    for mount in mounts {
        if store.has_shortcut_cycle(
            drive_id,
            &mount.anchor_item_id,
            &mount.target_drive_id,
            &mount.target_item_id,
        )? {
            tracing::warn!(
                drive_id,
                mount_id = mount.mount_id,
                target_drive = %mount.target_drive_id,
                target_item = %mount.target_item_id,
                "skipping cyclic shortcut mount"
            );
            continue;
        }
        match mount.sync_mode {
            MountSyncMode::Delta => {
                sync_mount_via_delta(source, store, drive_id, &mount, &mut scan, &mut on_page).await?;
            }
            MountSyncMode::Children => {
                sync_mount_via_children(source, store, drive_id, &mount, &mut scan, &mut on_page).await?;
            }
        }
    }
    Ok(scan)
}

fn rewrite_mount_item(mount: &SharedMountRow, mut it: RemoteItem, local_parent_id: String) -> RemoteItem {
    let orig_id = it.id;
    let target_drive = it
        .remote_drive_id
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| mount.target_drive_id.clone());
    let target_item = it
        .remote_item_id
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| orig_id.clone());
    it.id = mount_item_id(mount.mount_id, &orig_id);
    it.parent_id = Some(local_parent_id);
    it.remote_drive_id = Some(target_drive);
    it.remote_item_id = Some(target_item);
    it.shared = true;
    it
}

fn rewrite_mount_delta_changes(
    store: &Store,
    drive_id: i64,
    mount: &SharedMountRow,
    changes: Vec<RemoteChange>,
) -> Result<Vec<RemoteChange>, SyncError> {
    let mut out = Vec::with_capacity(changes.len());
    for change in changes {
        match change {
            RemoteChange::Upsert(it) => {
                // Skip the mount target root itself; the shortcut anchor in `items` represents it.
                if it.id == mount.target_item_id {
                    continue;
                }
                // Break cyclic nested shortcuts before storing them.
                if it.is_folder && it.is_remote_shortcut() {
                    if let (Some(rd), Some(ri)) = (it.remote_drive_id.as_deref(), it.remote_item_id.as_deref()) {
                        if (rd == mount.target_drive_id && ri == mount.target_item_id)
                            || store.has_shortcut_cycle(drive_id, &mount.anchor_item_id, rd, ri)?
                        {
                            tracing::warn!(
                                mount_id = mount.mount_id,
                                item = %it.name,
                                "breaking recursive shortcut cycle inside mounted share"
                            );
                            continue;
                        }
                    }
                }
                let local_parent = match it.parent_id.as_deref() {
                    Some(pid) if pid == mount.target_item_id => mount.anchor_item_id.clone(),
                    Some(pid) => mount_item_id(mount.mount_id, pid),
                    None => mount.anchor_item_id.clone(),
                };
                out.push(RemoteChange::Upsert(rewrite_mount_item(mount, it, local_parent)));
            }
            RemoteChange::Deleted { id } => {
                if id == mount.target_item_id {
                    continue;
                }
                out.push(RemoteChange::Deleted {
                    id: mount_item_id(mount.mount_id, &id),
                });
            }
        }
    }
    Ok(out)
}

async fn sync_mount_via_delta(
    source: &mut dyn DeltaSource,
    store: &mut Store,
    drive_id: i64,
    mount: &SharedMountRow,
    scan: &mut RemoteScan,
    on_page: &mut impl FnMut(&RemoteScan),
) -> Result<(), SyncError> {
    let mut link = store.next_mount_delta_request(mount.mount_id)?;
    let mut resynced = false;
    loop {
        let page = match source
            .item_delta_page(&mount.target_drive_id, &mount.target_item_id, link.as_deref())
            .await
        {
            Ok(p) => p,
            Err(GraphError::DeltaTokenExpired) if !resynced => {
                tracing::warn!(mount_id = mount.mount_id, "mount delta token expired, resyncing");
                store.reset_mount_delta(mount.mount_id)?;
                resynced = true;
                scan.resynced = true;
                link = None;
                continue;
            }
            Err(GraphError::Status {
                status: 400 | 405 | 501,
                ..
            }) => {
                // Personal OneDrive rejects item-scoped delta: switch permanently to paged children.
                tracing::info!(
                    mount_id = mount.mount_id,
                    "item-scoped delta unsupported; falling back to paged children refresh"
                );
                store.set_mount_sync_mode(mount.mount_id, MountSyncMode::Children)?;
                return sync_mount_via_children(source, store, drive_id, mount, scan, on_page).await;
            }
            Err(e @ (GraphError::AccessDenied(_) | GraphError::NotFound)) => {
                tracing::warn!(
                    mount_id = mount.mount_id,
                    name = %mount.name,
                    error = %e,
                    "shared mount revoked or inaccessible; marking inaccessible"
                );
                store.mark_mount_inaccessible(mount.mount_id, &e.to_string())?;
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        let rewritten = rewrite_mount_delta_changes(store, drive_id, mount, page.changes)?;
        let stats = store.apply_mount_delta_page(
            drive_id,
            mount.mount_id,
            &rewritten,
            page.next_link.as_deref(),
            page.delta_link.as_deref(),
        )?;
        scan.pages += 1;
        scan.upserted += stats.upserted;
        scan.deleted += stats.deleted;
        on_page(scan);
        match (page.next_link, page.delta_link) {
            (_, Some(_)) => return Ok(()),
            (Some(next), None) => link = Some(next),
            (None, None) => return Ok(()),
        }
    }
}

async fn sync_mount_via_children(
    source: &mut dyn DeltaSource,
    store: &mut Store,
    drive_id: i64,
    mount: &SharedMountRow,
    scan: &mut RemoteScan,
    on_page: &mut impl FnMut(&RemoteScan),
) -> Result<(), SyncError> {
    let epoch = store.begin_mount_children_refresh(mount.mount_id)?;
    let mut visited: HashSet<(String, String)> = HashSet::new();
    visited.insert((mount.target_drive_id.clone(), mount.target_item_id.clone()));
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    queue.push_back((mount.target_item_id.clone(), mount.anchor_item_id.clone()));

    while let Some((remote_folder_id, local_parent_id)) = queue.pop_front() {
        let mut next_link: Option<String> = None;
        loop {
            let (items, next) = match source
                .list_children_page(&mount.target_drive_id, &remote_folder_id, next_link.as_deref())
                .await
            {
                Ok(res) => res,
                Err(e @ (GraphError::AccessDenied(_) | GraphError::NotFound)) => {
                    if remote_folder_id == mount.target_item_id {
                        tracing::warn!(
                            mount_id = mount.mount_id,
                            name = %mount.name,
                            error = %e,
                            "shared mount revoked or inaccessible during children refresh"
                        );
                        store.mark_mount_inaccessible(mount.mount_id, &e.to_string())?;
                        return Ok(());
                    }
                    // Subfolder removed or access lost mid-walk: skip it without failing the whole mount.
                    break;
                }
                Err(e) => return Err(e.into()),
            };
            let mut rewritten = Vec::with_capacity(items.len());
            for item in items {
                let orig_id = item.id.clone();
                if item.is_folder && item.is_remote_shortcut() {
                    if let (Some(rd), Some(ri)) = (item.remote_drive_id.as_deref(), item.remote_item_id.as_deref()) {
                        if visited.contains(&(rd.to_owned(), ri.to_owned()))
                            || store.has_shortcut_cycle(drive_id, &mount.anchor_item_id, rd, ri)?
                        {
                            tracing::warn!(
                                mount_id = mount.mount_id,
                                item = %item.name,
                                "breaking recursive shortcut cycle during children refresh"
                            );
                            continue;
                        }
                    }
                }
                let is_sub_folder = item.is_folder && !item.package && !item.is_remote_shortcut();
                let mapped = rewrite_mount_item(mount, item, local_parent_id.clone());
                if is_sub_folder && visited.insert((mount.target_drive_id.clone(), orig_id.clone())) {
                    queue.push_back((orig_id, mapped.id.clone()));
                }
                rewritten.push(mapped);
            }
            let stats = store.apply_mount_children_page(drive_id, mount.mount_id, epoch, &rewritten)?;
            scan.pages += 1;
            scan.upserted += stats.upserted;
            on_page(scan);
            match next {
                Some(l) => next_link = Some(l),
                None => break,
            }
        }
    }
    let swept = store.finish_mount_children_refresh(drive_id, mount.mount_id, epoch)?;
    scan.deleted += swept;
    Ok(())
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
        assert_eq!(
            scan.upserted, 0,
            "unchanged items during re-enumeration do not bump upserted"
        );
        let c = store.counts(d).unwrap();
        assert_eq!(c.files + c.folders, 500, "no duplicate after re-enumeration");
    }

    #[tokio::test]
    async fn cancellable_enumeration_preserves_cursor_for_instant_resume() {
        let (mut store, d) = setup();
        let mut fake = FakeDrive::new(1_000).page_size(100);
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let res = observe_remote_cancellable(&mut fake, &mut store, d, Some(&cancel), |scan| {
            if scan.pages >= 3 {
                cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        })
        .await;
        assert!(matches!(res, Err(SyncError::Cancelled)));
        assert_eq!(fake.requests, 3, "should stop immediately after page 3");
        assert_eq!(store.next_delta_request(d).unwrap().as_deref(), Some("fake:next:300"));

        // Resuming picks up from page 4 with zero lost work.
        let scan = observe_remote(&mut fake, &mut store, d, |_| {}).await.unwrap();
        assert_eq!(scan.pages, 7);
        let c = store.counts(d).unwrap();
        assert_eq!(c.files + c.folders, 1_000);
    }
}
