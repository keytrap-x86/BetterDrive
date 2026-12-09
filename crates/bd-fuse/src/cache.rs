//! Contents of files kept on this computer.
//!
//! One sparse file per OneDrive file, filled a piece at a time as it is
//! read. A file modified here is complete and carries a `.dirty` note until
//! its new content reached OneDrive, so that nothing is lost across a restart.

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bd_cloudfiles::{Entry, Source, CHUNK};

/// What a modified file needs to be sent, or to be set aside on a conflict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirty {
    /// The version the modification started from.
    pub base: String,
    pub parent_id: String,
    pub name: String,
}

pub struct Content {
    pub id: String,
    path: PathBuf,
    file: File,
    pub version: String,
    pub size: u64,
    /// Which pieces of `CHUNK` bytes are on disk.
    have: Vec<bool>,
    pub dirty: Option<Dirty>,
    /// How many times the file is open in the folder.
    pub opens: u32,
    pub wrote: Instant,
    /// OneDrive holds another version than the one being read: pieces not
    /// yet on disk can no longer be fetched.
    pub stale: bool,
    /// False until `.meta` is loaded or `reset()` has prepared the sparse file
    /// under the per-file `Content` mutex (prevents concurrent `get()` zero-fills).
    initialized: bool,
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    static SERIAL: AtomicU64 = AtomicU64::new(0);
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{serial}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Stable across versions of the program: the cache outlives upgrades.
fn fnv(text: &str) -> u64 {
    text.bytes()
        .fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

fn key(id: &str) -> String {
    let readable: String = id.chars().filter(char::is_ascii_alphanumeric).take(32).collect();
    format!("{readable}-{:016x}", fnv(id))
}

fn pieces(size: u64) -> usize {
    size.div_ceil(CHUNK) as usize
}

fn io(e: std::io::Error) -> i32 {
    e.raw_os_error().unwrap_or(libc::EIO)
}

impl Content {
    fn meta(&self) -> PathBuf {
        self.path.with_extension("meta")
    }

    fn note(&self) -> PathBuf {
        self.path.with_extension("dirty")
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Forgets what is on disk and takes the shape of this version.
    fn reset(&mut self, entry: &Entry) -> std::io::Result<()> {
        self.file.set_len(0)?;
        self.file.set_len(entry.size)?;
        self.version = entry.version.clone();
        self.size = entry.size;
        self.have = vec![false; pieces(entry.size)];
        self.stale = false;
        let _ = std::fs::remove_file(self.meta());
        Ok(())
    }

    /// Remembers which pieces are on disk for the next run.
    pub fn persist(&self) {
        if self.dirty.is_some() {
            return;
        }
        let map: String = self.have.iter().map(|&h| if h { '1' } else { '0' }).collect();
        let data = format!("{}\n{}\n{map}\n", self.version, self.size);
        let _ = write_atomic(&self.meta(), data.as_bytes());
    }

    fn fetch(&mut self, source: &dyn Source, piece: usize) -> Result<(), i32> {
        if self.have[piece] {
            return Ok(());
        }
        if self.stale {
            return Err(libc::ESTALE);
        }
        let start = piece as u64 * CHUNK;
        let len = CHUNK.min(self.size - start);
        let data = source.read(&self.id, start, len).map_err(|_| libc::EIO)?;
        if data.len() as u64 != len {
            return Err(libc::EIO);
        }
        self.file.write_all_at(&data, start).map_err(io)?;
        self.have[piece] = true;
        Ok(())
    }

    /// Is the whole content on this computer?
    pub fn is_complete(&self) -> bool {
        self.dirty.is_some() || self.have.iter().all(|&have| have)
    }

    /// Downloads every piece that is not on disk yet.
    pub fn hydrate(&mut self, source: &dyn Source) -> Result<(), i32> {
        if self.dirty.is_some() {
            return Ok(());
        }
        for piece in 0..self.have.len() {
            self.fetch(source, piece)?;
        }
        Ok(())
    }

    pub fn read(&mut self, source: &dyn Source, offset: u64, len: u64) -> Result<Vec<u8>, i32> {
        let end = self.size.min(offset.saturating_add(len));
        if offset >= end {
            return Ok(Vec::new());
        }
        if self.dirty.is_none() {
            for piece in (offset / CHUNK) as usize..=((end - 1) / CHUNK) as usize {
                self.fetch(source, piece)?;
            }
        }
        let mut data = vec![0; (end - offset) as usize];
        self.file.read_exact_at(&mut data, offset).map_err(io)?;
        Ok(data)
    }

    fn mark_dirty(&mut self, source: &dyn Source, keep: bool, how: &Dirty) -> Result<(), i32> {
        if self.dirty.is_none() {
            if keep {
                self.hydrate(source)?;
            }
            let note = format!("{}\n{}\n{}\n{}\n", self.id, how.base, how.parent_id, how.name);
            write_atomic(&self.note(), note.as_bytes()).map_err(io)?;
            let _ = std::fs::remove_file(self.meta());
            self.dirty = Some(how.clone());
        }
        self.wrote = Instant::now();
        Ok(())
    }

    pub fn write(&mut self, source: &dyn Source, offset: u64, data: &[u8], how: &Dirty) -> Result<(), i32> {
        self.mark_dirty(source, true, how)?;
        self.file.write_all_at(data, offset).map_err(io)?;
        self.size = self.size.max(offset + data.len() as u64);
        Ok(())
    }

    pub fn truncate(&mut self, source: &dyn Source, size: u64, how: &Dirty) -> Result<(), i32> {
        self.mark_dirty(source, size > 0, how)?;
        self.file.set_len(size).map_err(io)?;
        self.size = size;
        Ok(())
    }

    pub fn sync_data(&self) {
        let _ = self.file.sync_all();
    }

    /// Takes the content of another file of this computer as a modification.
    pub fn take(&mut self, from: &Path, how: &Dirty) -> Result<(), i32> {
        std::fs::rename(from, &self.path)
            .or_else(|_| std::fs::copy(from, &self.path).and_then(|_| std::fs::remove_file(from)))
            .map_err(io)?;
        self.file = open(&self.path).map_err(io)?;
        let _ = self.file.sync_all();
        self.size = self.file.metadata().map_err(io)?.len();
        self.have = vec![true; pieces(self.size)];
        let note = format!("{}\n{}\n{}\n{}\n", self.id, how.base, how.parent_id, how.name);
        write_atomic(&self.note(), note.as_bytes()).map_err(io)?;
        let _ = std::fs::remove_file(self.meta());
        self.dirty = Some(how.clone());
        self.wrote = Instant::now();
        self.initialized = true;
        Ok(())
    }

    /// The modification reached OneDrive as this version.
    pub fn sent(&mut self, entry: &Entry) {
        self.version = entry.version.clone();
        self.size = self.file.metadata().map(|m| m.len()).unwrap_or(self.size);
        self.have = vec![true; pieces(self.size)];
        self.dirty = None;
        self.stale = false;
        let _ = std::fs::remove_file(self.note());
        self.persist();
    }

    /// A prior upload reached OneDrive as `entry`, while newer local edits are
    /// still dirty: advance `version` and `dirty.base` so the next upload applies
    /// cleanly on top of `entry` instead of falsely conflicting.
    pub fn rebased(&mut self, entry: &Entry) {
        self.version = entry.version.clone();
        self.stale = false;
        if let Some(how) = &mut self.dirty {
            how.base = entry.version.clone();
            let note = format!("{}\n{}\n{}\n{}\n", self.id, how.base, how.parent_id, how.name);
            let _ = write_atomic(&self.note(), note.as_bytes());
        }
    }

    /// Gives the modified content away (to be kept beside the file after a
    /// conflict) and goes back to holding nothing.
    pub fn set_aside(&mut self, to: &Path) -> std::io::Result<()> {
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::rename(&self.path, to)?;
        self.file = open(&self.path)?;
        self.dirty = None;
        self.size = 0;
        self.version = String::new();
        self.have = Vec::new();
        let _ = std::fs::remove_file(self.note());
        Ok(())
    }
}

fn open(path: &Path) -> std::io::Result<File> {
    File::options().read(true).write(true).create(true).truncate(false).open(path)
}

pub struct Cache {
    dir: PathBuf,
    live: Mutex<HashMap<String, Arc<Mutex<Content>>>>,
}

impl Cache {
    /// Opens the cache and takes back the modifications that were not sent.
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let mut live = HashMap::new();
        for file in std::fs::read_dir(dir)?.flatten() {
            let note = file.path();
            if note.extension().is_none_or(|e| e != "dirty") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&note) else { continue };
            let mut lines = text.lines();
            let (Some(id), Some(base), Some(parent_id), Some(name)) =
                (lines.next(), lines.next(), lines.next(), lines.next())
            else {
                continue;
            };
            let path = note.with_extension("");
            let Ok(file) = open(&path) else { continue };
            let size = file.metadata().map(|m| m.len()).unwrap_or(0);
            let content = Content {
                id: id.to_owned(),
                path,
                file,
                version: base.to_owned(),
                size,
                have: vec![true; pieces(size)],
                dirty: Some(Dirty {
                    base: base.to_owned(),
                    parent_id: parent_id.to_owned(),
                    name: name.to_owned(),
                }),
                opens: 0,
                wrote: Instant::now(),
                stale: false,
                initialized: true,
            };
            live.insert(id.to_owned(), Arc::new(Mutex::new(content)));
        }
        Ok(Self {
            dir: dir.to_owned(),
            live: Mutex::new(live),
        })
    }

    /// The content of this file, in step with the version OneDrive holds
    /// unless it is modified here or being read.
    pub fn get(&self, entry: &Entry) -> Result<Arc<Mutex<Content>>, i32> {
        // Insert a shared `Arc<Mutex<Content>>` into `self.live` BEFORE initializing
        // the backing sparse file, so concurrent callers serialize on the per-file mutex
        // instead of racing on `set_len(0)` outside `self.live`.
        let found = {
            let mut live = self.live.lock().map_err(|_| libc::EIO)?;
            if let Some(existing) = live.get(&entry.id) {
                existing.clone()
            } else {
                let path = self.dir.join(key(&entry.id));
                let file = open(&path).map_err(io)?;
                let content = Arc::new(Mutex::new(Content {
                    id: entry.id.clone(),
                    path,
                    file,
                    version: String::new(),
                    size: 0,
                    have: Vec::new(),
                    dirty: None,
                    opens: 0,
                    wrote: Instant::now(),
                    stale: false,
                    initialized: false,
                }));
                live.insert(entry.id.clone(), content.clone());
                content
            }
        };
        let mut content = found.lock().map_err(|_| libc::EIO)?;
        if !content.initialized {
            let known = std::fs::read_to_string(content.meta()).ok().and_then(|text| {
                let mut lines = text.lines();
                let version = lines.next()?;
                let size: u64 = lines.next()?.parse().ok()?;
                let have: Vec<bool> = lines.next().unwrap_or("").chars().map(|c| c == '1').collect();
                (version == entry.version && size == entry.size && have.len() == pieces(size)).then_some(have)
            });
            match known {
                Some(have) if content.file.metadata().map_err(io)?.len() == entry.size => {
                    content.version = entry.version.clone();
                    content.size = entry.size;
                    content.have = have;
                }
                _ => content.reset(entry).map_err(io)?,
            }
            content.initialized = true;
        } else if content.dirty.is_none() && content.version != entry.version {
            if content.opens == 0 {
                content.reset(entry).map_err(io)?;
            } else {
                content.stale = true;
            }
        }
        drop(content);
        Ok(found)
    }

    /// Size and date of this file if it is modified here. Never waits for
    /// the file itself, which may be busy being sent.
    pub fn modified(&self, id: &str) -> Option<(u64, Option<std::time::SystemTime>)> {
        if !self.live.lock().ok()?.contains_key(id) {
            return None;
        }
        let path = self.dir.join(key(id));
        if !path.with_extension("dirty").exists() {
            return None;
        }
        let meta = std::fs::metadata(path).ok()?;
        Some((meta.len(), meta.modified().ok()))
    }

    /// Called when a file handle is closed (`opens` was previously incremented):
    /// decrements `opens`, persists metadata, and evicts from `live` if idle.
    pub fn closed(&self, id: &str) {
        self.release_entry(id, true);
    }

    /// Evicts an idle, clean entry from `live` without touching `opens`.
    /// Call after `get()` paths that never incremented `opens` (e.g. `send_modified`, `rename`, `resize`).
    pub fn evict_if_idle(&self, id: &str) {
        self.release_entry(id, false);
    }

    fn release_entry(&self, id: &str, decrement_opens: bool) {
        let found = {
            let Ok(live) = self.live.lock() else { return };
            live.get(id).cloned()
        };
        let Some(entry) = found else { return };
        let idle = {
            let Ok(mut content) = entry.lock() else { return };
            if decrement_opens {
                content.opens = content.opens.saturating_sub(1);
            }
            if content.initialized {
                content.persist();
            }
            content.opens == 0 && content.dirty.is_none()
        };
        if idle {
            let Ok(mut live) = self.live.lock() else { return };
            let still_idle = live.get(id).is_some_and(|cur| {
                Arc::ptr_eq(cur, &entry)
                    && cur
                        .try_lock()
                        .is_ok_and(|c| c.opens == 0 && c.dirty.is_none())
            });
            if still_idle {
                live.remove(id);
            }
        }
    }

    /// The files modified here whose content has not reached OneDrive.
    pub fn dirty(&self) -> Vec<Arc<Mutex<Content>>> {
        // Snapshot values and drop `live` BEFORE touching any per-file `Content` lock.
        let all: Vec<Arc<Mutex<Content>>> = {
            let Ok(live) = self.live.lock() else { return Vec::new() };
            live.values().cloned().collect()
        };
        all.into_iter()
            .filter(|content| content.try_lock().is_ok_and(|c| c.dirty.is_some()))
            .collect()
    }

    /// Drops what is kept of a file that no longer exists.
    pub fn forget(&self, id: &str) {
        if let Ok(mut live) = self.live.lock() {
            live.remove(id);
        }
        let path = self.dir.join(key(id));
        for path in [path.with_extension("meta"), path.with_extension("dirty"), path] {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Frees the disk space of every file that is neither open nor waiting
    /// to be sent. Returns files and bytes freed.
    pub fn free(&self) -> (u64, u64) {
        let mut freed = (0, 0);
        let Ok(files) = std::fs::read_dir(&self.dir) else { return freed };
        let paths: Vec<PathBuf> = files.flatten().map(|f| f.path()).collect();
        // Hold `live` while checking and unlinking idle files so `Cache::get()`
        // cannot open a file concurrently with its removal.
        let Ok(live) = self.live.lock() else { return freed };
        let busy: std::collections::HashSet<PathBuf> = live.keys().map(|id| self.dir.join(key(id))).collect();
        for path in paths {
            if path.extension().is_some() || busy.contains(&path) || path.with_extension("dirty").exists() {
                continue;
            }
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            if std::fs::remove_file(&path).is_ok() {
                let _ = std::fs::remove_file(path.with_extension("meta"));
                if meta.blocks() > 0 {
                    freed.0 += 1;
                    freed.1 += meta.blocks() * 512;
                }
            }
        }
        freed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct MockSource {
        data: Vec<u8>,
        reads: Mutex<Vec<(u64, u64)>>,
    }

    impl MockSource {
        fn new(data: Vec<u8>) -> Self {
            Self {
                data,
                reads: Mutex::new(Vec::new()),
            }
        }

        fn take_reads(&self) -> Vec<(u64, u64)> {
            std::mem::take(&mut *self.reads.lock().unwrap())
        }
    }

    impl Source for MockSource {
        fn children(&self, _folder_id: &str) -> Result<Vec<Entry>, String> {
            Ok(Vec::new())
        }

        fn read(&self, _file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
            self.reads.lock().unwrap().push((offset, len));
            let end = (offset + len).min(self.data.len() as u64);
            Ok(self.data[offset as usize..end as usize].to_vec())
        }
    }

    fn temp_cache_dir(label: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("bd-fuse-cache-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn entry(id: &str, size: u64, version: &str) -> Entry {
        Entry {
            id: id.into(),
            name: "file.bin".into(),
            is_folder: false,
            size,
            modified: None,
            version: version.into(),
            shared: false,
            read_only: false,
            locked: false,
            can_add: true,
            can_edit: true,
            can_delete: true,
        }
    }

    #[test]
    fn sparse_read_fetches_only_needed_chunk_and_persists_meta_across_reopen() {
        let dir = temp_cache_dir("sparse");
        let total = 2 * CHUNK as usize + 512;
        let payload: Vec<u8> = (0..total).map(|i| (i % 251) as u8).collect();
        let source = MockSource::new(payload.clone());
        let e = entry("item-1", total as u64, "v1");

        {
            let cache = Cache::open(&dir).unwrap();
            let content = cache.get(&e).unwrap();
            let mut guard = content.lock().unwrap();
            guard.opens += 1;
            assert!(!guard.is_complete());

            // Read only inside chunk 2: chunks 0 and 1 must NOT be fetched.
            let got = guard.read(&source, 2 * CHUNK + 10, 64).unwrap();
            assert_eq!(got, payload[2 * CHUNK as usize + 10..][..64]);
            assert_eq!(source.take_reads(), vec![(2 * CHUNK, 512)]);
            assert!(!guard.is_complete());
            drop(guard);
            cache.closed(&e.id);
        }

        // Reopen cache: chunk 2 bitmap is restored from `.meta` so reading it does 0 fetches.
        let cache = Cache::open(&dir).unwrap();
        let content = cache.get(&e).unwrap();
        let mut guard = content.lock().unwrap();
        let got_again = guard.read(&source, 2 * CHUNK + 10, 64).unwrap();
        assert_eq!(got_again, payload[2 * CHUNK as usize + 10..][..64]);
        assert!(source.take_reads().is_empty());

        // Hydrate fetches only the missing chunks (0 and 1).
        guard.hydrate(&source).unwrap();
        assert!(guard.is_complete());
        assert_eq!(source.take_reads(), vec![(0, CHUNK), (CHUNK, CHUNK)]);
        drop(guard);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_change_resets_idle_file_and_marks_open_file_stale() {
        let dir = temp_cache_dir("version");
        let source = MockSource::new(vec![b'A'; 2 * CHUNK as usize]);
        let cache = Cache::open(&dir).unwrap();
        let v1 = entry("item-v", 2 * CHUNK, "v1");
        let v2 = entry("item-v", 2 * CHUNK, "v2");

        // Open file + version change => stale, unfetched chunk returns ESTALE.
        let content = cache.get(&v1).unwrap();
        {
            let mut guard = content.lock().unwrap();
            guard.opens = 1;
            let _ = guard.read(&source, 0, 16).unwrap();
        }
        let _ = cache.get(&v2).unwrap();
        {
            let mut guard = content.lock().unwrap();
            assert!(guard.stale);
            assert_eq!(guard.read(&source, CHUNK, 16), Err(libc::ESTALE));
        }

        // Closing evicts idle handle; next get with v2 resets cleanly.
        cache.closed(&v1.id);
        let fresh = cache.get(&v2).unwrap();
        let guard = fresh.lock().unwrap();
        assert!(!guard.stale);
        assert_eq!(guard.version, "v2");
        drop(guard);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dirty_write_truncate_rebase_sent_recovery_and_set_aside() {
        let dir = temp_cache_dir("dirty");
        let source = MockSource::new(b"hello world".to_vec());
        let e = entry("item-d", 11, "v1");
        let how = Dirty {
            base: "v1".into(),
            parent_id: "root".into(),
            name: "file.txt".into(),
        };

        {
            let cache = Cache::open(&dir).unwrap();
            let content = cache.get(&e).unwrap();
            let mut guard = content.lock().unwrap();
            guard.write(&source, 6, b"rust!", &how).unwrap();
            assert!(guard.dirty.is_some());
            assert_eq!(guard.read(&source, 0, 11).unwrap(), b"hello rust!");
            drop(guard);
            assert!(cache.modified(&e.id).is_some());
            assert_eq!(cache.dirty().len(), 1);
            // Closing a dirty file must NOT evict it from `live`.
            cache.evict_if_idle(&e.id);
            assert_eq!(cache.dirty().len(), 1);
        }

        // Reopen cache: dirty modification is recovered from `.dirty` note.
        let cache = Cache::open(&dir).unwrap();
        assert_eq!(cache.dirty().len(), 1);
        let recovered = cache.get(&e).unwrap();
        {
            let mut guard = recovered.lock().unwrap();
            assert_eq!(guard.dirty.as_ref(), Some(&how));
            assert_eq!(guard.read(&source, 0, 11).unwrap(), b"hello rust!");

            // Rebase updates version and dirty.base without clearing dirty state.
            let v2 = entry("item-d", 11, "v2");
            guard.rebased(&v2);
            assert_eq!(guard.version, "v2");
            assert_eq!(guard.dirty.as_ref().unwrap().base, "v2");

            // Truncate to 5 bytes updates size.
            guard.truncate(&source, 5, &how).unwrap();
            assert_eq!(guard.size, 5);
            assert_eq!(guard.read(&source, 0, 10).unwrap(), b"hello");

            // Mark sent clears dirty and persists `.meta`.
            let v3 = entry("item-d", 5, "v3");
            guard.sent(&v3);
            assert!(guard.dirty.is_none());
            assert_eq!(guard.version, "v3");
        }
        assert!(cache.modified(&e.id).is_none());
        assert!(cache.dirty().is_empty());

        // `take` adopts an external file and `set_aside` moves it to conflict path.
        let staged = dir.join("staged.tmp");
        std::fs::write(&staged, b"from temp").unwrap();
        let aside_target = dir.join("aside").join("conflict.txt");
        {
            let mut guard = recovered.lock().unwrap();
            guard.take(&staged, &how).unwrap();
            assert_eq!(guard.size, 9);
            assert!(guard.dirty.is_some());
            guard.set_aside(&aside_target).unwrap();
            assert!(guard.dirty.is_none());
            assert_eq!(guard.size, 0);
        }
        assert_eq!(std::fs::read(&aside_target).unwrap(), b"from temp");

        // `forget` and `free` remove idle cached files.
        cache.evict_if_idle(&e.id);
        let _ = cache.free();
        cache.forget(&e.id);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
