//! Writes requested by the system integration (Finder, Explorer, FUSE).
//!
//! By default (`WriteScope::All`), writes are allowed across the entire drive
//! and respect the user's OneDrive/SharePoint permissions (`items.read_only`
//! and Graph 403/423 responses). Optional CLI scopes (`WriteScope::Folder`,
//! `WriteScope::ReadOnly`) can still restrict writes to a single folder or
//! disable them completely.

use std::path::{Path, PathBuf};

use bd_graph::{CancelToken, GraphClient, GraphError, RemoteDrive};
use bd_model::names::{check_name, conflict_name, is_local_only, NameProblem};
use bd_model::RemoteItem;
use bd_store::{RemoteRow, Store};

/// Where local changes may be sent to OneDrive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WriteScope<'a> {
    /// Full drive access (default — respects OneDrive/SharePoint permissions).
    #[default]
    All,
    /// Restricted to a single folder subtree.
    Folder(&'a str),
    /// Read-only everywhere.
    ReadOnly,
}

#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    #[error("write refused: folder is mounted read-only")]
    ReadOnly,
    #[error("write refused: “{0}” is outside the write folder")]
    OutOfScope(String),
    #[error("permission denied by OneDrive: {0}")]
    AccessDenied(String),
    #[error("file is locked on OneDrive: {0}")]
    Locked(String),
    #[error("OneDrive storage quota exceeded: {0}")]
    QuotaExceeded(String),
    #[error("name not allowed by OneDrive: {0}")]
    BadName(NameProblem),
    #[error("“{0}” is one of the files that are not synced")]
    Ignored(String),
    #[error("{0}")]
    NotSignedIn(String),
    #[error("unknown item: {0}")]
    NotFound(String),
    #[error("an item with this name already exists")]
    NameTaken,
    #[error("the item changed on OneDrive since the known version")]
    Changed,
    #[error("the local file changed during upload")]
    LocalFileChanged,
    #[error("“{0}” is not a folder")]
    NotAFolder(String),
    #[error("a folder cannot be moved into itself")]
    Cycle,
    #[error("the folder is not empty")]
    NotEmpty,
    #[error("transfer cancelled")]
    Cancelled,
    #[error(transparent)]
    Remote(GraphError),
    #[error(transparent)]
    Store(#[from] bd_store::StoreError),
}

impl From<GraphError> for WriteError {
    fn from(e: GraphError) -> Self {
        match e {
            GraphError::NameConflict => WriteError::NameTaken,
            GraphError::PreconditionFailed => WriteError::Changed,
            GraphError::LocalFileChanged => WriteError::LocalFileChanged,
            GraphError::AccessDenied(msg) => WriteError::AccessDenied(msg),
            GraphError::Locked(msg) => WriteError::Locked(msg),
            GraphError::QuotaExceeded(msg) => WriteError::QuotaExceeded(msg),
            GraphError::Cancelled => WriteError::Cancelled,
            other => WriteError::Remote(other),
        }
    }
}

type Result<T> = std::result::Result<T, WriteError>;

/// A requested write.
#[derive(Debug, Clone)]
pub enum Op {
    CreateFolder {
        parent: String,
        name: String,
    },
    /// Never overwrites: if the name is taken, it is an error.
    CreateFile {
        parent: String,
        name: String,
        src: PathBuf,
    },
    /// New content, only if `base` (the version the system was looking at)
    /// is still the server's.
    Replace {
        id: String,
        src: PathBuf,
        base: Option<String>,
    },
    /// Renames or moves, in a single call: the item keeps its identity.
    /// For files, `base` (if provided) is checked against the known version
    /// and the server eTag is enforced via `If-Match`.
    Move {
        id: String,
        parent: String,
        name: String,
        base: Option<String>,
    },
    /// Deletes (OneDrive puts the item in its recycle bin). A file is only
    /// deleted if it still carries the known version (or `base` if provided).
    /// When `recursive` is `false`, deleting a non-empty folder returns `NotEmpty`.
    Delete {
        id: String,
        base: Option<String>,
        recursive: bool,
    },
}

/// Is this the name of a file that is never sent: system and temporary
/// files (.DS_Store, ._x, ~$x…) and the person's exclusions?
pub fn stays_local(name: &str) -> bool {
    let prefs = crate::prefs::current();
    is_local_only(name) || prefs.excludes(name) || prefs.excludes_path(name)
}

/// Is this relative path (from the drive root) excluded from syncing by
/// system/temp rules, basename exclusions, or relative-path exclusions?
pub fn stays_local_path(rel_path: &str) -> bool {
    let basename = rel_path.rsplit(['/', '\\']).find(|s| !s.is_empty()).unwrap_or(rel_path);
    is_local_only(basename) || crate::prefs::current().excludes_path(rel_path)
}

/// Cross-drive routing details for a write targeting a remote/mounted drive.
#[derive(Debug)]
struct CrossDriveTarget {
    drive_id: String,
    /// Target item ID on the remote drive (for Replace / Move / Delete).
    item_id: Option<String>,
    /// Target parent ID on the remote drive (for CreateFolder / CreateFile / Move).
    parent_id: Option<String>,
    /// Mount ID in `shared_mounts` when the item lives inside a mounted share.
    mount_id: Option<i64>,
    /// Local parent ID in `items` (anchor or namespaced ID) for recording the result.
    local_parent_id: Option<String>,
    /// Local item ID in `items` (for Replace / Delete / Move).
    local_item_id: Option<String>,
}

impl Op {
    /// True for structural mutations that can be queued durably in `pending_ops`.
    pub fn is_structural(&self) -> bool {
        matches!(self, Op::CreateFolder { .. } | Op::Move { .. } | Op::Delete { .. })
    }

    /// Resolves any already-remapped provisional IDs (`local:<seq>` -> real OneDrive ID)
    /// stored in `pending_id_remaps`.
    pub fn resolve_ids(&mut self, store: &Store, drive: i64) -> std::result::Result<(), bd_store::StoreError> {
        match self {
            Op::CreateFolder { parent, .. } | Op::CreateFile { parent, .. } => {
                *parent = store.resolve_id(drive, parent)?;
            }
            Op::Replace { id, .. } | Op::Delete { id, .. } => {
                *id = store.resolve_id(drive, id)?;
            }
            Op::Move { id, parent, .. } => {
                *id = store.resolve_id(drive, id)?;
                *parent = store.resolve_id(drive, parent)?;
            }
        }
        Ok(())
    }
}

/// Returns `true` when a `GraphError` is transient (offline, timeout, 5xx, throttling,
/// or transient token refresh failure) and should be queued / retried rather than refused.
pub fn is_transient_graph_error(e: &GraphError) -> bool {
    match e {
        GraphError::Http(_) | GraphError::Throttled { .. } | GraphError::Io(_) => true,
        GraphError::Status { status, .. } => *status >= 500 || *status == 408 || *status == 429,
        GraphError::Auth(auth_err) => !auth_err.is_permanent_rejection(),
        GraphError::DeltaTokenExpired
        | GraphError::PreconditionFailed
        | GraphError::NameConflict
        | GraphError::NotFound
        | GraphError::AccessDenied(_)
        | GraphError::Locked(_)
        | GraphError::QuotaExceeded(_)
        | GraphError::Decode(_)
        | GraphError::LocalFileChanged
        | GraphError::IntegrityMismatch(_)
        | GraphError::ChangeTokenExpired
        | GraphError::Cancelled => false,
    }
}

/// Returns `true` when a `WriteError` is transient and safe to queue into `pending_ops`.
pub fn is_transient_write_error(e: &WriteError) -> bool {
    match e {
        WriteError::Remote(g) => is_transient_graph_error(g),
        _ => false,
    }
}

/// A checked write, ready to go. Checking and recording touch the
/// database; sending does not need it: several uploads can therefore
/// happen at the same time.
#[derive(Debug)]
pub struct Plan {
    op: Op,
    /// Version (eTag) required on the server, to replace or delete a file.
    if_match: Option<String>,
    /// Cached remote size at check time, used for zero-byte 412 verification on `Op::Replace`.
    cached_size: Option<u64>,
    /// Cached remote QuickXorHash at check time, used for 412 verification on `Op::Replace`.
    cached_hash: Option<String>,
    /// True when `Op::Delete` targets a folder.
    is_folder: bool,
    /// Present when this write must be sent to another drive (mounted share or file shortcut).
    cross_drive: Option<CrossDriveTarget>,
}

impl Plan {
    pub fn op(&self) -> &Op {
        &self.op
    }

    pub fn if_match(&self) -> Option<&str> {
        self.if_match.as_deref()
    }

    pub fn is_folder(&self) -> bool {
        self.is_folder
    }
}

/// What the server did.
#[derive(Debug)]
pub enum Done {
    Wrote(RemoteItem),
    WroteInMount {
        item: RemoteItem,
        mount_id: i64,
        target_drive_id: String,
        local_parent_id: String,
    },
    /// A replace hit a version conflict: `server` is the latest server item
    /// (kept under the original name) and `conflict` is the newly uploaded
    /// conflict copy holding the local bytes.
    Conflicted {
        server: RemoteItem,
        conflict: Box<RemoteItem>,
    },
    Deleted(String),
}

/// Outcome of recording a completed write in `bd-store`.
#[derive(Debug)]
pub enum Recorded {
    Wrote(RemoteItem),
    Conflicted {
        server: RemoteItem,
        conflict: Box<RemoteItem>,
    },
    Deleted,
}

