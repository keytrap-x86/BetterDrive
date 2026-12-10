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

/// Summary of an instant lazy drive bootstrap (`delta?token=latest` + root children +
/// optional pre-loading of folder chains containing already-hydrated local files).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LazyBootstrapReport {
    pub upserted: u64,
    pub preloaded_folders: u64,
    pub remaining_unloaded_folders: u64,
}

/// Summary of one parallel background folder-fill batch.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FillBatchReport {
    pub folders_filled: u64,
    pub items_upserted: u64,
    pub remaining_unloaded_folders: u64,
}

/// Bootstraps a Business or SharePoint drive offline by importing metadata directly from
/// Microsoft OneDrive's local `SyncEngineDatabase.db` using only 2 Graph HTTP calls:
/// 1. `GET /root` (retrieves `root.id` to derive the 4-byte SharePoint drive prefix).
/// 2. `GET /root/delta?token=latest` (anchors real-time incremental delta updates).
///
/// Returns `Ok(None)` when the drive format is unsupported (e.g. Personal OneDrive),
/// `od_db_path` is absent/locked/unreadable, or no synced scope matches `criteria`,
/// allowing callers to fall back seamlessly to [`bootstrap_lazy_drive`].
pub async fn bootstrap_from_onedrive_db(
    graph: &bd_graph::GraphClient,
    store: &mut Store,
    drive_id: i64,
    od_db_path: &std::path::Path,
    criteria: &bd_store::OneDriveDbMatch<'_>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    on_progress: impl FnMut(u64, u64),
) -> Result<Option<bd_store::OneDriveDbImportReport>, SyncError> {
    let is_cancelled = || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed));
    if is_cancelled() {
        return Err(SyncError::Cancelled);
    }
    if !od_db_path.is_file() {
        return Ok(None);
    }

    let root = graph.root_item().await?;
    if is_cancelled() {
        return Err(SyncError::Cancelled);
    }
    if bd_store::extract_spo_drive_prefix4(&root.id).is_none() {
        return Ok(None);
    }

    let delta_link = graph.delta_latest_link().await?;
    if is_cancelled() {
        return Err(SyncError::Cancelled);
    }

    match store.import_from_onedrive_db(drive_id, &root, &delta_link, od_db_path, criteria, cancel, on_progress) {
        Ok(report) => Ok(report),
        Err(bd_store::StoreError::Cancelled) => Err(SyncError::Cancelled),
        Err(e) => Err(e.into()),
    }
}

