//! Local filesystem scanning and rename detection.

use bd_graph::RemoteDrive;
use bd_model::names;
use unicode_normalization::UnicodeNormalization;

use crate::checks;
use crate::engine::Engine;
use crate::fs::{exact_entry_exists, rel_path, stat, Stat, TMP_PREFIX};
use crate::SyncError;

type Result<T> = std::result::Result<T, SyncError>;

impl<R: RemoteDrive> Engine<R> {
    pub(crate) fn scan_local(&mut self) -> Result<()> {
        let started = std::time::Instant::now();
        self.unreadable.clear();
        let scan = self.store.next_scan_id(self.drive)?;
        let root = self.store.local_root(self.drive)?;
        let mut stack = vec![(self.root.clone(), root)];
        let mut in_tx = 0u32;
        let mut entries_seen = 0u64;
        let mut renames = 0u64;
        self.store.begin()?;
        let result = (|| -> Result<()> {
            while let Some((dir, node)) = stack.pop() {
                let listing = if self.simulate_unreadable.contains(&dir) {
                    Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "simulated"))
                } else {
                    std::fs::read_dir(&dir)
                };
                let entries = match listing {
                    Ok(e) => e,
                    // Folder gone during the scan: it will be seen as deleted.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        // The folder exists but does not answer (permissions, timeout of a
                        // network disk or a File Provider). Conclude nothing: everything we
                        // knew in it is kept as is, and the folder is reported.
                        self.unreadable.insert(rel_path(&self.root, &dir), e.to_string());
                        self.store.local_keep_subtree(self.drive, node, scan)?;
                        continue;
                    }
                };
                for entry in entries {
                    let entry = match entry {
                        Ok(e) => e,
                        Err(e) => {
                            self.unreadable.insert(rel_path(&self.root, &dir), e.to_string());
                            self.store.local_keep_subtree(self.drive, node, scan)?;
                            break;
                        }
                    };
                    let Ok(mut name) = entry.file_name().into_string() else {
                        continue;
                    };
                    if self.normalize_names && !unicode_normalization::is_nfc(&name) {
                        name = name.nfc().collect();
                    }
                    if name.starts_with(TMP_PREFIX) {
                        continue;
                    }
                    // Temporary and system files: never sent. Only exception, those
                    // that come from the server and are already synced at this place.
                    if names::is_ignored(&name) {
                        let synced = match self.store.local_child(self.drive, node, &name)? {
                            Some(known) => self.store.synced_by_node(known.node_id)?.is_some(),
                            None => false,
                        };
                        if !synced {
                            continue;
                        }
                    }
                    let entry_path = entry.path();
                    let st = match stat(&entry_path) {
                        Ok(st) => st,
                        // Gone between the listing and the read: will be seen as deleted.
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(e) => {
                            // Unreadable is not deleted: keep what we knew about it.
                            self.unreadable.insert(rel_path(&self.root, &entry_path), e.to_string());
                            if let Some(known) = self.store.local_child(self.drive, node, &name)? {
                                self.store.local_keep_subtree(self.drive, known.node_id, scan)?;
                            }
                            continue;
                        }
                    };
                    if !st.is_regular_or_dir {
                        continue;
                    }
                    let child = match self.renamed_from(node, &name, &st, scan)? {
                        Some(moved) => {
                            renames += 1;
                            moved
                        }
                        None => self.store.local_seen(
                            self.drive,
                            node,
                            &name,
                            st.is_folder,
                            st.size,
                            st.mtime_ns,
                            st.file_id,
                            scan,
                        )?,
                    };
                    entries_seen += 1;
                    if st.is_folder {
                        stack.push((entry_path, child));
                    }
                    in_tx += 1;
                    if in_tx >= 2000 {
                        self.store.commit()?;
                        self.store.begin()?;
                        in_tx = 0;
                    }
                }
            }
            self.store.local_finish_scan(self.drive, scan)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.store.commit()?;
                let duration_ms = started.elapsed().as_millis() as u64;
                if duration_ms >= 250 || !self.unreadable.is_empty() || renames > 0 {
                    tracing::info!(
                        target: "bd::sync",
                        drive_id = self.drive,
                        scan,
                        entries_seen,
                        renames,
                        unreadable = self.unreadable.len(),
                        duration_ms,
                        "scan_local complete"
                    );
                } else {
                    tracing::debug!(
                        target: "bd::sync",
                        drive_id = self.drive,
                        scan,
                        entries_seen,
                        duration_ms,
                        "scan_local complete"
                    );
                }
                Ok(())
            }
            Err(e) => {
                let _ = self.store.rollback();
                tracing::warn!(
                    target: "bd::sync",
                    drive_id = self.drive,
                    scan,
                    duration_ms = started.elapsed().as_millis() as u64,
                    err = %e,
                    "scan_local failed"
                );
                Err(e)
            }
        }
    }

    /// Is an unknown entry at this place a known item, renamed or moved?
    /// Yes if it carries the file identifier of a node that is no longer at
    /// its old place. For a file we also require the same size and date: an
    /// identifier reused by a brand-new file does not pass.
    fn renamed_from(&mut self, parent: i64, name: &str, st: &Stat, scan: i64) -> Result<Option<i64>> {
        if st.file_id == 0 || self.store.local_child(self.drive, parent, name)?.is_some() {
            return Ok(None);
        }
        for cand in self
            .store
            .local_rename_candidates(self.drive, st.file_id, st.is_folder, scan)?
        {
            if !st.is_folder && (cand.size != st.size || cand.mtime_ns != st.mtime_ns) {
                continue;
            }
            // The old place still exists with the same identifier: a hard link, not a rename.
            // On case-insensitive volumes (APFS, NTFS), `stat(old_path)` succeeds after a
            // case-only rename (`Report.docx` -> `report.docx`) with the same inode; verify
            // the directory listing actually contains the exact old filename before treating
            // it as a hard link.
            let old_path = checks::path_of(&self.store, &self.root, cand.node_id)?;
            let still_there =
                stat(&old_path).is_ok_and(|old| old.file_id == st.file_id) && exact_entry_exists(&old_path);
            if still_there {
                continue;
            }
            self.store
                .local_renamed(cand.node_id, parent, name, st.mtime_ns, scan)?;
            return Ok(Some(cand.node_id));
        }
        Ok(None)
    }
}