/// Briefly borrows a [`Guard`] (e.g. by locking a `Mutex<Provider>`),
/// guaranteeing the database lock is never held across async network calls.
pub trait GuardAccess {
    fn with_guard<T>(&mut self, f: impl FnOnce(&Guard<'_>) -> Result<T>) -> Result<T>;
}

struct ReplaceContext {
    parent_id: String,
    name: String,
    old_size: u64,
    old_hash: Option<String>,
}

impl Plan {
    pub async fn run<R: RemoteDrive>(self, remote: &mut R) -> Result<Done> {
        if let Some(target) = self.cross_drive {
            let wrap = |mut item: RemoteItem| -> Done {
                if let Some(mid) = target.mount_id {
                    let raw_id = item.id.clone();
                    item.id = bd_store::mount_item_id(mid, &raw_id);
                    if let Some(ref lp) = target.local_parent_id {
                        item.parent_id = Some(lp.clone());
                    }
                    item.remote_drive_id = Some(target.drive_id.clone());
                    item.remote_item_id = Some(raw_id);
                    Done::WroteInMount {
                        item,
                        mount_id: mid,
                        target_drive_id: target.drive_id.clone(),
                        local_parent_id: target.local_parent_id.clone().unwrap_or_default(),
                    }
                } else {
                    // Direct file shortcut on the primary drive: keep local shortcut ID and parent.
                    let raw_id = item.id.clone();
                    if let Some(ref lid) = target.local_item_id {
                        item.id = lid.clone();
                    }
                    if let Some(ref lp) = target.local_parent_id {
                        item.parent_id = Some(lp.clone());
                    }
                    item.remote_drive_id = Some(target.drive_id.clone());
                    item.remote_item_id = Some(raw_id);
                    Done::Wrote(item)
                }
            };
            return Ok(match self.op {
                Op::CreateFolder { name, .. } => {
                    let parent = target.parent_id.as_deref().ok_or(WriteError::Changed)?;
                    wrap(remote.create_folder_in_drive(&target.drive_id, parent, &name).await?)
                }
                Op::CreateFile { name, src, .. } => {
                    let parent = target.parent_id.as_deref().ok_or(WriteError::Changed)?;
                    wrap(
                        remote
                            .upload_new_in_drive(&target.drive_id, parent, &name, &src)
                            .await?,
                    )
                }
                Op::Replace { src, .. } => {
                    let etag = self.if_match.ok_or(WriteError::Changed)?;
                    let item_id = target.item_id.as_deref().ok_or(WriteError::Changed)?;
                    match remote
                        .upload_replace_in_drive(&target.drive_id, item_id, &etag, &src)
                        .await
                    {
                        Ok(item) => wrap(item),
                        Err(GraphError::PreconditionFailed) => {
                            let latest = remote.get_item_in_drive(&target.drive_id, item_id).await.map_err(|e| {
                                tracing::warn!(
                                    target: "bd_ffi::write",
                                    op = "verify_412",
                                    item_id = %item_id,
                                    err_msg = %bd_log::redact::sanitize_text(&e.to_string()),
                                    "remote verification after 412 failed; treating as conflict"
                                );
                                WriteError::Changed
                            })?;
                            let content_unchanged = (self.cached_size == Some(0) && latest.size == 0)
                                || (self.cached_hash.is_some()
                                    && latest.quick_xor_hash.as_deref() == self.cached_hash.as_deref());
                            if !content_unchanged {
                                return Err(WriteError::Changed);
                            }
                            let fresh_etag = latest
                                .etag
                                .as_deref()
                                .filter(|e| !e.is_empty())
                                .ok_or(WriteError::Changed)?;
                            wrap(
                                remote
                                    .upload_replace_in_drive(&target.drive_id, item_id, fresh_etag, &src)
                                    .await?,
                            )
                        }
                        Err(e) => return Err(e.into()),
                    }
                }
                Op::Move { name, .. } => {
                    let item_id = target.item_id.as_deref().ok_or(WriteError::Changed)?;
                    let parent = target.parent_id.as_deref().ok_or(WriteError::Changed)?;
                    wrap(
                        remote
                            .move_item_in_drive(&target.drive_id, item_id, parent, &name, self.if_match.as_deref())
                            .await?,
                    )
                }
                Op::Delete { id, recursive, .. } => {
                    let item_id = target.item_id.as_deref().ok_or(WriteError::Changed)?;
                    if self.is_folder && !recursive && remote.has_children_in_drive(&target.drive_id, item_id).await? {
                        return Err(WriteError::NotEmpty);
                    }
                    match remote
                        .delete_in_drive(&target.drive_id, item_id, self.if_match.as_deref())
                        .await
                    {
                        Ok(()) | Err(GraphError::NotFound) => {}
                        Err(e) => return Err(e.into()),
                    }
                    Done::Deleted(id)
                }
            });
        }
        Ok(match self.op {
            Op::CreateFolder { parent, name } => Done::Wrote(remote.create_folder(&parent, &name).await?),
            Op::CreateFile { parent, name, src } => Done::Wrote(remote.upload_new(&parent, &name, &src).await?),
            Op::Replace { id, src, .. } => {
                let etag = self.if_match.ok_or(WriteError::Changed)?;
                match remote.upload_replace(&id, &etag, &src).await {
                    Ok(item) => Done::Wrote(item),
                    Err(GraphError::PreconditionFailed) => {
                        // SharePoint frequently bumps a file's metadata `eTag` right after
                        // creation or property indexing without modifying its content bytes.
                        // Re-check the live server item: only retry once with the fresh `eTag`
                        // if the server's content hash (or 0-byte size) is still unchanged,
                        // so genuine concurrent edits are never overwritten.
                        let latest = remote.get_item(&id).await.map_err(|e| {
                            tracing::warn!(
                                target: "bd_ffi::write",
                                op = "verify_412",
                                item_id = %id,
                                err_msg = %bd_log::redact::sanitize_text(&e.to_string()),
                                "remote verification after 412 failed; treating as conflict"
                            );
                            WriteError::Changed
                        })?;
                        let content_unchanged = (self.cached_size == Some(0) && latest.size == 0)
                            || (self.cached_hash.is_some()
                                && latest.quick_xor_hash.as_deref() == self.cached_hash.as_deref());
                        if !content_unchanged {
                            return Err(WriteError::Changed);
                        }
                        let fresh_etag = latest
                            .etag
                            .as_deref()
                            .filter(|e| !e.is_empty())
                            .ok_or(WriteError::Changed)?;
                        Done::Wrote(remote.upload_replace(&id, fresh_etag, &src).await?)
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            Op::Move { id, parent, name, .. } => {
                Done::Wrote(remote.move_item(&id, &parent, &name, self.if_match.as_deref()).await?)
            }
            Op::Delete { id, recursive, .. } => {
                if self.is_folder && !recursive && remote.has_children(&id).await? {
                    return Err(WriteError::NotEmpty);
                }
                match remote.delete(&id, self.if_match.as_deref()).await {
                    Ok(()) | Err(GraphError::NotFound) => {}
                    Err(e) => return Err(e.into()),
                }
                Done::Deleted(id)
            }
        })
    }

    /// Runs the write against a [`GraphClient`] with optional cooperative cancellation
    /// and byte progress callbacks for file uploads (`CreateFile` and `Replace`).
    pub async fn run_cancellable(
        self,
        remote: &mut GraphClient,
        cancel: Option<&CancelToken>,
        on_progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    ) -> Result<Done> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(WriteError::Cancelled);
        }
        Ok(match self.op {
            Op::CreateFile { parent, name, src } => Done::Wrote(
                remote
                    .upload_new_cancellable(&parent, &name, &src, cancel, on_progress)
                    .await?,
            ),
            Op::Replace { id, src, .. } => {
                let etag = self.if_match.ok_or(WriteError::Changed)?;
                match remote
                    .upload_replace_cancellable(&id, &etag, &src, cancel, on_progress)
                    .await
                {
                    Ok(item) => Done::Wrote(item),
                    Err(GraphError::PreconditionFailed) => {
                        if cancel.is_some_and(CancelToken::is_cancelled) {
                            return Err(WriteError::Cancelled);
                        }
                        // SharePoint frequently bumps a file's metadata `eTag` right after
                        // creation or property indexing without modifying its content bytes.
                        // Re-check the live server item: only retry once with the fresh `eTag`
                        // if the server's content hash (or 0-byte size) is still unchanged,
                        // so genuine concurrent edits are never overwritten.
                        let latest = remote.get_item(&id).await.map_err(|e| {
                            tracing::warn!(
                                target: "bd_ffi::write",
                                op = "verify_412",
                                item_id = %id,
                                err_msg = %bd_log::redact::sanitize_text(&e.to_string()),
                                "remote verification after 412 failed; treating as conflict"
                            );
                            WriteError::Changed
                        })?;
                        let content_unchanged = (self.cached_size == Some(0) && latest.size == 0)
                            || (self.cached_hash.is_some()
                                && latest.quick_xor_hash.as_deref() == self.cached_hash.as_deref());
                        if !content_unchanged {
                            return Err(WriteError::Changed);
                        }
                        let fresh_etag = latest
                            .etag
                            .as_deref()
                            .filter(|e| !e.is_empty())
                            .ok_or(WriteError::Changed)?;
                        Done::Wrote(
                            remote
                                .upload_replace_cancellable(&id, fresh_etag, &src, cancel, on_progress)
                                .await?,
                        )
                    }
                    Err(e) => return Err(e.into()),
                }
            }
            _ => return self.run(remote).await,
        })
    }
}

/// Checks a write against the known tree, user permissions, and optional write scope.
pub struct Guard<'a> {
    pub store: &'a Store,
    pub drive: i64,
    pub scope: WriteScope<'a>,
}

impl Guard<'_> {
    /// The item, alive, and within `self.scope`. With `strict`, the drive root
    /// (and any configured write-folder root) cannot be renamed, moved, or deleted.
    /// Nothing inside a OneNote notebook. Granular SharePoint permissions
    /// (`can_add`, `can_edit`, `can_delete`, checkout lock) are enforced per operation
    /// in [`Guard::check`].
    fn inside(&self, id: &str, strict: bool) -> Result<RemoteRow> {
        if matches!(self.scope, WriteScope::ReadOnly) {
            return Err(WriteError::ReadOnly);
        }
        let row = self.store.effective_get(self.drive, id)?.filter(|r| !r.deleted);
        let row = row.ok_or_else(|| WriteError::NotFound(id.to_owned()))?;
        if let Some(mid) = row.mount_id {
            if self.store.is_mount_inaccessible(mid)? {
                return Err(WriteError::NotFound(id.to_owned()));
            }
        }
        let out = || WriteError::OutOfScope(row.name.clone());
        if row.package {
            return Err(out());
        }
        if strict && row.parent_id.is_none() {
            return Err(WriteError::AccessDenied("cannot modify the drive root".into()));
        }
        match self.scope {
            WriteScope::ReadOnly => Err(WriteError::ReadOnly),
            WriteScope::All => {
                // Ensure no ancestor is deleted or a OneNote package.
                let mut cur = row.clone();
                for _ in 0..4096 {
                    let Some(parent) = cur.parent_id.as_deref() else {
                        return Ok(row);
                    };
                    match self.store.effective_get(self.drive, parent)? {
                        Some(p) if !p.deleted && !p.package => cur = p,
                        _ => return Err(out()),
                    }
                }
                Err(out())
            }
            WriteScope::Folder(scope) => {
                if strict && id == scope {
                    return Err(out());
                }
                let mut cur = row.clone();
                // Wide bound: a tree deeper than this would be a loop in the database.
                for _ in 0..4096 {
                    if cur.id == scope {
                        return Ok(row);
                    }
                    let Some(parent) = cur.parent_id.as_deref() else {
                        return Err(out());
                    };
                    match self.store.effective_get(self.drive, parent)? {
                        Some(p) if !p.deleted && !p.package => cur = p,
                        _ => return Err(out()),
                    }
                }
                Err(out())
            }
        }
    }

    fn folder(&self, id: &str) -> Result<RemoteRow> {
        let row = self.inside(id, false)?;
        if !row.is_folder {
            return Err(WriteError::NotAFolder(row.name));
        }
        Ok(row)
    }

    fn free_name(&self, parent: &str, name: &str, except: Option<&str>) -> Result<()> {
        // System and temporary files (.DS_Store, ._x, ~$x…): never sent.
        if stays_local(name) {
            return Err(WriteError::Ignored(name.to_owned()));
        }
        if let Some(p) = check_name(name) {
            return Err(WriteError::BadName(p));
        }
        if let Some(parent_path) = self.store.effective_path_of(self.drive, parent)? {
            let rel_path = if parent_path.is_empty() {
                name.to_owned()
            } else {
                format!("{parent_path}/{name}")
            };
            if stays_local_path(&rel_path) {
                return Err(WriteError::Ignored(name.to_owned()));
            }
            let mut parts: Vec<&str> = parent_path.split('/').filter(|s| !s.is_empty()).collect();
            parts.push(name);
            if let Some(p) = bd_model::names::check_path(&parts) {
                return Err(WriteError::BadName(p));
            }
        }
        match self.store.effective_child(self.drive, parent, name)? {
            Some(other) if Some(other.id.as_str()) != except => Err(WriteError::NameTaken),
            _ => Ok(()),
        }
    }

    /// Resolves the mount ID associated with `row` (either an item inside a mount,
    /// or the folder anchor that owns a mount).
    fn mount_id_for_folder(&self, row: &RemoteRow) -> Result<Option<i64>> {
        if let Some(mid) = row.mount_id {
            return Ok(Some(mid));
        }
        if row.remote_drive_id.is_some() && row.is_folder {
            return Ok(self.store.get_mount_by_anchor(self.drive, &row.id)?.map(|m| m.mount_id));
        }
        Ok(None)
    }

    fn ensure_mount_writable(&self, mount_id: Option<i64>, name: &str) -> Result<()> {
        if let Some(mid) = mount_id {
            if let Some(m) = self.store.get_mount(mid)? {
                if m.inaccessible {
                    return Err(WriteError::NotFound(name.to_owned()));
                }
                if m.read_only {
                    return Err(WriteError::AccessDenied(name.to_owned()));
                }
            }
        }
        Ok(())
    }

    /// Checks the write. No network call happens before this succeeds.
    pub fn check(&self, op: Op) -> Result<Plan> {
        let mut if_match = None;
        let mut cached_size = None;
        let mut cached_hash = None;
        let mut is_folder = false;
        let mut cross_drive = None;
        match &op {
            Op::CreateFolder { parent, name } | Op::CreateFile { parent, name, .. } => {
                // System/temporary/excluded files (.DS_Store, ._*, .sb-*, user exclusions)
                // stay local everywhere—check BEFORE write-scope so routine Finder metadata
                // writes outside the write folder or in read-only mode never raise alerts.
                if stays_local(name) {
                    return Err(WriteError::Ignored(name.to_owned()));
                }
                let parent_row = self.folder(parent)?;
                let mount_id = self.mount_id_for_folder(&parent_row)?;
                self.ensure_mount_writable(mount_id, &parent_row.name)?;
                if parent_row.perms.requires_checkout() {
                    return Err(WriteError::Locked(format!(
                        "{} requires check-out on SharePoint",
                        parent_row.name
                    )));
                }
                if !parent_row.perms.can_add() {
                    return Err(WriteError::AccessDenied(parent_row.name));
                }
                self.free_name(parent, name, None)?;
                if let (Some(rd), Some(ri)) = (&parent_row.remote_drive_id, &parent_row.remote_item_id) {
                    cross_drive = Some(CrossDriveTarget {
                        drive_id: rd.clone(),
                        item_id: None,
                        parent_id: Some(ri.clone()),
                        mount_id,
                        local_parent_id: Some(parent_row.id.clone()),
                        local_item_id: None,
                    });
                }
            }
            Op::Replace { id, base, .. } => {
                let row = self.inside(id, true)?;
                if row.is_folder {
                    return Err(WriteError::OutOfScope(row.name));
                }
                if let Some(rel_path) = self.store.path_of(self.drive, id)? {
                    if !rel_path.is_empty() && stays_local_path(&rel_path) {
                        return Err(WriteError::Ignored(row.name));
                    }
                }
                self.ensure_mount_writable(row.mount_id, &row.name)?;
                if row.perms.is_locked() {
                    return Err(WriteError::Locked(row.name));
                }
                if !row.perms.can_edit() {
                    return Err(WriteError::AccessDenied(row.name));
                }
                let etag = row.etag.ok_or(WriteError::Changed)?;
                if let Some(b) = base.as_deref() {
                    // Callers may supply either the eTag (`version`) or content hash (`content_version`).
                    let matches_etag = b == etag;
                    let matches_hash = row.hash.as_deref() == Some(b);
                    if !matches_etag && !matches_hash {
                        return Err(WriteError::Changed);
                    }
                }
                cached_size = Some(row.size);
                cached_hash = row.hash;
                if_match = Some(etag);
                if let (Some(rd), Some(ri)) = (&row.remote_drive_id, &row.remote_item_id) {
                    cross_drive = Some(CrossDriveTarget {
                        drive_id: rd.clone(),
                        item_id: Some(ri.clone()),
                        parent_id: None,
                        mount_id: row.mount_id,
                        local_parent_id: row.parent_id.clone(),
                        local_item_id: Some(row.id.clone()),
                    });
                }
            }
            Op::Move { id, parent, name, base } => {
                let row = self.inside(id, true)?;
                let dest = self.folder(parent)?;
                let dest_mount_id = self.mount_id_for_folder(&dest)?;
                self.ensure_mount_writable(row.mount_id, &row.name)?;
                self.ensure_mount_writable(dest_mount_id, &dest.name)?;
                if row.perms.is_locked() {
                    return Err(WriteError::Locked(row.name));
                }
                if !row.perms.can_edit() {
                    return Err(WriteError::AccessDenied(row.name));
                }
                let changing_parent = row.parent_id.as_deref() != Some(parent.as_str());
                if changing_parent {
                    // SharePoint requires DeleteListItems on source and AddListItems on destination
                    // to move an item across folders (rename within the same folder only needs Edit).
                    if !row.perms.can_delete() {
                        return Err(WriteError::AccessDenied(row.name));
                    }
                    if dest.perms.requires_checkout() {
                        return Err(WriteError::Locked(dest.name));
                    }
                    if !dest.perms.can_add() {
                        return Err(WriteError::AccessDenied(dest.name));
                    }
                }
                self.free_name(parent, name, Some(id))?;
                if row.is_folder {
                    let mut cur = Some(parent.clone());
                    let mut steps = 0usize;
                    while let Some(c) = cur {
                        if &c == id || steps > 4096 {
                            return Err(WriteError::Cycle);
                        }
                        steps += 1;
                        cur = self.store.effective_get(self.drive, &c)?.and_then(|r| r.parent_id);
                    }
                } else {
                    if let Some(b) = base.as_deref() {
                        let matches_etag = row.etag.as_deref() == Some(b);
                        let matches_hash = row.hash.as_deref() == Some(b);
                        if !matches_etag && !matches_hash {
                            return Err(WriteError::Changed);
                        }
                    }
                    if_match = row.etag;
                }
                // Determine whether source and destination are on the same drive.
                // Note: moving/renaming a shortcut anchor itself (`row.mount_id.is_none()`)
                // operates on the primary drive.
                let src_drive = row.mount_id.and(row.remote_drive_id.as_deref());
                let dst_drive = dest_mount_id.and(dest.remote_drive_id.as_deref());
                if src_drive != dst_drive {
                    return Err(WriteError::AccessDenied(
                        "cannot move items across different drives".into(),
                    ));
                }
                if let (Some(rd), Some(ri), Some(dest_ri)) =
                    (src_drive, row.remote_item_id.as_deref(), dest.remote_item_id.as_deref())
                {
                    cross_drive = Some(CrossDriveTarget {
                        drive_id: rd.to_owned(),
                        item_id: Some(ri.to_owned()),
                        parent_id: Some(dest_ri.to_owned()),
                        mount_id: row.mount_id,
                        local_parent_id: Some(dest.id.clone()),
                        local_item_id: Some(row.id.clone()),
                    });
                }
            }
            Op::Delete { id, base, recursive } => {
                let row = self.inside(id, true)?;
                self.ensure_mount_writable(row.mount_id, &row.name)?;
                if row.perms.is_locked() {
                    return Err(WriteError::Locked(row.name));
                }
                if !row.perms.can_delete() {
                    return Err(WriteError::AccessDenied(row.name));
                }
                is_folder = row.is_folder;
                if row.is_folder {
                    if !*recursive && self.store.effective_has_live_children(self.drive, id)? {
                        return Err(WriteError::NotEmpty);
                    }
                } else {
                    if let Some(b) = base.as_deref() {
                        let matches_etag = row.etag.as_deref() == Some(b);
                        let matches_hash = row.hash.as_deref() == Some(b);
                        if !matches_etag && !matches_hash {
                            return Err(WriteError::Changed);
                        }
                    }
                    if_match = row.etag;
                }
                // Deleting an item *inside* a mounted share deletes it on the target drive;
                // deleting a shortcut anchor (`mount_id == None`) removes the shortcut on the primary drive.
                if let (Some(mid), Some(rd), Some(ri)) = (
                    row.mount_id,
                    row.remote_drive_id.as_deref(),
                    row.remote_item_id.as_deref(),
                ) {
                    cross_drive = Some(CrossDriveTarget {
                        drive_id: rd.to_owned(),
                        item_id: Some(ri.to_owned()),
                        parent_id: None,
                        mount_id: Some(mid),
                        local_parent_id: row.parent_id.clone(),
                        local_item_id: Some(row.id.clone()),
                    });
                }
            }
        }
        Ok(Plan {
            op,
            if_match,
            cached_size,
            cached_hash,
            is_folder,
            cross_drive,
        })
    }

    /// Snapshot of the target file's parent, name, size, and hash before resolving a conflict.
    fn replace_context(&self, id: &str) -> Result<ReplaceContext> {
        let row = self.inside(id, true)?;
        if row.is_folder {
            return Err(WriteError::OutOfScope(row.name));
        }
        if row.perms.is_locked() {
            return Err(WriteError::Locked(row.name));
        }
        if !row.perms.can_edit() {
            return Err(WriteError::AccessDenied(row.name));
        }
        let parent_id = row.parent_id.ok_or_else(|| WriteError::OutOfScope(row.name.clone()))?;
        Ok(ReplaceContext {
            parent_id,
            name: row.name,
            old_size: row.size,
            old_hash: row.hash,
        })
    }

    /// Allocates the next free conflict filename in `parent`, validated through
    /// [`Guard::check`] so write scope, parent permissions, and OneDrive naming
    /// limits are always enforced.
    fn plan_conflict_copy(
        &self,
        parent: &str,
        name: &str,
        src: &Path,
        conflict_label: &str,
        next_n: &mut u32,
    ) -> Result<Plan> {
        while *next_n <= 1000 {
            let n = *next_n;
            *next_n += 1;
            let candidate = conflict_name(name, conflict_label, n);
            match self.check(Op::CreateFile {
                parent: parent.to_owned(),
                name: candidate,
                src: src.to_path_buf(),
            }) {
                Ok(plan) => return Ok(plan),
                Err(WriteError::NameTaken) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(WriteError::NameTaken)
    }

    /// Records in the database what the server just did.
    pub fn record(&self, done: Done) -> Result<Recorded> {
        match done {
            Done::Wrote(item) => {
                self.store.remote_record_write(self.drive, &item)?;
                Ok(Recorded::Wrote(item))
            }
            Done::Conflicted { server, conflict } => {
                self.store.remote_record_write(self.drive, &server)?;
                self.store.remote_record_write(self.drive, &conflict)?;
                Ok(Recorded::Conflicted { server, conflict })
            }
            Done::WroteInMount {
                mut item,
                mount_id,
                target_drive_id,
                local_parent_id,
            } => {
                if item.remote_drive_id.is_none() {
                    item.remote_drive_id = Some(target_drive_id);
                }
                if !local_parent_id.is_empty() {
                    item.parent_id = Some(local_parent_id);
                }
                self.store.remote_record_write_in_mount(self.drive, mount_id, &item)?;
                Ok(Recorded::Wrote(item))
            }
            Done::Deleted(id) => {
                self.store.remote_record_delete(self.drive, &id)?;
                Ok(Recorded::Deleted)
            }
        }
    }
}

/// Executes a write operation end-to-end against [`GraphClient`] with optional
/// cooperative cancellation and byte progress callbacks, resolving `Op::Replace`
/// version conflicts via the shared conflict-copy workflow.
pub async fn execute_cancellable<G: GuardAccess>(
    access: &mut G,
    connect: impl FnOnce() -> Result<GraphClient>,
    op: Op,
    conflict_label: &str,
    cancel: Option<&CancelToken>,
    on_progress: Option<&(dyn Fn(u64, u64) + Send + Sync)>,
    on_start: impl FnOnce(),
) -> Result<Recorded> {
    let checked = access.with_guard(|guard| guard.check(op.clone()));
    let done = match (checked, op) {
        (Ok(plan), Op::Replace { id, src, base }) => {
            let mut remote = connect()?;
            on_start();
            match plan.run_cancellable(&mut remote, cancel, on_progress).await {
                Ok(done) => done,
                Err(WriteError::Changed) => {
                    resolve_replace_conflict(access, &mut remote, &id, &src, base.as_deref(), true, conflict_label)
                        .await?
                }
                Err(e) => return Err(e),
            }
        }
        (Err(WriteError::Changed), Op::Replace { id, src, base }) => {
            let mut remote = connect()?;
            on_start();
            resolve_replace_conflict(access, &mut remote, &id, &src, base.as_deref(), false, conflict_label).await?
        }
        (Ok(plan), _) => {
            let mut remote = connect()?;
            on_start();
            plan.run_cancellable(&mut remote, cancel, on_progress).await?
        }
        (Err(e), _) => return Err(e),
    };
    access.with_guard(|guard| guard.record(done))
}

/// Executes a write operation end-to-end (check → connect → network → conflict
/// resolution when `Op::Replace` hits `WriteError::Changed` → record in `bd-store`),
/// never holding the store lock across network calls and never connecting to the
/// remote if the local guard check fails.
pub async fn execute_with<R: RemoteDrive, G: GuardAccess>(
    access: &mut G,
    connect: impl FnOnce() -> Result<R>,
    op: Op,
    conflict_label: &str,
    on_start: impl FnOnce(),
) -> Result<Recorded> {
    let checked = access.with_guard(|guard| guard.check(op.clone()));
    let done = match (checked, op) {
        (Ok(plan), Op::Replace { id, src, base }) => {
            let mut remote = connect()?;
            on_start();
            match plan.run(&mut remote).await {
                Ok(done) => done,
                Err(WriteError::Changed) => {
                    resolve_replace_conflict(access, &mut remote, &id, &src, base.as_deref(), true, conflict_label)
                        .await?
                }
                Err(e) => return Err(e),
            }
        }
        (Err(WriteError::Changed), Op::Replace { id, src, base }) => {
            let mut remote = connect()?;
            on_start();
            resolve_replace_conflict(access, &mut remote, &id, &src, base.as_deref(), false, conflict_label).await?
        }
        (Ok(plan), _) => {
            let mut remote = connect()?;
            on_start();
            plan.run(&mut remote).await?
        }
        (Err(e), _) => return Err(e),
    };
    access.with_guard(|guard| guard.record(done))
}

/// Executes a write operation end-to-end against an already-constructed [`RemoteDrive`].
pub async fn execute<R: RemoteDrive, G: GuardAccess>(
    access: &mut G,
    remote: &mut R,
    op: Op,
    conflict_label: &str,
    on_start: impl FnOnce(),
) -> Result<Recorded> {
    let checked = access.with_guard(|guard| guard.check(op.clone()));
    let done = match (checked, op) {
        (Ok(plan), Op::Replace { id, src, base }) => {
            on_start();
            match plan.run(remote).await {
                Ok(done) => done,
                Err(WriteError::Changed) => {
                    resolve_replace_conflict(access, remote, &id, &src, base.as_deref(), true, conflict_label).await?
                }
                Err(e) => return Err(e),
            }
        }
        (Err(WriteError::Changed), Op::Replace { id, src, base }) => {
            on_start();
            resolve_replace_conflict(access, remote, &id, &src, base.as_deref(), false, conflict_label).await?
        }
        (Ok(plan), _) => {
            on_start();
            plan.run(remote).await?
        }
        (Err(e), _) => return Err(e),
    };
    access.with_guard(|guard| guard.record(done))
}

async fn resolve_replace_conflict<R: RemoteDrive, G: GuardAccess>(
    access: &mut G,
    remote: &mut R,
    id: &str,
    src: &Path,
    base: Option<&str>,
    from_server_412: bool,
    conflict_label: &str,
) -> Result<Done> {
    let ctx = access.with_guard(|guard| guard.replace_context(id))?;
    let mut latest = remote.get_item(id).await?;

    // SharePoint frequently bumps a file's metadata `eTag` right after creation or
    // property indexing without modifying its content bytes. Only retry replacement
    // when the live server content hash (or 0-byte size) still matches the base
    // version, so genuine concurrent edits are never overwritten.
    let content_unchanged = (from_server_412 && ctx.old_size == 0 && latest.size == 0)
        || (latest.quick_xor_hash.is_some()
            && (base == latest.quick_xor_hash.as_deref()
                || (from_server_412 && latest.quick_xor_hash == ctx.old_hash)));
    if content_unchanged {
        if let Some(fresh_etag) = latest.etag.as_deref().filter(|e| !e.is_empty()) {
            match remote.upload_replace(id, fresh_etag, src).await {
                Ok(item) => return Ok(Done::Wrote(item)),
                Err(GraphError::PreconditionFailed) => {
                    // Another edit landed between `get_item` and the retry; re-fetch
                    // and fall through to the conflict-copy path.
                    latest = remote.get_item(id).await?;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    // If the live server content already matches our local file bytes, record the
    // server item and finish cleanly without uploading a duplicate conflict copy.
    let local_size = std::fs::metadata(src).ok().map(|m| m.len());
    let same_content = (latest.size == 0 && local_size == Some(0))
        || (latest.quick_xor_hash.is_some() && bd_hash::hash_file(src).ok() == latest.quick_xor_hash);
    if same_content {
        return Ok(Done::Wrote(latest));
    }

    // Genuine content conflict: preserve the server version under the original name
    // and upload our local bytes as `name (conflict <computer>).ext` in the same folder.
    let mut next_n = 1u32;
    while next_n <= 1000 {
        let plan = access.with_guard(|guard| {
            guard.plan_conflict_copy(&ctx.parent_id, &ctx.name, src, conflict_label, &mut next_n)
        })?;
        match plan.run(remote).await {
            Ok(Done::Wrote(conflict)) | Ok(Done::WroteInMount { item: conflict, .. }) => {
                return Ok(Done::Conflicted {
                    server: latest,
                    conflict: Box::new(conflict),
                });
            }
            Err(WriteError::NameTaken) => continue,
            Err(e) => return Err(e),
            Ok(_) => unreachable!("CreateFile plan only produces Done::Wrote or Done::WroteInMount"),
        }
    }
    Err(WriteError::NameTaken)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bd_graph::{MemoryDrive, MEMORY_ROOT_ID as ROOT_ID};
    use bd_model::AccountKind;
    use std::path::Path;

    /// The three steps of a write, in sequence, as the bridge does.
    struct Writer<'a> {
        guard: Guard<'a>,
        remote: &'a mut MemoryDrive,
    }

    impl Writer<'_> {
        async fn apply(&mut self, op: Op) -> Result<Option<RemoteItem>> {
            let plan = self.guard.check(op)?;
            let done = plan.run(self.remote).await?;
            Ok(match self.guard.record(done)? {
                Recorded::Wrote(item) => Some(item),
                Recorded::Conflicted { server, .. } => Some(server),
                Recorded::Deleted => None,
            })
        }
        async fn create_folder(&mut self, parent: &str, name: &str) -> Result<RemoteItem> {
            Ok(self
                .apply(Op::CreateFolder {
                    parent: parent.into(),
                    name: name.into(),
                })
                .await?
                .unwrap())
        }
        async fn create_file(&mut self, parent: &str, name: &str, src: &Path) -> Result<RemoteItem> {
            Ok(self
                .apply(Op::CreateFile {
                    parent: parent.into(),
                    name: name.into(),
                    src: src.into(),
                })
                .await?
                .unwrap())
        }
        async fn replace(&mut self, id: &str, base: Option<&str>, src: &Path) -> Result<RemoteItem> {
            Ok(self
                .apply(Op::Replace {
                    id: id.into(),
                    src: src.into(),
                    base: base.map(Into::into),
                })
                .await?
                .unwrap())
        }
        async fn move_item(&mut self, id: &str, parent: &str, name: &str) -> Result<RemoteItem> {
            self.move_item_versioned(id, parent, name, None).await
        }
        async fn move_item_versioned(
            &mut self,
            id: &str,
            parent: &str,
            name: &str,
            base: Option<&str>,
        ) -> Result<RemoteItem> {
            Ok(self
                .apply(Op::Move {
                    id: id.into(),
                    parent: parent.into(),
                    name: name.into(),
                    base: base.map(Into::into),
                })
                .await?
                .unwrap())
        }
        async fn delete(&mut self, id: &str) -> Result<()> {
            self.apply(Op::Delete {
                id: id.into(),
                base: None,
                recursive: true,
            })
            .await
            .map(|_| ())
        }
    }

    struct World {
        store: Store,
        drive: i64,
        remote: MemoryDrive,
        dir: tempfile::TempDir,
        test: String,
        outside: String,
        outside_file: String,
    }

    async fn world() -> World {
        let mut remote = MemoryDrive::new();
        let test = remote.put_folder(ROOT_ID, "BetterDrive-Test").unwrap();
        let outside = remote.put_folder(ROOT_ID, "Documents").unwrap();
        let outside_file = remote.put_file(&outside, "important.txt", b"precieux").unwrap();
        let mut store = Store::open_in_memory().unwrap();
        let acc = store.upsert_account(AccountKind::Personal, None, "moi").unwrap();
        let drive = store.upsert_drive(acc, "d").unwrap();
        bd_sync::observe_remote(&mut remote, &mut store, drive, |_| {})
            .await
            .unwrap();
        remote.log.clear();
        World {
            store,
            drive,
            remote,
            dir: tempfile::tempdir().unwrap(),
            test,
            outside,
            outside_file,
        }
    }

    impl World {
        fn writer(&mut self) -> Writer<'_> {
            Writer {
                guard: Guard {
                    store: &self.store,
                    drive: self.drive,
                    scope: WriteScope::Folder(&self.test),
                },
                remote: &mut self.remote,
            }
        }
        fn full_writer(&mut self) -> Writer<'_> {
            Writer {
                guard: Guard {
                    store: &self.store,
                    drive: self.drive,
                    scope: WriteScope::All,
                },
                remote: &mut self.remote,
            }
        }
        fn file(&self, content: &[u8]) -> std::path::PathBuf {
            let p = self.dir.path().join("src");
            std::fs::write(&p, content).unwrap();
            p
        }
    }

    #[tokio::test]
    async fn writes_inside_the_test_folder_reach_the_drive_and_the_store() {
        let mut w = world().await;
        let test = w.test.clone();
        let src = w.file(b"bonjour");
        let sub = w.writer().create_folder(&test, "Sous").await.unwrap();
        let f = w.writer().create_file(&sub.id, "a.txt", &src).await.unwrap();
        let src2 = w.file(b"bonjour encore");
        let f2 = w.writer().replace(&f.id, f.etag.as_deref(), &src2).await.unwrap();
        assert_ne!(f.etag, f2.etag);
        w.writer().move_item(&f.id, &test, "b.txt").await.unwrap();
        let snap = w.remote.snapshot();
        assert_eq!(snap["BetterDrive-Test/b.txt"].as_deref(), Some(&b"bonjour encore"[..]));
        assert_eq!(w.store.remote_child(w.drive, &test, "b.txt").unwrap().unwrap().id, f.id);

        w.writer().delete(&sub.id).await.unwrap();
        w.writer().delete(&f.id).await.unwrap();
        assert!(w.store.remote_get(w.drive, &f.id).unwrap().unwrap().deleted);
        let snap = w.remote.snapshot();
        assert!(!snap.contains_key("BetterDrive-Test/b.txt"));
        assert_eq!(snap["Documents/important.txt"].as_deref(), Some(&b"precieux"[..]));
    }

    #[tokio::test]
    async fn nothing_outside_the_test_folder_can_be_written() {
        let mut w = world().await;
        let (test, outside, file) = (w.test.clone(), w.outside.clone(), w.outside_file.clone());
        let src = w.file(b"x");
        let inner = w.writer().create_file(&test, "dedans.txt", &src).await.unwrap();
        w.remote.log.clear();
        let before = w.remote.snapshot();

        let out = |r: Result<RemoteItem>| assert!(matches!(r, Err(WriteError::OutOfScope(_))), "{r:?}");
        out(w.writer().create_folder(&outside, "x").await);
        out(w.writer().create_folder(ROOT_ID, "x").await);
        out(w.writer().create_file(&outside, "x.txt", &src).await);
        out(w.writer().replace(&file, None, &src).await);
        out(w.writer().move_item(&file, &test, "vole.txt").await);
        out(w.writer().move_item(&inner.id, &outside, "sorti.txt").await);
        out(w.writer().move_item(&test, ROOT_ID, "Renomme").await);
        assert!(matches!(w.writer().delete(&file).await, Err(WriteError::OutOfScope(_))));
        assert!(matches!(
            w.writer().delete(&outside).await,
            Err(WriteError::OutOfScope(_))
        ));
        assert!(matches!(w.writer().delete(&test).await, Err(WriteError::OutOfScope(_))));
        assert!(matches!(
            w.writer().delete(ROOT_ID).await,
            Err(WriteError::AccessDenied(_))
        ));

        assert!(w.remote.log.is_empty(), "no write call may go out: {:?}", w.remote.log);
        assert_eq!(w.remote.snapshot(), before);
    }

    #[tokio::test]
    async fn full_scope_writes_anywhere_and_respects_read_only_items() {
        let mut w = world().await;
        let (outside, file) = (w.outside.clone(), w.outside_file.clone());
        let src = w.file(b"updated");
        // Can create at root and inside any writable folder.
        let top = w.full_writer().create_folder(ROOT_ID, "NewTop").await.unwrap();
        let created = w.full_writer().create_file(&top.id, "note.txt", &src).await.unwrap();
        assert_eq!(w.remote.snapshot()["NewTop/note.txt"].as_deref(), Some(&b"updated"[..]));
        // Cannot delete or rename the drive root itself.
        assert!(matches!(
            w.full_writer().delete(ROOT_ID).await,
            Err(WriteError::AccessDenied(_))
        ));
        // Read-only items/folders (learned from 403) are refused before network calls.
        w.store.remote_set_read_only(w.drive, &file, true).unwrap();
        w.store.remote_set_read_only(w.drive, &outside, true).unwrap();
        assert!(matches!(
            w.full_writer().delete(&file).await,
            Err(WriteError::AccessDenied(_))
        ));
        assert!(matches!(
            w.full_writer().create_file(&outside, "blocked.txt", &src).await,
            Err(WriteError::AccessDenied(_))
        ));
        // Clearing read-only restores write access.
        assert_eq!(w.store.remote_clear_read_only(w.drive).unwrap(), 2);
        w.full_writer().delete(&created.id).await.unwrap();
    }

    #[tokio::test]
    async fn granular_sharepoint_permissions_enforce_contribute_no_delete_and_checkout_locks() {
        use bd_model::ItemPermissions;

        let mut w = world().await;
        let (outside, file) = (w.outside.clone(), w.outside_file.clone());
        let src = w.file(b"v2");

        // Contribute without Delete (Add + Edit, no Delete):
        // - can create files inside folder
        // - can edit/rename file within same folder
        // - CANNOT delete file or move it to another folder
        let no_del = ItemPermissions::from_sp_low_mask(0x0000_0007, false, false);
        w.store.remote_set_perms(w.drive, &outside, no_del).unwrap();
        w.store.remote_set_perms(w.drive, &file, no_del).unwrap();

        let added = w.full_writer().create_file(&outside, "added.txt", &src).await.unwrap();
        let renamed = w.full_writer().move_item(&file, &outside, "renamed.txt").await.unwrap();
        let _edited = w
            .full_writer()
            .replace(&renamed.id, renamed.etag.as_deref(), &src)
            .await
            .unwrap();
        assert!(matches!(
            w.full_writer().delete(&file).await,
            Err(WriteError::AccessDenied(_))
        ));
        assert!(matches!(
            w.full_writer().move_item(&file, ROOT_ID, "moved-out.txt").await,
            Err(WriteError::AccessDenied(_))
        ));
        // Newly created file inherits Contribute-without-Delete from its parent folder immediately.
        assert!(matches!(
            w.full_writer().delete(&added.id).await,
            Err(WriteError::AccessDenied(_))
        ));
        w.store
            .remote_set_perms(w.drive, &added.id, ItemPermissions::FULL)
            .unwrap();
        w.full_writer().delete(&added.id).await.unwrap();

        // Checked out by another user: edit and delete fail with Locked
        let locked = ItemPermissions::from_sp_low_mask(0x0000_000F, false, true);
        w.store.remote_set_perms(w.drive, &file, locked).unwrap();
        assert!(matches!(
            w.full_writer().replace(&file, None, &src).await,
            Err(WriteError::Locked(_))
        ));
        assert!(matches!(
            w.full_writer().delete(&file).await,
            Err(WriteError::Locked(_))
        ));

        // Broken inheritance: read-only parent folder with a writable child folder still allows writes inside child!
        let child_dir = w.full_writer().create_folder(&outside, "WritableSub").await.unwrap();
        w.store
            .remote_set_perms(w.drive, &outside, ItemPermissions::READ_ONLY)
            .unwrap();
        w.store
            .remote_set_perms(w.drive, &child_dir.id, ItemPermissions::FULL)
            .unwrap();
        assert!(matches!(
            w.full_writer().create_file(&outside, "blocked.txt", &src).await,
            Err(WriteError::AccessDenied(_))
        ));
        let ok = w
            .full_writer()
            .create_file(&child_dir.id, "allowed.txt", &src)
            .await
            .unwrap();
        assert_eq!(ok.name, "allowed.txt");
    }

    #[tokio::test]
    async fn without_a_test_folder_everything_is_read_only() {
        let mut w = world().await;
        let test = w.test.clone();
        let src = w.file(b"x");
        let mut writer = Writer {
            guard: Guard {
                store: &w.store,
                drive: w.drive,
                scope: WriteScope::ReadOnly,
            },
            remote: &mut w.remote,
        };
        assert!(matches!(
            writer.create_file(&test, "a.txt", &src).await,
            Err(WriteError::ReadOnly)
        ));
        assert!(matches!(writer.delete(&test).await, Err(WriteError::ReadOnly)));
    }

    #[tokio::test]
    async fn stale_versions_bad_names_and_taken_names_are_refused() {
        let mut w = world().await;
        let test = w.test.clone();
        let src = w.file(b"v1");
        let f = w.writer().create_file(&test, "a.txt", &src).await.unwrap();
        assert!(matches!(
            w.writer().create_file(&test, "A.TXT", &src).await,
            Err(WriteError::NameTaken)
        ));
        assert!(matches!(
            w.writer().create_folder(&test, "a:b").await,
            Err(WriteError::BadName(_))
        ));
        assert!(matches!(
            w.writer().create_file(&test, ".DS_Store", &src).await,
            Err(WriteError::Ignored(_))
        ));
        assert!(matches!(
            w.writer().create_file(&test, "._a.txt", &src).await,
            Err(WriteError::Ignored(_))
        ));
        assert!(matches!(
            w.writer().move_item(&f.id, &test, "fin.").await,
            Err(WriteError::BadName(_))
        ));
        // Stale version in front of the system: do not overwrite.
        assert!(matches!(
            w.writer().replace(&f.id, Some("vieux"), &src).await,
            Err(WriteError::Changed)
        ));
        // Changed elsewhere without the database knowing: the server refuses (eTag).
        w.remote.write(&f.id, b"autre appareil").unwrap();
        assert!(matches!(
            w.writer().replace(&f.id, f.etag.as_deref(), &src).await,
            Err(WriteError::Changed)
        ));
        assert!(matches!(w.writer().delete(&f.id).await, Err(WriteError::Changed)));
        assert_eq!(
            w.remote.snapshot()["BetterDrive-Test/a.txt"].as_deref(),
            Some(&b"autre appareil"[..])
        );
        // A folder cannot be moved into itself.
        let d = w.writer().create_folder(&test, "D").await.unwrap();
        let e = w.writer().create_folder(&d.id, "E").await.unwrap();
        assert!(matches!(
            w.writer().move_item(&d.id, &e.id, "D").await,
            Err(WriteError::Cycle)
        ));
    }

    #[tokio::test]
    async fn cross_drive_mount_routes_writes_and_enforces_read_only_and_same_drive_moves() {
        let mut w = world().await;

        // Attach a remote drive with a shared folder and an existing file.
        let mut owner = MemoryDrive::new();
        let remote_root = owner.put_folder(ROOT_ID, "SharedProj").unwrap();
        let remote_sub = owner.put_folder(&remote_root, "Sub").unwrap();
        let remote_file = owner.put_file(&remote_root, "doc.txt", b"v1").unwrap();
        w.remote.attach_remote_drive("DRV_OWNER", owner);

        // Add a folder shortcut on the primary drive pointing to SharedProj.
        let shortcut_id = w
            .remote
            .put_shortcut(ROOT_ID, "TeamShare", "DRV_OWNER", &remote_root, true, 0)
            .unwrap();
        bd_sync::observe_remote(&mut w.remote, &mut w.store, w.drive, |_| {})
            .await
            .unwrap();
        bd_sync::observe_mounts(&mut w.remote, &mut w.store, w.drive, |_| {})
            .await
            .unwrap();

        let mount = w.store.get_mount_by_anchor(w.drive, &shortcut_id).unwrap().unwrap();
        let mounted_file_id = bd_store::mount_item_id(mount.mount_id, &remote_file);
        let mounted_sub_id = bd_store::mount_item_id(mount.mount_id, &remote_sub);

        // Create a file inside the mounted share -> routed to DRV_OWNER.
        let src = w.file(b"hello mount");
        let created = w
            .full_writer()
            .create_file(&shortcut_id, "new.txt", &src)
            .await
            .unwrap();
        assert_eq!(created.remote_drive_id.as_deref(), Some("DRV_OWNER"));
        assert_eq!(
            w.remote.remote_drive_mut("DRV_OWNER").unwrap().snapshot()["SharedProj/new.txt"].as_deref(),
            Some(&b"hello mount"[..])
        );

        // Replace an existing mounted file -> routed to DRV_OWNER.
        let v2 = w.file(b"v2 content");
        let replaced = w.full_writer().replace(&mounted_file_id, None, &v2).await.unwrap();
        assert_eq!(replaced.id, mounted_file_id);
        assert_eq!(
            w.remote.remote_drive_mut("DRV_OWNER").unwrap().snapshot()["SharedProj/doc.txt"].as_deref(),
            Some(&b"v2 content"[..])
        );

        // Move within the same mounted share succeeds.
        let moved = w
            .full_writer()
            .move_item(&mounted_file_id, &mounted_sub_id, "doc-moved.txt")
            .await
            .unwrap();
        assert_eq!(moved.id, mounted_file_id);
        assert_eq!(
            w.remote.remote_drive_mut("DRV_OWNER").unwrap().snapshot()["SharedProj/Sub/doc-moved.txt"].as_deref(),
            Some(&b"v2 content"[..])
        );

        // Cross-drive move (from mounted share to primary drive root) is refused.
        assert!(matches!(
            w.full_writer().move_item(&mounted_file_id, ROOT_ID, "escape.txt").await,
            Err(WriteError::AccessDenied(_))
        ));

        // Marking the mount read-only refuses writes before any network call.
        w.store.mark_mount_read_only(w.drive, mount.mount_id).unwrap();
        assert!(matches!(
            w.full_writer().create_file(&shortcut_id, "blocked.txt", &src).await,
            Err(WriteError::AccessDenied(_))
        ));
        assert!(matches!(
            w.full_writer().delete(&mounted_file_id).await,
            Err(WriteError::AccessDenied(_))
        ));
    }

    struct DirectGuard<'a> {
        store: &'a Store,
        drive: i64,
        scope: WriteScope<'a>,
    }

    impl GuardAccess for DirectGuard<'_> {
        fn with_guard<T>(&mut self, f: impl FnOnce(&Guard<'_>) -> Result<T>) -> Result<T> {
            let guard = Guard {
                store: self.store,
                drive: self.drive,
                scope: self.scope,
            };
            f(&guard)
        }
    }

    /// Wrapper that injects specific `GraphError`s on `upload_replace` for testing
    /// non-conflict error handling.
    struct FailingReplaceDrive<F> {
        inner: MemoryDrive,
        fail: F,
    }

    #[async_trait::async_trait]
    impl<F: Fn() -> GraphError + Send + Sync> bd_graph::DeltaSource for FailingReplaceDrive<F> {
        async fn delta_page(&mut self, link: Option<&str>) -> bd_graph::Result<bd_model::DeltaPage> {
            self.inner.delta_page(link).await
        }
    }

    #[async_trait::async_trait]
    impl<F: Fn() -> GraphError + Send + Sync> RemoteDrive for FailingReplaceDrive<F> {
        async fn download(
            &mut self,
            id: &str,
            dest: &Path,
            expected: &bd_graph::DownloadExpectation,
        ) -> bd_graph::Result<bd_graph::DownloadReceipt> {
            self.inner.download(id, dest, expected).await
        }
        async fn upload_new(&mut self, parent_id: &str, name: &str, src: &Path) -> bd_graph::Result<RemoteItem> {
            self.inner.upload_new(parent_id, name, src).await
        }
        async fn upload_replace(&mut self, _id: &str, _if_match: &str, _src: &Path) -> bd_graph::Result<RemoteItem> {
            Err((self.fail)())
        }
        async fn create_folder(&mut self, parent_id: &str, name: &str) -> bd_graph::Result<RemoteItem> {
            self.inner.create_folder(parent_id, name).await
        }
        async fn move_item(
            &mut self,
            id: &str,
            new_parent_id: &str,
            new_name: &str,
            if_match: Option<&str>,
        ) -> bd_graph::Result<RemoteItem> {
            self.inner.move_item(id, new_parent_id, new_name, if_match).await
        }
        async fn delete(&mut self, id: &str, if_match: Option<&str>) -> bd_graph::Result<()> {
            self.inner.delete(id, if_match).await
        }
        async fn has_children(&mut self, id: &str) -> bd_graph::Result<bool> {
            self.inner.has_children(id).await
        }
        async fn get_item(&mut self, id: &str) -> bd_graph::Result<RemoteItem> {
            self.inner.get_item(id).await
        }
    }

    #[tokio::test]
    async fn replace_conflict_on_precondition_failed_creates_conflict_copy_and_records_both() {
        let mut w = world().await;
        let test = w.test.clone();
        let v1 = w.file(b"v1");
        let f = w.writer().create_file(&test, "report.docx", &v1).await.unwrap();

        // Another device modifies the file on OneDrive without our store knowing.
        w.remote.write(&f.id, b"server v2").unwrap();
        let local = w.file(b"local edit");

        let mut access = DirectGuard {
            store: &w.store,
            drive: w.drive,
            scope: WriteScope::Folder(&test),
        };
        let recorded = execute(
            &mut access,
            &mut w.remote,
            Op::Replace {
                id: f.id.clone(),
                src: local,
                base: f.etag.clone(),
            },
            "Workstation",
            || {},
        )
        .await
        .unwrap();

        let Recorded::Conflicted { server, conflict } = recorded else {
            panic!("expected Recorded::Conflicted, got {recorded:?}");
        };
        assert_eq!(server.id, f.id);
        assert_eq!(conflict.name, "report (conflict Workstation).docx");
        assert_eq!(conflict.parent_id.as_deref(), Some(test.as_str()));

        // Both versions exist on OneDrive with intact bytes.
        let snap = w.remote.snapshot();
        assert_eq!(snap["BetterDrive-Test/report.docx"].as_deref(), Some(&b"server v2"[..]));
        assert_eq!(
            snap["BetterDrive-Test/report (conflict Workstation).docx"].as_deref(),
            Some(&b"local edit"[..])
        );

        // Both items are recorded in bd-store.
        let stored_server = w.store.remote_get(w.drive, &server.id).unwrap().unwrap();
        assert_eq!(stored_server.etag, server.etag);
        let stored_conflict = w
            .store
            .remote_child(w.drive, &test, "report (conflict Workstation).docx")
            .unwrap()
            .unwrap();
        assert_eq!(stored_conflict.id, conflict.id);
    }

    #[tokio::test]
    async fn replace_conflict_on_stale_base_increments_suffix_when_name_taken() {
        let mut w = world().await;
        let test = w.test.clone();
        let v1 = w.file(b"v1");
        let f = w.writer().create_file(&test, "notes.txt", &v1).await.unwrap();
        // Pre-occupy the first conflict name on the server.
        w.remote
            .put_file(&test, "notes (conflict Laptop).txt", b"older conflict")
            .unwrap();
        w.remote.write(&f.id, b"server newer").unwrap();
        bd_sync::observe_remote(&mut w.remote, &mut w.store, w.drive, |_| {})
            .await
            .unwrap();

        let local = w.file(b"local conflicting bytes");
        let mut access = DirectGuard {
            store: &w.store,
            drive: w.drive,
            scope: WriteScope::All,
        };
        let recorded = execute(
            &mut access,
            &mut w.remote,
            Op::Replace {
                id: f.id.clone(),
                src: local,
                base: Some("stale-version".into()),
            },
            "Laptop",
            || {},
        )
        .await
        .unwrap();

        let Recorded::Conflicted { server, conflict } = recorded else {
            panic!("expected Recorded::Conflicted, got {recorded:?}");
        };
        assert_eq!(server.id, f.id);
        assert_eq!(conflict.name, "notes (conflict Laptop 2).txt");
        let snap = w.remote.snapshot();
        assert_eq!(
            snap["BetterDrive-Test/notes.txt"].as_deref(),
            Some(&b"server newer"[..])
        );
        assert_eq!(
            snap["BetterDrive-Test/notes (conflict Laptop 2).txt"].as_deref(),
            Some(&b"local conflicting bytes"[..])
        );
    }

    #[tokio::test]
    async fn metadata_only_etag_bump_retries_cleanly_without_conflict_copy() {
        let mut w = world().await;
        let test = w.test.clone();
        let v1 = w.file(b"initial bytes");
        let f = w.writer().create_file(&test, "doc.docx", &v1).await.unwrap();

        // SharePoint bumps metadata eTag without modifying file bytes.
        w.remote.bump_etag(&f.id).unwrap();
        let local = w.file(b"updated bytes");
        let mut access = DirectGuard {
            store: &w.store,
            drive: w.drive,
            scope: WriteScope::All,
        };
        let recorded = execute(
            &mut access,
            &mut w.remote,
            Op::Replace {
                id: f.id.clone(),
                src: local,
                base: f.etag.clone(),
            },
            "PC",
            || {},
        )
        .await
        .unwrap();

        let Recorded::Wrote(updated) = recorded else {
            panic!("expected clean Recorded::Wrote, got {recorded:?}");
        };
        assert_eq!(updated.id, f.id);
        let snap = w.remote.snapshot();
        assert_eq!(
            snap["BetterDrive-Test/doc.docx"].as_deref(),
            Some(&b"updated bytes"[..])
        );
        assert!(!snap.contains_key("BetterDrive-Test/doc (conflict PC).docx"));
    }

    #[tokio::test]
    async fn identical_remote_content_completes_without_duplicate_conflict_copy() {
        let mut w = world().await;
        let test = w.test.clone();
        let v1 = w.file(b"v1");
        let f = w.writer().create_file(&test, "same.txt", &v1).await.unwrap();

        // Server already has the exact same bytes as local.
        w.remote.write(&f.id, b"same bytes").unwrap();
        let local = w.file(b"same bytes");
        let mut access = DirectGuard {
            store: &w.store,
            drive: w.drive,
            scope: WriteScope::All,
        };
        let recorded = execute(
            &mut access,
            &mut w.remote,
            Op::Replace {
                id: f.id.clone(),
                src: local,
                base: f.etag.clone(),
            },
            "PC",
            || {},
        )
        .await
        .unwrap();

        assert!(matches!(recorded, Recorded::Wrote(_)), "{recorded:?}");
        let snap = w.remote.snapshot();
        assert_eq!(snap["BetterDrive-Test/same.txt"].as_deref(), Some(&b"same bytes"[..]));
        assert!(!snap.contains_key("BetterDrive-Test/same (conflict PC).txt"));
    }

    #[tokio::test]
    async fn non_conflict_errors_never_create_conflict_copies() {
        for (make_err, check_err) in [
            (
                (|| GraphError::AccessDenied("denied".into())) as fn() -> GraphError,
                (|e: &WriteError| matches!(e, WriteError::AccessDenied(_))) as fn(&WriteError) -> bool,
            ),
            (
                || GraphError::Locked("checked out".into()),
                |e: &WriteError| matches!(e, WriteError::Locked(_)),
            ),
            (
                || GraphError::QuotaExceeded("full".into()),
                |e: &WriteError| matches!(e, WriteError::QuotaExceeded(_)),
            ),
        ] {
            let mut w = world().await;
            let test = w.test.clone();
            let v1 = w.file(b"v1");
            let f = w.writer().create_file(&test, "protected.txt", &v1).await.unwrap();
            let local = w.file(b"local");
            let mut failing = FailingReplaceDrive {
                inner: w.remote,
                fail: make_err,
            };
            let mut access = DirectGuard {
                store: &w.store,
                drive: w.drive,
                scope: WriteScope::All,
            };
            let err = execute(
                &mut access,
                &mut failing,
                Op::Replace {
                    id: f.id.clone(),
                    src: local,
                    base: f.etag.clone(),
                },
                "PC",
                || {},
            )
            .await
            .unwrap_err();
            assert!(check_err(&err), "unexpected error: {err:?}");
            assert!(
                !failing
                    .inner
                    .snapshot()
                    .contains_key("BetterDrive-Test/protected (conflict PC).txt"),
                "non-conflict error must not create conflict copy"
            );
        }

        // Also check ReadOnly and OutOfScope from Guard::check.
        let mut w = world().await;
        let outside_file = w.outside_file.clone();
        let local = w.file(b"local");
        let mut ro_access = DirectGuard {
            store: &w.store,
            drive: w.drive,
            scope: WriteScope::ReadOnly,
        };
        assert!(matches!(
            execute(
                &mut ro_access,
                &mut w.remote,
                Op::Replace {
                    id: outside_file.clone(),
                    src: local.clone(),
                    base: Some("stale".into()),
                },
                "PC",
                || {},
            )
            .await,
            Err(WriteError::ReadOnly)
        ));
        let test = w.test.clone();
        let mut scoped_access = DirectGuard {
            store: &w.store,
            drive: w.drive,
            scope: WriteScope::Folder(&test),
        };
        assert!(matches!(
            execute(
                &mut scoped_access,
                &mut w.remote,
                Op::Replace {
                    id: outside_file,
                    src: local,
                    base: Some("stale".into()),
                },
                "PC",
                || {},
            )
            .await,
            Err(WriteError::OutOfScope(_))
        ));
        assert!(!w.remote.snapshot().keys().any(|k| k.contains("(conflict")));
    }

    #[test]
    fn local_file_changed_maps_to_transient_write_error() {
        let err = WriteError::from(GraphError::LocalFileChanged);
        assert!(matches!(err, WriteError::LocalFileChanged));
        assert_eq!(crate::write_code(&err), "local_file_changed");
    }

    #[tokio::test]
    async fn replace_retries_once_on_metadata_only_etag_bump() {
        let mut w = world().await;
        let test = w.test.clone();
        let src_v1 = w.file(b"initial content");
        let f = w.writer().create_file(&test, "doc.txt", &src_v1).await.unwrap();
        let stale_etag = f.etag.clone().unwrap();

        // Simulate SharePoint metadata-only eTag bump (content bytes unchanged).
        w.remote.bump_etag(&f.id).unwrap();
        let bumped_etag = w.remote.etag_of(&f.id).unwrap();
        assert_ne!(stale_etag, bumped_etag);

        // macOS passes the cached eTag as `base`; Plan::run must compare the live
        // QuickXorHash against the cached SQLite hash, not `base`, and retry once.
        let src_v2 = w.file(b"updated content");
        let updated = w.writer().replace(&f.id, Some(&stale_etag), &src_v2).await.unwrap();
        assert_ne!(updated.etag.as_deref(), Some(bumped_etag.as_str()));
        assert_eq!(
            w.remote.snapshot()["BetterDrive-Test/doc.txt"].as_deref(),
            Some(&b"updated content"[..])
        );
        let row = w.store.remote_get(w.drive, &f.id).unwrap().unwrap();
        assert_eq!(row.etag, updated.etag);
        assert_eq!(row.size, b"updated content".len() as u64);
    }

    #[tokio::test]
    async fn replace_retries_once_on_zero_byte_file_etag_bump() {
        let mut w = world().await;
        let test = w.test.clone();
        let empty = w.file(b"");
        let f = w.writer().create_file(&test, "empty.txt", &empty).await.unwrap();
        let stale_etag = f.etag.clone().unwrap();

        // Metadata-only eTag bump on a 0-byte file: retry succeeds.
        w.remote.bump_etag(&f.id).unwrap();
        let filled = w.file(b"now has bytes");
        let updated = w.writer().replace(&f.id, Some(&stale_etag), &filled).await.unwrap();
        assert_eq!(
            w.remote.snapshot()["BetterDrive-Test/empty.txt"].as_deref(),
            Some(&b"now has bytes"[..])
        );
        assert_eq!(w.store.remote_get(w.drive, &f.id).unwrap().unwrap().etag, updated.etag);

        // A 0-byte file whose remote content grew (genuine remote edit) must NOT retry.
        let empty2 = w.file(b"");
        let f2 = w.writer().create_file(&test, "empty2.txt", &empty2).await.unwrap();
        w.remote.write(&f2.id, b"remote wrote bytes").unwrap();
        let local = w.file(b"local bytes");
        assert!(matches!(
            w.writer().replace(&f2.id, f2.etag.as_deref(), &local).await,
            Err(WriteError::Changed)
        ));
        assert_eq!(
            w.remote.snapshot()["BetterDrive-Test/empty2.txt"].as_deref(),
            Some(&b"remote wrote bytes"[..])
        );
    }

    #[tokio::test]
    async fn replace_refuses_when_remote_content_changed() {
        let mut w = world().await;
        let test = w.test.clone();
        let src_v1 = w.file(b"v1");
        let f = w.writer().create_file(&test, "shared.txt", &src_v1).await.unwrap();

        // Another device modifies the file's content bytes remotely.
        w.remote.write(&f.id, b"remote edit").unwrap();

        let src_local = w.file(b"local edit");
        assert!(matches!(
            w.writer().replace(&f.id, f.etag.as_deref(), &src_local).await,
            Err(WriteError::Changed)
        ));
        assert_eq!(
            w.remote.snapshot()["BetterDrive-Test/shared.txt"].as_deref(),
            Some(&b"remote edit"[..])
        );
    }

    #[tokio::test]
    async fn replace_412_guardrails_never_overwrite_on_bad_get_item_or_second_412() {
        use async_trait::async_trait;
        use bd_graph::DeltaSource;
        use bd_model::DeltaPage;

        enum GetItemMode {
            Fail,
            EmptyEtag,
            Normal,
        }

        struct FaultyDrive {
            inner: MemoryDrive,
            mode: GetItemMode,
            always_412_replace: bool,
            replace_calls: usize,
        }

        #[async_trait]
        impl DeltaSource for FaultyDrive {
            async fn delta_page(&mut self, link: Option<&str>) -> bd_graph::Result<DeltaPage> {
                self.inner.delta_page(link).await
            }
        }

        #[async_trait]
        impl RemoteDrive for FaultyDrive {
            async fn download(
                &mut self,
                id: &str,
                dest: &Path,
                expected: &bd_graph::DownloadExpectation,
            ) -> bd_graph::Result<bd_graph::DownloadReceipt> {
                self.inner.download(id, dest, expected).await
            }
            async fn upload_new(&mut self, parent_id: &str, name: &str, src: &Path) -> bd_graph::Result<RemoteItem> {
                self.inner.upload_new(parent_id, name, src).await
            }
            async fn upload_replace(&mut self, id: &str, if_match: &str, src: &Path) -> bd_graph::Result<RemoteItem> {
                self.replace_calls += 1;
                if self.always_412_replace {
                    return Err(GraphError::PreconditionFailed);
                }
                self.inner.upload_replace(id, if_match, src).await
            }
            async fn create_folder(&mut self, parent_id: &str, name: &str) -> bd_graph::Result<RemoteItem> {
                self.inner.create_folder(parent_id, name).await
            }
            async fn move_item(
                &mut self,
                id: &str,
                new_parent_id: &str,
                new_name: &str,
                if_match: Option<&str>,
            ) -> bd_graph::Result<RemoteItem> {
                self.inner.move_item(id, new_parent_id, new_name, if_match).await
            }
            async fn delete(&mut self, id: &str, if_match: Option<&str>) -> bd_graph::Result<()> {
                self.inner.delete(id, if_match).await
            }
            async fn get_item(&mut self, id: &str) -> bd_graph::Result<RemoteItem> {
                match self.mode {
                    GetItemMode::Fail => Err(GraphError::NotFound),
                    GetItemMode::EmptyEtag => {
                        let mut item = self.inner.get_item(id).await?;
                        item.etag = Some(String::new());
                        Ok(item)
                    }
                    GetItemMode::Normal => self.inner.get_item(id).await,
                }
            }
            async fn has_children(&mut self, id: &str) -> bd_graph::Result<bool> {
                self.inner.has_children(id).await
            }
        }

        let mut w = world().await;
        let test = w.test.clone();
        let src_v1 = w.file(b"safe");
        let f = w.writer().create_file(&test, "guard.txt", &src_v1).await.unwrap();
        w.remote.bump_etag(&f.id).unwrap();
        let src_v2 = w.file(b"overwrite attempt");

        let guard = Guard {
            store: &w.store,
            drive: w.drive,
            scope: WriteScope::Folder(&test),
        };

        // 1. get_item fails -> Err(WriteError::Changed), only 1 upload_replace call.
        let mut faulty = FaultyDrive {
            inner: w.remote,
            mode: GetItemMode::Fail,
            always_412_replace: false,
            replace_calls: 0,
        };
        let plan = guard
            .check(Op::Replace {
                id: f.id.clone(),
                src: src_v2.clone(),
                base: f.etag.clone(),
            })
            .unwrap();
        assert!(matches!(plan.run(&mut faulty).await, Err(WriteError::Changed)));
        assert_eq!(faulty.replace_calls, 1);

        // 2. get_item returns empty eTag -> Err(WriteError::Changed), no retry.
        faulty.mode = GetItemMode::EmptyEtag;
        faulty.replace_calls = 0;
        let plan = guard
            .check(Op::Replace {
                id: f.id.clone(),
                src: src_v2.clone(),
                base: f.etag.clone(),
            })
            .unwrap();
        assert!(matches!(plan.run(&mut faulty).await, Err(WriteError::Changed)));
        assert_eq!(faulty.replace_calls, 1);

        // 3. Retry also hits 412 -> fails after at most 1 retry (2 upload_replace calls total).
        faulty.mode = GetItemMode::Normal;
        faulty.always_412_replace = true;
        faulty.replace_calls = 0;
        let plan = guard
            .check(Op::Replace {
                id: f.id.clone(),
                src: src_v2,
                base: f.etag,
            })
            .unwrap();
        assert!(matches!(plan.run(&mut faulty).await, Err(WriteError::Changed)));
        assert_eq!(faulty.replace_calls, 2);
        assert_eq!(
            faulty.inner.snapshot()["BetterDrive-Test/guard.txt"].as_deref(),
            Some(&b"safe"[..])
        );
    }

    #[tokio::test]
    async fn versioned_moves_guard_files_and_exempt_folders() {
        let mut w = world().await;
        let test = w.test.clone();
        let src_v1 = w.file(b"v1");
        let f = w.writer().create_file(&test, "doc.txt", &src_v1).await.unwrap();

        // Stale base is rejected by Guard::check before any remote call.
        w.remote.log.clear();
        assert!(matches!(
            w.writer()
                .move_item_versioned(&f.id, &test, "renamed.txt", Some("stale-etag"))
                .await,
            Err(WriteError::Changed)
        ));
        assert!(w.remote.log.is_empty(), "stale move must not hit the server");

        // Matching base succeeds and returns a new eTag that can be chained into replace.
        let moved = w
            .writer()
            .move_item_versioned(&f.id, &test, "renamed.txt", f.etag.as_deref())
            .await
            .unwrap();
        assert_ne!(moved.etag, f.etag);
        let src_v2 = w.file(b"v2");
        let replaced = w
            .writer()
            .replace(&moved.id, moved.etag.as_deref(), &src_v2)
            .await
            .unwrap();
        assert_eq!(
            w.remote.snapshot()["BetterDrive-Test/renamed.txt"].as_deref(),
            Some(&b"v2"[..])
        );

        // Concurrent remote edit unseen by SQLite: move fails on MemoryDrive with Changed
        // before any coalesced replace can overwrite the remote content.
        w.remote.write(&replaced.id, b"remote edit").unwrap();
        assert!(matches!(
            w.writer()
                .move_item_versioned(&replaced.id, &test, "moved-again.txt", replaced.etag.as_deref())
                .await,
            Err(WriteError::Changed)
        ));
        assert_eq!(
            w.remote.snapshot()["BetterDrive-Test/renamed.txt"].as_deref(),
            Some(&b"remote edit"[..])
        );

        // Folders ignore base and do not send If-Match (their eTag changes when children change).
        let dir = w.writer().create_folder(&test, "Dir").await.unwrap();
        let _child = w.writer().create_file(&dir.id, "c.txt", &src_v1).await.unwrap();
        let moved_dir = w
            .writer()
            .move_item_versioned(&dir.id, &test, "DirRenamed", Some("outdated-folder-etag"))
            .await
            .unwrap();
        assert_eq!(moved_dir.name, "DirRenamed");
    }
}
