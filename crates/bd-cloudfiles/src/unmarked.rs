//! A plain file can be a safe-save replacement, or a completely unrelated
//! file found at an existing OneDrive path after a restart or an import.

use std::io::Read as _;
use std::path::Path;

use bd_model::names::{check_name, computer_name, conflict_name};

use crate::swap_bases::SwapBase;
use crate::{chunks, Entry, ReplaceOutcome, Source, SourceError, CHUNK};

/// An unreadable file isn't evidence of a conflict. Let the caller retry it.
pub(crate) fn matches_content(path: &Path, len: u64, server: &Entry) -> std::io::Result<bool> {
    if len != server.size {
        return Ok(false);
    }
    if len == 0 {
        return Ok(true);
    }
    let expected = server
        .hash
        .as_deref()
        .filter(|h| !h.is_empty())
        .unwrap_or(&server.version);
    Ok(!expected.is_empty() && bd_hash::hash_file(path)? == expected)
}

fn local_error(e: std::io::Error) -> SourceError {
    SourceError::new("local_file_changed", e.to_string(), true)
}

/// Compare against live bytes without hydrating a placeholder. This is only
/// needed when the catalog has no hash or when reusing an earlier upload.
fn remote_matches(source: &dyn Source, path: &Path, entry: &Entry) -> Result<bool, SourceError> {
    let mut local = std::fs::File::open(path).map_err(local_error)?;
    let mut buf = vec![0u8; entry.size.min(CHUNK) as usize];
    for (offset, len) in chunks(0, entry.size) {
        let bytes = source.read(&entry.id, offset, len).map_err(SourceError::passing)?;
        let block = &mut buf[..len as usize];
        if bytes.len() != block.len() {
            return Err(SourceError::passing("OneDrive file size changed during comparison"));
        }
        local.read_exact(block).map_err(local_error)?;
        if bytes != block {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A local sibling with unsent edits must keep its name and its own bytes.
fn can_reuse_copy(source: &dyn Source, path: &Path, len: u64, copy: &Entry) -> Result<bool, SourceError> {
    if copy.is_folder || copy.size != len {
        return Ok(false);
    }
    if copy.hash.as_deref().is_some_and(|h| !h.is_empty()) && !matches_content(path, len, copy).map_err(local_error)? {
        return Ok(false);
    }
    let sibling = path.with_file_name(&copy.name);
    match sibling.symlink_metadata() {
        Ok(meta) if !meta.is_file() || meta.len() != len => return Ok(false),
        Ok(_) => {
            #[cfg(windows)]
            if let Some(info) = crate::windows::placeholder_info(&sibling) {
                if !info.is_in_sync() || crate::read_mark(info.blob()) != Some((&copy.id, &copy.version)) {
                    return Ok(false);
                }
                return remote_matches(source, path, copy);
            }
            if !matches_content(&sibling, len, copy).map_err(local_error)? {
                return Ok(false);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(local_error(e)),
    }
    remote_matches(source, path, copy)
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UnmarkedResult {
    Adopt(Entry),
    Uploaded(Entry),
    Conflicted { server: Entry, conflict: Entry },
}

/// Only a recorded base for this very item authorizes a replacement. The
/// current catalog version says nothing about which bytes the user edited.
pub(crate) fn resolve_existing(
    source: &dyn Source,
    parent_id: &str,
    path: &Path,
    len: u64,
    server: Entry,
    base: Option<SwapBase>,
) -> Result<UnmarkedResult, SourceError> {
    if matches_content(path, len, &server).map_err(local_error)? {
        return Ok(UnmarkedResult::Adopt(server));
    }
    if let Some(base) = base.filter(|b| b.id == server.id && !b.base_version.is_empty()) {
        return source
            .replace(&base.id, &base.base_version, path)
            .map(|result| match result {
                ReplaceOutcome::Replaced(entry) => UnmarkedResult::Uploaded(entry),
                ReplaceOutcome::Conflicted { server, conflict } => UnmarkedResult::Conflicted { server, conflict },
            });
    }

    // A different filename must not bypass exclusions, locks, or the write
    // scope of the original file. The parent must also allow new files.
    source.check_replace(&server.id)?;
    // On drives without a QuickXorHash the version can be an opaque eTag.
    // Don't generate conflict copies of identical files on first import.
    if len == server.size && server.hash.as_deref().is_none_or(str::is_empty) && remote_matches(source, path, &server)?
    {
        return Ok(UnmarkedResult::Adopt(server));
    }
    let label = computer_name();
    for n in 1..=1000 {
        let name = conflict_name(&server.name, &label, n);
        if let Some(problem) = check_name(&name) {
            return Err(SourceError::new("bad_name", problem.to_string(), false));
        }
        match source.check_create(parent_id, &name) {
            // A previous attempt may have finished the upload just before
            // Windows refused conversion or the process exited.
            Err(e) if e.code == "name_taken" => {
                if let Some(copy) = source.child(parent_id, &name).map_err(SourceError::passing)? {
                    if copy.id != server.id && copy.name == name && can_reuse_copy(source, path, len, &copy)? {
                        return Ok(UnmarkedResult::Conflicted { server, conflict: copy });
                    }
                }
                continue;
            }
            Err(e) => return Err(e),
            Ok(()) => {}
        }
        // Leave room for the conflict placeholder without displacing an
        // unsent local file, even one that OneDrive doesn't know about yet.
        match path.with_file_name(&name).symlink_metadata() {
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(SourceError::new("internal", e.to_string(), true)),
        }
        // The name can be taken between the check and the create. Only
        // create_file's non-overwriting contract decides who got it.
        match source.create_file(parent_id, &name, path) {
            Ok(conflict) => return Ok(UnmarkedResult::Conflicted { server, conflict }),
            Err(e) if e.code == "name_taken" => continue,
            Err(e) => return Err(e),
        }
    }
    Err(SourceError::new(
        "name_taken",
        "no free name for a conflict copy. Rename the local file and try again",
        false,
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    const NAME: &str = "TBSettings.db";

    fn file(id: &str, name: &str, bytes: &[u8]) -> Entry {
        Entry {
            id: id.into(),
            name: name.into(),
            size: bytes.len() as u64,
            hash: Some(bd_hash::hash_bytes(bytes)),
            version: "live-version".into(),
            is_folder: false,
            modified: None,
            shared: false,
            read_only: false,
            locked: false,
            can_add: true,
            can_edit: true,
            can_delete: true,
            writable: Some(true),
        }
    }

    #[derive(Default)]
    struct Files {
        original_error: Option<SourceError>,
        create_error: Option<SourceError>,
        upload_error: Mutex<Option<SourceError>>,
        live: Option<Vec<u8>>,
        created: Mutex<Vec<(String, Vec<u8>)>>,
        replaced: Mutex<Vec<(String, String)>>,
    }

    impl Source for Files {
        fn children(&self, _: &str) -> Result<Vec<Entry>, String> {
            panic!("a collision must not trigger a directory scan")
        }

        fn child(&self, parent_id: &str, name: &str) -> Result<Option<Entry>, String> {
            assert_eq!(parent_id, "fsc");
            Ok(self
                .created
                .lock()
                .unwrap()
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, bytes)| file("copy", name, bytes)))
        }

        fn read(&self, id: &str, offset: u64, len: u64) -> Result<Vec<u8>, String> {
            assert!(len <= CHUNK);
            assert!(matches!(id, "original" | "copy"));
            let bytes = self.live.as_ref().expect("unexpected remote read");
            Ok(bytes[offset as usize..bytes.len().min((offset + len) as usize)].to_vec())
        }

        fn check_replace(&self, id: &str) -> Result<(), SourceError> {
            assert_eq!(id, "original");
            self.original_error.clone().map_or(Ok(()), Err)
        }

        fn check_create(&self, parent_id: &str, name: &str) -> Result<(), SourceError> {
            assert_eq!(parent_id, "fsc");
            assert_ne!(name, NAME);
            if self.child(parent_id, name).unwrap().is_some() {
                return Err(SourceError::new("name_taken", "exists", false));
            }
            self.create_error.clone().map_or(Ok(()), Err)
        }

        fn create_file(&self, parent_id: &str, name: &str, content: &Path) -> Result<Entry, SourceError> {
            assert_eq!(parent_id, "fsc");
            assert_ne!(name, NAME);
            if let Some(err) = self.upload_error.lock().unwrap().take() {
                return Err(err);
            }
            let bytes = std::fs::read(content).unwrap();
            let copy = file("copy", name, &bytes);
            self.created.lock().unwrap().push((name.to_owned(), bytes));
            Ok(copy)
        }

        fn replace(&self, id: &str, base: &str, content: &Path) -> Result<ReplaceOutcome, SourceError> {
            self.replaced.lock().unwrap().push((id.into(), base.into()));
            Ok(ReplaceOutcome::Replaced(file(
                id,
                NAME,
                &std::fs::read(content).unwrap(),
            )))
        }
    }

    fn base(id: &str, version: &str) -> Option<SwapBase> {
        Some(SwapBase {
            id: id.into(),
            base_version: version.into(),
        })
    }

    #[test]
    fn missing_empty_or_unrelated_base_preserves_both_versions_even_at_equal_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NAME);
        std::fs::write(&path, b"local").unwrap();
        let server = file("original", NAME, b"cloud");
        let name = conflict_name(NAME, &computer_name(), 1);
        for base in [None, base("original", ""), base("other-id", "live-version")] {
            let source = Files::default();
            let result = resolve_existing(&source, "fsc", &path, 5, server.clone(), base).unwrap();
            assert_eq!(
                result,
                UnmarkedResult::Conflicted {
                    server: server.clone(),
                    conflict: file("copy", &name, b"local"),
                }
            );
            assert_eq!(*source.created.lock().unwrap(), [(name.clone(), b"local".to_vec())]);
            assert!(source.replaced.lock().unwrap().is_empty());
            assert_eq!(std::fs::read(&path).unwrap(), b"local");
        }
    }

    #[test]
    fn identical_content_is_adopted_and_unreadable_content_retried_without_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NAME);
        let source = Files::default();
        let mut server = file("original", NAME, b"cloud");
        let error = resolve_existing(&source, "fsc", &path, 5, server.clone(), None).unwrap_err();
        assert!(error.passing);
        std::fs::write(&path, b"cloud").unwrap();
        let mut legacy = server.clone();
        legacy.version = legacy.hash.take().unwrap();
        for server in [server.clone(), legacy] {
            assert_eq!(
                resolve_existing(&source, "fsc", &path, 5, server.clone(), None).unwrap(),
                UnmarkedResult::Adopt(server.clone()),
            );
        }
        std::fs::write(&path, []).unwrap();
        server.size = 0;
        server.hash = None;
        assert_eq!(
            resolve_existing(&source, "fsc", &path, 0, server.clone(), None).unwrap(),
            UnmarkedResult::Adopt(server),
        );
        assert!(source.replaced.lock().unwrap().is_empty());
        assert!(source.created.lock().unwrap().is_empty());
    }

    #[test]
    fn hashless_equal_length_files_are_compared_in_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NAME);
        let bytes = vec![42; CHUNK as usize + 1];
        std::fs::write(&path, &bytes).unwrap();
        let mut server = file("original", NAME, &bytes);
        server.hash = None;
        let mut source = Files {
            live: Some(bytes),
            ..Files::default()
        };
        assert_eq!(
            resolve_existing(&source, "fsc", &path, server.size, server.clone(), None).unwrap(),
            UnmarkedResult::Adopt(server.clone()),
        );
        source.live.as_mut().unwrap()[CHUNK as usize] = 77;
        assert!(matches!(
            resolve_existing(&source, "fsc", &path, server.size, server, None).unwrap(),
            UnmarkedResult::Conflicted { .. }
        ));
        assert_eq!(source.created.lock().unwrap().len(), 1);
        assert!(source.replaced.lock().unwrap().is_empty());
    }

    #[test]
    fn retry_reuses_verified_upload_but_preserves_new_edits_to_the_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NAME);
        std::fs::write(&path, b"local").unwrap();
        let mut source = Files {
            live: Some(b"local".to_vec()),
            ..Files::default()
        };
        let server = file("original", NAME, b"cloud");
        let attempt = |source: &Files| resolve_existing(source, "fsc", &path, 5, server.clone(), None).unwrap();
        let first = attempt(&source);
        let UnmarkedResult::Conflicted { conflict, .. } = &first else {
            panic!("expected conflict");
        };
        std::fs::write(dir.path().join(&conflict.name), b"local").unwrap();
        assert_eq!(attempt(&source), first);
        assert_eq!(source.created.lock().unwrap().len(), 1);

        // Even if the catalog still remembers the previous hash, a remote
        // edit to the sibling must not cause us to discard local bytes.
        source.live = Some(b"newer".to_vec());
        assert_ne!(attempt(&source), first);
        assert_eq!(source.created.lock().unwrap().len(), 2);
        assert!(source.replaced.lock().unwrap().is_empty());
    }

    #[test]
    fn retry_never_reuses_a_sibling_with_unsent_local_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NAME);
        std::fs::write(&path, b"local").unwrap();
        let source = Files::default();
        let server = file("original", NAME, b"cloud");
        let label = computer_name();
        let first = conflict_name(NAME, &label, 1);
        source.created.lock().unwrap().push((first.clone(), b"local".to_vec()));
        std::fs::write(dir.path().join(&first), b"edits").unwrap();
        let result = resolve_existing(&source, "fsc", &path, 5, server.clone(), None).unwrap();
        assert_eq!(
            result,
            UnmarkedResult::Conflicted {
                server,
                conflict: file("copy", &conflict_name(NAME, &label, 2), b"local"),
            }
        );
        assert_eq!(std::fs::read(dir.path().join(first)).unwrap(), b"edits");
    }

    #[test]
    fn incomplete_remote_read_is_retried_without_creating_a_copy() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NAME);
        std::fs::write(&path, b"local").unwrap();
        let mut server = file("original", NAME, b"cloud");
        server.hash = None;
        let source = Files {
            live: Some(b"cl".to_vec()),
            ..Files::default()
        };
        assert!(
            resolve_existing(&source, "fsc", &path, 5, server, None)
                .unwrap_err()
                .passing
        );
        assert!(source.created.lock().unwrap().is_empty());
        assert!(source.replaced.lock().unwrap().is_empty());
    }

    #[test]
    fn a_known_base_is_still_checked_against_the_original_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NAME);
        std::fs::write(&path, b"local").unwrap();
        let source = Files::default();
        let server = file("original", NAME, b"changed remotely");
        resolve_existing(&source, "fsc", &path, 5, server, base("original", "base-version")).unwrap();
        assert_eq!(
            *source.replaced.lock().unwrap(),
            [("original".into(), "base-version".into())]
        );
        assert!(source.created.lock().unwrap().is_empty());
    }

    #[test]
    fn local_collision_and_lost_create_race_use_the_next_free_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NAME);
        std::fs::write(&path, b"local").unwrap();
        let label = computer_name();
        let first = dir.path().join(conflict_name(NAME, &label, 1));
        std::fs::write(&first, b"unsent").unwrap();
        let source = Files {
            upload_error: Mutex::new(Some(SourceError::new("name_taken", "just created", false))),
            ..Files::default()
        };
        resolve_existing(&source, "fsc", &path, 5, file("original", NAME, b"old"), None).unwrap();
        assert_eq!(std::fs::read(first).unwrap(), b"unsent");
        assert_eq!(
            *source.created.lock().unwrap(),
            [(conflict_name(NAME, &label, 3), b"local".to_vec())]
        );
        assert!(source.replaced.lock().unwrap().is_empty());
    }

    #[test]
    fn errors_do_not_fall_back_to_overwriting_or_renaming_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(NAME);
        std::fs::write(&path, b"local").unwrap();
        for error in [
            SourceError::new("ignored", "excluded", false),
            SourceError::new("locked", "locked", false),
            SourceError::new("access_denied", "no create permission", false),
            SourceError::passing("offline"),
        ] {
            let mut source = Files::default();
            match error.code {
                "access_denied" => source.create_error = Some(error.clone()),
                "network" => *source.upload_error.lock().unwrap() = Some(error.clone()),
                _ => source.original_error = Some(error.clone()),
            }
            let result = resolve_existing(&source, "fsc", &path, 5, file("original", NAME, b"old"), None);
            assert_eq!(result, Err(error));
            assert_eq!(std::fs::read(&path).unwrap(), b"local");
            assert!(source.replaced.lock().unwrap().is_empty());
            assert!(source.created.lock().unwrap().is_empty());
        }
    }
}
