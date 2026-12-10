//! Discovery and read-only scope inspection for importing an existing
//! local OneDrive or SharePoint folder from Microsoft OneDrive's
//! `SyncEngineDatabase.db` into BetterDrive.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use bd_model::normalize_guid;

use crate::host::{DetectedDrive, DetectedDriveKind};

/// A local OneDrive or SharePoint folder inspected for direct DB-backed import.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedFolderCandidate {
    pub folder: PathBuf,
    pub label: String,
    pub db_path: Option<PathBuf>,
    pub scope_id: Option<String>,
    pub site_id: Option<String>,
    pub web_id: Option<String>,
    pub list_id: Option<String>,
    pub web_url: Option<String>,
    pub has_sync_token: bool,
    pub is_sharepoint_library: bool,
    pub email: Option<String>,
    pub site_title: Option<String>,
    pub library_title: Option<String>,
    pub in_place: bool,
}

impl ImportedFolderCandidate {
    /// True when enough SharePoint / OneDrive location metadata exists to resolve
    /// the remote drive via Microsoft Graph.
    pub fn has_cloud_target(&self) -> bool {
        self.web_url.is_some() || self.list_id.is_some() || self.site_id.is_some()
    }

    /// Converts this inspected folder into a [`DetectedDrive`] for the shared
    /// migration pipeline (`bootstrap_from_onedrive_db` + optional in-place takeover).
    pub fn to_detected_drive(&self, supports_in_place: bool) -> DetectedDrive {
        DetectedDrive {
            kind: Some(if self.is_sharepoint_library {
                DetectedDriveKind::SharePointLibrary
            } else {
                DetectedDriveKind::Business
            }),
            label: self.label.clone(),
            email: self.email.clone(),
            web_url: self.web_url.clone(),
            site_id: self.site_id.clone(),
            web_id: self.web_id.clone(),
            list_id: self.list_id.clone(),
            site_title: self.site_title.clone(),
            library_title: self.library_title.clone(),
            folder: self.folder.clone(),
            onedrive_db: self.db_path.clone(),
            can_take_over_in_place: supports_in_place && self.folder.is_dir(),
            ..DetectedDrive::default()
        }
    }
}

fn norm_folder_key(path: &Path) -> String {
    let trimmed = path.to_string_lossy();
    let trimmed = trimmed.trim_end_matches(['/', '\\']);
    if cfg!(windows) {
        trimmed.to_ascii_lowercase()
    } else {
        trimmed.replace('\\', "/").to_ascii_lowercase()
    }
}