/// Bootstraps a large drive in seconds without downloading all 100k–1M+ metadata items:
/// 1. Captures the current `deltaLink` via `delta?token=latest` (1 HTTP call).
/// 2. Fetches root metadata + root direct children (2 HTTP calls).
/// 3. Optionally resolves and pre-loads ONLY the folder chains in `preload_relative_dirs`
///    (folders containing already-hydrated local files during in-place OneDrive takeover)
///    in parallel level-by-level so every hydrated local file has its `QuickXorHash` ready
///    before `reconcile()` runs.
/// 4. Commits `deltaLink` so real-time push notifications, incremental delta, on-demand
///    folder opening, and parallel background fill work immediately.
pub async fn bootstrap_lazy_drive(
    graph: &bd_graph::GraphClient,
    store: &mut Store,
    drive_id: i64,
    preload_relative_dirs: &[Vec<String>],
    cancel: Option<&std::sync::atomic::AtomicBool>,
    mut on_progress: impl FnMut(u64),
) -> Result<LazyBootstrapReport, SyncError> {
    let is_cancelled = || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed));
    if is_cancelled() {
        return Err(SyncError::Cancelled);
    }

    let delta_link = graph.delta_latest_link().await?;
    if is_cancelled() {
        return Err(SyncError::Cancelled);
    }

    let root = graph.root_item().await?;
    store.upsert_lazy_root(drive_id, &root)?;
    let root_children = graph.list_all_children(&root.id).await?;
    let mut upserted = store.apply_folder_children(drive_id, &root.id, &root_children, true)?;
    let mut preloaded_folders = 1u64;
    on_progress(upserted);

    // Pre-load folder chains containing locally hydrated files level-by-level in parallel
    // (capped at 6 concurrent HTTP/2 calls matching `GraphClient`'s concurrency cap).
    let max_depth = preload_relative_dirs.iter().map(Vec::len).max().unwrap_or(0);
    for depth in 0..max_depth {
        if is_cancelled() {
            return Err(SyncError::Cancelled);
        }
        let mut unique_prefixes: Vec<&[String]> = Vec::new();
        let mut seen_keys: HashSet<String> = HashSet::new();
        for chain in preload_relative_dirs {
            if chain.len() > depth {
                let prefix = &chain[..=depth];
                let key = prefix.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>().join("/");
                if seen_keys.insert(key) {
                    unique_prefixes.push(prefix);
                }
            }
        }
        let mut to_fetch: Vec<String> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        for prefix in unique_prefixes {
            let mut cur_id = root.id.clone();
            let mut found = true;
            for seg in prefix {
                match store.effective_child(drive_id, &cur_id, seg)? {
                    Some(row) if row.is_folder && !row.deleted => cur_id = row.id,
                    _ => {
                        found = false;
                        break;
                    }
                }
            }
            if found && !store.is_folder_loaded(drive_id, &cur_id)? && seen_ids.insert(cur_id.clone()) {
                to_fetch.push(cur_id);
            }
        }
        if to_fetch.is_empty() {
            continue;
        }
        let mut join_set = tokio::task::JoinSet::new();
        let mut iter = to_fetch.into_iter();
        const PRELOAD_CONCURRENCY: usize = 6;
        for fid in iter.by_ref().take(PRELOAD_CONCURRENCY) {
            let g = graph.clone();
            join_set.spawn(async move {
                let res = g.list_all_children(&fid).await;
                (fid, res)
            });
        }
        while let Some(joined) = join_set.join_next().await {
            if let Ok((fid, res)) = joined {
                match res {
                    Ok(children) => {
                        upserted += store.apply_folder_children(drive_id, &fid, &children, true)?;
                        preloaded_folders += 1;
                        on_progress(upserted);
                    }
                    Err(GraphError::NotFound) => {
                        let _ = store.mark_folder_loaded(drive_id, &fid);
                    }
                    Err(e) => {
                        join_set.abort_all();
                        return Err(e.into());
                    }
                }
            }
            if is_cancelled() {
                join_set.abort_all();
                return Err(SyncError::Cancelled);
            }
            if let Some(next_fid) = iter.next() {
                let g = graph.clone();
                join_set.spawn(async move {
                    let res = g.list_all_children(&next_fid).await;
                    (next_fid, res)
                });
            }
        }
    }

    store.set_delta_link(drive_id, &delta_link)?;
    let remaining_unloaded_folders = store.unloaded_folder_count(drive_id)?;
    Ok(LazyBootstrapReport {
        upserted,
        preloaded_folders,
        remaining_unloaded_folders,
    })
}

