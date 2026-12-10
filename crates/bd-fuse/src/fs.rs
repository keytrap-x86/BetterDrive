//! The folder as Linux sees it.
//!
//! Folders are listed from the source each time (with a one-second memory),
//! so the folder is always what OneDrive holds. A file's content comes from
//! the cache, which downloads what is read. What is created here waits in
//! the "aside" folder, one directory per OneDrive folder, until it is sent;
//! files that are never sent (temporary files, exclusions) stay there.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bd_adapter_core::pool::{DedupPool, EnqueueResult};
use bd_adapter_core::{Entry, ReplaceOutcome, Sent, Source, SourceError, Wakeup};
use fuser::{
    Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner, OpenAccMode,
    OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};

use crate::cache::{Cache, Content, Dirty};
use crate::{is_indexer, is_scratch};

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
/// Prefix for optimistic temporary folder IDs before Graph assigns a canonical ID.
const PENDING_DIR_PREFIX: &str = "__bd_pending_dir_";

enum Mutation {
    Mkdir {
        temp_id: String,
        parent_id: String,
        name: String,
    },
    Delete {
        id: String,
        parent_id: String,
        name: String,
    },
    Move {
        id: String,
        from_parent: String,
        to_parent: String,
        old_name: String,
        new_name: String,
    },
    ReplaceOver {
        src: Box<Entry>,
        dst: Box<Entry>,
        from_parent: String,
        to_parent: String,
        src_name: String,
        dst_name: String,
    },
}

struct QueuedMutation {
    op: Mutation,
    touched_dirs: Vec<String>,
}

#[derive(Default)]
struct MutationState {
    queue: VecDeque<QueuedMutation>,
    in_flight: bool,
    closed: bool,
    /// Optimistic temporary folder ID -> canonical server ID once `create_folder` succeeds.
    aliases: HashMap<String, String>,
    /// Optimistic temporary folder ID -> nearest real ancestor ID for local policy checks.
    ancestors: HashMap<String, String>,
    /// Temporary folder IDs whose creation failed on the server.
    failed: HashSet<String>,
    /// Number of queued/in-flight mutations touching each folder ID.
    pending_dirs: HashMap<String, usize>,
    /// Folders whose optimistic state diverged after a background error and need refresh.
    stale_dirs: HashSet<String>,
}

struct MutationQueue {
    state: Mutex<MutationState>,
    wake: Condvar,
    drained: Condvar,
}

impl MutationQueue {
    fn new() -> Self {
        Self {
            state: Mutex::new(MutationState::default()),
            wake: Condvar::new(),
            drained: Condvar::new(),
        }
    }

    fn is_pending_id(id: &str) -> bool {
        id.starts_with(PENDING_DIR_PREFIX)
    }

    fn resolve_id(&self, id: &str) -> String {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut cur = id;
        let mut hops = 0;
        while let Some(next) = st.aliases.get(cur) {
            cur = next;
            hops += 1;
            if hops > 64 {
                break;
            }
        }
        cur.to_owned()
    }

    fn policy_parent(&self, id: &str) -> String {
        let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut cur = id;
        let mut hops = 0;
        while let Some(next) = st.aliases.get(cur) {
            cur = next;
            hops += 1;
            if hops > 64 {
                break;
            }
        }
        if Self::is_pending_id(cur) {
            if let Some(anc) = st.ancestors.get(cur) {
                return anc.clone();
            }
        }
        cur.to_owned()
    }

    fn register_pending_dir(&self, temp_id: &str, real_ancestor: String) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.ancestors.insert(temp_id.to_owned(), real_ancestor);
    }

    fn record_alias(&self, temp_id: &str, real_id: String) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.aliases.insert(temp_id.to_owned(), real_id.clone());
        if let Some(count) = st.pending_dirs.remove(temp_id) {
            *st.pending_dirs.entry(real_id).or_insert(0) += count;
        }
    }

    fn record_failed(&self, temp_id: &str) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.failed.insert(temp_id.to_owned());
    }

    fn is_failed(&self, id: &str) -> bool {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).failed.contains(id)
    }

    fn has_pending_dir(&self, folder_id: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending_dirs
            .get(folder_id)
            .copied()
            .unwrap_or(0)
            > 0
    }

    fn mark_stale(&self, folder_id: &str) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stale_dirs
            .insert(folder_id.to_owned());
    }

    fn clear_stale(&self) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).stale_dirs.clear();
    }

    #[cfg(test)]
    fn is_stale(&self, folder_id: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .stale_dirs
            .contains(folder_id)
    }

    fn enqueue(&self, op: Mutation, dirs: &[&str]) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if st.closed {
            return;
        }
        let mut touched_dirs = Vec::new();
        for &d in dirs {
            if !touched_dirs.iter().any(|existing: &String| existing == d) {
                touched_dirs.push(d.to_owned());
                *st.pending_dirs.entry(d.to_owned()).or_insert(0) += 1;
            }
        }
        st.queue.push_back(QueuedMutation { op, touched_dirs });
        self.wake.notify_one();
    }

    fn complete_dirs(&self, dirs: &[String]) -> Vec<String> {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut now_idle = Vec::new();
        for dir in dirs {
            let mut key = dir.as_str();
            let mut hops = 0;
            while let Some(next) = st.aliases.get(key) {
                key = next;
                hops += 1;
                if hops > 64 {
                    break;
                }
            }
            let resolved = key.to_owned();
            if let Some(count) = st.pending_dirs.get_mut(&resolved) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    st.pending_dirs.remove(&resolved);
                    now_idle.push(resolved);
                }
            }
        }
        now_idle
    }

    fn flush(&self) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        while !st.closed && (!st.queue.is_empty() || st.in_flight) {
            st = self.drained.wait(st).unwrap_or_else(|p| p.into_inner());
        }
    }

    fn close(&self) {
        let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
        st.closed = true;
        self.wake.notify_all();
        self.drained.notify_all();
    }
}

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

struct CreatedLocal {
    entry: Entry,
    len: u64,
    modified: SystemTime,
}

#[derive(Default)]
struct LocalState {
    opens: u32,
    writes: u32,
    created: Option<CreatedLocal>,
}

impl LocalState {
    fn is_empty(&self) -> bool {
        self.opens == 0 && self.created.is_none()
    }
}

fn clear_created(open: &mut HashMap<PathBuf, LocalState>, path: &Path) {
    if let Some(state) = open.get_mut(path) {
        state.created = None;
        if state.is_empty() {
            open.remove(path);
        }
    }
}

