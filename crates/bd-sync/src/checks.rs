//! Name validation, OneNote package detection, cycle/container checks, and
//! local/remote change detection helpers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use bd_model::names::{self, NameProblem};
use bd_store::{LocalRow, RemoteRow, Store, SyncedRow};

use crate::fs::stat;
use crate::SyncError;

type Result<T> = std::result::Result<T, SyncError>;

pub(crate) fn path_of(store: &Store, root: &Path, node: i64) -> Result<PathBuf> {
    let mut p = root.to_path_buf();
    p.extend(store.local_path(node)?);
    Ok(p)
}

pub(crate) fn node_of_remote(store: &Store, drive: i64, remote_id: Option<&str>) -> Result<Option<LocalRow>> {
    let Some(id) = remote_id else { return Ok(None) };
    match store.synced_by_remote(drive, id)? {
        Some(s) => Ok(store.local_get(s.node_id)?),
        None => Ok(None),
    }
}

/// The remote item matching a local node: through its link if it has
/// one, otherwise through the same path from the root.
pub(crate) fn preview_remote_at(store: &Store, drive: i64, node: i64) -> Result<Option<RemoteRow>> {
    if let Some(s) = store.synced_by_node(node)? {
        return Ok(store.remote_get(drive, &s.remote_id)?);
    }
    let Some(root) = store.remote_root(drive)? else {
        return Ok(None);
    };
    let mut cur = store.remote_get(drive, &root)?;
    for part in store.local_path(node)? {
        let Some(r) = cur else { return Ok(None) };
        cur = store.remote_child(drive, &r.id, &part)?;
    }
    Ok(cur)
}

/// Does this item, or a not-yet-sent folder containing it, carry a name
/// OneDrive refuses? Returns the offending relative path and reason if so.
pub(crate) fn name_block(store: &Store, l: &LocalRow) -> Result<Option<(String, NameProblem)>> {
    // Walk ancestors once to build the relative path and check unchecked names.
    let mut chain: Vec<LocalRow> = Vec::new();
    let mut cur = Some(l.clone());
    let mut guard = 0;
    while let Some(n) = cur {
        if n.parent_node.is_none() {
            break;
        }
        let next_parent = n.parent_node;
        chain.push(n);
        guard += 1;
        if guard > 4096 {
            break;
        }
        cur = match next_parent {
            Some(p) => store.local_get(p)?,
            None => None,
        };
    }
    // `chain` is child -> ... -> top-level; reverse to build path prefixes cheaply.
    chain.reverse();
    let mut path_parts: Vec<String> = Vec::with_capacity(chain.len());
    let mut check_from = 0usize;
    for (idx, n) in chain.iter().enumerate() {
        path_parts.push(bd_store::clean_name(&n.name).to_owned());
        if n.node_id != l.node_id {
            if let Some(s) = store.synced_by_node(n.node_id)? {
                if s.name == n.name {
                    check_from = idx + 1;
                }
            }
        }
    }
    for idx in (check_from..chain.len()).rev() {
        if let Some(problem) = names::check_name(&chain[idx].name) {
            return Ok(Some((path_parts[..=idx].join("/"), problem)));
        }
    }
    if let Some(problem) = names::check_path(&path_parts) {
        return Ok(Some((path_parts.join("/"), problem)));
    }
    Ok(None)
}

/// Is the remote item a OneNote notebook, or stored inside one?
/// Like the official client, we do not sync these items: OneNote handles
/// them itself, and copying them file by file would corrupt the notebook.
pub(crate) fn in_package(
    store: &Store,
    drive: i64,
    package_cache: &mut HashMap<String, bool>,
    r: &RemoteRow,
) -> Result<bool> {
    if r.package {
        return Ok(true);
    }
    let mut chain: Vec<String> = Vec::new();
    let mut cur = r.parent_id.clone();
    let mut found = false;
    while let Some(id) = cur {
        if let Some(&known) = package_cache.get(&id) {
            found = known;
            break;
        }
        let Some(p) = store.remote_get(drive, &id)? else {
            break;
        };
        chain.push(id);
        if p.package {
            found = true;
            break;
        }
        if chain.len() > 4096 {
            break;
        }
        cur = p.parent_id;
    }
    for id in chain {
        package_cache.insert(id, found);
    }
    Ok(found)
}