fn norm_url_key(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn clean_opt(opt: Option<String>) -> Option<String> {
    opt.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn derive_label(site_title: Option<&str>, library_title: Option<&str>, folder: &Path) -> String {
    match (site_title, library_title) {
        (Some(s), Some(l)) if !s.is_empty() && !l.is_empty() => format!("{s} - {l}"),
        (Some(s), _) if !s.is_empty() => s.to_owned(),
        (_, Some(l)) if !l.is_empty() => l.to_owned(),
        _ => folder
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .unwrap_or("SharePoint")
            .to_owned(),
    }
}

/// Discovers local `SyncEngineDatabase.db` files under
/// `%LOCALAPPDATA%\Microsoft\OneDrive\settings\{Business*,Personal}`.
pub fn discover_candidate_onedrive_dbs() -> Vec<PathBuf> {
    let Some(local) = dirs::data_local_dir() else {
        return Vec::new();
    };
    discover_candidate_dbs_in(&local.join("Microsoft").join("OneDrive").join("settings"))
}

fn discover_candidate_dbs_in(settings_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(settings_dir) else {
        return Vec::new();
    };
    let mut business = Vec::new();
    let mut personal = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let db = path.join("SyncEngineDatabase.db");
        if !db.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with("business") {
            business.push((name, db));
        } else if name == "personal" {
            personal.push((name, db));
        }
    }
    business.sort_by(|a, b| a.0.cmp(&b.0));
    personal.sort_by(|a, b| a.0.cmp(&b.0));
    business.into_iter().chain(personal).map(|(_, p)| p).collect()
}

fn match_scope_in_explicit_db(db: &Path, folder: &Path) -> Option<bd_ffi::OneDriveDbScope> {
    match bd_ffi::find_scope_for_folder(db, folder) {
        Ok(Some(exact)) => return Some(exact),
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                target: "bd::app",
                db = %db.display(),
                folder = %folder.display(),
                err = %err,
                "failed to match OneDrive DB scope for folder"
            );
            return None;
        }
    }
    let scopes = match bd_ffi::inspect_onedrive_db_scopes(db) {
        Ok(scopes) => scopes,
        Err(err) => {
            tracing::warn!(
                target: "bd::app",
                db = %db.display(),
                err = %err,
                "failed to inspect OneDrive DB scopes"
            );
            return None;
        }
    };
    let sp_synced: Vec<bd_ffi::OneDriveDbScope> = scopes
        .iter()
        .filter(|s| s.is_sharepoint_library && s.has_sync_token)
        .cloned()
        .collect();
    if sp_synced.len() == 1 {
        return sp_synced.into_iter().next();
    }
    let all_synced: Vec<bd_ffi::OneDriveDbScope> = scopes.into_iter().filter(|s| s.has_sync_token).collect();
    if all_synced.len() == 1 {
        return all_synced.into_iter().next();
    }
    None
}

fn enrich_from_registry(candidate: &mut ImportedFolderCandidate, registry_drives: &[DetectedDrive]) {
    let cand_folder_key = norm_folder_key(&candidate.folder);
    let cand_list = candidate.list_id.as_deref().and_then(normalize_guid);
    let cand_url = candidate.web_url.as_deref().map(norm_url_key);

    let matched = registry_drives.iter().find(|d| {
        if norm_folder_key(&d.folder) == cand_folder_key {
            return true;
        }
        if let (Some(cl), Some(dl)) = (cand_list.as_deref(), d.list_id.as_deref().and_then(normalize_guid)) {
            if cl == dl {
                return true;
            }
        }
        if let (Some(cu), Some(du)) = (cand_url.as_deref(), d.web_url.as_deref().map(norm_url_key)) {
            if cu == du {
                return true;
            }
        }
        false
    });

    let Some(reg) = matched else {
        return;
    };
    if candidate.db_path.is_none() {
        candidate.db_path = reg.onedrive_db.clone();
    }
    if candidate.email.is_none() {
        candidate.email = clean_opt(reg.email.clone());
    }
    if candidate.site_title.is_none() {
        candidate.site_title = clean_opt(reg.site_title.clone());
    }
    if candidate.library_title.is_none() {
        candidate.library_title = clean_opt(reg.library_title.clone());
    }
    if candidate.site_id.is_none() {
        candidate.site_id = reg.site_id.as_deref().and_then(normalize_guid);
    }
    if candidate.web_id.is_none() {
        candidate.web_id = reg.web_id.as_deref().and_then(normalize_guid);
    }
    if candidate.list_id.is_none() {
        candidate.list_id = reg.list_id.as_deref().and_then(normalize_guid);
    }
    if candidate.web_url.is_none() {
        candidate.web_url = clean_opt(reg.web_url.clone());
    }
    if let Some(kind) = reg.kind {
        candidate.is_sharepoint_library = kind == DetectedDriveKind::SharePointLibrary;
    }
    if !reg.label.trim().is_empty() {
        candidate.label = reg.label.trim().to_owned();
    }
}

