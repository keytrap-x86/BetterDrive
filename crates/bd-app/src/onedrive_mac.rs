//! macOS OneDrive CloudStorage inventory parsing, QuickXorHash state.db audit,
//! and unsynced-file copy helpers.
//!
//! Compiled on macOS and under `#[cfg(test)]` so all classification, JSON
//! deserialization, QuickXorHash diffing against `state.db`, and non-destructive
//! copy invariants are verified by unit tests on every platform.

use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::host::{DetectedDrive, DetectedDriveKind};

/// One `OneDrive-*` directory scanned metadata-only by `Host.swift`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct ScannedOneDriveFolder {
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub hydrated_files: u64,
    #[serde(default)]
    pub hydrated_bytes: u64,
    #[serde(default)]
    pub dehydrated_files: u64,
    #[serde(default)]
    pub modified_local_count: u64,
    #[serde(default)]
    pub personal_vault: bool,
    #[serde(default)]
    pub office_locks: usize,
    #[serde(default)]
    pub materialized_files: Vec<String>,
    #[serde(default)]
    pub shared_library: bool,
}

/// JSON payload returned by `bd_host_onedrive_inventory()`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct CloudStorageInventory {
    #[serde(default)]
    pub granted: bool,
    #[serde(default)]
    pub drives: Vec<ScannedOneDriveFolder>,
}

/// Classifies a `~/Library/CloudStorage` folder name into a [`DetectedDriveKind`].
/// Returns `None` for non-OneDrive folders.
pub fn classify_onedrive_folder(name: &str) -> Option<DetectedDriveKind> {
    let suffix = name.strip_prefix("OneDrive-")?;
    if suffix.is_empty() {
        return None;
    }
    if suffix.eq_ignore_ascii_case("Personal") || suffix.eq_ignore_ascii_case("Personnel") {
        Some(DetectedDriveKind::Personal)
    } else if suffix.to_ascii_lowercase().starts_with("sharedlibraries-") {
        Some(DetectedDriveKind::SharePointLibrary)
    } else {
        Some(DetectedDriveKind::Business)
    }
}

/// Parses the JSON returned by `bd_host_onedrive_inventory()`.
pub fn parse_inventory_json(raw: &str) -> CloudStorageInventory {
    serde_json::from_str(raw).unwrap_or_default()
}

/// Strips the leading `OneDrive-SharedLibraries-` prefix (case-insensitive) when present.
fn strip_shared_libraries_prefix(name: &str) -> &str {
    const PREFIX: &str = "OneDrive-SharedLibraries-";
    if name.len() >= PREFIX.len() && name[..PREFIX.len()].eq_ignore_ascii_case(PREFIX) {
        &name[PREFIX.len()..]
    } else {
        name
    }
}

/// Converts a scanned Swift [`CloudStorageInventory`] into `DetectedDrive` entries
/// and sorted folder paths for [`crate::host::OneDriveFound`].
pub fn build_detected_drives(inventory: &CloudStorageInventory) -> (Vec<DetectedDrive>, Vec<PathBuf>) {
    let mut drives = Vec::new();
    let mut folders = Vec::new();

    for scanned in &inventory.drives {
        let kind = if scanned.shared_library {
            DetectedDriveKind::SharePointLibrary
        } else {
            let Some(k) = classify_onedrive_folder(&scanned.name) else {
                continue;
            };
            k
        };
        let (site_title, library_title) = if kind == DetectedDriveKind::SharePointLibrary {
            let raw_title = strip_shared_libraries_prefix(&scanned.name);
            let (site, lib) = crate::sharepoint_discovery::parse_site_and_library_title(raw_title);
            ((!site.is_empty()).then_some(site), lib)
        } else {
            (None, None)
        };
        let path = PathBuf::from(&scanned.path);
        let mut warnings = vec![rust_i18n::t!("wizard.warn_macos_isolated").into_owned()];
        if scanned.personal_vault {
            warnings.push(rust_i18n::t!("wizard.warn_personal_vault").into_owned());
        }
        if scanned.office_locks > 0 {
            warnings.push(rust_i18n::t!("wizard.warn_office_locks", count = scanned.office_locks).into_owned());
        }
        folders.push(path.clone());
        drives.push(DetectedDrive {
            kind: Some(kind),
            label: scanned.name.clone(),
            site_title,
            library_title,
            folder: path,
            hydrated_files: scanned.hydrated_files,
            hydrated_bytes: scanned.hydrated_bytes,
            dehydrated_files: scanned.dehydrated_files,
            modified_local_count: scanned.modified_local_count,
            personal_vault: scanned.personal_vault,
            office_locks: scanned.office_locks,
            can_take_over_in_place: false,
            warnings,
            ..DetectedDrive::default()
        });
    }

    drives.sort_by(|a, b| a.label.cmp(&b.label));
    folders.sort();
    (drives, folders)
}