/// The “Notebook.url” shortcut the official client puts in place of a
/// OneNote notebook: it must never be sent. `parent_remote` is the remote
/// folder matching the file's local folder.
pub(crate) fn is_package_shortcut(store: &Store, drive: i64, l: &LocalRow, parent_remote: &str) -> Result<bool> {
    if l.is_folder || l.name.len() <= 4 || !l.name.is_char_boundary(l.name.len() - 4) {
        return Ok(false);
    }
    let (stem, ext) = l.name.split_at(l.name.len() - 4);
    if !ext.eq_ignore_ascii_case(".url") {
        return Ok(false);
    }
    Ok(store
        .remote_child(drive, parent_remote, stem)?
        .is_some_and(|r| r.package))
}

/// True if sending this move would put a folder into its own descendants
/// on the server (the other side made the reverse move).
/// In that case the server wins and the local move is undone.
pub(crate) fn move_would_cycle(store: &Store, drive: i64, r: &RemoteRow, l: &LocalRow) -> Result<bool> {
    if !r.is_folder {
        return Ok(false);
    }
    let Some(parent) = l.parent_node else { return Ok(false) };
    let Some(ps) = store.synced_by_node(parent)? else {
        return Ok(false);
    };
    let mut cur = Some(ps.remote_id);
    let mut guard = 0;
    while let Some(id) = cur {
        if id == r.id {
            return Ok(true);
        }
        guard += 1;
        if guard > 4096 {
            return Ok(true);
        }
        cur = store.remote_get(drive, &id)?.and_then(|p| p.parent_id);
    }
    Ok(false)
}

/// Case “Project” becomes “Project/Project”: a synced item was moved
/// locally into a new folder that carries its old name. The folder cannot
/// be created while the item keeps that name on the server, and the item
/// cannot go into it while the folder does not exist.
pub(crate) fn holds_name_of_own_container(
    store: &Store,
    r: &RemoteRow,
    os: &SyncedRow,
    container: &LocalRow,
) -> Result<bool> {
    if r.deleted || r.parent_id != os.parent_remote_id || r.name != os.name {
        return Ok(false);
    }
    let Some(o) = store.local_get(os.node_id)? else {
        return Ok(false);
    };
    if !o.present || o.parked {
        return Ok(false);
    }
    let mut cur = o.parent_node;
    let mut guard = 0;
    while let Some(id) = cur {
        if id == container.node_id {
            return Ok(true);
        }
        guard += 1;
        if guard > 4096 {
            break;
        }
        cur = store.local_get(id)?.and_then(|p| p.parent_node);
    }
    Ok(false)
}

pub(crate) fn remote_changed(r: &RemoteRow, s: &SyncedRow) -> bool {
    match (&r.hash, &s.hash) {
        (Some(a), Some(b)) => a != b,
        _ => r.etag != s.etag,
    }
}

/// `Some(true)` if the local content differs from the last synced state,
/// `Some(false)` if unchanged, or `None` if the file disappeared or changed
/// on disk since the scan.
pub(crate) fn local_changed(
    store: &Store,
    drive: i64,
    root: &Path,
    l: &LocalRow,
    s: &mut SyncedRow,
    backfill_synced: bool,
) -> Result<Option<bool>> {
    if l.is_folder {
        return Ok(Some(false));
    }
    if !unchanged_on_disk(store, root, l)? {
        return Ok(None);
    }
    let Some(hash) = local_hash(store, root, l)? else {
        return Ok(None);
    };
    let Some(synced_hash) = &s.hash else {
        if l.size != s.local_size || l.mtime_ns != s.local_mtime_ns {
            return Ok(Some(true));
        }
        if backfill_synced {
            s.hash = Some(hash);
            store.synced_put(drive, s)?;
        }
        return Ok(Some(false));
    };
    Ok(Some(&hash != synced_hash))
}

pub(crate) fn local_hash(store: &Store, root: &Path, l: &LocalRow) -> Result<Option<String>> {
    if l.is_folder {
        return Ok(None);
    }
    if let Some(h) = &l.hash {
        return Ok(Some(h.clone()));
    }
    match bd_hash::hash_file(&path_of(store, root, l.node_id)?) {
        Ok(h) => {
            store.local_set_hash(l.node_id, &h)?;
            Ok(Some(h))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Is the file still as the scan saw it? If not, we do not touch it.
pub(crate) fn unchanged_on_disk(store: &Store, root: &Path, l: &LocalRow) -> Result<bool> {
    match stat(&path_of(store, root, l.node_id)?) {
        Ok(st) => Ok(st.is_folder == l.is_folder
            && st.size == l.size
            && st.mtime_ns == l.mtime_ns
            && st.file_id == l.file_id),
        Err(_) => Ok(false),
    }
}
