//! The folder as Linux sees it.
//!
//! Folders are listed from the source each time (with a one-second memory),
//! so the folder is always what OneDrive holds. A file's content comes from
//! the cache, which downloads what is read. What is created here waits in
//! the "aside" folder, one directory per OneDrive folder, until it is sent;
//! files that are never sent (temporary files, exclusions) stay there.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bd_cloudfiles::pool::{DedupPool, EnqueueResult};
use bd_cloudfiles::{Entry, Sent, Source, SourceError, Wakeup, SETTLE};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner, OpenAccMode,
    OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};

use crate::cache::{Cache, Content, Dirty};
use crate::{conflict_name, is_indexer, is_scratch};

/// How long Linux may remember a name or a size without asking again.
const TTL: Duration = Duration::from_secs(1);
/// How long the list of a folder is reused.
const LISTING: Duration = Duration::from_secs(1);
/// How long the answer to "may this folder be written" is reused.
const WRITABLE: Duration = Duration::from_secs(5);
/// Two refusals of the same change closer than this are one attempt.
const REPEAT: Duration = Duration::from_secs(2);
/// Shown by a listing for an item nobody looked up yet.
const UNKNOWN_INO: u64 = u64::MAX - 1;
/// Maximum concurrent local file uploads in the FUSE adapter.
const MAX_UPLOAD_WORKERS: usize = 3;
/// Upper bound on queued upload jobs to keep memory bounded under burst writes.
const MAX_QUEUED_UPLOADS: usize = 256;

struct Listing {
    at: Instant,
    entries: Vec<Entry>,
    by_name: HashMap<String, usize>,
    by_id: HashMap<String, usize>,
}

#[derive(Clone)]
enum Kind {
    /// An item of the source.
    Remote(Entry),
    /// A file waiting aside, or staying there.
    Local { name: String },
}

#[derive(Clone)]
struct Node {
    kind: Kind,
    /// The folder of the source that holds it (empty for the root).
    parent_id: String,
    lookups: u64,
}

fn remote_key(id: &str) -> String {
    format!("r\n{id}")
}

fn local_key(parent_id: &str, name: &str) -> String {
    format!("l\n{parent_id}\n{name}")
}

impl Node {
    fn key(&self) -> String {
        match &self.kind {
            Kind::Remote(entry) => remote_key(&entry.id),
            Kind::Local { name } => local_key(&self.parent_id, name),
        }
    }
}

struct Nodes {
    by_ino: HashMap<u64, Node>,
    by_key: HashMap<String, u64>,
    next: u64,
}

impl Nodes {
    /// The number of this item, given once and kept while Linux uses it.
    fn remember(&mut self, kind: Kind, parent_id: &str, looked_up: bool) -> u64 {
        let node = Node {
            kind,
            parent_id: parent_id.to_owned(),
            lookups: 0,
        };
        let key = node.key();
        let ino = match self.by_key.get(&key) {
            Some(&ino) => ino,
            None => {
                self.next += 1;
                self.by_key.insert(key, self.next);
                self.next
            }
        };
        let kept = self.by_ino.entry(ino).or_insert_with(|| node.clone());
        kept.kind = node.kind;
        kept.parent_id = node.parent_id;
        kept.lookups += looked_up as u64;
        ino
    }

    fn known(&self, key: &str) -> Option<u64> {
        self.by_key.get(key).copied()
    }

    /// The number now stands for another item (a file aside that was sent,
    /// a file renamed over another one).
    fn rebind(&mut self, ino: u64, kind: Kind, parent_id: &str) {
        let Some(node) = self.by_ino.get_mut(&ino) else { return };
        let old = node.key();
        node.kind = kind;
        node.parent_id = parent_id.to_owned();
        let new = node.key();
        if self.by_key.get(&old) == Some(&ino) {
            self.by_key.remove(&old);
        }
        self.by_key.insert(new, ino);
    }

    fn drop_key(&mut self, key: &str) {
        if let Some(ino) = self.by_key.remove(key) {
            // Linux still holds the number until it forgets it.
            if self.by_ino.get(&ino).is_some_and(|n| n.lookups == 0) {
                self.by_ino.remove(&ino);
            }
        }
    }

    fn forget(&mut self, ino: u64, count: u64) {
        if ino == 1 {
            return;
        }
        let Some(node) = self.by_ino.get_mut(&ino) else { return };
        node.lookups = node.lookups.saturating_sub(count);
        if node.lookups == 0 {
            let key = node.key();
            self.by_ino.remove(&ino);
            if self.by_key.get(&key) == Some(&ino) {
                self.by_key.remove(&key);
            }
        }
    }
}

enum Handle {
    Remote {
        content: Arc<Mutex<Content>>,
        id: String,
        write: bool,
        how: Dirty,
    },
    Local {
        file: File,
        path: PathBuf,
        write: bool,
    },
    Dir(Vec<(u64, FileType, OsString)>),
}

enum Found {
    Remote(Entry),
    Local(std::fs::Metadata),
}

enum UploadJob {
    Modified {
        content: Arc<Mutex<Content>>,
    },
    Created {
        parent_id: String,
        name: String,
        path: PathBuf,
    },
}

struct UploadOutcome {
    sent: Sent,
    rewake: bool,
}

pub struct Shared {
    source: Arc<dyn Source>,
    cache: Cache,
    aside: PathBuf,
    nodes: Mutex<Nodes>,
    dirs: Mutex<HashMap<String, Arc<Listing>>>,
    handles: Mutex<HashMap<u64, Arc<Handle>>>,
    next_fh: AtomicU64,
    /// Files aside that are open, and how many times. Also held while one
    /// of them is being sent, so that nobody opens it meanwhile.
    local: Mutex<HashMap<PathBuf, u32>>,
    writable: Mutex<HashMap<String, (Instant, bool)>>,
    refusals: Mutex<HashMap<String, Instant>>,
    /// Files aside that the source refused, with the date they had then.
    refused_local: Mutex<HashMap<PathBuf, SystemTime>>,
    on_local_change: Option<Wakeup>,
    uploads: OnceLock<DedupPool<UploadJob>>,
    /// Completed upload counts accumulated by worker threads between calls.
    completed: Mutex<Sent>,
    uid: u32,
    gid: u32,
}

fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, Errno> {
    mutex.lock().map_err(|_| Errno::EIO)
}

fn errno(code: i32) -> Errno {
    Errno::from_i32(code)
}

fn asked_by_indexer(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/comm")).is_ok_and(|name| is_indexer(name.trim()))
}

/// Identifiers become directory names: anything unusual is written `%XX`.
fn encode(id: &str) -> String {
    let mut out = String::new();
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'!' | b'-' | b'_') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn decode(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = name.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

impl Shared {
    pub fn new(
        source: Arc<dyn Source>,
        root_id: &str,
        cache: Cache,
        aside: PathBuf,
        on_local_change: Option<Wakeup>,
    ) -> Arc<Self> {
        let root_entry = source.root_entry().unwrap_or(Entry {
            id: root_id.to_owned(),
            name: String::new(),
            is_folder: true,
            size: 0,
            modified: None,
            version: String::new(),
            shared: false,
            read_only: false,
            locked: false,
            can_add: true,
            can_edit: true,
            can_delete: false,
        });
        let root = Node {
            kind: Kind::Remote(root_entry),
            parent_id: String::new(),
            lookups: 1,
        };
        let nodes = Nodes {
            by_key: HashMap::from([(root.key(), 1)]),
            by_ino: HashMap::from([(1, root)]),
            next: 1,
        };
        let shared = Arc::new(Self {
            source,
            cache,
            aside,
            nodes: Mutex::new(nodes),
            dirs: Mutex::new(HashMap::new()),
            handles: Mutex::new(HashMap::new()),
            next_fh: AtomicU64::new(1),
            local: Mutex::new(HashMap::new()),
            writable: Mutex::new(HashMap::new()),
            refusals: Mutex::new(HashMap::new()),
            refused_local: Mutex::new(HashMap::new()),
            on_local_change,
            uploads: OnceLock::new(),
            completed: Mutex::new(Sent::default()),
            // SAFETY: these calls cannot fail and touch no memory.
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
        });
        let weak_run = Arc::downgrade(&shared);
        let weak_done = Arc::downgrade(&shared);
        let pool = DedupPool::new(
            "bd-fuse-upload",
            MAX_UPLOAD_WORKERS,
            MAX_QUEUED_UPLOADS,
            move |job| {
                let Some(shared) = weak_run.upgrade() else {
                    return UploadOutcome {
                        sent: Sent::default(),
                        rewake: false,
                    };
                };
                match job {
                    UploadJob::Modified { content } => shared.send_modified(&content),
                    UploadJob::Created { parent_id, name, path } => shared.send_created(&parent_id, &name, &path),
                }
            },
            move |outcome, dirty_again, backpressured| {
                let Some(shared) = weak_done.upgrade() else {
                    return;
                };
                if let Ok(mut completed) = shared.completed.lock() {
                    completed.merge(outcome.sent);
                }
                if outcome.rewake || dirty_again || backpressured {
                    shared.wake_local();
                }
            },
        );
        let _ = shared.uploads.set(pool);
        shared
    }

    fn uploads(&self) -> &DedupPool<UploadJob> {
        self.uploads.get().expect("upload pool initialized in Shared::new")
    }

    pub fn shutdown(&self) {
        if let Some(pool) = self.uploads.get() {
            pool.shutdown();
        }
    }

    fn wake_local(&self) {
        if let Some(wake) = &self.on_local_change {
            wake();
        }
    }

    pub fn cache(&self) -> &Cache {
        &self.cache
    }

    /// Folders are listed again from the source at their next use.
    pub fn refresh(&self) {
        if let Ok(mut dirs) = self.dirs.lock() {
            dirs.clear();
        }
        if let Ok(mut writable) = self.writable.lock() {
            writable.clear();
        }
    }

    fn invalidate(&self, folder_id: &str) {
        if let Ok(mut dirs) = self.dirs.lock() {
            dirs.remove(folder_id);
        }
        if let Ok(mut writable) = self.writable.lock() {
            writable.remove(&format!("d:{folder_id}"));
        }
    }

    fn node(&self, ino: INodeNo) -> Result<Node, Errno> {
        lock(&self.nodes)?.by_ino.get(&ino.0).cloned().ok_or(Errno::ENOENT)
    }

    /// The identifier of the folder behind this number.
    fn folder(&self, ino: INodeNo) -> Result<String, Errno> {
        match self.node(ino)?.kind {
            Kind::Remote(entry) if entry.is_folder => Ok(entry.id),
            _ => Err(Errno::ENOTDIR),
        }
    }

    fn listing(&self, folder_id: &str) -> Result<Arc<Listing>, Errno> {
        if let Some(found) = lock(&self.dirs)?.get(folder_id) {
            if found.at.elapsed() < LISTING {
                return Ok(found.clone());
            }
        }
        let entries = self.source.children(folder_id).map_err(|_| Errno::EIO)?;
        let listing = Arc::new(Listing {
            at: Instant::now(),
            by_name: entries.iter().enumerate().map(|(i, e)| (e.name.clone(), i)).collect(),
            by_id: entries.iter().enumerate().map(|(i, e)| (e.id.clone(), i)).collect(),
            entries,
        });
        lock(&self.dirs)?.insert(folder_id.to_owned(), listing.clone());
        Ok(listing)
    }

    fn aside_dir(&self, parent_id: &str) -> PathBuf {
        self.aside.join(encode(parent_id))
    }

    fn local_path(&self, parent_id: &str, name: &str) -> PathBuf {
        self.aside_dir(parent_id).join(name)
    }

    fn locals(&self, parent_id: &str) -> Vec<(OsString, std::fs::Metadata)> {
        let Ok(files) = std::fs::read_dir(self.aside_dir(parent_id)) else {
            return Vec::new();
        };
        files
            .flatten()
            .filter_map(|file| Some((file.file_name(), file.metadata().ok()?)))
            .filter(|(_, meta)| meta.is_file())
            .collect()
    }

    /// What this name is in this folder. A file aside hides an item of the
    /// source with the same name: it is about to replace it.
    fn find(&self, parent_id: &str, name: &str) -> Result<Option<Found>, Errno> {
        if let Ok(meta) = std::fs::metadata(self.local_path(parent_id, name)) {
            if meta.is_file() {
                return Ok(Some(Found::Local(meta)));
            }
        }
        let listing = self.listing(parent_id)?;
        Ok(listing.by_name.get(name).map(|&i| Found::Remote(listing.entries[i].clone())))
    }

    fn cache_writable(&self, key: String, answer: bool) {
        if let Ok(mut known) = self.writable.lock() {
            if known.len() >= 4096 {
                known.retain(|_, (at, _)| at.elapsed() < WRITABLE);
                if known.len() >= 4096 {
                    known.clear();
                }
            }
            known.insert(key, (Instant::now(), answer));
        }
    }

    /// May things be created in this folder?
    fn is_writable(&self, folder_id: &str) -> bool {
        let key = format!("d:{folder_id}");
        if let Ok(known) = self.writable.lock() {
            if let Some(&(at, answer)) = known.get(&key) {
                if at.elapsed() < WRITABLE {
                    return answer;
                }
            }
        }
        let answer = self.source.check_create(folder_id, "betterdrive-write-probe").is_ok();
        self.cache_writable(key, answer);
        answer
    }

    /// May this specific file be edited?
    fn is_file_writable(&self, file_id: &str) -> bool {
        let key = format!("f:{file_id}");
        if let Ok(known) = self.writable.lock() {
            if let Some(&(at, answer)) = known.get(&key) {
                if at.elapsed() < WRITABLE {
                    return answer;
                }
            }
        }
        let answer = self.source.check_replace(file_id).is_ok();
        self.cache_writable(key, answer);
        answer
    }

    fn attr(&self, ino: u64, kind: FileType, size: u64, modified: SystemTime, perm: u16) -> FileAttr {
        FileAttr {
            ino: INodeNo(ino),
            size,
            blocks: size.div_ceil(512),
            atime: modified,
            mtime: modified,
            ctime: modified,
            crtime: modified,
            kind,
            perm,
            nlink: if kind == FileType::Directory { 2 } else { 1 },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            flags: 0,
            blksize: 4096,
        }
    }

    fn remote_attr(&self, ino: u64, entry: &Entry, _parent_id: &str) -> FileAttr {
        let mut modified = UNIX_EPOCH + Duration::from_secs(entry.modified.unwrap_or(0).max(0) as u64);
        if entry.is_folder {
            let perm = if entry.can_add && self.is_writable(&entry.id) {
                0o755
            } else {
                0o555
            };
            return self.attr(ino, FileType::Directory, 4096, modified, perm);
        }
        let mut size = entry.size;
        if let Some((local_size, local_date)) = self.cache.modified(&entry.id) {
            size = local_size;
            modified = local_date.unwrap_or(modified);
        }
        let perm = if entry.can_edit && self.is_file_writable(&entry.id) {
            0o644
        } else {
            0o444
        };
        self.attr(ino, FileType::RegularFile, size, modified, perm)
    }

    fn local_attr(&self, ino: u64, meta: &std::fs::Metadata) -> FileAttr {
        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
        self.attr(ino, FileType::RegularFile, meta.len(), modified, 0o644)
    }

    /// Numbers the item and describes it, for an answer Linux will remember.
    fn entry_of(&self, parent_id: &str, name: &str, found: Found) -> Result<FileAttr, Errno> {
        Ok(match found {
            Found::Remote(entry) => {
                let ino = lock(&self.nodes)?.remember(Kind::Remote(entry.clone()), parent_id, true);
                self.remote_attr(ino, &entry, parent_id)
            }
            Found::Local(meta) => {
                let kind = Kind::Local { name: name.to_owned() };
                let ino = lock(&self.nodes)?.remember(kind, parent_id, true);
                self.local_attr(ino, &meta)
            }
        })
    }

    fn current_attr(&self, ino: INodeNo) -> Result<FileAttr, Errno> {
        let node = self.node(ino)?;
        match &node.kind {
            Kind::Local { name } => {
                let meta = std::fs::metadata(self.local_path(&node.parent_id, name)).map_err(Errno::from)?;
                Ok(self.local_attr(ino.0, &meta))
            }
            Kind::Remote(entry) => {
                // The source may know better than what was seen at the last look.
                let fresh = if ino.0 == 1 {
                    self.source.root_entry()
                } else {
                    self.listing(&node.parent_id)
                        .ok()
                        .and_then(|listing| listing.by_id.get(&entry.id).map(|&i| listing.entries[i].clone()))
                };
                if let Some(fresh) = &fresh {
                    if let Some(kept) = lock(&self.nodes)?.by_ino.get_mut(&ino.0) {
                        kept.kind = Kind::Remote(fresh.clone());
                    }
                }
                Ok(self.remote_attr(ino.0, fresh.as_ref().unwrap_or(entry), &node.parent_id))
            }
        }
    }

    /// Writes a refusal in the journal, once per attempt.
    fn refuse(&self, action: &str, what: &str, err: &SourceError) {
        let key = format!("{action}\n{what}");
        if let Ok(mut seen) = self.refusals.lock() {
            seen.retain(|_, at| at.elapsed() < REPEAT);
            if seen.insert(key, Instant::now()).is_some() {
                return;
            }
        }
        self.source.refused(action, what, err);
    }

    /// A refusal is "permission denied"; a passing trouble is an I/O error.
    fn failed(&self, action: &str, what: &str, err: &SourceError) -> Errno {
        if err.passing {
            return Errno::EIO;
        }
        self.refuse(action, what, err);
        Errno::EACCES
    }

    fn stays_aside(&self, name: &str) -> bool {
        is_scratch(name) || self.source.stays_local(name)
    }

    fn register(&self, handle: Handle) -> Result<FileHandle, Errno> {
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        lock(&self.handles)?.insert(fh, Arc::new(handle));
        Ok(FileHandle(fh))
    }

    fn handle(&self, fh: FileHandle) -> Result<Arc<Handle>, Errno> {
        lock(&self.handles)?.get(&fh.0).cloned().ok_or(Errno::EBADF)
    }

    fn name(name: &OsStr) -> Result<&str, Errno> {
        name.to_str().ok_or(Errno::EINVAL)
    }

    /// Creates a file aside, after asking the source whether a file of this
    /// name may exist in this folder.
    fn make_local(&self, parent: INodeNo, name: &OsStr) -> Result<(String, PathBuf, File, FileAttr), Errno> {
        let parent_id = self.folder(parent)?;
        let name = Self::name(name)?;
        if self.find(&parent_id, name)?.is_some() {
            return Err(Errno::EEXIST);
        }
        if !self.stays_aside(name) {
            if let Err(err) = self.source.check_create(&parent_id, name) {
                return Err(self.failed("create_file", name, &err));
            }
        }
        let path = self.local_path(&parent_id, name);
        std::fs::create_dir_all(self.aside_dir(&parent_id)).map_err(Errno::from)?;
        let file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(Errno::from)?;
        let meta = file.metadata().map_err(Errno::from)?;
        let attr = self.entry_of(&parent_id, name, Found::Local(meta))?;
        Ok((parent_id, path, file, attr))
    }

    fn open_node(&self, ino: INodeNo, flags: OpenFlags, pid: u32) -> Result<FileHandle, Errno> {
        let node = self.node(ino)?;
        let write = flags.acc_mode() != OpenAccMode::O_RDONLY;
        match node.kind {
            Kind::Local { name } => {
                let path = self.local_path(&node.parent_id, &name);
                let mut open = lock(&self.local)?;
                let file = File::options().read(true).write(write).open(&path).map_err(Errno::from)?;
                *open.entry(path.clone()).or_insert(0) += 1;
                drop(open);
                self.register(Handle::Local { file, path, write })
            }
            Kind::Remote(entry) if entry.is_folder => Err(Errno::EISDIR),
            Kind::Remote(entry) => {
                if write && self.source.check_replace(&entry.id).is_err() {
                    // Told to the program at once; not worth a line in the journal.
                    return Err(Errno::EACCES);
                }
                let content = self.cache.get(&entry).map_err(errno)?;
                {
                    let mut guard = match lock(&content) {
                        Ok(g) => g,
                        Err(e) => {
                            self.cache.evict_if_idle(&entry.id);
                            return Err(e);
                        }
                    };
                    if !guard.is_complete() && asked_by_indexer(pid) {
                        // It would download the whole drive, one file after the other.
                        // Release the cache entry so the FD is not leaked (opens was not incremented).
                        drop(guard);
                        self.cache.evict_if_idle(&entry.id);
                        return Err(Errno::EACCES);
                    }
                    guard.opens += 1;
                }
                let id = entry.id.clone();
                let res = self.register(Handle::Remote {
                    content,
                    how: Dirty {
                        base: entry.version,
                        parent_id: node.parent_id,
                        name: entry.name,
                    },
                    id: entry.id,
                    write,
                });
                if res.is_err() {
                    self.cache.closed(&id);
                }
                res
            }
        }
    }

    fn close(&self, fh: FileHandle) {
        let Some(handle) = self.handles.lock().ok().and_then(|mut h| h.remove(&fh.0)) else {
            return;
        };
        match &*handle {
            Handle::Remote { id, write, .. } => {
                self.cache.closed(id);
                if *write {
                    self.wake_local();
                }
            }
            Handle::Local { path, write, .. } => {
                let closed_last = if let Ok(mut open) = self.local.lock() {
                    if let Some(count) = open.get_mut(path) {
                        *count -= 1;
                        if *count == 0 {
                            open.remove(path);
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                } else {
                    false
                };
                if *write && closed_last {
                    let is_scratch_file = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| self.stays_aside(n));
                    if !is_scratch_file {
                        self.wake_local();
                    }
                }
            }
            Handle::Dir(_) => {}
        }
    }

    fn remove(&self, parent: INodeNo, name: &OsStr, folder: bool) -> Result<(), Errno> {
        let parent_id = self.folder(parent)?;
        let name = Self::name(name)?;
        let action = "delete";
        match self.find(&parent_id, name)?.ok_or(Errno::ENOENT)? {
            Found::Local(_) if folder => Err(Errno::ENOTDIR),
            Found::Local(_) => {
                let _open = lock(&self.local)?;
                std::fs::remove_file(self.local_path(&parent_id, name)).map_err(Errno::from)?;
                lock(&self.nodes)?.drop_key(&local_key(&parent_id, name));
                Ok(())
            }
            Found::Remote(entry) => {
                if entry.is_folder != folder {
                    return Err(if folder { Errno::ENOTDIR } else { Errno::EISDIR });
                }
                if folder && (!self.listing(&entry.id)?.entries.is_empty() || !self.locals(&entry.id).is_empty()) {
                    return Err(Errno::ENOTEMPTY);
                }
                if let Err(err) = self.source.check_delete(&entry.id) {
                    return Err(self.failed(action, name, &err));
                }
                if let Err(err) = self.source.delete(&entry.id) {
                    return Err(self.failed(action, name, &err));
                }
                self.cache.forget(&entry.id);
                self.invalidate(&parent_id);
                lock(&self.nodes)?.drop_key(&remote_key(&entry.id));
                Ok(())
            }
        }
    }

    fn rename(&self, parent: INodeNo, name: &OsStr, new_parent: INodeNo, new_name: &OsStr, flags: RenameFlags) -> Result<(), Errno> {
        let (from, to) = (self.folder(parent)?, self.folder(new_parent)?);
        let (name, new_name) = (Self::name(name)?, Self::name(new_name)?);
        if flags.intersects(RenameFlags::RENAME_EXCHANGE | RenameFlags::RENAME_WHITEOUT) {
            return Err(Errno::EINVAL);
        }
        let source = self.find(&from, name)?.ok_or(Errno::ENOENT)?;
        let target = self.find(&to, new_name)?;
        if target.is_some() && flags.contains(RenameFlags::RENAME_NOREPLACE) {
            return Err(Errno::EEXIST);
        }
        match source {
            Found::Local(_) => {
                let _open = lock(&self.local)?;
                let path = self.local_path(&from, name);
                let ino = lock(&self.nodes)?.known(&local_key(&from, name));
                match target {
                    // A program saved through a temporary file: the file of
                    // the source keeps its identity and gets new content.
                    Some(Found::Remote(old)) => {
                        if old.is_folder {
                            return Err(Errno::EISDIR);
                        }
                        if let Err(err) = self.source.check_replace(&old.id) {
                            return Err(self.failed("replace", new_name, &err));
                        }
                        let how = Dirty {
                            base: old.version.clone(),
                            parent_id: to.clone(),
                            name: old.name.clone(),
                        };
                        let content = self.cache.get(&old).map_err(errno)?;
                        let taken = lock(&content).and_then(|mut c| c.take(&path, &how).map_err(errno));
                        if let Err(e) = taken {
                            self.cache.evict_if_idle(&old.id);
                            return Err(e);
                        }
                        if let Some(ino) = ino {
                            lock(&self.nodes)?.rebind(ino, Kind::Remote(old), &to);
                        }
                        self.wake_local();
                    }
                    Some(Found::Local(_)) | None => {
                        if target.is_none() && !self.stays_aside(new_name) {
                            if let Err(err) = self.source.check_create(&to, new_name) {
                                return Err(self.failed("create_file", new_name, &err));
                            }
                        }
                        std::fs::create_dir_all(self.aside_dir(&to)).map_err(Errno::from)?;
                        std::fs::rename(&path, self.local_path(&to, new_name)).map_err(Errno::from)?;
                        let mut nodes = lock(&self.nodes)?;
                        nodes.drop_key(&local_key(&to, new_name));
                        if let Some(ino) = ino {
                            let kind = Kind::Local {
                                name: new_name.to_owned(),
                            };
                            nodes.rebind(ino, kind, &to);
                        }
                        drop(nodes);
                        if !self.stays_aside(new_name) {
                            self.wake_local();
                        }
                    }
                }
                Ok(())
            }
            Found::Remote(moved) => {
                if self.stays_aside(new_name) {
                    // It would leave OneDrive while staying in the folder.
                    return Err(Errno::EPERM);
                }
                let ino = lock(&self.nodes)?.known(&remote_key(&moved.id));
                match target {
                    Some(Found::Remote(old)) => {
                        if moved.is_folder || old.is_folder {
                            return Err(Errno::ENOTEMPTY);
                        }
                        if let Err(err) = self.source.check_replace(&old.id) {
                            return Err(self.failed("replace", new_name, &err));
                        }
                        if let Err(err) = self.source.check_delete(&moved.id) {
                            return Err(self.failed("delete", name, &err));
                        }
                        // The content of the moved file becomes a modification of the other one.
                        let copy = self.local_path(&to, &format!(".{new_name}.betterdrive-move"));
                        std::fs::create_dir_all(self.aside_dir(&to)).map_err(Errno::from)?;
                        let copied = (|| -> Result<(), Errno> {
                            let content = self.cache.get(&moved).map_err(errno)?;
                            let mut content = lock(&content)?;
                            if content.opens > 0 {
                                return Err(Errno::EBUSY);
                            }
                            content.hydrate(&*self.source).map_err(errno)?;
                            std::fs::copy(content.path(), &copy).map_err(Errno::from)?;
                            Ok(())
                        })();
                        if let Err(e) = copied {
                            let _ = std::fs::remove_file(&copy);
                            self.cache.evict_if_idle(&moved.id);
                            return Err(e);
                        }
                        let how = Dirty {
                            base: old.version.clone(),
                            parent_id: to.clone(),
                            name: old.name.clone(),
                        };
                        let content = self.cache.get(&old).map_err(errno)?;
                        let taken = lock(&content).and_then(|mut c| c.take(&copy, &how).map_err(errno));
                        if let Err(e) = taken {
                            let _ = std::fs::remove_file(&copy);
                            self.cache.evict_if_idle(&old.id);
                            self.cache.evict_if_idle(&moved.id);
                            return Err(e);
                        }
                        if let Err(err) = self.source.delete(&moved.id) {
                            self.refuse("delete", name, &err);
                        }
                        self.cache.forget(&moved.id);
                        let mut nodes = lock(&self.nodes)?;
                        match ino {
                            Some(ino) => nodes.rebind(ino, Kind::Remote(old), &to),
                            None => nodes.drop_key(&remote_key(&moved.id)),
                        }
                        drop(nodes);
                        self.wake_local();
                    }
                    other => {
                        if let Err(err) = self.source.check_move(&moved.id, &to, new_name) {
                            return Err(self.failed("move", name, &err));
                        }
                        if matches!(other, Some(Found::Local(_))) {
                            let _open = lock(&self.local)?;
                            let _ = std::fs::remove_file(self.local_path(&to, new_name));
                            lock(&self.nodes)?.drop_key(&local_key(&to, new_name));
                        }
                        if let Err(err) = self.source.move_item(&moved.id, &to, new_name) {
                            return Err(self.failed("move", name, &err));
                        }
                        if let Some(ino) = ino {
                            let entry = Entry {
                                name: new_name.to_owned(),
                                ..moved
                            };
                            lock(&self.nodes)?.rebind(ino, Kind::Remote(entry), &to);
                        }
                    }
                }
                self.invalidate(&from);
                self.invalidate(&to);
                Ok(())
            }
        }
    }

    fn resize(&self, ino: INodeNo, size: u64) -> Result<(), Errno> {
        let node = self.node(ino)?;
        match node.kind {
            Kind::Local { name } => {
                let _open = lock(&self.local)?;
                let file = File::options()
                    .write(true)
                    .open(self.local_path(&node.parent_id, &name))
                    .map_err(Errno::from)?;
                file.set_len(size).map_err(Errno::from)
            }
            Kind::Remote(entry) if entry.is_folder => Err(Errno::EISDIR),
            Kind::Remote(entry) => {
                if let Err(err) = self.source.check_replace(&entry.id) {
                    return Err(self.failed("replace", &entry.name, &err));
                }
                let how = Dirty {
                    base: entry.version.clone(),
                    parent_id: node.parent_id,
                    name: entry.name.clone(),
                };
                let content = self.cache.get(&entry).map_err(errno)?;
                let res = lock(&content).and_then(|mut c| c.truncate(&*self.source, size, &how).map_err(errno));
                if res.is_err() {
                    self.cache.evict_if_idle(&entry.id);
                }
                res
            }
        }
    }

    fn take_completed(&self) -> Sent {
        self.completed
            .lock()
            .map(|mut c| std::mem::take(&mut *c))
            .unwrap_or_default()
    }

    /// Dispatches settled local creations and modifications into the bounded
    /// upload worker pool without blocking on active transfers.
    pub fn dispatch_local_changes(&self) -> Sent {
        let mut sent = self.take_completed();
        let pool = self.uploads();

        for content in self.cache.dirty() {
            let key = {
                let Ok(guard) = content.lock() else { continue };
                if guard.dirty.is_none() {
                    continue;
                }
                if guard.opens > 0 {
                    sent.waiting += 1;
                    continue;
                }
                if let Some(remaining) = SETTLE.checked_sub(guard.wrote.elapsed()) {
                    sent.wait_until(remaining);
                    continue;
                }
                format!("id:{}", guard.id)
            };
            match pool.enqueue(key, UploadJob::Modified { content }) {
                EnqueueResult::Queued => {}
                EnqueueResult::Deduplicated => {
                    sent.waiting += 1;
                }
                EnqueueResult::Full => {
                    sent.wait_until(Duration::from_millis(50));
                }
                EnqueueResult::Closed => return sent,
            }
        }

        let Ok(folders) = std::fs::read_dir(&self.aside) else {
            return sent;
        };
        for folder in folders.flatten() {
            if !folder.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Some(parent_id) = folder.file_name().to_str().and_then(decode) else {
                continue;
            };
            let Ok(files) = std::fs::read_dir(folder.path()) else { continue };
            for file in files.flatten() {
                let Ok(name) = file.file_name().into_string() else { continue };
                if self.stays_aside(&name) {
                    continue;
                }
                let path = file.path();
                let modified = {
                    let Ok(open) = self.local.lock() else { continue };
                    let Ok(meta) = std::fs::metadata(&path) else { continue };
                    if !meta.is_file() {
                        continue;
                    }
                    let modified = meta.modified().unwrap_or(UNIX_EPOCH);
                    if open.contains_key(&path) {
                        sent.waiting += 1;
                        continue;
                    }
                    if let Ok(age) = modified.elapsed() {
                        if let Some(remaining) = SETTLE.checked_sub(age) {
                            sent.wait_until(remaining);
                            continue;
                        }
                    }
                    modified
                };
                if self
                    .refused_local
                    .lock()
                    .is_ok_and(|r| r.get(&path) == Some(&modified))
                {
                    continue;
                }
                let key = format!("path:{}", path.to_string_lossy());
                match pool.enqueue(
                    key,
                    UploadJob::Created {
                        parent_id: parent_id.clone(),
                        name,
                        path,
                    },
                ) {
                    EnqueueResult::Queued => {}
                    EnqueueResult::Deduplicated => {
                        sent.waiting += 1;
                    }
                    EnqueueResult::Full => {
                        sent.wait_until(Duration::from_millis(50));
                    }
                    EnqueueResult::Closed => return sent,
                }
            }
            // Nothing left to send for this folder (succeeds only when empty).
            let _ = std::fs::remove_dir(folder.path());
        }
        sent
    }

    /// Sends what was created or modified in the folder and has settled,
    /// dispatching into the bounded upload worker pool and waiting for the
    /// active batch to finish.
    pub fn send_local_changes(&self) -> Sent {
        let mut total = self.dispatch_local_changes();
        self.uploads().wait_idle();
        total.merge(self.take_completed());
        // If a conflict set a file aside in `aside/`, dispatch and flush it in the same pass.
        if total.refused > 0 {
            let followup = self.dispatch_local_changes();
            self.uploads().wait_idle();
            total.merge(followup);
            total.merge(self.take_completed());
        }
        total
    }

    fn send_modified(&self, content: &Arc<Mutex<Content>>) -> UploadOutcome {
        let mut sent = Sent::default();
        // Snapshot metadata and stage an immutable copy under the per-file lock,
        // then drop the lock BEFORE any network upload so FUSE worker threads
        // never block on slow uploads.
        let (id, how, snap_wrote, snap_size, stage) = {
            let Ok(guard) = content.lock() else {
                return UploadOutcome { sent, rewake: false };
            };
            let Some(how) = guard.dirty.clone() else {
                return UploadOutcome { sent, rewake: false };
            };
            if guard.opens > 0 {
                sent.waiting += 1;
                return UploadOutcome { sent, rewake: false };
            }
            if let Some(remaining) = SETTLE.checked_sub(guard.wrote.elapsed()) {
                sent.wait_until(remaining);
                return UploadOutcome { sent, rewake: true };
            }
            guard.sync_data();
            let seq = self.next_fh.fetch_add(1, Ordering::Relaxed);
            let stage = guard
                .path()
                .with_extension(format!("upload-{}-{seq}", std::process::id()));
            if std::fs::copy(guard.path(), &stage).is_err() {
                let _ = std::fs::remove_file(&stage);
                sent.waiting += 1;
                return UploadOutcome { sent, rewake: true };
            }
            (guard.id.clone(), how, guard.wrote, guard.size, stage)
        };

        self.invalidate(&how.parent_id);
        // Never over a version this computer has not seen.
        let theirs = self
            .listing(&how.parent_id)
            .ok()
            .and_then(|listing| listing.by_id.get(&id).map(|&i| listing.entries[i].version.clone()));
        let result = match theirs {
            Some(version) if version != how.base => {
                Err(SourceError::new("changed", "the file changed on OneDrive meanwhile", false))
            }
            _ => self.source.replace(&id, &how.base, &stage),
        };
        let _ = std::fs::remove_file(&stage);

        let mut rewake = false;
        match result {
            Ok(entry) => {
                let evict = {
                    let Ok(mut guard) = content.lock() else {
                        return UploadOutcome { sent, rewake: false };
                    };
                    if guard.dirty.as_ref() != Some(&how) {
                        false
                    } else if guard.wrote == snap_wrote && guard.size == snap_size && guard.opens == 0 {
                        guard.sent(&entry);
                        true
                    } else {
                        // Edited or opened while the upload was in flight: keep dirty on top
                        // of the newly uploaded version so the newer edits are never lost.
                        guard.rebased(&entry);
                        sent.waiting += 1;
                        rewake = true;
                        false
                    }
                };
                if evict {
                    self.cache.evict_if_idle(&id);
                }
                if let Ok(mut nodes) = self.nodes.lock() {
                    if let Some(ino) = nodes.known(&remote_key(&entry.id)) {
                        nodes.rebind(ino, Kind::Remote(entry), &how.parent_id);
                    }
                }
                sent.replaced += 1;
            }
            Err(err) if err.passing => {
                sent.waiting += 1;
                rewake = true;
            }
            Err(err) => {
                // Choose a free conflict name without holding the per-file mutex.
                let mut name = conflict_name(&how.name, 1);
                let mut n = 1u32;
                let mut free = false;
                while n <= 1000 {
                    match self.find(&how.parent_id, &name) {
                        Ok(None) => {
                            free = true;
                            break;
                        }
                        Ok(Some(_)) => {
                            n += 1;
                            name = conflict_name(&how.name, n);
                        }
                        Err(_) => {
                            // Cannot verify conflict name availability right now: retry later.
                            sent.waiting += 1;
                            return UploadOutcome { sent, rewake: true };
                        }
                    }
                }
                if !free {
                    sent.waiting += 1;
                    return UploadOutcome { sent, rewake: true };
                }
                let aside_ok = {
                    let Ok(mut guard) = content.lock() else {
                        return UploadOutcome { sent, rewake: false };
                    };
                    if guard.dirty.as_ref() != Some(&how) {
                        return UploadOutcome { sent, rewake: false };
                    }
                    if guard.opens > 0 {
                        sent.waiting += 1;
                        return UploadOutcome { sent, rewake: false };
                    }
                    guard.set_aside(&self.local_path(&how.parent_id, &name)).is_ok()
                };
                if aside_ok {
                    self.cache.forget(&id);
                    self.source.refused("replace", &how.name, &err);
                    sent.refused += 1;
                    rewake = true;
                }
            }
        }
        self.invalidate(&how.parent_id);
        UploadOutcome { sent, rewake }
    }

    fn send_created(&self, parent_id: &str, name: &str, path: &Path) -> UploadOutcome {
        let mut sent = Sent::default();
        let (len, modified) = {
            let Ok(open) = self.local.lock() else {
                return UploadOutcome { sent, rewake: false };
            };
            let Ok(meta) = std::fs::metadata(path) else {
                return UploadOutcome { sent, rewake: false };
            };
            if !meta.is_file() {
                return UploadOutcome { sent, rewake: false };
            }
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            if open.contains_key(path) {
                sent.waiting += 1;
                return UploadOutcome { sent, rewake: false };
            }
            if let Ok(age) = modified.elapsed() {
                if let Some(remaining) = SETTLE.checked_sub(age) {
                    sent.wait_until(remaining);
                    return UploadOutcome { sent, rewake: true };
                }
            }
            (meta.len(), modified)
        };
        if self.refused_local.lock().is_ok_and(|r| r.get(path) == Some(&modified)) {
            return UploadOutcome { sent, rewake: false };
        }
        // Release `self.local` before network upload so other local files stay responsive.
        let mut rewake = false;
        match self.source.create_file(parent_id, name, path) {
            Ok(entry) => {
                let Ok(open) = self.local.lock() else {
                    return UploadOutcome { sent, rewake: false };
                };
                if open.contains_key(path) {
                    // Re-opened while uploading: keep local file intact so open writes are not lost.
                    drop(open);
                    self.invalidate(parent_id);
                    sent.created += 1;
                    sent.waiting += 1;
                    return UploadOutcome { sent, rewake: true };
                }
                let unchanged = std::fs::metadata(path)
                    .is_ok_and(|m| m.len() == len && m.modified().unwrap_or(UNIX_EPOCH) == modified);
                // The file sent is the content of the new item: keep it.
                let kept = self.cache.get(&entry).and_then(|content| {
                    let mut content = content.lock().map_err(|_| libc::EIO)?;
                    let how = Dirty {
                        base: entry.version.clone(),
                        parent_id: parent_id.to_owned(),
                        name: name.to_owned(),
                    };
                    content.take(path, &how)?;
                    if unchanged {
                        content.sent(&entry);
                    }
                    Ok(())
                });
                drop(open);
                if kept.is_err() && unchanged {
                    let _ = std::fs::remove_file(path);
                }
                if let Some(dir) = path.parent() {
                    let _ = std::fs::remove_dir(dir);
                }
                if unchanged {
                    self.cache.evict_if_idle(&entry.id);
                } else {
                    sent.waiting += 1;
                    rewake = true;
                }
                if let Ok(mut nodes) = self.nodes.lock() {
                    if let Some(ino) = nodes.known(&local_key(parent_id, name)) {
                        nodes.rebind(ino, Kind::Remote(entry), parent_id);
                    }
                }
                self.invalidate(parent_id);
                sent.created += 1;
            }
            Err(err) if err.passing => {
                sent.waiting += 1;
                rewake = true;
            }
            Err(err) => {
                if let Ok(mut refused) = self.refused_local.lock() {
                    refused.insert(path.to_owned(), modified);
                }
                self.source.refused("create_file", name, &err);
                sent.refused += 1;
            }
        }
        UploadOutcome { sent, rewake }
    }
}

pub struct Fs(pub Arc<Shared>);

impl Filesystem for Fs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let s = &self.0;
        let found = s.folder(parent).and_then(|parent_id| {
            let name = name.to_str().ok_or(Errno::ENOENT)?;
            let found = s.find(&parent_id, name)?.ok_or(Errno::ENOENT)?;
            s.entry_of(&parent_id, name, found)
        });
        match found {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn forget(&self, _req: &Request, ino: INodeNo, nlookup: u64) {
        if let Ok(mut nodes) = self.0.nodes.lock() {
            nodes.forget(ino.0, nlookup);
        }
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        match self.0.current_attr(ino) {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        _mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let s = &self.0;
        let done = size.map_or(Ok(()), |size| s.resize(ino, size)).and_then(|()| {
            // Dates are kept for files that stay here; OneDrive sets its own.
            if let (Some(mtime), Ok(Node { kind: Kind::Local { name }, parent_id, .. })) = (mtime, s.node(ino)) {
                let when = match mtime {
                    TimeOrNow::SpecificTime(when) => when,
                    TimeOrNow::Now => SystemTime::now(),
                };
                if let Ok(file) = File::options().write(true).open(s.local_path(&parent_id, &name)) {
                    let _ = file.set_modified(when);
                }
            }
            s.current_attr(ino)
        });
        match done {
            Ok(attr) => reply.attr(&TTL, &attr),
            Err(e) => reply.error(e),
        }
    }

    fn mknod(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _rdev: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        if mode & libc::S_IFMT != libc::S_IFREG {
            return reply.error(Errno::EPERM);
        }
        match self.0.make_local(parent, name) {
            Ok((_, _, _, attr)) => {
                if name.to_str().is_some_and(|n| !self.0.stays_aside(n)) {
                    self.0.wake_local();
                }
                reply.entry(&TTL, &attr, Generation(0));
            }
            Err(e) => reply.error(e),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let s = &self.0;
        let made = s.folder(parent).and_then(|parent_id| {
            let name = Shared::name(name)?;
            if s.find(&parent_id, name)?.is_some() {
                return Err(Errno::EEXIST);
            }
            if s.stays_aside(name) {
                s.refuse(
                    "create_folder",
                    name,
                    &SourceError::new("ignored", "folders that are not synced cannot be created in this folder", false),
                );
                return Err(Errno::EPERM);
            }
            let entry = s
                .source
                .create_folder(&parent_id, name)
                .map_err(|err| s.failed("create_folder", name, &err))?;
            s.invalidate(&parent_id);
            s.entry_of(&parent_id, name, Found::Remote(entry))
        });
        match made {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.0.remove(parent, name, false) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        match self.0.remove(parent, name, true) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        match self.0.rename(parent, name, newparent, newname, flags) {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, _kill_suid_gid: bool, reply: ReplyOpen) {
        match self.0.open_node(ino, flags, req.pid()) {
            Ok(fh) => reply.opened(fh, FopenFlags::empty()),
            Err(e) => reply.error(e),
        }
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let s = &self.0;
        let data = s.handle(fh).and_then(|handle| match &*handle {
            Handle::Remote { content, .. } => lock(content)?.read(&*s.source, offset, size as u64).map_err(errno),
            Handle::Local { file, .. } => {
                let mut data = vec![0; size as usize];
                let mut filled = 0;
                while filled < data.len() {
                    match file.read_at(&mut data[filled..], offset + filled as u64) {
                        Ok(0) => break,
                        Ok(n) => filled += n,
                        Err(e) => return Err(Errno::from(e)),
                    }
                }
                data.truncate(filled);
                Ok(data)
            }
            Handle::Dir(_) => Err(Errno::EISDIR),
        });
        match data {
            Ok(data) => reply.data(&data),
            Err(e) => reply.error(e),
        }
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let s = &self.0;
        let done = s.handle(fh).and_then(|handle| match &*handle {
            Handle::Remote { write: false, .. } => Err(Errno::EBADF),
            Handle::Remote { content, how, .. } => {
                lock(content)?.write(&*s.source, offset, data, how).map_err(errno)
            }
            Handle::Local { file, .. } => file.write_all_at(data, offset).map_err(Errno::from),
            Handle::Dir(_) => Err(Errno::EISDIR),
        });
        match done {
            Ok(()) => reply.written(data.len() as u32),
            Err(e) => reply.error(e),
        }
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lock_owner: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.0.close(fh);
        reply.ok();
    }

    fn fsync(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, datasync: bool, reply: ReplyEmpty) {
        let done = self.0.handle(fh).and_then(|handle| match &*handle {
            Handle::Remote { content, .. } => {
                lock(content)?.sync_data();
                Ok(())
            }
            Handle::Local { file, .. } => {
                let res = if datasync { file.sync_data() } else { file.sync_all() };
                res.map_err(Errno::from)
            }
            Handle::Dir(_) => Ok(()),
        });
        match done {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let s = &self.0;
        let opened = s.folder(ino).and_then(|folder_id| {
            let listing = s.listing(&folder_id)?;
            let locals = s.locals(&folder_id);
            let nodes = lock(&s.nodes)?;
            let up = nodes.by_ino.get(&ino.0).map_or(1, |node| {
                nodes.known(&remote_key(&node.parent_id)).unwrap_or(1)
            });
            let mut rows = vec![
                (ino.0, FileType::Directory, OsString::from(".")),
                (up, FileType::Directory, OsString::from("..")),
            ];
            for (name, _) in &locals {
                let key = local_key(&folder_id, &name.to_string_lossy());
                rows.push((nodes.known(&key).unwrap_or(UNKNOWN_INO), FileType::RegularFile, name.clone()));
            }
            for entry in &listing.entries {
                if locals.iter().any(|(name, _)| name.to_str() == Some(entry.name.as_str())) {
                    continue;
                }
                let kind = if entry.is_folder {
                    FileType::Directory
                } else {
                    FileType::RegularFile
                };
                let ino = nodes.known(&remote_key(&entry.id)).unwrap_or(UNKNOWN_INO);
                rows.push((ino, kind, OsString::from(&entry.name)));
            }
            drop(nodes);
            s.register(Handle::Dir(rows))
        });
        match opened {
            Ok(fh) => reply.opened(fh, FopenFlags::empty()),
            Err(e) => reply.error(e),
        }
    }

    fn readdir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let handle = match self.0.handle(fh) {
            Ok(handle) => handle,
            Err(e) => return reply.error(e),
        };
        let Handle::Dir(rows) = &*handle else {
            return reply.error(Errno::ENOTDIR);
        };
        for (i, (ino, kind, name)) in rows.iter().enumerate().skip(offset as usize) {
            if reply.add(INodeNo(*ino), i as u64 + 1, *kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        self.0.close(fh);
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        // The space is OneDrive's; the app shows the real quota.
        let blocks = 1 << 28;
        reply.statfs(blocks, blocks, blocks, 1 << 24, 1 << 24, 4096, 255, 4096);
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        _mode: u32,
        _umask: u32,
        _flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let s = &self.0;
        let made = s.make_local(parent, name).and_then(|(_, path, file, attr)| {
            *lock(&s.local)?.entry(path.clone()).or_insert(0) += 1;
            Ok((attr, s.register(Handle::Local { file, path, write: true })?))
        });
        match made {
            Ok((attr, fh)) => reply.created(&TTL, &attr, Generation(0), fh, FopenFlags::empty()),
            Err(e) => reply.error(e),
        }
    }
}
