//! Contents of files kept on this computer.
//!
//! One sparse file per OneDrive file, filled a piece at a time as it is
//! read. A file modified here is complete and carries a `.dirty` note until
//! its new content reached OneDrive, so that nothing is lost across a restart.

use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::{FileExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bd_adapter_core::{Entry, Source, CHUNK};

/// Non-hydrating local sync/cache state of an item inside a BetterDrive mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemStatus {
    /// Remote file with no local cached blocks.
    Cloud,
    /// Remote file with local cached content available offline.
    Cached,
    /// New or modified local file waiting to upload to OneDrive.
    Syncing,
    /// Directory inside the synced drive.
    Folder,
    /// Item not found or local-only scratch/excluded file.
    Unknown,
}

impl ItemStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cloud => "cloud",
            Self::Cached => "cached",
            Self::Syncing => "syncing",
            Self::Folder => "folder",
            Self::Unknown => "unknown",
        }
    }
}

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
    pub hash: Option<String>,
    pub size: u64,
    /// Which pieces of `CHUNK` bytes are on disk.
    have: Vec<bool>,
    /// True once all pieces have been verified against `hash` (or no hash is expected).
    verified: bool,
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
    bd_model::private_fs::write_private_atomic_synced(path, data)
}

/// Stable across versions of the program: the cache outlives upgrades.
fn fnv(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3)
    })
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
        self.hash = entry.hash.clone();
        self.size = entry.size;
        self.have = vec![false; pieces(entry.size)];
        self.verified = false;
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

    /// Verifies the full cached file against `self.hash` using constant-memory streaming.
    fn verify_hash(&mut self) -> Result<(), i32> {
        let Some(expected) = self.hash.as_deref().filter(|h| !h.is_empty()) else {
            self.verified = true;
            return Ok(());
        };
        let mut hasher = bd_hash::QuickXor::new();
        let mut buf = [0u8; 32 * 1024];
        let mut offset = 0u64;
        while offset < self.size {
            let take = (self.size - offset).min(buf.len() as u64) as usize;
            self.file.read_exact_at(&mut buf[..take], offset).map_err(io)?;
            hasher.update(&buf[..take]);
            offset += take as u64;
        }
        let actual = hasher.finalize_base64();
        if actual != expected {
            tracing::warn!(
                target: "bd::fuse",
                id = %self.id,
                size = self.size,
                "FUSE cache hash mismatch; invalidating cached pieces"
            );
            self.have.fill(false);
            self.verified = false;
            let _ = std::fs::remove_file(self.meta());
            return Err(libc::EIO);
        }
        self.verified = true;
        Ok(())
    }

    /// Is the whole content on this computer?
    pub fn is_complete(&self) -> bool {
        self.dirty.is_some() || self.have.iter().all(|&have| have)
    }

    fn write_dirty_note(&mut self, how: &Dirty) -> Result<(), i32> {
        let note = format!("{}\n{}\n{}\n{}\n", self.id, how.base, how.parent_id, how.name);
        write_atomic(&self.note(), note.as_bytes()).map_err(io)?;
        let _ = std::fs::remove_file(self.meta());
        self.dirty = Some(how.clone());
        Ok(())
    }

    /// Groups sorted piece indices into contiguous `[start, end)` byte ranges.
    fn piece_ranges(missing: &[usize], file_size: u64) -> Vec<(u64, u64)> {
        let mut ranges = Vec::new();
        let mut i = 0;
        while i < missing.len() {
            let first = missing[i];
            let mut last = first;
            while i + 1 < missing.len() && missing[i + 1] == last + 1 {
                i += 1;
                last = missing[i];
            }
            let start = first as u64 * CHUNK;
            let end = ((last as u64 + 1) * CHUNK).min(file_size);
            if start < end {
                ranges.push((start, end));
            }
            i += 1;
        }
        ranges
    }

    /// Fetches missing pieces determined by `needed` WITHOUT holding `cell`'s
    /// mutex across network I/O, so concurrent readers/writers never stall behind
    /// another thread's download.
    fn fetch_pieces(
        cell: &Mutex<Content>,
        source: &dyn Source,
        needed: impl Fn(&Content) -> Vec<usize>,
    ) -> Result<(), i32> {
        let (id, version, size, missing) = {
            let guard = cell.lock().map_err(|_| libc::EIO)?;
            if guard.dirty.is_some() {
                return Ok(());
            }
            if guard.stale {
                return Err(libc::ESTALE);
            }
            let missing = needed(&guard);
            if missing.is_empty() {
                return Ok(());
            }
            (guard.id.clone(), guard.version.clone(), guard.size, missing)
        };

        for (range_start, range_end) in Self::piece_ranges(&missing, size) {
            let mut errno_err: Option<i32> = None;
            let res = source.read_chunks(&id, range_start, range_end, &mut |offset, data| {
                let expected = CHUNK.min(range_end.saturating_sub(offset));
                if data.len() as u64 != expected {
                    errno_err = Some(libc::EIO);
                    return Err("short chunk read".into());
                }
                let piece = (offset / CHUNK) as usize;
                let mut guard = match cell.lock() {
                    Ok(g) => g,
                    Err(_) => {
                        errno_err = Some(libc::EIO);
                        return Err("poisoned mutex".into());
                    }
                };
                if guard.dirty.is_some() {
                    return Ok(());
                }
                if guard.version != version || guard.size != size {
                    errno_err = Some(libc::ESTALE);
                    return Err("version changed".into());
                }
                if piece < guard.have.len() && !guard.have[piece] {
                    if let Err(e) = guard.file.write_all_at(&data, offset) {
                        errno_err = Some(io(e));
                        return Err("cache write failed".into());
                    }
                    guard.have[piece] = true;
                    if guard.have.iter().all(|&have| have) && !guard.verified {
                        if let Err(e) = guard.verify_hash() {
                            errno_err = Some(e);
                            return Err("hash mismatch".into());
                        }
                    }
                }
                Ok(())
            });
            if res.is_err() {
                return Err(errno_err.unwrap_or(libc::EIO));
            }
        }
        Ok(())
    }

    /// Downloads every piece that is not on disk yet, releasing `cell` during network reads.
    pub fn hydrate_locked(cell: &Mutex<Content>, source: &dyn Source) -> Result<(), i32> {
        Self::fetch_pieces(cell, source, |c| (0..c.have.len()).filter(|&p| !c.have[p]).collect())
    }

    /// Reads `[offset, offset + len)` without holding `cell`'s mutex during network fetches.
    pub fn read_locked(cell: &Mutex<Content>, source: &dyn Source, offset: u64, len: u64) -> Result<Vec<u8>, i32> {
        Self::fetch_pieces(cell, source, |c| {
            let end = c.size.min(offset.saturating_add(len));
            if offset >= end {
                return Vec::new();
            }
            let first = (offset / CHUNK) as usize;
            let last = ((end - 1) / CHUNK) as usize;
            (first..=last.min(c.have.len().saturating_sub(1)))
                .filter(|&p| !c.have[p])
                .collect()
        })?;
        let guard = cell.lock().map_err(|_| libc::EIO)?;
        let end = guard.size.min(offset.saturating_add(len));
        if offset >= end {
            return Ok(Vec::new());
        }
        let mut data = vec![0; (end - offset) as usize];
        guard.file.read_exact_at(&mut data, offset).map_err(io)?;
        Ok(data)
    }

    /// Writes `data` at `offset`, hydrating only missing chunks that remain visible
    /// after the write and releasing `cell`'s mutex during all network reads.
    pub fn write_locked(
        cell: &Mutex<Content>,
        source: &dyn Source,
        offset: u64,
        data: &[u8],
        how: &Dirty,
    ) -> Result<(), i32> {
        let write_start = offset;
        let write_end = offset.saturating_add(data.len() as u64);
        loop {
            let needs_fetch = {
                let mut guard = cell.lock().map_err(|_| libc::EIO)?;
                if guard.dirty.is_some() {
                    guard.file.write_all_at(data, offset).map_err(io)?;
                    guard.size = guard.size.max(write_end);
                    guard.have = vec![true; pieces(guard.size)];
                    guard.wrote = Instant::now();
                    return Ok(());
                }
                if guard.stale {
                    return Err(libc::ESTALE);
                }
                let missing: Vec<usize> = (0..guard.have.len())
                    .filter(|&p| {
                        if guard.have[p] {
                            return false;
                        }
                        let chunk_start = p as u64 * CHUNK;
                        let chunk_end = ((p as u64 + 1) * CHUNK).min(guard.size);
                        // Skip chunks completely overwritten by `[write_start, write_end)`.
                        !(write_start <= chunk_start && write_end >= chunk_end)
                    })
                    .collect();
                if missing.is_empty() {
                    guard.write_dirty_note(how)?;
                    guard.file.write_all_at(data, offset).map_err(io)?;
                    guard.size = guard.size.max(write_end);
                    guard.have = vec![true; pieces(guard.size)];
                    guard.wrote = Instant::now();
                    return Ok(());
                }
                missing
            };
            Self::fetch_pieces(cell, source, move |c| {
                needs_fetch
                    .iter()
                    .copied()
                    .filter(|&p| p < c.have.len() && !c.have[p])
                    .collect()
            })?;
        }
    }

    /// Truncates the file to `size`, hydrating only missing chunks within `[0, size)`
    /// and releasing `cell`'s mutex during all network reads.
    pub fn truncate_locked(cell: &Mutex<Content>, source: &dyn Source, size: u64, how: &Dirty) -> Result<(), i32> {
        loop {
            let needs_fetch = {
                let mut guard = cell.lock().map_err(|_| libc::EIO)?;
                if guard.dirty.is_some() {
                    guard.file.set_len(size).map_err(io)?;
                    guard.size = size;
                    guard.have = vec![true; pieces(size)];
                    guard.wrote = Instant::now();
                    return Ok(());
                }
                if guard.stale {
                    return Err(libc::ESTALE);
                }
                let kept_pieces = pieces(size.min(guard.size));
                let missing: Vec<usize> = (0..kept_pieces.min(guard.have.len()))
                    .filter(|&p| !guard.have[p])
                    .collect();
                if missing.is_empty() {
                    guard.write_dirty_note(how)?;
                    guard.file.set_len(size).map_err(io)?;
                    guard.size = size;
                    guard.have = vec![true; pieces(size)];
                    guard.wrote = Instant::now();
                    return Ok(());
                }
                missing
            };
            Self::fetch_pieces(cell, source, move |c| {
                needs_fetch
                    .iter()
                    .copied()
                    .filter(|&p| p < c.have.len() && !c.have[p])
                    .collect()
            })?;
        }
    }

    pub fn sync_data(&self) {
        let _ = self.file.sync_all();
    }

    /// Takes the content of another file of this computer as a modification.
    pub fn take(&mut self, from: &Path, how: &Dirty) -> Result<(), i32> {
        std::fs::rename(from, &self.path)
            .or_else(|_| bd_model::private_fs::copy_private(from, &self.path).and_then(|_| std::fs::remove_file(from)))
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
        self.hash = entry.hash.clone();
        self.size = self.file.metadata().map(|m| m.len()).unwrap_or(self.size);
        self.have = vec![true; pieces(self.size)];
        self.verified = true;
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

    /// Gives the modified content away and goes back to holding nothing.
    #[cfg(test)]
    pub fn set_aside(&mut self, to: &Path) -> std::io::Result<()> {
        if to.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "unsafe aside path",
            ));
        }
        let Some(file_name) = to.file_name().and_then(|n| n.to_str()) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "unsafe aside filename",
            ));
        };
        if !bd_model::names::is_safe_filename(file_name) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "unsafe aside filename",
            ));
        }
        if let Some(dir) = to.parent() {
            bd_model::private_fs::create_private_dir_all(dir)?;
        }
        std::fs::rename(&self.path, to)?;
        self.file = open(&self.path)?;
        self.dirty = None;
        self.size = 0;
        self.version = String::new();
        self.hash = None;
        self.have = Vec::new();
        self.verified = false;
        let _ = std::fs::remove_file(self.note());
        Ok(())
    }
}