/// Inspects `folder` for direct DB-backed import, consulting `explicit_db` (when
/// provided), otherwise scanning `candidate_dbs`, and enriching metadata with
/// `registry_drives`.
pub fn inspect_folder_for_import(
    folder: &Path,
    explicit_db: Option<&Path>,
    candidate_dbs: &[PathBuf],
    registry_drives: &[DetectedDrive],
) -> ImportedFolderCandidate {
    let matched: Option<(PathBuf, bd_ffi::OneDriveDbScope)> = if let Some(db) = explicit_db {
        match_scope_in_explicit_db(db, folder).map(|s| (db.to_path_buf(), s))
    } else {
        candidate_dbs
            .iter()
            .find_map(|db| match bd_ffi::find_scope_for_folder(db, folder) {
                Ok(Some(scope)) => Some((db.clone(), scope)),
                Ok(None) => None,
                Err(err) => {
                    tracing::warn!(
                        target: "bd::app",
                        db = %db.display(),
                        folder = %folder.display(),
                        err = %err,
                        "failed to match OneDrive DB scope for folder"
                    );
                    None
                }
            })
    };

    let mut candidate = if let Some((db_path, scope)) = matched {
        ImportedFolderCandidate {
            folder: folder.to_path_buf(),
            label: derive_label(None, None, folder),
            db_path: Some(db_path),
            scope_id: Some(scope.scope_id),
            site_id: scope.site_id,
            web_id: scope.web_id,
            list_id: scope.list_id,
            web_url: scope.web_url,
            has_sync_token: scope.has_sync_token,
            is_sharepoint_library: scope.is_sharepoint_library,
            email: None,
            site_title: None,
            library_title: None,
            in_place: false,
        }
    } else {
        let leaf_is_onedrive = folder
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.to_ascii_lowercase().starts_with("onedrive"));
        ImportedFolderCandidate {
            folder: folder.to_path_buf(),
            label: derive_label(None, None, folder),
            db_path: None,
            scope_id: None,
            site_id: None,
            web_id: None,
            list_id: None,
            web_url: None,
            has_sync_token: false,
            is_sharepoint_library: !leaf_is_onedrive,
            email: None,
            site_title: None,
            library_title: None,
            in_place: false,
        }
    };

    if explicit_db.is_none() || candidate.db_path.is_some() {
        enrich_from_registry(&mut candidate, registry_drives);
        candidate.label = derive_label(
            candidate.site_title.as_deref(),
            candidate.library_title.as_deref(),
            &candidate.folder,
        );
        // Preserve an explicit registry label if titles weren't separated.
        let folder_key = norm_folder_key(&candidate.folder);
        if candidate.site_title.is_none() && candidate.library_title.is_none() {
            if let Some(reg) = registry_drives
                .iter()
                .find(|d| norm_folder_key(&d.folder) == folder_key)
            {
                if !reg.label.trim().is_empty() {
                    candidate.label = reg.label.trim().to_owned();
                }
            }
        }
    }

    candidate
}