/// Fetches up to `batch_size` unloaded folders in parallel (up to `concurrency` concurrent
/// HTTP/2 streams) and commits their children into SQLite, marking each folder loaded.
pub async fn fill_unloaded_batch(
    graph: &bd_graph::GraphClient,
    store: &mut Store,
    drive_id: i64,
    batch_size: usize,
    concurrency: usize,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<FillBatchReport, SyncError> {
    let folder_ids = store.next_unloaded_folders(drive_id, batch_size)?;
    let (folders_filled, items_upserted) =
        fill_folder_ids_parallel(graph, store, drive_id, folder_ids, concurrency, cancel).await?;
    let remaining_unloaded_folders = store.unloaded_folder_count(drive_id)?;
    Ok(FillBatchReport {
        folders_filled,
        items_upserted,
        remaining_unloaded_folders,
    })
}

/// Fetches up to `batch_size` unloaded direct child folders of `parent_id` in parallel
/// (used for fast shallow depth-1 warm-up after lazy bootstrap so top-level folders open
/// instantaneously while deep subfolders load on demand in ~200 ms).
pub async fn fill_unloaded_children_of_batch(
    graph: &bd_graph::GraphClient,
    store: &mut Store,
    drive_id: i64,
    parent_id: &str,
    batch_size: usize,
    concurrency: usize,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<FillBatchReport, SyncError> {
    let folder_ids = store.next_unloaded_child_folders(drive_id, parent_id, batch_size)?;
    let (folders_filled, items_upserted) =
        fill_folder_ids_parallel(graph, store, drive_id, folder_ids, concurrency, cancel).await?;
    let remaining_unloaded_folders = store.unloaded_child_folder_count(drive_id, parent_id)?;
    Ok(FillBatchReport {
        folders_filled,
        items_upserted,
        remaining_unloaded_folders,
    })
}

async fn fill_folder_ids_parallel(
    graph: &bd_graph::GraphClient,
    store: &mut Store,
    drive_id: i64,
    folder_ids: Vec<String>,
    concurrency: usize,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<(u64, u64), SyncError> {
    let is_cancelled = || cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed));
    if is_cancelled() {
        return Err(SyncError::Cancelled);
    }
    if folder_ids.is_empty() {
        return Ok((0, 0));
    }
    let concurrency = concurrency.max(1);
    let mut join_set = tokio::task::JoinSet::new();
    let mut iter = folder_ids.into_iter();
    for fid in iter.by_ref().take(concurrency) {
        let g = graph.clone();
        join_set.spawn(async move {
            let res = g.list_all_children(&fid).await;
            (fid, res)
        });
    }
    let mut folders_filled = 0u64;
    let mut items_upserted = 0u64;
    while let Some(joined) = join_set.join_next().await {
        if let Ok((fid, res)) = joined {
            match res {
                Ok(children) => {
                    items_upserted += store.apply_folder_children(drive_id, &fid, &children, true)?;
                    folders_filled += 1;
                }
                Err(GraphError::NotFound) => {
                    let _ = store.mark_folder_loaded(drive_id, &fid);
                    folders_filled += 1;
                }
                Err(e) => {
                    join_set.abort_all();
                    return Err(e.into());
                }
            }
        }
        if is_cancelled() {
            join_set.abort_all();
            return Err(SyncError::Cancelled);
        }
        if let Some(next_fid) = iter.next() {
            let g = graph.clone();
            join_set.spawn(async move {
                let res = g.list_all_children(&next_fid).await;
                (next_fid, res)
            });
        }
    }
    Ok((folders_filled, items_upserted))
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

    #[tokio::test]
    async fn lazy_bootstrap_and_parallel_background_fill_end_to_end() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Tiny local HTTP/1.1 mock for Microsoft Graph lazy bootstrap + parallel fill.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let base_for_srv = base_url.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base = base_for_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");

                    let (status, body) = if path.contains("/root/delta") && path.contains("token=latest") {
                        (
                            "200 OK",
                            format!(r#"{{"value":[],"@odata.deltaLink":"{base}/me/drive/root/delta?token=anchor42"}}"#),
                        )
                    } else if path.starts_with("/me/drive/root/children") || path.contains("/items/ROOT/children") {
                        (
                            "200 OK",
                            r#"{"value":[
                                {"id":"HYD","name":"Hydrated","folder":{"childCount":1},"parentReference":{"id":"ROOT"}},
                                {"id":"LAZY","name":"Lazy","folder":{"childCount":1},"parentReference":{"id":"ROOT"}},
                                {"id":"GONE","name":"DeletedOnWeb","folder":{"childCount":1},"parentReference":{"id":"ROOT"}},
                                {"id":"EMPTY","name":"Empty","folder":{"childCount":0},"parentReference":{"id":"ROOT"}},
                                {"id":"F_ROOT","name":"readme.txt","size":10,"file":{"hashes":{"quickXorHash":"QR"}},"parentReference":{"id":"ROOT"}}
                            ]}"#
                            .to_owned(),
                        )
                    } else if path.starts_with("/me/drive/root") {
                        (
                            "200 OK",
                            r#"{"id":"ROOT","name":"root","folder":{"childCount":5}}"#.to_owned(),
                        )
                    } else if path.contains("/items/HYD/children") {
                        (
                            "200 OK",
                            r#"{"value":[
                                {"id":"HYDSUB","name":"2026","folder":{"childCount":1},"parentReference":{"id":"HYD"}}
                            ]}"#
                            .to_owned(),
                        )
                    } else if path.contains("/items/HYDSUB/children") {
                        (
                            "200 OK",
                            r#"{"value":[
                                {"id":"FHYD","name":"budget.xlsx","size":999,"file":{"hashes":{"quickXorHash":"QHYD"}},"parentReference":{"id":"HYDSUB"}}
                            ]}"#
                            .to_owned(),
                        )
                    } else if path.contains("/items/LAZY/children") {
                        (
                            "200 OK",
                            r#"{"value":[
                                {"id":"FLAZY","name":"archive.pdf","size":500,"file":{"hashes":{"quickXorHash":"QLAZY"}},"parentReference":{"id":"LAZY"}}
                            ]}"#
                            .to_owned(),
                        )
                    } else if path.contains("/items/GONE/children") {
                        ("404 Not Found", r#"{"error":{"code":"itemNotFound"}}"#.to_owned())
                    } else {
                        ("404 Not Found", r#"{"error":{"code":"notFound"}}"#.to_owned())
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        struct StaticToken;
        #[async_trait::async_trait]
        impl bd_auth::TokenSource for StaticToken {
            async fn access_token(&self) -> Result<String, bd_auth::AuthError> {
                Ok("test-token".into())
            }
            async fn invalidate(&self) {}
        }

        let graph = bd_graph::GraphClient::with_base(std::sync::Arc::new(StaticToken), &base_url).unwrap();
        let (mut store, d) = setup();

        // 1. Instant lazy bootstrap with hydrated chain ["Hydrated", "2026"].
        let preload = vec![vec!["Hydrated".to_owned(), "2026".to_owned()]];
        let mut progress_hits = 0u64;
        let report = bootstrap_lazy_drive(&graph, &mut store, d, &preload, None, |_| progress_hits += 1)
            .await
            .unwrap();
        assert!(
            progress_hits >= 3,
            "expected >= 3 progress hits, got {progress_hits}, report={report:?}"
        );
        assert_eq!(report.preloaded_folders, 3, "ROOT + HYD + HYD_SUB preloaded");
        assert_eq!(
            report.remaining_unloaded_folders, 2,
            "LAZY + GONE stay unloaded; EMPTY is already loaded"
        );
        assert!(store.has_completed_initial_sync(d).unwrap());
        assert!(store.is_folder_loaded(d, "ROOT").unwrap());
        assert!(store.is_folder_loaded(d, "EMPTY").unwrap());
        assert!(store.is_folder_loaded(d, "HYD").unwrap());
        assert!(store.is_folder_loaded(d, "HYDSUB").unwrap());
        assert!(!store.is_folder_loaded(d, "LAZY").unwrap());
        // Hydrated file hash is immediately available before takeover!
        let hyd_file = store.remote_get(d, "FHYD").unwrap().expect("hydrated file preloaded");
        assert_eq!(hyd_file.hash.as_deref(), Some("QHYD"));
        assert!(
            store.remote_get(d, "FLAZY").unwrap().is_none(),
            "lazy folder not fetched yet"
        );

        // 2. Shallow depth-1 warm-up loads LAZY and cleanly marks 404 GONE as loaded.
        let fill = fill_unloaded_children_of_batch(&graph, &mut store, d, "ROOT", 10, 4, None)
            .await
            .unwrap();
        assert_eq!(fill.folders_filled, 2);
        assert_eq!(fill.items_upserted, 1);
        assert_eq!(fill.remaining_unloaded_folders, 0);
        assert!(store.is_folder_loaded(d, "LAZY").unwrap());
        assert!(store.is_folder_loaded(d, "GONE").unwrap());
        assert!(store.remote_get(d, "FLAZY").unwrap().is_some());

        server.abort();
    }

    #[tokio::test]
    async fn bootstrap_from_onedrive_db_uses_only_two_http_calls() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let od_db = dir.path().join("SyncEngineDatabase.db");
        let scope_id = "51b0289903a444af88c8274d0c519e6b+1";
        let folder_id = "11111111222233334444555555555555+1";
        let file_id = "44444444555566667777888888888888+1";
        {
            let conn = rusqlite::Connection::open(&od_db).unwrap();
            conn.execute_batch(
                "CREATE TABLE od_ScopeInfo_Records (scopeID TEXT, listID TEXT, webURL TEXT, lastKnownFolderPath TEXT, syncTokenData TEXT);
                 CREATE TABLE od_ClientFolder_Records (resourceID TEXT, parentResourceID TEXT, parentScopeID TEXT, eTag TEXT, folderName TEXT, locallyDeleted INTEGER, serverDeleted INTEGER, sharedItem INTEGER);
                 CREATE TABLE od_ClientFile_Records (resourceID TEXT, parentResourceID TEXT, eTag TEXT, fileName TEXT, size INTEGER, lastChange INTEGER, locallyDeleted INTEGER, serverDeleted INTEGER, isOneNoteShortcut INTEGER, sharedItem INTEGER, localHashDigest BLOB, localHashAlgorithm INTEGER, serverHashDigest BLOB, serverHashAlgorithm INTEGER);",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES (?1, 'ce0610eba18c4b68a283c393fe477748', 'https://contoso.sharepoint.com/sites/Team', 'C:\\Users\\Alice\\Team', 'tok')",
                [scope_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO od_ClientFolder_Records VALUES (?1, ?2, ?2, NULL, 'Docs', 0, 0, 0)",
                rusqlite::params![folder_id, scope_id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO od_ClientFile_Records VALUES (?1, ?2, NULL, 'Plan.pdf', 1234, 1700000000, 0, 0, NULL, NULL, ?3, 5, NULL, NULL)",
                rusqlite::params![file_id, folder_id, vec![7u8; 20]],
            )
            .unwrap();
        }

        let hits = std::sync::Arc::new(AtomicUsize::new(0));
        let hits_srv = hits.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let base_for_srv = base_url.clone();
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base = base_for_srv.clone();
                let hits = hits_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    hits.fetch_add(1, Ordering::SeqCst);

                    let (status, body) = if path.contains("/root/delta") && path.contains("token=latest") {
                        (
                            "200 OK",
                            format!(r#"{{"value":[],"@odata.deltaLink":"{base}/me/drive/root/delta?token=anchor99"}}"#),
                        )
                    } else if path.starts_with("/me/drive/root") && !path.contains("children") {
                        (
                            "200 OK",
                            r#"{"id":"01KEQ7SAN6Y2GOVW7725BZO354PWSELRRZ","name":"root","folder":{"childCount":1}}"#
                                .to_owned(),
                        )
                    } else {
                        (
                            "500 Internal Server Error",
                            r#"{"error":{"code":"unexpected"}}"#.to_owned(),
                        )
                    };

                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        struct StaticToken;
        #[async_trait::async_trait]
        impl bd_auth::TokenSource for StaticToken {
            async fn access_token(&self) -> Result<String, bd_auth::AuthError> {
                Ok("test-token".into())
            }
            async fn invalidate(&self) {}
        }

        let graph = bd_graph::GraphClient::with_base(std::sync::Arc::new(StaticToken), &base_url).unwrap();
        let (mut store, d) = setup();
        let criteria = bd_store::OneDriveDbMatch {
            list_id: Some("ce0610eba18c4b68a283c393fe477748"),
            ..Default::default()
        };
        let report = bootstrap_from_onedrive_db(&graph, &mut store, d, &od_db, &criteria, None, |_, _| {})
            .await
            .unwrap()
            .expect("should import locally");

        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "must make exactly 2 HTTP calls (root + delta?token=latest)"
        );
        assert_eq!(report.folders, 1);
        assert_eq!(report.files, 1);
        assert!(store.has_completed_initial_sync(d).unwrap());
        assert_eq!(store.unloaded_folder_count(d).unwrap(), 0);

        let prefix = bd_store::extract_spo_drive_prefix4("01KEQ7SAN6Y2GOVW7725BZO354PWSELRRZ").unwrap();
        let expected_file_id = bd_store::compute_spo_drive_item_id(prefix, file_id).unwrap();
        let file = store.remote_get(d, &expected_file_id).unwrap().unwrap();
        assert_eq!(file.name, "Plan.pdf");
        assert_eq!(file.size, 1234);

        server.abort();
    }
}