fn open(path: &Path) -> std::io::Result<File> {
    bd_model::private_fs::open_private(path)
}

pub struct Cache {
    dir: PathBuf,
    live: Mutex<HashMap<String, Arc<Mutex<Content>>>>,
}

impl Cache {
    /// Opens the cache and takes back the modifications that were not sent.
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        let started = Instant::now();
        bd_model::private_fs::create_private_dir_all(dir)?;
        let mut live = HashMap::new();
        let mut skipped_dirty = 0u64;
        for file in std::fs::read_dir(dir)?.flatten() {
            let note = file.path();
            if note.extension().is_none_or(|e| e != "dirty") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&note) else {
                skipped_dirty += 1;
                continue;
            };
            let mut lines = text.lines();
            let (Some(id), Some(base), Some(parent_id), Some(name)) =
                (lines.next(), lines.next(), lines.next(), lines.next())
            else {
                skipped_dirty += 1;
                continue;
            };
            let path = note.with_extension("");
            let Ok(file) = open(&path) else {
                skipped_dirty += 1;
                continue;
            };
            let size = file.metadata().map(|m| m.len()).unwrap_or(0);
            let content = Content {
                id: id.to_owned(),
                path,
                file,
                version: base.to_owned(),
                hash: None,
                size,
                have: vec![true; pieces(size)],
                verified: false,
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
        if !live.is_empty() || skipped_dirty > 0 {
            tracing::info!(
                target: "bd::fuse",
                recovered_dirty = live.len(),
                skipped_dirty,
                duration_ms = started.elapsed().as_millis() as u64,
                "FUSE cache opened"
            );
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
                    hash: None,
                    size: 0,
                    have: Vec::new(),
                    verified: false,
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
                    content.hash = entry.hash.clone();
                    content.size = entry.size;
                    content.have = have;
                    content.verified = false;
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
                Arc::ptr_eq(cur, &entry) && cur.try_lock().is_ok_and(|c| c.opens == 0 && c.dirty.is_none())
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

    /// Frees the disk space of one file that is neither open nor waiting to be
    /// sent. Returns bytes freed (0 if online-only, open, or dirty).
    pub fn free_id(&self, id: &str) -> u64 {
        // Hold `live` while checking and unlinking so `Cache::get()` cannot
        // open the file concurrently with its removal.
        let Ok(live) = self.live.lock() else { return 0 };
        if live.contains_key(id) {
            return 0;
        }
        let path = self.dir.join(key(id));
        if path.with_extension("dirty").exists() {
            return 0;
        }
        let Ok(meta) = std::fs::metadata(&path) else { return 0 };
        if std::fs::remove_file(&path).is_ok() {
            let _ = std::fs::remove_file(path.with_extension("meta"));
            meta.blocks() * 512
        } else {
            0
        }
    }

    /// Returns the local cache/sync state of a remote file without opening or
    /// hydrating it.
    pub fn status_of(&self, id: &str) -> ItemStatus {
        let path = self.dir.join(key(id));
        if path.with_extension("dirty").exists() {
            return ItemStatus::Syncing;
        }
        if let Ok(live) = self.live.lock() {
            if let Some(entry) = live.get(id) {
                return match entry.try_lock() {
                    Ok(c) if c.dirty.is_some() => ItemStatus::Syncing,
                    Ok(c) if c.have.iter().any(|&h| h) => ItemStatus::Cached,
                    Ok(_) => ItemStatus::Cloud,
                    // Busy being read/written right now: treat as cached (or syncing if dirty).
                    Err(_) => ItemStatus::Cached,
                };
            }
        }
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.blocks() > 0 || (meta.len() == 0 && path.with_extension("meta").exists()) {
                return ItemStatus::Cached;
            }
        }
        ItemStatus::Cloud
    }

    /// Frees the disk space of every file that is neither open nor waiting
    /// to be sent. Returns files and bytes freed.
    pub fn free(&self) -> (u64, u64) {
        let mut freed = (0, 0);
        let Ok(files) = std::fs::read_dir(&self.dir) else {
            return freed;
        };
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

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

    struct TestSource {
        data: Vec<u8>,
        reads: Mutex<Vec<(u64, u64)>>,
        /// Optional gate: when reading `slow_offset`, notify `started` and wait for `release`.
        slow_offset: Option<u64>,
        started: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<Option<mpsc::Receiver<()>>>,
    }

    impl TestSource {
        fn new(data: Vec<u8>) -> Self {
            Self {
                data,
                reads: Mutex::new(Vec::new()),
                slow_offset: None,
                started: Mutex::new(None),
                release: Mutex::new(None),
            }
        }
    }

    impl Source for TestSource {
        fn children(&self, _folder_id: &str) -> Result<Vec<Entry>, String> {
            Ok(Vec::new())
        }

        fn read(&self, _file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
            self.reads.lock().unwrap().push((offset, len));
            if self.slow_offset == Some(offset) {
                if let Some(tx) = self.started.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if let Some(rx) = self.release.lock().unwrap().take() {
                    let _ = rx.recv_timeout(Duration::from_secs(5));
                }
            }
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

    fn make_sized_entry(id: &str, size: u64) -> Entry {
        entry(id, size, "v1")
    }

    struct MemSource {
        data: HashMap<String, Vec<u8>>,
    }

    impl Source for MemSource {
        fn children(&self, _folder_id: &str) -> Result<Vec<Entry>, String> {
            Ok(Vec::new())
        }
        fn read(&self, file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
            let bytes = self.data.get(file_id).ok_or_else(|| "missing".to_owned())?;
            let start = offset as usize;
            let end = (offset + len) as usize;
            Ok(bytes[start..end].to_vec())
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bd-fuse-cache-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file_entry(id: &str, name: &str, size: u64) -> Entry {
        Entry {
            id: id.into(),
            name: name.into(),
            is_folder: false,
            size,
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

    struct StaticSource(Vec<u8>);

    impl Source for StaticSource {
        fn children(&self, _folder_id: &str) -> Result<Vec<Entry>, String> {
            Ok(Vec::new())
        }
        fn read(&self, _file_id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
            let start = offset as usize;
            let end = (offset + len).min(self.0.len() as u64) as usize;
            Ok(self.0[start..end].to_vec())
        }
    }

    fn make_entry(id: &str, data: &[u8], hash: Option<String>) -> Entry {
        Entry {
            id: id.into(),
            name: "f.bin".into(),
            is_folder: false,
            size: data.len() as u64,
            modified: None,
            version: "v1".into(),
            hash,
            shared: false,
            read_only: false,
            locked: false,
            writable: Some(true),
            can_add: true,
            can_edit: true,
            can_delete: true,
        }
    }

    fn temp_cache(tag: &str) -> (PathBuf, Cache) {
        let dir = std::env::temp_dir().join(format!("bd-fuse-cache-test-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Cache::open(&dir).unwrap();
        (dir, cache)
    }

    #[test]
    fn concurrent_reads_do_not_block_behind_network_fetch_mutex() {
        let (dir, cache) = temp_cache("lockfree-read");
        let size = 3 * CHUNK;
        let data: Vec<u8> = (0..size as usize).map(|i| (i % 251) as u8).collect();
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut src = TestSource::new(data.clone());
        src.slow_offset = Some(0);
        *src.started.lock().unwrap() = Some(started_tx);
        *src.release.lock().unwrap() = Some(release_rx);
        let source = Arc::new(src);

        let content = cache.get(&make_sized_entry("f1", size)).unwrap();
        let content_bg = content.clone();
        let source_bg = source.clone();
        let reader1 = std::thread::spawn(move || Content::read_locked(&content_bg, &*source_bg, 0, 16).unwrap());

        // Wait until reader1 is blocked inside `source.read` for chunk 0.
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Reader 2 must acquire the mutex and complete chunk 2 while reader1 is still in flight.
        let chunk2 = Content::read_locked(&content, &*source, 2 * CHUNK, 16).unwrap();
        assert_eq!(chunk2, &data[2 * CHUNK as usize..2 * CHUNK as usize + 16]);

        release_tx.send(()).unwrap();
        let chunk0 = reader1.join().unwrap();
        assert_eq!(chunk0, &data[..16]);

        let _ = std::fs::remove_dir_all(&dir);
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
            {
                let mut guard = content.lock().unwrap();
                guard.opens += 1;
                assert!(!guard.is_complete());
            }

            // Read only inside chunk 2: chunks 0 and 1 must NOT be fetched.
            let got = Content::read_locked(&content, &source, 2 * CHUNK + 10, 64).unwrap();
            assert_eq!(got, payload[2 * CHUNK as usize + 10..][..64]);
            assert_eq!(source.take_reads(), vec![(2 * CHUNK, 512)]);
            assert!(!content.lock().unwrap().is_complete());
            cache.closed(&e.id);
        }

        // Reopen cache: chunk 2 bitmap is restored from `.meta` so reading it does 0 fetches.
        let cache = Cache::open(&dir).unwrap();
        let content = cache.get(&e).unwrap();
        let got_again = Content::read_locked(&content, &source, 2 * CHUNK + 10, 64).unwrap();
        assert_eq!(got_again, payload[2 * CHUNK as usize + 10..][..64]);
        assert!(source.take_reads().is_empty());

        // Hydrate fetches only the missing chunks (0 and 1).
        Content::hydrate_locked(&content, &source).unwrap();
        assert!(content.lock().unwrap().is_complete());
        assert_eq!(source.take_reads(), vec![(0, CHUNK), (CHUNK, CHUNK)]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn free_id_evicts_single_idle_file_and_leaves_others_untouched() {
        let dir = temp_dir("single");
        let cache = Cache::open(&dir).unwrap();
        let data_a = vec![b'A'; 8192];
        let data_b = vec![b'B'; 8192];
        let src = MemSource {
            data: HashMap::from([("f1".into(), data_a.clone()), ("f2".into(), data_b.clone())]),
        };
        let e1 = file_entry("f1", "a.bin", data_a.len() as u64);
        let e2 = file_entry("f2", "b.bin", data_b.len() as u64);

        assert_eq!(cache.status_of("f1"), ItemStatus::Cloud);
        assert_eq!(cache.status_of("f2"), ItemStatus::Cloud);

        // Hydrate and close both files.
        for e in [&e1, &e2] {
            let c = cache.get(e).unwrap();
            c.lock().unwrap().opens += 1;
            let bytes = Content::read_locked(&c, &src, 0, e.size).unwrap();
            assert_eq!(bytes.len() as u64, e.size);
            cache.closed(&e.id);
        }

        assert_eq!(cache.status_of("f1"), ItemStatus::Cached);
        assert_eq!(cache.status_of("f2"), ItemStatus::Cached);

        // Evict only f1.
        let freed = cache.free_id("f1");
        assert!(freed >= 8192, "expected at least 8192 bytes freed, got {freed}");
        assert_eq!(cache.status_of("f1"), ItemStatus::Cloud);
        assert_eq!(cache.status_of("f2"), ItemStatus::Cached);

        // Evicting f1 again returns 0.
        assert_eq!(cache.free_id("f1"), 0);

        // f1 backing file and .meta sidecar are both gone.
        let p1 = dir.join(key("f1"));
        assert!(!p1.exists());
        assert!(!p1.with_extension("meta").exists());

        // f2 backing file and .meta sidecar remain intact.
        let p2 = dir.join(key("f2"));
        assert!(p2.exists());
        assert!(p2.with_extension("meta").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hydrate_verifies_quick_xor_hash_and_rejects_corrupted_bytes() {
        let dir = std::env::temp_dir().join(format!("bd-fuse-hash-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache = Cache::open(&dir).unwrap();

        let good_data = b"authentic linux fuse content".to_vec();
        let bad_data = b"corrupted linux fuse content".to_vec();
        let expected_hash = bd_hash::hash_bytes(&good_data);

        // Corrupted source bytes must fail hydration with EIO and clear cached pieces.
        let entry_bad = make_entry("BAD", &good_data, Some(expected_hash.clone()));
        let content_bad = cache.get(&entry_bad).unwrap();
        assert_eq!(
            Content::hydrate_locked(&content_bad, &StaticSource(bad_data)),
            Err(libc::EIO)
        );
        assert!(
            !content_bad.lock().unwrap().is_complete(),
            "corrupted file must not stay marked complete"
        );

        // Authentic source bytes must pass hydration.
        let entry_good = make_entry("GOOD", &good_data, Some(expected_hash));
        let content_good = cache.get(&entry_good).unwrap();
        assert_eq!(
            Content::hydrate_locked(&content_good, &StaticSource(good_data.clone())),
            Ok(())
        );
        assert!(content_good.lock().unwrap().is_complete());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncate_hydrates_only_kept_chunks_and_releases_mutex() {
        let (dir, cache) = temp_cache("truncate-min");
        let size = 3 * CHUNK + 100;
        let data: Vec<u8> = (0..size as usize).map(|i| (i % 241) as u8).collect();
        let source = TestSource::new(data.clone());
        let content = cache.get(&make_sized_entry("f-trunc", size)).unwrap();
        let how = Dirty {
            base: "v1".into(),
            parent_id: "root".into(),
            name: "file.bin".into(),
        };

        // Truncate to 512 bytes: only chunk 0 is kept; chunks 1..3 must NOT be downloaded.
        Content::truncate_locked(&content, &source, 512, &how).unwrap();
        let reads = source.reads.lock().unwrap().clone();
        assert_eq!(reads, vec![(0, CHUNK)]);
        let got = Content::read_locked(&content, &source, 0, 1024).unwrap();
        assert_eq!(got, &data[..512]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_skips_completely_overwritten_chunks_and_releases_mutex() {
        let (dir, cache) = temp_cache("write-min");
        let size = 3 * CHUNK;
        let data: Vec<u8> = (0..size as usize).map(|i| (i % 239) as u8).collect();
        let source = TestSource::new(data.clone());
        let content = cache.get(&make_sized_entry("f-write", size)).unwrap();
        let how = Dirty {
            base: "v1".into(),
            parent_id: "root".into(),
            name: "file.bin".into(),
        };

        // Overwrite the entire middle chunk (chunk 1): only chunks 0 and 2 remain visible.
        let replacement = vec![0xAAu8; CHUNK as usize];
        Content::write_locked(&content, &source, CHUNK, &replacement, &how).unwrap();
        let reads = source.reads.lock().unwrap().clone();
        assert_eq!(reads, vec![(0, CHUNK), (2 * CHUNK, CHUNK)]);

        // Verify all three chunks have the expected bytes.
        assert_eq!(Content::read_locked(&content, &source, 0, 16).unwrap(), &data[..16]);
        assert_eq!(
            Content::read_locked(&content, &source, CHUNK, 16).unwrap(),
            &[0xAAu8; 16]
        );
        assert_eq!(
            Content::read_locked(&content, &source, 2 * CHUNK, 16).unwrap(),
            &data[2 * CHUNK as usize..2 * CHUNK as usize + 16]
        );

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
        content.lock().unwrap().opens = 1;
        let _ = Content::read_locked(&content, &source, 0, 16).unwrap();
        let _ = cache.get(&v2).unwrap();
        assert!(content.lock().unwrap().stale);
        assert_eq!(Content::read_locked(&content, &source, CHUNK, 16), Err(libc::ESTALE));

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
            Content::write_locked(&content, &source, 6, b"rust!", &how).unwrap();
            assert!(content.lock().unwrap().dirty.is_some());
            assert_eq!(Content::read_locked(&content, &source, 0, 11).unwrap(), b"hello rust!");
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
        assert_eq!(recovered.lock().unwrap().dirty.as_ref(), Some(&how));
        assert_eq!(
            Content::read_locked(&recovered, &source, 0, 11).unwrap(),
            b"hello rust!"
        );

        // Rebase updates version and dirty.base without clearing dirty state.
        {
            let mut guard = recovered.lock().unwrap();
            let v2 = entry("item-d", 11, "v2");
            guard.rebased(&v2);
            assert_eq!(guard.version, "v2");
            assert_eq!(guard.dirty.as_ref().unwrap().base, "v2");
        }

        // Truncate to 5 bytes updates size.
        Content::truncate_locked(&recovered, &source, 5, &how).unwrap();
        assert_eq!(recovered.lock().unwrap().size, 5);
        assert_eq!(Content::read_locked(&recovered, &source, 0, 10).unwrap(), b"hello");

        // Mark sent clears dirty and persists `.meta`.
        {
            let mut guard = recovered.lock().unwrap();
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

    #[test]
    fn free_id_refuses_open_and_dirty_files() {
        let dir = temp_dir("open-dirty");
        let cache = Cache::open(&dir).unwrap();
        let data = vec![b'X'; 8192];
        let src = MemSource {
            data: HashMap::from([("f-open".into(), data.clone()), ("f-dirty".into(), data.clone())]),
        };
        let e_open = file_entry("f-open", "open.bin", data.len() as u64);
        let e_dirty = file_entry("f-dirty", "dirty.bin", data.len() as u64);

        // Open and hydrate f-open, but do NOT close it.
        {
            let c = cache.get(&e_open).unwrap();
            c.lock().unwrap().opens += 1;
            Content::read_locked(&c, &src, 0, e_open.size).unwrap();
        }
        assert_eq!(cache.status_of("f-open"), ItemStatus::Cached);
        assert_eq!(cache.free_id("f-open"), 0);

        // Modify f-dirty and close it (still dirty, waiting for upload).
        {
            let c = cache.get(&e_dirty).unwrap();
            c.lock().unwrap().opens += 1;
            let how = Dirty {
                base: "v1".into(),
                parent_id: "root".into(),
                name: "dirty.bin".into(),
            };
            Content::write_locked(&c, &src, 0, b"local-edit", &how).unwrap();
            cache.closed("f-dirty");
        }
        assert_eq!(cache.status_of("f-dirty"), ItemStatus::Syncing);
        assert_eq!(cache.free_id("f-dirty"), 0);
        // Dirty content and .dirty sidecar must still exist.
        let p_dirty = dir.join(key("f-dirty"));
        assert!(p_dirty.exists());
        assert!(p_dirty.with_extension("dirty").exists());

        // Closing f-open allows it to be evicted.
        cache.closed("f-open");
        assert!(cache.free_id("f-open") >= 8192);
        assert_eq!(cache.status_of("f-open"), ItemStatus::Cloud);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_aside_rejects_traversal_and_unsafe_filenames() {
        let base = std::env::temp_dir().join(format!("bd-fuse-set-aside-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let cache_dir = base.join("cache");
        let aside_dir = base.join("aside").join("parent");
        let cache = Cache::open(&cache_dir).unwrap();
        let entry = Entry {
            id: "item-1".into(),
            name: "doc.txt".into(),
            is_folder: false,
            size: 5,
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
        };
        let content = cache.get(&entry).unwrap();
        let mut guard = content.lock().unwrap();

        let escape_target = aside_dir.join("../../canary.txt");
        let err = guard.set_aside(&escape_target).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!base.join("canary.txt").exists());

        let drive_target = aside_dir.join("C:canary.txt");
        let err = guard.set_aside(&drive_target).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
        assert!(!drive_target.exists());

        let safe_target = aside_dir.join("doc (conflict).txt");
        guard.set_aside(&safe_target).unwrap();
        assert!(safe_target.exists());

        drop(guard);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cache_dirs_and_files_enforce_private_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let source = StaticSource(vec![b'a'; 16]);
        let parent = std::env::temp_dir().join(format!("bd-fuse-cache-perms-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cache_dir = parent.join("contents");
        let cache = Cache::open(&cache_dir).unwrap();
        assert_eq!(mode(&parent), 0o755, "parent above cache_dir must not be modified");
        assert_eq!(mode(&cache_dir) & 0o077, 0);

        let entry = Entry {
            id: "file-1".into(),
            name: "secret.txt".into(),
            is_folder: false,
            size: 16,
            modified: Some(0),
            version: "v1".into(),
            hash: None,
            shared: false,
            read_only: false,
            locked: false,
            can_add: true,
            can_edit: true,
            can_delete: true,
            writable: Some(true),
        };
        let content = cache.get(&entry).unwrap();
        let _ = Content::read_locked(&content, &source, 0, 16).unwrap();
        {
            let guard = content.lock().unwrap();
            guard.persist();
            assert_eq!(mode(guard.path()) & 0o077, 0, "cached content must be 0600");
            assert_eq!(mode(&guard.meta()) & 0o077, 0, ".meta sidecar must be 0600");
        }
        let dirty = Dirty {
            base: "v1".into(),
            parent_id: "root".into(),
            name: "secret.txt".into(),
        };
        Content::write_locked(&content, &source, 0, b"updated", &dirty).unwrap();
        {
            let mut guard = content.lock().unwrap();
            assert_eq!(mode(&guard.note()) & 0o077, 0, ".dirty sidecar must be 0600");

            let aside_dir = parent.join("aside").join("root");
            let aside_file = aside_dir.join("conflict.txt");
            guard.set_aside(&aside_file).unwrap();
            assert_eq!(mode(&aside_dir) & 0o077, 0, "aside dir must be 0700");
            assert_eq!(mode(&aside_file) & 0o077, 0, "set_aside file must be 0600");
        }

        assert_eq!(mode(&parent), 0o755);
        let _ = std::fs::remove_dir_all(&parent);
    }
}