/// Discovers importable unmigrated OneDrive / SharePoint folders from both
/// detected OneDrive registry drives and local `SyncEngineDatabase.db` scopes,
/// excluding already-mounted folders and already-added SharePoint `list_id`s.
pub fn discover_importable_folders(
    candidate_dbs: &[PathBuf],
    registry_drives: &[DetectedDrive],
    mounted_folders: &[PathBuf],
    existing_list_ids: &[String],
) -> Vec<ImportedFolderCandidate> {
    let mounted_keys: HashSet<String> = mounted_folders.iter().map(|p| norm_folder_key(p)).collect();
    let existing_lists: HashSet<String> = existing_list_ids.iter().filter_map(|id| normalize_guid(id)).collect();

    let mut out: Vec<ImportedFolderCandidate> = Vec::new();
    let mut seen_folders: HashSet<String> = HashSet::new();

    let already_added = |folder: &Path, list_id: Option<&str>, seen: &HashSet<String>| -> bool {
        let key = norm_folder_key(folder);
        if mounted_keys.contains(&key) || seen.contains(&key) {
            return true;
        }
        if let Some(norm) = list_id.and_then(normalize_guid) {
            if existing_lists.contains(&norm) {
                return true;
            }
        }
        false
    };

    // 1. Prioritize SharePoint libraries from OneDrive registry discovery.
    let mut sorted_registry: Vec<&DetectedDrive> = registry_drives.iter().collect();
    sorted_registry.sort_by_key(|d| match d.kind {
        Some(DetectedDriveKind::SharePointLibrary) => 0,
        Some(DetectedDriveKind::Business) => 1,
        None => 2,
        Some(DetectedDriveKind::Personal) => 3,
    });
    for reg in sorted_registry {
        if already_added(&reg.folder, reg.list_id.as_deref(), &seen_folders) {
            continue;
        }
        let mut cand =
            inspect_folder_for_import(&reg.folder, reg.onedrive_db.as_deref(), candidate_dbs, registry_drives);
        enrich_from_registry(&mut cand, registry_drives);
        seen_folders.insert(norm_folder_key(&cand.folder));
        out.push(cand);
    }

    // 2. Scan candidate SyncEngineDatabase.db files for SharePoint scopes whose local
    //    folder exists on disk even if OneDrive is stopped/unlinked or registry keys are absent.
    for db in candidate_dbs {
        let scopes = match bd_ffi::inspect_onedrive_db_scopes(db) {
            Ok(scopes) => scopes,
            Err(err) => {
                tracing::warn!(
                    target: "bd::app",
                    db = %db.display(),
                    err = %err,
                    "failed to inspect candidate OneDrive DB scopes"
                );
                continue;
            }
        };
        for scope in scopes {
            if !scope.is_sharepoint_library {
                continue;
            }
            let Some(ref raw_folder) = scope.last_known_folder_path else {
                continue;
            };
            let folder = PathBuf::from(raw_folder);
            if !folder.is_dir() || already_added(&folder, scope.list_id.as_deref(), &seen_folders) {
                continue;
            }
            let mut cand = ImportedFolderCandidate {
                folder: folder.clone(),
                label: derive_label(None, None, &folder),
                db_path: Some(db.clone()),
                scope_id: Some(scope.scope_id),
                site_id: scope.site_id,
                web_id: scope.web_id,
                list_id: scope.list_id,
                web_url: scope.web_url,
                has_sync_token: scope.has_sync_token,
                is_sharepoint_library: true,
                email: None,
                site_title: None,
                library_title: None,
                in_place: false,
            };
            enrich_from_registry(&mut cand, registry_drives);
            seen_folders.insert(norm_folder_key(&cand.folder));
            out.push(cand);
        }
    }

    out.sort_by(|a, b| {
        b.is_sharepoint_library
            .cmp(&a.is_sharepoint_library)
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
    out
}

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::*;

    fn create_scope_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE od_ScopeInfo_Records (
                scopeID TEXT PRIMARY KEY,
                siteID TEXT,
                webID TEXT,
                listID TEXT,
                webURL TEXT,
                lastKnownFolderPath TEXT,
                syncTokenData TEXT
             );",
        )
        .unwrap();
    }

    #[test]
    fn inspect_folder_finds_scope_in_candidate_dbs_and_enriches_from_registry() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("OneDrive/settings/Business1");
        std::fs::create_dir_all(&settings).unwrap();
        let db = settings.join("SyncEngineDatabase.db");
        create_scope_db(&db);

        let sp_folder = dir.path().join("CODEXTIME/Codex Cloud - Documents");
        std::fs::create_dir_all(&sp_folder).unwrap();
        let folder_str = sp_folder.to_string_lossy().into_owned();

        let conn = Connection::open(&db).unwrap();
        conn.execute(
            "INSERT INTO od_ScopeInfo_Records VALUES ('sp+1', '{11111111-2222-3333-4444-555555555555}', '{AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE}', 'ce0610eba18c4b68a283c393fe477748', 'https://contoso.sharepoint.com/sites/CodexCloud/Documents', ?1, '1;3;tok')",
            [folder_str.as_str()],
        )
        .unwrap();

        let reg = vec![DetectedDrive {
            kind: Some(DetectedDriveKind::SharePointLibrary),
            label: "Codex Cloud - Documents".into(),
            email: Some("eball@codextime.com".into()),
            site_title: Some("Codex Cloud".into()),
            library_title: Some("Documents".into()),
            folder: sp_folder.clone(),
            ..DetectedDrive::default()
        }];

        let candidate_dbs = discover_candidate_dbs_in(&dir.path().join("OneDrive/settings"));
        assert_eq!(candidate_dbs, vec![db.clone()]);

        let cand = inspect_folder_for_import(&sp_folder, None, &candidate_dbs, &reg);
        assert_eq!(cand.db_path.as_deref(), Some(db.as_path()));
        assert_eq!(cand.scope_id.as_deref(), Some("sp+1"));
        assert_eq!(cand.list_id.as_deref(), Some("ce0610eba18c4b68a283c393fe477748"));
        assert_eq!(cand.email.as_deref(), Some("eball@codextime.com"));
        assert_eq!(cand.label, "Codex Cloud - Documents");
        assert!(cand.is_sharepoint_library);
        assert!(cand.has_cloud_target());
        assert!(!cand.in_place);
    }

    #[test]
    fn inspect_folder_accepts_explicit_db_override_for_renamed_folder() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ArchivedSyncEngine.db");
        create_scope_db(&db);
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES ('sp1+1', 's1', 'w1', 'ce0610eba18c4b68a283c393fe477748', 'https://contoso.sharepoint.com/sites/CodexCloud/Documents', 'C:\\Old\\Codex Cloud - Documents', 'tok1')",
                [],
            )
            .unwrap();
        }

        let renamed_folder = dir.path().join("CompletelyRenamedCopy");
        std::fs::create_dir_all(&renamed_folder).unwrap();

        // Since explicit DB has a single SharePoint scope with a sync token, it resolves cleanly.
        let cand = inspect_folder_for_import(&renamed_folder, Some(&db), &[], &[]);
        assert_eq!(cand.db_path.as_deref(), Some(db.as_path()));
        assert_eq!(cand.list_id.as_deref(), Some("ce0610eba18c4b68a283c393fe477748"));
        assert!(cand.is_sharepoint_library);
    }

    #[test]
    fn discover_importable_folders_filters_mounted_and_existing_list_ids() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("SyncEngineDatabase.db");
        create_scope_db(&db);

        let folder_a = dir.path().join("Codex Cloud - Documents");
        let folder_b = dir.path().join("Finance - Documents");
        let folder_c = dir.path().join("Mounted Lib");
        std::fs::create_dir_all(&folder_a).unwrap();
        std::fs::create_dir_all(&folder_b).unwrap();
        std::fs::create_dir_all(&folder_c).unwrap();

        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES ('a+1', 's1', 'w1', '11111111111111111111111111111111', 'https://contoso.sharepoint.com/sites/A', ?1, 'tok1')",
                [folder_a.to_string_lossy().as_ref()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES ('b+1', 's2', 'w2', '22222222222222222222222222222222', 'https://contoso.sharepoint.com/sites/B', ?1, 'tok2')",
                [folder_b.to_string_lossy().as_ref()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO od_ScopeInfo_Records VALUES ('c+1', 's3', 'w3', '33333333333333333333333333333333', 'https://contoso.sharepoint.com/sites/C', ?1, 'tok3')",
                [folder_c.to_string_lossy().as_ref()],
            )
            .unwrap();
        }

        // folder_c is mounted by path; folder_b matches an already-added list_id (with braces/caps).
        let discovered = discover_importable_folders(
            &[db],
            &[],
            &[folder_c],
            &["{22222222-2222-2222-2222-222222222222}".to_owned()],
        );
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].folder, folder_a);
        assert_eq!(
            discovered[0].list_id.as_deref(),
            Some("11111111111111111111111111111111")
        );
    }
}