fn is_quick_xor_hash(value: &str) -> bool {
    value.len() == 28
        && value.ends_with('=')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// Normalizes a relative path into safe non-escaping path components.
fn safe_relative_parts(rel: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    for component in Path::new(rel).components() {
        match component {
            Component::Normal(os) => {
                let s = os.to_str()?;
                if !s.is_empty() {
                    parts.push(s);
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then_some(parts)
}

/// Audits ONLY the explicitly provided 100% locally materialized relative paths
/// inside `source_root` against `state.db` (opened via `bd_ffi::Bridge` at `data_dir`).
///
/// Cloud-only placeholders are never present in `materialized_rel_paths` and are
/// never opened or hashed. Returns the sorted list of relative paths that are
/// either absent from `state.db` or differ in size / `QuickXorHash`.
pub fn audit_materialized_files_against_state_db(
    source_root: &Path,
    materialized_rel_paths: &[String],
    data_dir: &Path,
) -> Result<Vec<String>, String> {
    if materialized_rel_paths.is_empty() {
        return Ok(Vec::new());
    }
    let bridge = bd_ffi::Bridge::open(data_dir).map_err(|e| e.to_string())?;
    let root_id = serde_json::from_str::<serde_json::Value>(&bridge.call(r#"{"op":"root"}"#))
        .ok()
        .and_then(|v| v.get("ok")?.get("id")?.as_str().map(str::to_owned))
        .ok_or_else(|| "remote root not enumerated in state.db".to_owned())?;
    let prefs = bd_ffi::prefs::sync(data_dir);

    let mut unsynced = Vec::new();
    for rel in materialized_rel_paths {
        let Some(parts) = safe_relative_parts(rel) else {
            continue;
        };
        let Some(&file_name) = parts.last() else {
            continue;
        };
        if bd_ffi::write::stays_local(file_name) || prefs.excludes(file_name) {
            continue;
        }
        let mut full_path = source_root.to_path_buf();
        for part in &parts {
            full_path.push(part);
        }
        let Ok(meta) = std::fs::symlink_metadata(&full_path) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }

        // Walk parent folders in state.db to look up the remote item.
        let mut current_parent: Option<String> = Some(root_id.clone());
        let mut remote_file: Option<serde_json::Value> = None;
        for (idx, part) in parts.iter().enumerate() {
            let Some(pid) = current_parent.as_deref() else {
                break;
            };
            let req = serde_json::json!({ "op": "child", "parent": pid, "name": part }).to_string();
            let item = serde_json::from_str::<serde_json::Value>(&bridge.call(&req))
                .ok()
                .and_then(|v| v.get("ok").cloned())
                .filter(|v| !v.is_null());
            if idx + 1 == parts.len() {
                remote_file = item.filter(|v| v.get("folder").and_then(serde_json::Value::as_bool) != Some(true));
            } else {
                current_parent = item
                    .filter(|v| v.get("folder").and_then(serde_json::Value::as_bool) == Some(true))
                    .and_then(|v| v.get("id").and_then(serde_json::Value::as_str).map(str::to_owned));
            }
        }

        let is_unsynced = match remote_file {
            None => true,
            Some(item) => {
                let remote_size = item.get("size").and_then(serde_json::Value::as_u64).unwrap_or(0);
                let version = item.get("version").and_then(serde_json::Value::as_str);
                let remote_hash = item
                    .get("contentVersion")
                    .and_then(serde_json::Value::as_str)
                    .filter(|h| Some(*h) != version && is_quick_xor_hash(h));
                if meta.len() != remote_size {
                    true
                } else if let Some(expected) = remote_hash {
                    bd_hash::hash_file(&full_path)
                        .ok()
                        .is_some_and(|actual| actual != expected)
                } else {
                    false
                }
            }
        };

        if is_unsynced {
            unsynced.push(parts.join("/"));
        }
    }

    unsynced.sort();
    unsynced.dedup();
    Ok(unsynced)
}

/// Copies only the confirmed unsynced relative paths from `source_root` into `dst_root`,
/// preserving directory structure and never modifying or deleting source files.
#[cfg(test)]
pub fn copy_unsynced_files_to_dir(source_root: &Path, dst_root: &Path, rel_paths: &[String]) -> u64 {
    let mut copied = 0u64;
    for rel in rel_paths {
        let Some(parts) = safe_relative_parts(rel) else {
            continue;
        };
        let mut src = source_root.to_path_buf();
        let mut dst = dst_root.to_path_buf();
        for part in &parts {
            src.push(part);
            dst.push(part);
        }
        if !src.is_file() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            if std::fs::create_dir_all(parent).is_err() {
                continue;
            }
        }
        if std::fs::copy(&src, &dst).is_ok() {
            copied += 1;
        }
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("bd-test-{prefix}-{nanos}"));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn classifies_onedrive_cloudstorage_folders() {
        assert_eq!(
            classify_onedrive_folder("OneDrive-Personal"),
            Some(DetectedDriveKind::Personal)
        );
        assert_eq!(
            classify_onedrive_folder("OneDrive-Personnel"),
            Some(DetectedDriveKind::Personal)
        );
        assert_eq!(
            classify_onedrive_folder("OneDrive-Contoso"),
            Some(DetectedDriveKind::Business)
        );
        assert_eq!(
            classify_onedrive_folder("OneDrive-SharedLibraries-Contoso"),
            Some(DetectedDriveKind::SharePointLibrary)
        );
        assert_eq!(classify_onedrive_folder("Dropbox"), None);
        assert_eq!(classify_onedrive_folder("OneDrive-"), None);
    }

    #[test]
    fn parses_inventory_and_builds_detected_drives() {
        let raw = r#"{
            "granted": true,
            "drives": [
                {
                    "name": "OneDrive-SharedLibraries-Contoso",
                    "path": "/Users/alice/Library/CloudStorage/OneDrive-SharedLibraries-Contoso",
                    "hydrated_files": 2,
                    "hydrated_bytes": 4096,
                    "dehydrated_files": 15,
                    "modified_local_count": 1,
                    "personal_vault": false,
                    "office_locks": 0,
                    "materialized_files": ["Team/Spec.docx", "Team/Notes.txt"]
                },
                {
                    "name": "OneDrive-Personal",
                    "path": "/Users/alice/Library/CloudStorage/OneDrive-Personal",
                    "hydrated_files": 5,
                    "hydrated_bytes": 20480,
                    "dehydrated_files": 100,
                    "modified_local_count": 2,
                    "personal_vault": true,
                    "office_locks": 1,
                    "materialized_files": ["Budget.xlsx"]
                }
            ]
        }"#;
        let inv = parse_inventory_json(raw);
        assert!(inv.granted);
        let (drives, folders) = build_detected_drives(&inv);
        assert_eq!(drives.len(), 2);
        assert_eq!(folders.len(), 2);
        assert_eq!(drives[0].label, "OneDrive-Personal");
        assert_eq!(drives[0].kind, Some(DetectedDriveKind::Personal));
        assert_eq!(drives[0].hydrated_bytes, 20480);
        assert_eq!(drives[0].dehydrated_files, 100);
        assert_eq!(drives[0].modified_local_count, 2);
        assert!(drives[0].personal_vault);
        assert_eq!(drives[0].office_locks, 1);
        assert!(!drives[0].can_take_over_in_place);
        assert_eq!(drives[1].label, "OneDrive-SharedLibraries-Contoso");
        assert_eq!(drives[1].kind, Some(DetectedDriveKind::SharePointLibrary));
        assert_eq!(drives[1].site_title.as_deref(), Some("Contoso"));
        assert_eq!(drives[1].library_title, None);
    }

    #[test]
    fn parses_expanded_macos_shared_library_titles() {
        let raw = r#"{
            "granted": true,
            "drives": [
                {
                    "name": "Engineering - Documents",
                    "path": "/Users/alice/Library/CloudStorage/OneDrive-SharedLibraries-Contoso/Engineering - Documents",
                    "hydrated_files": 3,
                    "hydrated_bytes": 1024,
                    "dehydrated_files": 4,
                    "shared_library": true
                },
                {
                    "name": "Marketing",
                    "path": "/Users/alice/Library/CloudStorage/OneDrive-SharedLibraries-Contoso/Marketing",
                    "hydrated_files": 1,
                    "hydrated_bytes": 512,
                    "dehydrated_files": 0,
                    "shared_library": true
                },
                {
                    "name": "OneDrive-SharedLibraries-EmptyOrg",
                    "path": "/Users/alice/Library/CloudStorage/OneDrive-SharedLibraries-EmptyOrg",
                    "hydrated_files": 0,
                    "hydrated_bytes": 0,
                    "dehydrated_files": 0,
                    "shared_library": true
                }
            ]
        }"#;
        let inv = parse_inventory_json(raw);
        let (drives, folders) = build_detected_drives(&inv);
        assert_eq!(drives.len(), 3);
        assert_eq!(folders.len(), 3);

        assert_eq!(drives[0].label, "Engineering - Documents");
        assert_eq!(drives[0].kind, Some(DetectedDriveKind::SharePointLibrary));
        assert_eq!(drives[0].site_title.as_deref(), Some("Engineering"));
        assert_eq!(drives[0].library_title.as_deref(), Some("Documents"));

        assert_eq!(drives[1].label, "Marketing");
        assert_eq!(drives[1].kind, Some(DetectedDriveKind::SharePointLibrary));
        assert_eq!(drives[1].site_title.as_deref(), Some("Marketing"));
        assert_eq!(drives[1].library_title, None);

        assert_eq!(drives[2].label, "OneDrive-SharedLibraries-EmptyOrg");
        assert_eq!(drives[2].kind, Some(DetectedDriveKind::SharePointLibrary));
        assert_eq!(drives[2].site_title.as_deref(), Some("EmptyOrg"));
        assert_eq!(drives[2].library_title, None);
    }

    #[test]
    fn audits_only_materialized_files_by_quickxorhash_and_copies_unsynced() {
        let data_dir = temp_dir("mac-audit-db");
        let onedrive_dir = temp_dir("mac-audit-od");
        let betterdrive_dir = temp_dir("mac-audit-bd");

        // Create local files:
        // 1. synced.txt: matches remote size & QuickXorHash -> NOT unsynced
        // 2. edited_same_size.txt: same size as remote, different QuickXorHash -> UNSYNCED
        // 3. Docs/new_local.txt: not in state.db at all -> UNSYNCED
        // 4. cloud_only_placeholder.bin: NOT in materialized_files -> NEVER read/hashed/copied
        std::fs::create_dir_all(onedrive_dir.join("Docs")).unwrap();
        let synced_path = onedrive_dir.join("synced.txt");
        let edited_path = onedrive_dir.join("edited_same_size.txt");
        let new_local_path = onedrive_dir.join("Docs/new_local.txt");
        let placeholder_path = onedrive_dir.join("cloud_only_placeholder.bin");

        std::fs::write(&synced_path, b"hello synced world").unwrap();
        std::fs::write(&edited_path, b"LOCAL_EDIT").unwrap();
        std::fs::write(&new_local_path, b"brand new local note").unwrap();
        std::fs::write(&placeholder_path, b"do not touch").unwrap();

        let synced_hash = bd_hash::hash_file(&synced_path).unwrap();
        // Remote version of edited_same_size.txt has same length (10 bytes) but different content
        let remote_edited_tmp = temp_dir("mac-audit-tmp").join("remote.txt");
        std::fs::write(&remote_edited_tmp, b"CLOUD_ORIG").unwrap();
        let remote_edited_hash = bd_hash::hash_file(&remote_edited_tmp).unwrap();
        assert_ne!(synced_hash, remote_edited_hash);

        // Seed state.db via bd_ffi::Bridge -> rusqlite directly in data_dir/state.db
        {
            let bridge = bd_ffi::Bridge::open(&data_dir).unwrap();
            drop(bridge);
            let db_path = data_dir.join("state.db");
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO accounts (account_id, kind, username) VALUES (1, 'personal', 'alice@example.com')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO drives (drive_id, account_id, remote_id) VALUES (1, 1, 'drive-1')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size, remote_etag, remote_ctag, remote_hash, remote_deleted, dirty)
                 VALUES (1, 'root-id', NULL, '', 1, 0, '', '', NULL, 0, 0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size, remote_etag, remote_ctag, remote_hash, remote_deleted, dirty)
                 VALUES (1, 'file-1', 'root-id', 'synced.txt', 0, 18, 'e1', 'c1', ?1, 0, 0)",
                rusqlite::params![synced_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size, remote_etag, remote_ctag, remote_hash, remote_deleted, dirty)
                 VALUES (1, 'file-2', 'root-id', 'edited_same_size.txt', 0, 10, 'e2', 'c2', ?1, 0, 0)",
                rusqlite::params![remote_edited_hash],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO items (drive_id, remote_id, remote_parent_id, name, is_folder, remote_size, remote_etag, remote_ctag, remote_hash, remote_deleted, dirty)
                 VALUES (1, 'dir-docs', 'root-id', 'Docs', 1, 0, 'e3', 'c3', NULL, 0, 0)",
                [],
            )
            .unwrap();
        }

        // Only pass the 3 materialized files (omitting cloud_only_placeholder.bin).
        let materialized = vec![
            "synced.txt".to_owned(),
            "edited_same_size.txt".to_owned(),
            "Docs/new_local.txt".to_owned(),
        ];

        let unsynced = audit_materialized_files_against_state_db(&onedrive_dir, &materialized, &data_dir).unwrap();
        assert_eq!(
            unsynced,
            vec!["Docs/new_local.txt".to_owned(), "edited_same_size.txt".to_owned()]
        );

        let copied = copy_unsynced_files_to_dir(&onedrive_dir, &betterdrive_dir, &unsynced);
        assert_eq!(copied, 2);
        assert_eq!(
            std::fs::read(betterdrive_dir.join("edited_same_size.txt")).unwrap(),
            b"LOCAL_EDIT"
        );
        assert_eq!(
            std::fs::read(betterdrive_dir.join("Docs/new_local.txt")).unwrap(),
            b"brand new local note"
        );
        assert!(!betterdrive_dir.join("synced.txt").exists());
        assert!(!betterdrive_dir.join("cloud_only_placeholder.bin").exists());
        // Source files must remain completely untouched
        assert_eq!(std::fs::read(&edited_path).unwrap(), b"LOCAL_EDIT");
        assert_eq!(std::fs::read(&new_local_path).unwrap(), b"brand new local note");

        let _ = std::fs::remove_dir_all(&data_dir);
        let _ = std::fs::remove_dir_all(&onedrive_dir);
        let _ = std::fs::remove_dir_all(&betterdrive_dir);
    }
}