fn release_local(open: &mut HashMap<PathBuf, LocalState>, path: &Path, write: bool) {
    if let Some(state) = open.get_mut(path) {
        state.opens = state.opens.saturating_sub(1);
        if write {
            state.writes = state.writes.saturating_sub(1);
        }
        if state.is_empty() {
            open.remove(path);
        }
    }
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
    root_id: String,
    cache: Cache,
    aside: PathBuf,
    nodes: Mutex<Nodes>,
    dirs: Mutex<HashMap<String, Arc<Listing>>>,
    handles: Mutex<HashMap<u64, Arc<Handle>>>,
    next_fh: AtomicU64,
    /// Files aside that are open (total and write counts) or have a deferred
    /// remote entry waiting for writers to close before promotion.
    local: Mutex<HashMap<PathBuf, LocalState>>,
    writable: Mutex<HashMap<String, (Instant, bool)>>,
    refusals: Mutex<HashMap<String, Instant>>,
    /// Files aside that the source refused, with the date they had then.
    refused_local: Mutex<HashMap<PathBuf, SystemTime>>,
    settle: Duration,
    on_local_change: Option<Wakeup>,
    uploads: OnceLock<DedupPool<UploadJob>>,
    /// Completed upload counts accumulated by worker threads between calls.
    completed: Mutex<Sent>,
    /// Ordered background queue for `mkdir`, `remove`, and `rename` Graph calls.
    mutations: MutationQueue,
    next_pending_dir: AtomicU64,
    mutation_worker: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Modified remote files whose upload was permanently refused, keyed by item id
    /// with `(wrote, size)` so we don't retry or spam refusals until edited again.
    refused_modified: Mutex<HashMap<String, (Instant, u64)>>,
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
    #[cfg(test)]
    pub fn new(
        source: Arc<dyn Source>,
        root_id: &str,
        cache: Cache,
        aside: PathBuf,
        on_local_change: Option<Wakeup>,
    ) -> Arc<Self> {
        Self::new_with_settle(source, root_id, cache, aside, on_local_change, bd_adapter_core::SETTLE)
    }

    pub fn new_with_settle(
        source: Arc<dyn Source>,
        root_id: &str,
        cache: Cache,
        aside: PathBuf,
        on_local_change: Option<Wakeup>,
        settle: Duration,
    ) -> Arc<Self> {
        let root_entry = source.root_entry().unwrap_or(Entry {
            id: root_id.to_owned(),
            name: String::new(),
            is_folder: true,
            size: 0,
            modified: None,
            version: String::new(),
            hash: None,
            shared: false,
            read_only: false,
            locked: false,
            can_add: true,
            can_edit: true,
            can_delete: false,
            writable: None,
        });
        let root_id = root_entry.id.clone();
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
            root_id,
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
            settle,
            on_local_change,
            uploads: OnceLock::new(),
            completed: Mutex::new(Sent::default()),
            mutations: MutationQueue::new(),
            next_pending_dir: AtomicU64::new(1),
            mutation_worker: Mutex::new(None),
            refused_modified: Mutex::new(HashMap::new()),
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
        Self::start_mutation_worker(&shared);
        shared
    }

    fn uploads(&self) -> &DedupPool<UploadJob> {
        self.uploads.get().expect("upload pool initialized in Shared::new")
    }

    fn wake_local(&self) {
        if let Some(wake) = &self.on_local_change {
            wake();
        }
    }

    fn start_mutation_worker(shared: &Arc<Self>) {
        let weak: Weak<Self> = Arc::downgrade(shared);
        let handle = std::thread::Builder::new()
            .name("betterdrive-fuse-mutations".into())
            .spawn(move || loop {
                let Some(this) = weak.upgrade() else {
                    return;
                };
                let item = {
                    let mut st = this.mutations.state.lock().unwrap_or_else(|p| p.into_inner());
                    loop {
                        if let Some(next) = st.queue.pop_front() {
                            st.in_flight = true;
                            break Some(next);
                        }
                        if st.closed {
                            break None;
                        }
                        st = this.mutations.wake.wait(st).unwrap_or_else(|p| p.into_inner());
                    }
                };
                let Some(item) = item else {
                    return;
                };
                this.run_mutation(item.op);
                let now_idle = this.mutations.complete_dirs(&item.touched_dirs);
                for dir in now_idle {
                    this.invalidate(&dir);
                }
                {
                    let mut st = this.mutations.state.lock().unwrap_or_else(|p| p.into_inner());
                    st.in_flight = false;
                    if st.queue.is_empty() {
                        this.mutations.drained.notify_all();
                    }
                }
            })
            .ok();
        if let Ok(mut slot) = shared.mutation_worker.lock() {
            *slot = handle;
        }
    }

    /// Waits for all queued background mutations to finish executing.
    pub fn flush_mutations(&self) {
        self.mutations.flush();
    }

    /// Drains pending mutations and stops the background worker thread and upload pool cleanly.
    pub fn shutdown(&self) {
        self.mutations.flush();
        self.mutations.close();
        if let Some(worker) = self.mutation_worker.lock().ok().and_then(|mut w| w.take()) {
            let _ = worker.join();
        }
        if let Some(pool) = self.uploads.get() {
            pool.shutdown();
        }
    }

    fn next_pending_dir_id(&self) -> String {
        let n = self.next_pending_dir.fetch_add(1, Ordering::Relaxed);
        format!("{PENDING_DIR_PREFIX}{n}")
    }

    fn run_mutation(&self, op: Mutation) {
        match op {
            Mutation::Mkdir {
                temp_id,
                parent_id,
                name,
            } => {
                let real_parent = self.mutations.resolve_id(&parent_id);
                if self.mutations.is_failed(&parent_id) || MutationQueue::is_pending_id(&real_parent) {
                    self.mutations.record_failed(&temp_id);
                    self.mutations.mark_stale(&real_parent);
                    self.invalidate(&real_parent);
                    return;
                }
                match self.source.create_folder(&real_parent, &name) {
                    Ok(real_entry) => {
                        self.mutations.record_alias(&temp_id, real_entry.id.clone());
                        self.rekey_optimistic_folder(&temp_id, &real_entry, &real_parent);
                    }
                    Err(reason) => {
                        self.mutations.record_failed(&temp_id);
                        self.refuse("create_folder", &name, &reason);
                        if let Ok(mut nodes) = self.nodes.lock() {
                            nodes.drop_key(&remote_key(&temp_id));
                        }
                        self.invalidate(&temp_id);
                        self.invalidate(&real_parent);
                        self.mutations.mark_stale(&real_parent);
                    }
                }
            }
            Mutation::Delete { id, parent_id, name } => {
                let real_id = self.mutations.resolve_id(&id);
                let real_parent = self.mutations.resolve_id(&parent_id);
                if self.mutations.is_failed(&id) || MutationQueue::is_pending_id(&real_id) {
                    return;
                }
                if let Err(reason) = self.source.delete(&real_id) {
                    self.refuse("delete", &name, &reason);
                    self.invalidate(&real_parent);
                    self.mutations.mark_stale(&real_parent);
                }
            }
            Mutation::Move {
                id,
                from_parent,
                to_parent,
                old_name,
                new_name,
            } => {
                let real_id = self.mutations.resolve_id(&id);
                let real_from = self.mutations.resolve_id(&from_parent);
                let real_to = self.mutations.resolve_id(&to_parent);
                if self.mutations.is_failed(&id)
                    || self.mutations.is_failed(&to_parent)
                    || MutationQueue::is_pending_id(&real_id)
                    || MutationQueue::is_pending_id(&real_to)
                {
                    self.invalidate(&real_from);
                    self.invalidate(&real_to);
                    self.mutations.mark_stale(&real_from);
                    self.mutations.mark_stale(&real_to);
                    return;
                }
                if let Err(reason) = self.source.move_item(&real_id, &real_to, &new_name) {
                    self.refuse("move", &old_name, &reason);
                    self.invalidate(&real_from);
                    self.invalidate(&real_to);
                    self.mutations.mark_stale(&real_from);
                    self.mutations.mark_stale(&real_to);
                }
            }
            Mutation::ReplaceOver {
                src,
                dst,
                from_parent,
                to_parent,
                src_name,
                dst_name,
            } => {
                let real_from = self.mutations.resolve_id(&from_parent);
                let real_to = self.mutations.resolve_id(&to_parent);
                let seq = self.next_fh.fetch_add(1, Ordering::Relaxed);
                let stage = match self.local_path(&real_to, &format!(".{dst_name}.{seq}.betterdrive-move")) {
                    Ok(path) => path,
                    Err(_) => {
                        self.refuse("replace", &dst_name, &SourceError::refused("invalid destination name"));
                        self.invalidate(&real_from);
                        self.invalidate(&real_to);
                        self.mutations.mark_stale(&real_from);
                        self.mutations.mark_stale(&real_to);
                        return;
                    }
                };
                let _ = bd_model::private_fs::create_private_dir_all(&self.aside_dir(&real_to));
                let hydrated = (|| -> Result<(), String> {
                    let content = self
                        .cache
                        .get(&src)
                        .map_err(|_| "could not open source cache entry".to_owned())?;
                    Content::hydrate_locked(&content, &*self.source)
                        .map_err(|_| "could not download source file".to_owned())?;
                    let src_path = content
                        .lock()
                        .map_err(|_| "cache lock poisoned".to_owned())?
                        .path()
                        .to_owned();
                    bd_model::private_fs::copy_private(&src_path, &stage).map_err(|e| e.to_string())?;
                    Ok(())
                })();
                if let Err(reason) = hydrated {
                    let _ = std::fs::remove_file(&stage);
                    self.cache.evict_if_idle(&src.id);
                    self.refuse("replace", &dst_name, &SourceError::refused(reason));
                    self.invalidate(&real_from);
                    self.invalidate(&real_to);
                    self.mutations.mark_stale(&real_from);
                    self.mutations.mark_stale(&real_to);
                    return;
                }
                match self.source.replace(&dst.id, &dst.version, &stage) {
                    Ok(ReplaceOutcome::Replaced(updated)) => {
                        if let Ok(dst_content) = self.cache.get(&updated) {
                            let how = Dirty {
                                base: updated.version.clone(),
                                parent_id: real_to.clone(),
                                name: updated.name.clone(),
                            };
                            if let Ok(mut guard) = dst_content.lock() {
                                if guard.take(&stage, &how).is_ok() {
                                    guard.sent(&updated);
                                }
                            }
                            self.cache.evict_if_idle(&updated.id);
                        }
                        let _ = std::fs::remove_file(&stage);
                        if let Err(reason) = self.source.delete(&src.id) {
                            self.refuse("delete", &src_name, &reason);
                            self.invalidate(&real_from);
                            self.mutations.mark_stale(&real_from);
                        }
                        self.cache.forget(&src.id);
                    }
                    Ok(ReplaceOutcome::Conflicted { .. }) => {
                        let _ = std::fs::remove_file(&stage);
                        self.cache.forget(&dst.id);
                        if let Err(reason) = self.source.delete(&src.id) {
                            self.refuse("delete", &src_name, &reason);
                        }
                        self.cache.forget(&src.id);
                        self.invalidate(&real_from);
                        self.invalidate(&real_to);
                    }
                    Err(reason) => {
                        let _ = std::fs::remove_file(&stage);
                        self.cache.evict_if_idle(&src.id);
                        self.refuse("replace", &dst_name, &reason);
                        self.invalidate(&real_from);
                        self.invalidate(&real_to);
                        self.mutations.mark_stale(&real_from);
                        self.mutations.mark_stale(&real_to);
                    }
                }
            }
        }
    }

    fn rekey_optimistic_folder(&self, temp_id: &str, real_entry: &Entry, real_parent: &str) {
        let old_aside = self.aside_dir(temp_id);
        let new_aside = self.aside_dir(&real_entry.id);
        if old_aside.exists() && !new_aside.exists() {
            let _ = std::fs::rename(&old_aside, &new_aside);
        }
        if let Ok(mut dirs) = self.dirs.lock() {
            if let Some(sub) = dirs.remove(temp_id) {
                dirs.insert(real_entry.id.clone(), sub);
            }
            if let Some(parent_listing) = dirs.get(real_parent).cloned() {
                let mut entries = parent_listing.entries.clone();
                if let Some(pos) = entries.iter().position(|e| e.id == temp_id) {
                    entries[pos] = real_entry.clone();
                    dirs.insert(real_parent.to_owned(), Self::build_listing(entries));
                }
            }
        }
        if let Ok(mut nodes) = self.nodes.lock() {
            if let Some(ino) = nodes.known(&remote_key(temp_id)) {
                nodes.rebind(ino, Kind::Remote(real_entry.clone()), real_parent);
            }
            let child_inos: Vec<u64> = nodes
                .by_ino
                .iter()
                .filter_map(|(&ino, n)| (n.parent_id == temp_id).then_some(ino))
                .collect();
            for ino in child_inos {
                if let Some(node) = nodes.by_ino.get(&ino).cloned() {
                    nodes.rebind(ino, node.kind, &real_entry.id);
                }
            }
        }
    }

    fn build_listing(entries: Vec<Entry>) -> Arc<Listing> {
        Arc::new(Listing {
            at: Instant::now(),
            by_name: entries.iter().enumerate().map(|(i, e)| (e.name.clone(), i)).collect(),
            by_id: entries.iter().enumerate().map(|(i, e)| (e.id.clone(), i)).collect(),
            entries,
        })
    }

    fn listing_add(&self, folder_id: &str, entry: Entry) {
        let folder_id = self.mutations.resolve_id(folder_id);
        let base = self
            .dirs
            .lock()
            .ok()
            .and_then(|d| d.get(&folder_id).cloned())
            .or_else(|| self.listing(&folder_id).ok());
        let mut entries = base.map(|l| l.entries.clone()).unwrap_or_default();
        entries.retain(|e| e.id != entry.id && e.name != entry.name);
        entries.push(entry);
        if let Ok(mut dirs) = self.dirs.lock() {
            dirs.insert(folder_id, Self::build_listing(entries));
        }
    }

    fn listing_remove(&self, folder_id: &str, item_id: &str) {
        let folder_id = self.mutations.resolve_id(folder_id);
        let base = self.dirs.lock().ok().and_then(|d| d.get(&folder_id).cloned());
        let Some(base) = base else { return };
        let mut entries = base.entries.clone();
        entries.retain(|e| e.id != item_id);
        if let Ok(mut dirs) = self.dirs.lock() {
            dirs.insert(folder_id, Self::build_listing(entries));
        }
    }

    fn listing_create_empty(&self, folder_id: &str) {
        if let Ok(mut dirs) = self.dirs.lock() {
            dirs.insert(folder_id.to_owned(), Self::build_listing(Vec::new()));
        }
    }

    pub fn cache(&self) -> &Cache {
        &self.cache
    }

    /// Frees the disk space of one idle, clean remote file at `relative` path
    /// inside the mount. Never evicts open, dirty, or local-aside files.
    pub fn free_file(&self, relative: &Path) -> u64 {
        let mut names = Vec::new();
        for comp in relative.components() {
            match comp {
                std::path::Component::CurDir => continue,
                std::path::Component::Normal(n) => {
                    let Some(s) = n.to_str() else { return 0 };
                    names.push(s);
                }
                _ => return 0,
            }
        }
        if names.is_empty() {
            return 0;
        }
        let mut current_id = self.root_id.clone();
        let last_idx = names.len() - 1;
        for (i, name) in names.iter().enumerate() {
            let Ok(local) = self.local_path(&current_id, name) else {
                return 0;
            };
            if local.exists() {
                return 0;
            }
            let Ok(listing) = self.listing(&current_id) else {
                return 0;
            };
            let Some(&idx) = listing.by_name.get(*name) else {
                return 0;
            };
            let entry = &listing.entries[idx];
            if i < last_idx {
                if !entry.is_folder {
                    return 0;
                }
                current_id = entry.id.clone();
            } else {
                if entry.is_folder {
                    return 0;
                }
                return self.cache.free_id(&entry.id);
            }
        }
        0
    }

    /// Returns the local sync/cache state of `relative` path inside the mount
    /// without hydrating or downloading any remote content.
    pub fn item_status(&self, relative: &Path) -> crate::ItemStatus {
        use crate::ItemStatus;
        let mut names = Vec::new();
        for comp in relative.components() {
            match comp {
                std::path::Component::CurDir => continue,
                std::path::Component::Normal(n) => {
                    let Some(s) = n.to_str() else {
                        return ItemStatus::Unknown;
                    };
                    names.push(s);
                }
                _ => return ItemStatus::Unknown,
            }
        }
        let mut current_id = self.root_id.clone();
        let mut current_is_folder = true;
        let last_idx = names.len().saturating_sub(1);
        for (i, name) in names.iter().enumerate() {
            let Ok(local) = self.local_path(&current_id, name) else {
                return ItemStatus::Unknown;
            };
            if std::fs::metadata(&local).is_ok_and(|m| m.is_file()) {
                if i == last_idx {
                    if is_scratch(name) || self.source.stays_local(name) {
                        return ItemStatus::Unknown;
                    }
                    return ItemStatus::Syncing;
                }
                return ItemStatus::Unknown;
            }
            let Ok(listing) = self.listing(&current_id) else {
                return ItemStatus::Unknown;
            };
            let Some(&idx) = listing.by_name.get(*name) else {
                return ItemStatus::Unknown;
            };
            let entry = &listing.entries[idx];
            if i < last_idx && !entry.is_folder {
                return ItemStatus::Unknown;
            }
            current_id = entry.id.clone();
            current_is_folder = entry.is_folder;
        }
        if current_is_folder {
            let has_pending_local = self.locals(&current_id).into_iter().any(|(name, _)| {
                let s = name.to_string_lossy();
                !is_scratch(&s) && !self.source.stays_local(&s)
            });
            if has_pending_local {
                ItemStatus::Syncing
            } else {
                ItemStatus::Folder
            }
        } else {
            self.cache.status_of(&current_id)
        }
    }

    /// Folders are listed again from the source at their next use.
    pub fn refresh(&self) {
        if let Ok(mut dirs) = self.dirs.lock() {
            dirs.retain(|id, _| self.mutations.has_pending_dir(id));
        }
        if let Ok(mut writable) = self.writable.lock() {
            writable.clear();
        }
        self.mutations.clear_stale();
    }

    /// Inode numbers currently known for remote items, so `Mount::refresh` can
    /// invalidate cached kernel attributes and page cache immediately.
    pub fn remote_inodes(&self) -> Vec<u64> {
        let Ok(nodes) = self.nodes.lock() else {
            return Vec::new();
        };
        nodes
            .by_ino
            .iter()
            .filter_map(|(&ino, node)| matches!(node.kind, Kind::Remote(_)).then_some(ino))
            .collect()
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
            Kind::Remote(entry) if entry.is_folder => Ok(self.mutations.resolve_id(&entry.id)),
            _ => Err(Errno::ENOTDIR),
        }
    }

    fn listing(&self, folder_id: &str) -> Result<Arc<Listing>, Errno> {
        let folder_id = self.mutations.resolve_id(folder_id);
        if let Some(found) = lock(&self.dirs)?.get(&folder_id) {
            if found.at.elapsed() < LISTING || self.mutations.has_pending_dir(&folder_id) {
                return Ok(found.clone());
            }
        }
        if MutationQueue::is_pending_id(&folder_id) {
            let empty = Self::build_listing(Vec::new());
            lock(&self.dirs)?.insert(folder_id, empty.clone());
            return Ok(empty);
        }
        let entries: Vec<Entry> = self
            .source
            .children(&folder_id)
            .map_err(|_| Errno::EIO)?
            .into_iter()
            .filter(|e| bd_model::names::is_safe_filename(&e.name))
            .collect();
        let listing = Self::build_listing(entries);
        lock(&self.dirs)?.insert(folder_id, listing.clone());
        Ok(listing)
    }

    fn aside_dir(&self, parent_id: &str) -> PathBuf {
        self.aside.join(encode(parent_id))
    }

    fn local_path(&self, parent_id: &str, name: &str) -> Result<PathBuf, Errno> {
        if !bd_model::names::is_safe_filename(name) {
            return Err(Errno::EINVAL);
        }
        Ok(self.aside_dir(parent_id).join(name))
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
        let local = self.local_path(parent_id, name)?;
        if let Ok(meta) = std::fs::metadata(local) {
            if meta.is_file() {
                return Ok(Some(Found::Local(meta)));
            }
        }
        let listing = self.listing(parent_id)?;
        Ok(listing
            .by_name
            .get(name)
            .map(|&i| Found::Remote(listing.entries[i].clone())))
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
        let folder_id = self.mutations.policy_parent(folder_id);
        let key = format!("d:{folder_id}");
        if let Ok(known) = self.writable.lock() {
            if let Some(&(at, answer)) = known.get(&key) {
                if at.elapsed() < WRITABLE {
                    return answer;
                }
            }
        }
        let answer = self.source.check_create(&folder_id, "betterdrive-write-probe").is_ok();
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
            let writable = entry
                .writable
                .unwrap_or_else(|| entry.can_add && self.is_writable(&entry.id));
            let perm = if writable { 0o755 } else { 0o555 };
            return self.attr(ino, FileType::Directory, 4096, modified, perm);
        }
        let mut size = entry.size;
        if let Some((local_size, local_date)) = self.cache.modified(&entry.id) {
            size = local_size;
            modified = local_date.unwrap_or(modified);
        }
        let writable = entry
            .writable
            .unwrap_or_else(|| entry.can_edit && self.is_file_writable(&entry.id));
        let perm = if writable { 0o644 } else { 0o444 };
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
                let meta = std::fs::metadata(self.local_path(&node.parent_id, name)?).map_err(Errno::from)?;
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

    fn stays_aside(&self, parent_id: &str, name: &str) -> bool {
        is_scratch(name) || self.source.stays_local_in(parent_id, name)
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
        if !self.stays_aside(&parent_id, name) {
            let policy_parent = self.mutations.policy_parent(&parent_id);
            if let Err(err) = self.source.check_create(&policy_parent, name) {
                return Err(self.failed("create_file", name, &err));
            }
        }
        let path = self.local_path(&parent_id, name)?;
        bd_model::private_fs::create_private_dir_all(&self.aside_dir(&parent_id)).map_err(Errno::from)?;
        let file = bd_model::private_fs::open_private_new(&path).map_err(Errno::from)?;
        let meta = file.metadata().map_err(Errno::from)?;
        let attr = self.entry_of(&parent_id, name, Found::Local(meta))?;
        Ok((parent_id, path, file, attr))
    }

    fn open_node(&self, ino: INodeNo, flags: OpenFlags, pid: u32) -> Result<FileHandle, Errno> {
        let node = self.node(ino)?;
        let write = flags.acc_mode() != OpenAccMode::O_RDONLY;
        match node.kind {
            Kind::Local { name } => {
                let path = self.local_path(&node.parent_id, &name)?;
                let mut open = lock(&self.local)?;
                match File::options().read(true).write(write).open(&path) {
                    Ok(file) => {
                        let state = open.entry(path.clone()).or_default();
                        state.opens += 1;
                        if write {
                            state.writes += 1;
                        }
                        drop(open);
                        let res = self.register(Handle::Local {
                            file,
                            path: path.clone(),
                            write,
                        });
                        if res.is_err() {
                            if let Ok(mut open) = self.local.lock() {
                                release_local(&mut open, &path, write);
                            }
                        }
                        res
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        drop(open);
                        // `send_created` may have just migrated this file to `Kind::Remote`.
                        let refreshed = self.node(ino)?;
                        match refreshed.kind {
                            Kind::Remote(entry) => self.open_remote_node(ino, entry, refreshed.parent_id, write, pid),
                            Kind::Local { .. } => Err(Errno::ENOENT),
                        }
                    }
                    Err(e) => Err(Errno::from(e)),
                }
            }
            Kind::Remote(entry) => self.open_remote_node(ino, entry, node.parent_id, write, pid),
        }
    }

    fn open_remote_node(
        &self,
        ino: INodeNo,
        entry: Entry,
        parent_id: String,
        write: bool,
        pid: u32,
    ) -> Result<FileHandle, Errno> {
        if entry.is_folder {
            return Err(Errno::EISDIR);
        }
        let entry = self
            .listing(&parent_id)
            .ok()
            .and_then(|listing| listing.by_id.get(&entry.id).map(|&i| listing.entries[i].clone()))
            .inspect(|fresh| {
                if let Ok(mut nodes) = self.nodes.lock() {
                    if let Some(kept) = nodes.by_ino.get_mut(&ino.0) {
                        kept.kind = Kind::Remote(fresh.clone());
                    }
                }
            })
            .unwrap_or(entry);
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
                parent_id,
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
                let last_writer_closed = if let Ok(mut open) = self.local.lock() {
                    release_local(&mut open, path, *write);
                    *write && open.get(path).is_none_or(|s| s.writes == 0)
                } else {
                    false
                };
                if last_writer_closed {
                    let parent_id = path
                        .parent()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .and_then(decode);
                    let is_scratch_file = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                        if let Some(ref pid) = parent_id {
                            self.stays_aside(pid, n)
                        } else {
                            is_scratch(n) || self.source.stays_local(n)
                        }
                    });
                    if !is_scratch_file {
                        self.wake_local();
                    }
                }
            }
            Handle::Dir(_) => {}
        }
    }

    fn mkdir(&self, parent: INodeNo, name: &OsStr) -> Result<FileAttr, Errno> {
        let parent_id = self.folder(parent)?;
        let name = Self::name(name)?;
        if self.find(&parent_id, name)?.is_some() {
            return Err(Errno::EEXIST);
        }
        if self.stays_aside(&parent_id, name) {
            self.refuse(
                "create_folder",
                name,
                &SourceError::new(
                    "ignored",
                    "folders that are not synced cannot be created in this folder",
                    false,
                ),
            );
            return Err(Errno::EPERM);
        }
        let policy_parent = self.mutations.policy_parent(&parent_id);
        if let Err(reason) = self.source.check_create(&policy_parent, name) {
            return Err(self.failed("create_folder", name, &reason));
        }
        let temp_id = self.next_pending_dir_id();
        self.mutations.register_pending_dir(&temp_id, policy_parent);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs() as i64);
        let optimistic = Entry {
            id: temp_id.clone(),
            name: name.to_owned(),
            is_folder: true,
            size: 0,
            modified: now,
            version: String::new(),
            hash: None,
            shared: false,
            read_only: false,
            locked: false,
            writable: Some(true),
            can_add: true,
            can_edit: true,
            can_delete: true,
        };
        self.listing_add(&parent_id, optimistic.clone());
        self.listing_create_empty(&temp_id);
        let attr = self.entry_of(&parent_id, name, Found::Remote(optimistic))?;
        self.mutations.enqueue(
            Mutation::Mkdir {
                temp_id: temp_id.clone(),
                parent_id: parent_id.clone(),
                name: name.to_owned(),
            },
            &[&parent_id, &temp_id],
        );
        Ok(attr)
    }

    fn remove(&self, parent: INodeNo, name: &OsStr, folder: bool) -> Result<(), Errno> {
        let parent_id = self.folder(parent)?;
        let name = Self::name(name)?;
        let action = "delete";
        match self.find(&parent_id, name)?.ok_or(Errno::ENOENT)? {
            Found::Local(_) if folder => Err(Errno::ENOTDIR),
            Found::Local(_) => {
                let mut open = lock(&self.local)?;
                let path = self.local_path(&parent_id, name)?;
                std::fs::remove_file(&path).map_err(Errno::from)?;
                clear_created(&mut open, &path);
                lock(&self.nodes)?.drop_key(&local_key(&parent_id, name));
                Ok(())
            }
            Found::Remote(entry) => {
                if entry.is_folder != folder {
                    return Err(if folder { Errno::ENOTDIR } else { Errno::EISDIR });
                }
                let entry_id = self.mutations.resolve_id(&entry.id);
                if folder && (!self.listing(&entry_id)?.entries.is_empty() || !self.locals(&entry_id).is_empty()) {
                    return Err(Errno::ENOTEMPTY);
                }
                if !MutationQueue::is_pending_id(&entry_id) {
                    if let Err(err) = self.source.check_delete(&entry_id) {
                        return Err(self.failed(action, name, &err));
                    }
                }
                self.cache.forget(&entry_id);
                self.listing_remove(&parent_id, &entry.id);
                if entry_id != entry.id {
                    self.listing_remove(&parent_id, &entry_id);
                }
                if folder {
                    self.invalidate(&entry_id);
                }
                let mut nodes = lock(&self.nodes)?;
                nodes.drop_key(&remote_key(&entry.id));
                if entry_id != entry.id {
                    nodes.drop_key(&remote_key(&entry_id));
                }
                drop(nodes);
                self.mutations.enqueue(
                    Mutation::Delete {
                        id: entry_id,
                        parent_id: parent_id.clone(),
                        name: name.to_owned(),
                    },
                    &[&parent_id],
                );
                Ok(())
            }
        }
    }

    fn rename(
        &self,
        parent: INodeNo,
        name: &OsStr,
        new_parent: INodeNo,
        new_name: &OsStr,
        flags: RenameFlags,
    ) -> Result<(), Errno> {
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
                let mut open = lock(&self.local)?;
                let path = self.local_path(&from, name)?;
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
                        clear_created(&mut open, &path);
                        if let Some(ino) = ino {
                            lock(&self.nodes)?.rebind(ino, Kind::Remote(old), &to);
                        }
                        self.wake_local();
                    }
                    Some(Found::Local(_)) | None => {
                        if target.is_none() && !self.stays_aside(&to, new_name) {
                            let policy_to = self.mutations.policy_parent(&to);
                            if let Err(err) = self.source.check_create(&policy_to, new_name) {
                                return Err(self.failed("create_file", new_name, &err));
                            }
                        }
                        let target_path = self.local_path(&to, new_name)?;
                        bd_model::private_fs::create_private_dir_all(&self.aside_dir(&to)).map_err(Errno::from)?;
                        std::fs::rename(&path, &target_path).map_err(Errno::from)?;
                        if path != target_path {
                            clear_created(&mut open, &path);
                            clear_created(&mut open, &target_path);
                        }
                        let mut nodes = lock(&self.nodes)?;
                        nodes.drop_key(&local_key(&to, new_name));
                        if let Some(ino) = ino {
                            let kind = Kind::Local {
                                name: new_name.to_owned(),
                            };
                            nodes.rebind(ino, kind, &to);
                        }
                        drop(nodes);
                        if !self.stays_aside(&to, new_name) {
                            self.wake_local();
                        }
                    }
                }
                Ok(())
            }
            Found::Remote(moved) => {
                if self.stays_aside(&to, new_name) {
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
                        // Refuse if the source file is currently open locally.
                        let src_content = self.cache.get(&moved).map_err(errno)?;
                        let is_open = lock(&src_content)?.opens > 0;
                        if is_open {
                            self.cache.evict_if_idle(&moved.id);
                            return Err(Errno::EBUSY);
                        }
                        self.cache.evict_if_idle(&moved.id);

                        // Optimistically update local listings/nodes and enqueue hydration +
                        // replacement + source deletion onto the background mutation worker.
                        let updated_old = Entry {
                            size: moved.size,
                            ..old.clone()
                        };
                        self.cache.forget(&old.id);
                        self.listing_remove(&from, &moved.id);
                        self.listing_add(&to, updated_old.clone());
                        let mut nodes = lock(&self.nodes)?;
                        match ino {
                            Some(ino) => nodes.rebind(ino, Kind::Remote(updated_old), &to),
                            None => nodes.drop_key(&remote_key(&moved.id)),
                        }
                        drop(nodes);
                        self.mutations.enqueue(
                            Mutation::ReplaceOver {
                                src: Box::new(moved),
                                dst: Box::new(old),
                                from_parent: from.clone(),
                                to_parent: to.clone(),
                                src_name: name.to_owned(),
                                dst_name: new_name.to_owned(),
                            },
                            &[&from, &to],
                        );
                    }
                    other => {
                        let moved_id = self.mutations.resolve_id(&moved.id);
                        if !MutationQueue::is_pending_id(&moved_id) && !MutationQueue::is_pending_id(&to) {
                            if let Err(err) = self.source.check_move(&moved_id, &to, new_name) {
                                return Err(self.failed("move", name, &err));
                            }
                        } else {
                            let policy_to = self.mutations.policy_parent(&to);
                            if let Err(err) = self.source.check_create(&policy_to, new_name) {
                                return Err(self.failed("move", name, &err));
                            }
                            if !MutationQueue::is_pending_id(&moved_id) {
                                if let Err(err) = self.source.check_delete(&moved_id) {
                                    return Err(self.failed("move", name, &err));
                                }
                            }
                        }
                        if matches!(other, Some(Found::Local(_))) {
                            let mut open = lock(&self.local)?;
                            if let Ok(target_path) = self.local_path(&to, new_name) {
                                let _ = std::fs::remove_file(&target_path);
                                clear_created(&mut open, &target_path);
                            }
                            lock(&self.nodes)?.drop_key(&local_key(&to, new_name));
                        }
                        let updated = Entry {
                            id: moved_id.clone(),
                            name: new_name.to_owned(),
                            ..moved.clone()
                        };
                        self.listing_remove(&from, &moved.id);
                        if moved_id != moved.id {
                            self.listing_remove(&from, &moved_id);
                        }
                        self.listing_add(&to, updated.clone());
                        if let Some(ino) = ino {
                            let rebound = Entry {
                                writable: None,
                                ..updated
                            };
                            lock(&self.nodes)?.rebind(ino, Kind::Remote(rebound), &to);
                        }
                        self.mutations.enqueue(
                            Mutation::Move {
                                id: moved_id,
                                from_parent: from.clone(),
                                to_parent: to.clone(),
                                old_name: name.to_owned(),
                                new_name: new_name.to_owned(),
                            },
                            &[&from, &to],
                        );
                    }
                }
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
                    .open(self.local_path(&node.parent_id, &name)?)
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
                let res = Content::truncate_locked(&content, &*self.source, size, &how).map_err(errno);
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
                if let Some(remaining) = self.settle.checked_sub(guard.wrote.elapsed()) {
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
            let resolved_parent = self.mutations.resolve_id(&parent_id);
            if MutationQueue::is_pending_id(&resolved_parent) {
                sent.waiting += 1;
                continue;
            }
            let Ok(files) = std::fs::read_dir(folder.path()) else {
                continue;
            };
            for file in files.flatten() {
                let Ok(name) = file.file_name().into_string() else {
                    continue;
                };
                if self.stays_aside(&resolved_parent, &name) {
                    continue;
                }
                let path = file.path();
                let modified = {
                    let Ok(open) = self.local.lock() else { continue };
                    if let Some(state) = open.get(&path) {
                        if state.writes > 0 {
                            sent.waiting += 1;
                            continue;
                        }
                        if state.created.is_some() {
                            None
                        } else {
                            let Ok(meta) = std::fs::metadata(&path) else { continue };
                            if !meta.is_file() {
                                continue;
                            }
                            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
                            if let Ok(age) = modified.elapsed() {
                                if let Some(remaining) = self.settle.checked_sub(age) {
                                    sent.wait_until(remaining);
                                    continue;
                                }
                            }
                            Some(modified)
                        }
                    } else {
                        let Ok(meta) = std::fs::metadata(&path) else { continue };
                        if !meta.is_file() {
                            continue;
                        }
                        let modified = meta.modified().unwrap_or(UNIX_EPOCH);
                        if let Ok(age) = modified.elapsed() {
                            if let Some(remaining) = self.settle.checked_sub(age) {
                                sent.wait_until(remaining);
                                continue;
                            }
                        }
                        Some(modified)
                    }
                };
                if let Some(modified) = modified {
                    if self.refused_local.lock().is_ok_and(|r| r.get(&path) == Some(&modified)) {
                        continue;
                    }
                }
                let key = format!("path:{}", path.to_string_lossy());
                match pool.enqueue(
                    key,
                    UploadJob::Created {
                        parent_id: resolved_parent.clone(),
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
            if let Some(remaining) = self.settle.checked_sub(guard.wrote.elapsed()) {
                sent.wait_until(remaining);
                return UploadOutcome { sent, rewake: true };
            }
            if self
                .refused_modified
                .lock()
                .is_ok_and(|r| r.get(&guard.id) == Some(&(guard.wrote, guard.size)))
            {
                return UploadOutcome { sent, rewake: false };
            }
            guard.sync_data();
            let seq = self.next_fh.fetch_add(1, Ordering::Relaxed);
            let stage = guard
                .path()
                .with_extension(format!("upload-{}-{seq}", std::process::id()));
            if bd_model::private_fs::copy_private(guard.path(), &stage).is_err() {
                let _ = std::fs::remove_file(&stage);
                sent.waiting += 1;
                return UploadOutcome { sent, rewake: true };
            }
            (guard.id.clone(), how, guard.wrote, guard.size, stage)
        };

        self.invalidate(&how.parent_id);
        let result = self.source.replace(&id, &how.base, &stage);
        let _ = std::fs::remove_file(&stage);

        let mut rewake = false;
        match result {
            Ok(ReplaceOutcome::Replaced(entry)) => {
                if let Ok(mut refused) = self.refused_modified.lock() {
                    refused.remove(&id);
                }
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
            Ok(ReplaceOutcome::Conflicted { server, .. }) => {
                if let Ok(mut refused) = self.refused_modified.lock() {
                    refused.remove(&id);
                }
                // The shared engine already uploaded the local snapshot as a conflict copy
                // and recorded both `server` and the conflict copy in `bd-store`.
                let drop_dirty = {
                    let Ok(mut guard) = content.lock() else {
                        return UploadOutcome { sent, rewake: false };
                    };
                    if guard.dirty.as_ref() != Some(&how) {
                        false
                    } else if guard.wrote == snap_wrote && guard.size == snap_size && guard.opens == 0 {
                        true
                    } else {
                        // Newer edits arrived while the conflict copy was uploading: keep
                        // them dirty on top of `server` so they are never lost.
                        guard.rebased(&server);
                        sent.waiting += 1;
                        rewake = true;
                        false
                    }
                };
                if drop_dirty {
                    self.cache.forget(&id);
                }
                sent.replaced += 1;
            }
            Err(err) if err.passing => {
                sent.waiting += 1;
                rewake = true;
            }
            Err(err) => {
                // Non-conflict permanent error (AccessDenied, QuotaExceeded, Locked, ReadOnly,
                // OutOfScope): record the refusal without calling `set_aside` or creating
                // spurious `(conflict)` files.
                if let Ok(mut refused) = self.refused_modified.lock() {
                    refused.insert(id.clone(), (snap_wrote, snap_size));
                }
                self.source.refused("replace", &how.name, &err);
                sent.refused += 1;
            }
        }
        self.invalidate(&how.parent_id);
        UploadOutcome { sent, rewake }
    }

    fn promote_created(
        &self,
        parent_id: &str,
        name: &str,
        path: &Path,
        created: CreatedLocal,
        mut open: MutexGuard<'_, HashMap<PathBuf, LocalState>>,
        sent: &mut Sent,
    ) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            clear_created(&mut open, path);
            drop(open);
            self.invalidate(parent_id);
            return false;
        };
        let unchanged = meta.len() == created.len && meta.modified().unwrap_or(UNIX_EPOCH) == created.modified;
        // The file sent is the content of the new item: keep it.
        let kept = self.cache.get(&created.entry).and_then(|content| {
            let mut content = content.lock().map_err(|_| libc::EIO)?;
            let how = Dirty {
                base: created.entry.version.clone(),
                parent_id: parent_id.to_owned(),
                name: name.to_owned(),
            };
            content.take(path, &how)?;
            if unchanged {
                content.sent(&created.entry);
            }
            Ok(())
        });
        if kept.is_err() && !unchanged {
            let entry_id = created.entry.id.clone();
            open.entry(path.to_owned()).or_default().created = Some(created);
            drop(open);
            self.cache.evict_if_idle(&entry_id);
            self.invalidate(parent_id);
            sent.waiting += 1;
            return true;
        }
        clear_created(&mut open, path);
        if kept.is_err() && unchanged {
            let _ = std::fs::remove_file(path);
        }
        if let Ok(mut nodes) = self.nodes.lock() {
            if let Some(ino) = nodes.known(&local_key(parent_id, name)) {
                nodes.rebind(ino, Kind::Remote(created.entry.clone()), parent_id);
            }
        }
        drop(open);
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir(dir);
        }
        let rewake = if unchanged {
            self.cache.evict_if_idle(&created.entry.id);
            false
        } else {
            sent.waiting += 1;
            true
        };
        self.invalidate(parent_id);
        rewake
    }

    fn send_created(&self, parent_id: &str, name: &str, path: &Path) -> UploadOutcome {
        let mut sent = Sent::default();
        let (len, modified, stage) = {
            let Ok(mut open) = self.local.lock() else {
                return UploadOutcome { sent, rewake: false };
            };
            if open.get(path).is_some_and(|state| state.created.is_some()) {
                if open.get(path).is_some_and(|state| state.writes > 0) {
                    sent.waiting += 1;
                    return UploadOutcome { sent, rewake: false };
                }
                let mut rewake = false;
                if let Some(created) = open.get_mut(path).and_then(|state| state.created.take()) {
                    rewake = self.promote_created(parent_id, name, path, created, open, &mut sent);
                }
                return UploadOutcome { sent, rewake };
            }
            let Ok(meta) = std::fs::metadata(path) else {
                return UploadOutcome { sent, rewake: false };
            };
            if !meta.is_file() {
                return UploadOutcome { sent, rewake: false };
            }
            let modified = meta.modified().unwrap_or(UNIX_EPOCH);
            let writes = open.get(path).map_or(0, |state| state.writes);
            if writes > 0 {
                sent.waiting += 1;
                return UploadOutcome { sent, rewake: false };
            }
            if let Ok(age) = modified.elapsed() {
                if let Some(remaining) = self.settle.checked_sub(age) {
                    sent.wait_until(remaining);
                    return UploadOutcome { sent, rewake: true };
                }
            }
            if self.refused_local.lock().is_ok_and(|r| r.get(path) == Some(&modified)) {
                return UploadOutcome { sent, rewake: false };
            }
            let seq = self.next_fh.fetch_add(1, Ordering::Relaxed);
            let stage = self.aside.join(format!("upload-{}-{seq}", std::process::id()));
            if bd_model::private_fs::copy_private(path, &stage).is_err() {
                let _ = std::fs::remove_file(&stage);
                sent.waiting += 1;
                return UploadOutcome { sent, rewake: true };
            }
            (meta.len(), modified, stage)
        };
        // Release `self.local` before network upload so other local files stay responsive.
        let mut rewake = false;
        let result = self.source.create_file(parent_id, name, &stage);
        let _ = std::fs::remove_file(&stage);
        match result {
            Ok(entry) => {
                let Ok(mut open) = self.local.lock() else {
                    return UploadOutcome { sent, rewake: false };
                };
                let created = CreatedLocal { entry, len, modified };
                if open.get(path).is_some_and(|state| state.writes > 0) {
                    // Re-opened for writing while uploading: defer promotion until writers close.
                    open.entry(path.to_owned()).or_default().created = Some(created);
                    drop(open);
                    self.invalidate(parent_id);
                    sent.created += 1;
                    sent.waiting += 1;
                    return UploadOutcome { sent, rewake: true };
                }
                rewake = self.promote_created(parent_id, name, path, created, open, &mut sent);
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
        let started = Instant::now();
        let s = &self.0;
        let found = s.folder(parent).and_then(|parent_id| {
            let name = name.to_str().ok_or(Errno::ENOENT)?;
            let found = s.find(&parent_id, name)?.ok_or(Errno::ENOENT)?;
            s.entry_of(&parent_id, name, found)
        });
        let duration_ms = started.elapsed().as_millis() as u64;
        if duration_ms >= 50 {
            tracing::warn!(target: "bd::fuse", op = "lookup", parent = parent.0, duration_ms, ok = found.is_ok(), "slow FUSE op");
        }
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
        let started = Instant::now();
        let res = self.0.current_attr(ino);
        let duration_ms = started.elapsed().as_millis() as u64;
        if duration_ms >= 50 {
            tracing::warn!(target: "bd::fuse", op = "getattr", ino = ino.0, duration_ms, ok = res.is_ok(), "slow FUSE op");
        }
        match res {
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
            if let (
                Some(mtime),
                Ok(Node {
                    kind: Kind::Local { name },
                    parent_id,
                    ..
                }),
            ) = (mtime, s.node(ino))
            {
                let when = match mtime {
                    TimeOrNow::SpecificTime(when) => when,
                    TimeOrNow::Now => SystemTime::now(),
                };
                if let Ok(path) = s.local_path(&parent_id, &name) {
                    if let Ok(file) = File::options().write(true).open(path) {
                        let _ = file.set_modified(when);
                    }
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
            Ok((parent_id, _, _, attr)) => {
                if name.to_str().is_some_and(|n| !self.0.stays_aside(&parent_id, n)) {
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
        let started = Instant::now();
        let res = self.0.mkdir(parent, name);
        let duration_ms = started.elapsed().as_millis() as u64;
        match &res {
            Ok(attr) => {
                tracing::debug!(target: "bd::fuse", op = "mkdir", parent = parent.0, ino = attr.ino.0, duration_ms, "FUSE mkdir");
            }
            Err(e) => {
                tracing::warn!(target: "bd::fuse", op = "mkdir", parent = parent.0, errno = ?e, duration_ms, "FUSE mkdir failed");
            }
        }
        match res {
            Ok(attr) => reply.entry(&TTL, &attr, Generation(0)),
            Err(e) => reply.error(e),
        }
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let started = Instant::now();
        let res = self.0.remove(parent, name, false);
        let duration_ms = started.elapsed().as_millis() as u64;
        match &res {
            Ok(()) => tracing::debug!(target: "bd::fuse", op = "unlink", parent = parent.0, duration_ms, "FUSE unlink"),
            Err(e) => {
                tracing::warn!(target: "bd::fuse", op = "unlink", parent = parent.0, errno = ?e, duration_ms, "FUSE unlink failed")
            }
        }
        match res {
            Ok(()) => reply.ok(),
            Err(e) => reply.error(e),
        }
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let started = Instant::now();
        let res = self.0.remove(parent, name, true);
        let duration_ms = started.elapsed().as_millis() as u64;
        match &res {
            Ok(()) => tracing::debug!(target: "bd::fuse", op = "rmdir", parent = parent.0, duration_ms, "FUSE rmdir"),
            Err(e) => {
                tracing::warn!(target: "bd::fuse", op = "rmdir", parent = parent.0, errno = ?e, duration_ms, "FUSE rmdir failed")
            }
        }
        match res {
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
        let started = Instant::now();
        let res = self.0.rename(parent, name, newparent, newname, flags);
        let duration_ms = started.elapsed().as_millis() as u64;
        match &res {
            Ok(()) => {
                tracing::debug!(target: "bd::fuse", op = "rename", parent = parent.0, newparent = newparent.0, duration_ms, "FUSE rename")
            }
            Err(e) => {
                tracing::warn!(target: "bd::fuse", op = "rename", parent = parent.0, newparent = newparent.0, errno = ?e, duration_ms, "FUSE rename failed")
            }
        }
        match res {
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
        let started = Instant::now();
        let s = &self.0;
        let data = s.handle(fh).and_then(|handle| match &*handle {
            Handle::Remote { content, .. } => {
                Content::read_locked(content, &*s.source, offset, size as u64).map_err(errno)
            }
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
        let duration_ms = started.elapsed().as_millis() as u64;
        if let Err(e) = &data {
            tracing::warn!(target: "bd::fuse", op = "read", fh = fh.0, offset, size, errno = ?e, duration_ms, "FUSE read failed");
        } else if duration_ms >= 50 {
            tracing::warn!(target: "bd::fuse", op = "read", fh = fh.0, offset, size, duration_ms, "slow FUSE read");
        }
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
                Content::write_locked(content, &*s.source, offset, data, how).map_err(errno)
            }
            Handle::Local { write: false, .. } => Err(Errno::EBADF),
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
            let up = nodes
                .by_ino
                .get(&ino.0)
                .map_or(1, |node| nodes.known(&remote_key(&node.parent_id)).unwrap_or(1));
            let mut rows = vec![
                (ino.0, FileType::Directory, OsString::from(".")),
                (up, FileType::Directory, OsString::from("..")),
            ];
            for (name, _) in &locals {
                let key = local_key(&folder_id, &name.to_string_lossy());
                rows.push((
                    nodes.known(&key).unwrap_or(UNKNOWN_INO),
                    FileType::RegularFile,
                    name.clone(),
                ));
            }
            for entry in &listing.entries {
                if locals
                    .iter()
                    .any(|(name, _)| name.to_str() == Some(entry.name.as_str()))
                {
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
        flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let s = &self.0;
        let write = (flags & libc::O_ACCMODE) != libc::O_RDONLY;
        let made = s.make_local(parent, name).and_then(|(_, path, file, attr)| {
            let mut open = lock(&s.local)?;
            let state = open.entry(path.clone()).or_default();
            state.opens += 1;
            if write {
                state.writes += 1;
            }
            drop(open);
            let res = s.register(Handle::Local {
                file,
                path: path.clone(),
                write,
            });
            if res.is_err() {
                if let Ok(mut open) = s.local.lock() {
                    release_local(&mut open, &path, write);
                }
            }
            Ok((attr, res?))
        });
        match made {
            Ok((attr, fh)) => reply.created(&TTL, &attr, Generation(0), fh, FopenFlags::empty()),
            Err(e) => reply.error(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    struct MockItem {
        entry: Entry,
        parent: String,
        data: Vec<u8>,
    }

    struct AsyncMockSource {
        items: Mutex<HashMap<String, MockItem>>,
        log: Mutex<Vec<String>>,
        refused: Mutex<Vec<(String, String, String)>>,
        counter: AtomicU64,
        fail_move: Mutex<Option<String>>,
        /// Optional barrier to hold background Graph calls until the test releases them.
        gate: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl AsyncMockSource {
        fn new() -> Self {
            Self {
                items: Mutex::new(HashMap::new()),
                log: Mutex::new(Vec::new()),
                refused: Mutex::new(Vec::new()),
                counter: AtomicU64::new(1),
                fail_move: Mutex::new(None),
                gate: Mutex::new(None),
            }
        }

        fn add(&self, id: &str, parent: &str, name: &str, data: Option<&[u8]>) {
            let entry = Entry {
                id: id.into(),
                name: name.into(),
                is_folder: data.is_none(),
                size: data.map_or(0, |d| d.len() as u64),
                modified: Some(1_700_000_000),
                version: "v1".into(),
                hash: None,
                shared: false,
                read_only: false,
                locked: false,
                writable: Some(true),
                can_add: true,
                can_edit: true,
                can_delete: true,
            };
            self.items.lock().unwrap().insert(
                id.into(),
                MockItem {
                    entry,
                    parent: parent.into(),
                    data: data.unwrap_or_default().to_vec(),
                },
            );
        }

        fn wait_gate(&self) {
            if let Some(rx) = self.gate.lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(5));
            }
        }
    }

    impl Source for AsyncMockSource {
        fn children(&self, folder_id: &str) -> Result<Vec<Entry>, String> {
            let items = self.items.lock().unwrap();
            let mut list: Vec<Entry> = items
                .values()
                .filter(|i| i.parent == folder_id)
                .map(|i| i.entry.clone())
                .collect();
            list.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(list)
        }

        fn read(&self, file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
            self.wait_gate();
            let items = self.items.lock().unwrap();
            let data = &items.get(file_id).ok_or("gone")?.data;
            let end = (offset + len).min(data.len() as u64);
            Ok(data[offset as usize..end as usize].to_vec())
        }

        fn check_create(&self, _parent_id: &str, _name: &str) -> Result<(), SourceError> {
            Ok(())
        }

        fn check_delete(&self, _id: &str) -> Result<(), SourceError> {
            Ok(())
        }

        fn check_move(&self, _id: &str, _parent_id: &str, _name: &str) -> Result<(), SourceError> {
            Ok(())
        }

        fn check_replace(&self, _id: &str) -> Result<(), SourceError> {
            Ok(())
        }

        fn create_folder(&self, parent_id: &str, name: &str) -> Result<Entry, SourceError> {
            self.wait_gate();
            let id = format!("srv-dir-{}", self.counter.fetch_add(1, Ordering::Relaxed));
            self.add(&id, parent_id, name, None);
            self.log
                .lock()
                .unwrap()
                .push(format!("mkdir {parent_id}/{name} -> {id}"));
            Ok(self.items.lock().unwrap()[&id].entry.clone())
        }

        fn move_item(&self, id: &str, parent_id: &str, name: &str) -> Result<(), SourceError> {
            self.wait_gate();
            if self.fail_move.lock().unwrap().as_deref() == Some(id) {
                return Err(SourceError::refused("server rejected move"));
            }
            let mut items = self.items.lock().unwrap();
            let item = items.get_mut(id).ok_or_else(|| SourceError::refused("not found"))?;
            item.parent = parent_id.into();
            item.entry.name = name.into();
            drop(items);
            self.log
                .lock()
                .unwrap()
                .push(format!("move {id} -> {parent_id}/{name}"));
            Ok(())
        }

        fn delete(&self, id: &str) -> Result<(), SourceError> {
            self.wait_gate();
            self.items.lock().unwrap().remove(id);
            self.log.lock().unwrap().push(format!("delete {id}"));
            Ok(())
        }

        fn replace(&self, id: &str, _version: &str, content: &Path) -> Result<ReplaceOutcome, SourceError> {
            let bytes = std::fs::read(content).map_err(|e| SourceError::refused(e.to_string()))?;
            let mut items = self.items.lock().unwrap();
            let item = items.get_mut(id).ok_or_else(|| SourceError::refused("not found"))?;
            item.data = bytes;
            item.entry.size = item.data.len() as u64;
            item.entry.version = format!("v{}", self.counter.fetch_add(1, Ordering::Relaxed));
            let entry = item.entry.clone();
            drop(items);
            self.log.lock().unwrap().push(format!("replace {id}"));
            Ok(ReplaceOutcome::Replaced(entry))
        }

        fn refused(&self, action: &str, what: &str, err: &SourceError) {
            self.refused
                .lock()
                .unwrap()
                .push((action.into(), what.into(), err.message.clone()));
        }
    }

    fn make_shared(tag: &str, source: Arc<AsyncMockSource>) -> (PathBuf, Arc<Shared>) {
        let base = std::env::temp_dir().join(format!("bd-fuse-fs-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let cache = Cache::open(&base.join("cache")).unwrap();
        let aside = base.join("aside");
        std::fs::create_dir_all(&aside).unwrap();
        let shared = Shared::new(source, "root", cache, aside, None);
        (base, shared)
    }

    #[test]
    fn mkdir_move_and_remove_return_immediately_and_drain_in_causal_order() {
        let source = Arc::new(AsyncMockSource::new());
        source.add("f1", "root", "doc.txt", Some(b"hello"));
        let (tx, rx) = mpsc::channel();
        *source.gate.lock().unwrap() = Some(rx);
        let (base, shared) = make_shared("causal-order", source.clone());

        // Trigger all three mutations while the background worker is blocked at `gate`.
        let dir_attr = shared.mkdir(INodeNo(1), OsStr::new("Projects")).unwrap();
        shared
            .rename(
                INodeNo(1),
                OsStr::new("doc.txt"),
                dir_attr.ino,
                OsStr::new("moved.txt"),
                RenameFlags::empty(),
            )
            .unwrap();
        shared.remove(dir_attr.ino, OsStr::new("moved.txt"), false).unwrap();

        // None of the Graph calls have completed yet because `gate` is still held,
        // yet all FUSE callbacks already returned Ok.
        assert!(source.log.lock().unwrap().is_empty());

        tx.send(()).unwrap();
        shared.shutdown();

        assert_eq!(
            *source.log.lock().unwrap(),
            vec![
                "mkdir root/Projects -> srv-dir-1",
                "move f1 -> srv-dir-1/moved.txt",
                "delete f1",
            ]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rename_remote_over_remote_is_nonblocking_and_replaces_then_deletes_in_background() {
        let source = Arc::new(AsyncMockSource::new());
        source.add("f-src", "root", "src.txt", Some(b"new content"));
        source.add("f-dst", "root", "dst.txt", Some(b"old content"));
        let (tx, rx) = mpsc::channel();
        *source.gate.lock().unwrap() = Some(rx);
        let (base, shared) = make_shared("replace-over", source.clone());

        shared
            .rename(
                INodeNo(1),
                OsStr::new("src.txt"),
                INodeNo(1),
                OsStr::new("dst.txt"),
                RenameFlags::empty(),
            )
            .unwrap();
        // FUSE rename returned without blocking on `read` (hydration) or `delete`.
        assert!(source.log.lock().unwrap().is_empty());

        tx.send(()).unwrap();
        shared.shutdown();

        assert_eq!(*source.log.lock().unwrap(), vec!["replace f-dst", "delete f-src"]);
        assert_eq!(source.items.lock().unwrap()["f-dst"].data, b"new content");
        assert!(!source.items.lock().unwrap().contains_key("f-src"));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn background_mutation_failure_reports_refusal_and_reconciles_stale_folder() {
        let source = Arc::new(AsyncMockSource::new());
        source.add("f1", "root", "keep.txt", Some(b"data"));
        *source.fail_move.lock().unwrap() = Some("f1".into());
        let (base, shared) = make_shared("stale-reconcile", source.clone());

        shared
            .rename(
                INodeNo(1),
                OsStr::new("keep.txt"),
                INodeNo(1),
                OsStr::new("renamed.txt"),
                RenameFlags::empty(),
            )
            .unwrap();
        shared.flush_mutations();

        assert!(shared.mutations.is_stale("root"));
        let refused = source.refused.lock().unwrap().clone();
        assert_eq!(
            refused,
            vec![("move".into(), "keep.txt".into(), "server rejected move".into())]
        );
        // Subsequent listing reconciles back to canonical server state (`keep.txt`).
        let names: Vec<String> = shared
            .listing("root")
            .unwrap()
            .entries
            .iter()
            .map(|e| e.name.clone())
            .collect();
        assert_eq!(names, vec!["keep.txt"]);

        shared.shutdown();
        let _ = std::fs::remove_dir_all(&base);
    }

    fn test_entry(id: &str, name: &str, is_folder: bool) -> Entry {
        Entry {
            id: id.into(),
            name: name.into(),
            is_folder,
            size: if is_folder { 0 } else { 10 },
            modified: None,
            version: "v1".into(),
            hash: None,
            shared: false,
            read_only: false,
            locked: false,
            writable: Some(true),
            can_add: true,
            can_edit: true,
            can_delete: true,
        }
    }

    fn new_nodes() -> Nodes {
        let root = Node {
            kind: Kind::Remote(test_entry("root", "", true)),
            parent_id: String::new(),
            lookups: 1,
        };
        Nodes {
            by_key: HashMap::from([(root.key(), 1)]),
            by_ino: HashMap::from([(1, root)]),
            next: 1,
        }
    }

    struct CountingSource {
        root: Entry,
        entries: Vec<Entry>,
        check_create_calls: AtomicUsize,
        check_replace_calls: AtomicUsize,
        check_move_calls: AtomicUsize,
    }

    impl Source for CountingSource {
        fn root_entry(&self) -> Option<Entry> {
            Some(self.root.clone())
        }

        fn children(&self, folder_id: &str) -> Result<Vec<Entry>, String> {
            if folder_id == self.root.id {
                Ok(self.entries.clone())
            } else {
                Ok(Vec::new())
            }
        }

        fn read(&self, _file_id: &str, _offset: u64, _len: u64) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }

        fn check_create(&self, _parent_id: &str, _name: &str) -> Result<(), SourceError> {
            self.check_create_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn check_replace(&self, _id: &str) -> Result<(), SourceError> {
            self.check_replace_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn check_move(&self, _id: &str, _parent_id: &str, _name: &str) -> Result<(), SourceError> {
            self.check_move_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn move_item(&self, _id: &str, _parent_id: &str, _name: &str) -> Result<(), SourceError> {
            Ok(())
        }
    }

    fn make_entry(id: &str, name: &str, is_folder: bool, writable: Option<bool>) -> Entry {
        Entry {
            id: id.into(),
            name: name.into(),
            is_folder,
            size: if is_folder { 0 } else { 128 },
            modified: Some(1_700_000_000),
            version: "v1".into(),
            hash: None,
            shared: false,
            read_only: writable == Some(false),
            locked: false,
            can_add: true,
            can_edit: true,
            can_delete: true,
            writable,
        }
    }

    fn temp_shared(source: Arc<CountingSource>, tag: &str) -> (Arc<Shared>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("bd-fuse-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Cache::open(&dir.join("cache")).unwrap();
        let aside = dir.join("aside");
        std::fs::create_dir_all(&aside).unwrap();
        let shared = Shared::new(source, "root", cache, aside, None);
        (shared, dir)
    }

    #[test]
    fn lookup_and_getattr_skip_write_probes_when_writable_is_precomputed() {
        let mut entries = Vec::with_capacity(1000);
        for i in 0..500 {
            entries.push(make_entry(
                &format!("d-{i}"),
                &format!("dir-{i}"),
                true,
                Some(i % 2 == 0),
            ));
        }
        for i in 0..500 {
            entries.push(make_entry(
                &format!("f-{i}"),
                &format!("file-{i}.txt"),
                false,
                Some(i % 2 == 0),
            ));
        }
        let source = Arc::new(CountingSource {
            root: make_entry("root", "", true, Some(true)),
            entries,
            check_create_calls: AtomicUsize::new(0),
            check_replace_calls: AtomicUsize::new(0),
            check_move_calls: AtomicUsize::new(0),
        });
        let (shared, dir) = temp_shared(source.clone(), "precomputed");

        // Root getattr
        let root_attr = shared.current_attr(INodeNo(1)).unwrap();
        assert_eq!(root_attr.perm, 0o755);

        // Lookup + getattr across all 500 folders and 500 files
        for i in 0..500 {
            let name = format!("dir-{i}");
            let found = shared.find("root", &name).unwrap().unwrap();
            let attr = shared.entry_of("root", &name, found).unwrap();
            let expected_perm = if i % 2 == 0 { 0o755 } else { 0o555 };
            assert_eq!(attr.perm, expected_perm);
            let ga = shared.current_attr(attr.ino).unwrap();
            assert_eq!(ga.perm, expected_perm);
        }
        for i in 0..500 {
            let name = format!("file-{i}.txt");
            let found = shared.find("root", &name).unwrap().unwrap();
            let attr = shared.entry_of("root", &name, found).unwrap();
            let expected_perm = if i % 2 == 0 { 0o644 } else { 0o444 };
            assert_eq!(attr.perm, expected_perm);
            let ga = shared.current_attr(attr.ino).unwrap();
            assert_eq!(ga.perm, expected_perm);
        }

        assert_eq!(source.check_create_calls.load(Ordering::SeqCst), 0);
        assert_eq!(source.check_replace_calls.load(Ordering::SeqCst), 0);
        shared.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_attr_falls_back_to_probes_when_writable_is_none() {
        let source = Arc::new(CountingSource {
            root: make_entry("root", "", true, None),
            entries: vec![
                make_entry("d-1", "Docs", true, None),
                make_entry("f-1", "a.txt", false, None),
            ],
            check_create_calls: AtomicUsize::new(0),
            check_replace_calls: AtomicUsize::new(0),
            check_move_calls: AtomicUsize::new(0),
        });
        let (shared, dir) = temp_shared(source.clone(), "fallback");

        let d_found = shared.find("root", "Docs").unwrap().unwrap();
        let d_attr = shared.entry_of("root", "Docs", d_found).unwrap();
        assert_eq!(d_attr.perm, 0o755);

        let f_found = shared.find("root", "a.txt").unwrap().unwrap();
        let f_attr = shared.entry_of("root", "a.txt", f_found).unwrap();
        assert_eq!(f_attr.perm, 0o644);

        assert_eq!(source.check_create_calls.load(Ordering::SeqCst), 1);
        assert_eq!(source.check_replace_calls.load(Ordering::SeqCst), 1);
        shared.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_clears_precomputed_writable_on_rebound_entry() {
        let source = Arc::new(CountingSource {
            root: make_entry("root", "", true, Some(true)),
            entries: vec![make_entry("f-1", "old.txt", false, Some(true))],
            check_create_calls: AtomicUsize::new(0),
            check_replace_calls: AtomicUsize::new(0),
            check_move_calls: AtomicUsize::new(0),
        });
        let (shared, dir) = temp_shared(source.clone(), "rename");

        let found = shared.find("root", "old.txt").unwrap().unwrap();
        let attr = shared.entry_of("root", "old.txt", found).unwrap();
        shared
            .rename(
                INodeNo(1),
                OsStr::new("old.txt"),
                INodeNo(1),
                OsStr::new("new.txt"),
                RenameFlags::empty(),
            )
            .unwrap();

        let node = shared.node(attr.ino).unwrap();
        match node.kind {
            Kind::Remote(entry) => {
                assert_eq!(entry.name, "new.txt");
                assert_eq!(entry.writable, None);
            }
            Kind::Local { .. } => panic!("expected remote node after rename"),
        }
        shared.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct DummySource {
        entries: Vec<Entry>,
    }

    impl Source for DummySource {
        fn children(&self, _folder_id: &str) -> Result<Vec<Entry>, String> {
            Ok(self.entries.clone())
        }
        fn read(&self, _file_id: &str, _offset: u64, _len: u64) -> Result<Vec<u8>, String> {
            Ok(Vec::new())
        }
        fn check_create(&self, _parent_id: &str, _name: &str) -> Result<(), SourceError> {
            Ok(())
        }
    }

    fn make_traversal_entry(id: &str, name: &str) -> Entry {
        Entry {
            id: id.into(),
            name: name.into(),
            is_folder: false,
            size: 10,
            modified: None,
            version: "v1".into(),
            hash: None,
            shared: false,
            read_only: false,
            locked: false,
            can_add: true,
            can_edit: true,
            can_delete: true,
            writable: Some(true),
        }
    }

    #[test]
    fn nodes_remember_assigns_and_reuses_inodes_and_tracks_lookups() {
        let mut nodes = new_nodes();
        let entry1 = test_entry("f1", "a.txt", false);

        // Remember without lookup: inode allocated, lookups == 0.
        let ino = nodes.remember(Kind::Remote(entry1.clone()), "root", false);
        assert_eq!(ino, 2);
        assert_eq!(nodes.known(&remote_key("f1")), Some(2));
        assert_eq!(nodes.by_ino[&2].lookups, 0);

        // Lookup same key: reuses inode 2, increments lookups, updates entry metadata.
        let mut updated = entry1;
        updated.version = "v2".into();
        let ino_again = nodes.remember(Kind::Remote(updated), "root", true);
        assert_eq!(ino_again, 2);
        assert_eq!(nodes.by_ino[&2].lookups, 1);
        match &nodes.by_ino[&2].kind {
            Kind::Remote(e) => assert_eq!(e.version, "v2"),
            Kind::Local { .. } => panic!("expected Remote"),
        }

        // Local file gets a distinct inode.
        let local_ino = nodes.remember(Kind::Local { name: "new.txt".into() }, "root", true);
        assert_eq!(local_ino, 3);
        assert_eq!(nodes.known(&local_key("root", "new.txt")), Some(3));
    }

    #[test]
    fn nodes_rebind_switches_key_and_preserves_inode_and_lookups() {
        let mut nodes = new_nodes();
        let ino = nodes.remember(
            Kind::Local {
                name: "draft.txt".into(),
            },
            "root",
            true,
        );
        nodes.remember(
            Kind::Local {
                name: "draft.txt".into(),
            },
            "root",
            true,
        );
        assert_eq!(nodes.by_ino[&ino].lookups, 2);

        // After upload, local file is rebound to its remote Entry under the same inode.
        let remote = test_entry("f-uploaded", "draft.txt", false);
        nodes.rebind(ino, Kind::Remote(remote), "root");

        assert!(nodes.known(&local_key("root", "draft.txt")).is_none());
        assert_eq!(nodes.known(&remote_key("f-uploaded")), Some(ino));
        assert_eq!(nodes.by_ino[&ino].lookups, 2);
        assert!(matches!(nodes.by_ino[&ino].kind, Kind::Remote(ref e) if e.id == "f-uploaded"));
    }

    #[test]
    fn nodes_drop_key_and_forget_respect_lookup_counts_and_protect_root() {
        let mut nodes = new_nodes();
        let unlooked = nodes.remember(Kind::Remote(test_entry("f1", "a.txt", false)), "root", false);
        let looked = nodes.remember(Kind::Remote(test_entry("f2", "b.txt", false)), "root", true);
        nodes.remember(Kind::Remote(test_entry("f2", "b.txt", false)), "root", true);

        // Dropping key with 0 lookups removes both by_key and by_ino immediately.
        nodes.drop_key(&remote_key("f1"));
        assert!(nodes.known(&remote_key("f1")).is_none());
        assert!(!nodes.by_ino.contains_key(&unlooked));

        // Dropping key with active lookups removes by_key but retains by_ino until forgotten.
        nodes.drop_key(&remote_key("f2"));
        assert!(nodes.known(&remote_key("f2")).is_none());
        assert!(nodes.by_ino.contains_key(&looked));

        // Partial forget keeps node; forgetting remaining lookups removes it.
        nodes.forget(looked, 1);
        assert_eq!(nodes.by_ino[&looked].lookups, 1);
        nodes.forget(looked, 5); // saturates safely to 0
        assert!(!nodes.by_ino.contains_key(&looked));

        // Root inode 1 is never forgotten.
        nodes.forget(1, 100);
        assert!(nodes.by_ino.contains_key(&1));
    }

    #[test]
    fn encode_and_decode_round_trip_special_characters() {
        for raw in ["root", "ABC!123-def_456", "drive/with spaces%and:colons"] {
            let enc = encode(raw);
            assert!(!enc.contains('/'));
            assert_eq!(decode(&enc).as_deref(), Some(raw));
        }
        assert!(decode("bad%ZZ").is_none());
        assert!(decode("truncated%2").is_none());
    }

    #[test]
    fn local_path_and_listing_reject_unsafe_names() {
        let base = std::env::temp_dir().join(format!("bd-fuse-fs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let source = Arc::new(DummySource {
            entries: vec![
                make_traversal_entry("ok", "safe.txt"),
                make_traversal_entry("bad1", "../../canary.txt"),
                make_traversal_entry("bad2", "..\\canary.txt"),
                make_traversal_entry("bad3", "C:canary.txt"),
                make_traversal_entry("bad4", ".."),
            ],
        });
        let cache = Cache::open(&base.join("cache")).unwrap();
        let shared = Shared::new(source, "root-id", cache, base.join("aside"), None);

        for bad in [
            "",
            ".",
            "..",
            "../../canary.txt",
            "..\\canary.txt",
            "C:canary.txt",
            "a/b",
        ] {
            assert_eq!(shared.local_path("root-id", bad), Err(Errno::EINVAL), "bad: {bad:?}");
            assert!(
                matches!(shared.find("root-id", bad), Err(Errno::EINVAL)),
                "find bad: {bad:?}"
            );
        }
        let ok_path = shared.local_path("root-id", "safe.txt").unwrap();
        assert!(ok_path.starts_with(shared.aside_dir("root-id")));

        let listing = shared.listing("root-id").unwrap();
        let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["safe.txt"]);

        shared.shutdown();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn make_local_creates_private_aside_dir_and_staged_file() {
        use std::os::unix::fs::PermissionsExt as _;

        let parent = std::env::temp_dir().join(format!("bd-fuse-fs-perms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();

        let data = parent.join("folder");
        bd_model::private_fs::create_private_dir_all(&data).unwrap();
        let cache = Cache::open(&data.join("contents")).unwrap();
        let aside = data.join("aside");
        bd_model::private_fs::create_private_dir_all(&aside).unwrap();

        let shared = Shared::new(
            Arc::new(DummySource { entries: Vec::new() }),
            "root",
            cache,
            aside.clone(),
            None,
        );
        let (_parent_id, staged_path, _file, _attr) =
            shared.make_local(INodeNo::ROOT, OsStr::new("draft.txt")).unwrap();

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&parent), 0o755, "parent dir above data must not be modified");
        assert_eq!(mode(&data) & 0o077, 0);
        assert_eq!(mode(&aside) & 0o077, 0);
        assert_eq!(mode(staged_path.parent().unwrap()) & 0o077, 0);
        assert_eq!(mode(&staged_path) & 0o077, 0);

        shared.shutdown();
        let _ = std::fs::remove_dir_all(&parent);
    }
}
