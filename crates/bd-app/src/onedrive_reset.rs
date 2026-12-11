//! Fail-closed protection against OneDrive mass cloud deletions after
//! Windows in-place takeover, revert, restore, or uninstallation.
//!
//! Once `StorageProviderSyncRootManager::Unregister` succeeds on a OneDrive sync
//! root, OneDrive's dehydrated cloud stubs are gone from disk while OneDrive's
//! local `SyncEngineDatabase.db` still expects them. Relaunching OneDrive
//! against that stale database (and the `.849C9593-D756-4E56-8D6E-42412F2A707B`
//! folder identity sentinel) causes OneDrive to queue mass cloud deletions.
//!
//! This module persists `onedrive-reset-required.json` and provides pure-filesystem
//! helpers to remove the folder sentinel and neutralize only OneDrive's sync-state
//! SQLite databases (preserving account configuration and policy `.ini` files).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Marker file in BetterDrive's shared data folder indicating at least one
/// OneDrive sync root was scrubbed and OneDrive's local sync cache MUST be
/// reset before OneDrive is allowed to run again.
pub const RESET_STATE_FILE: &str = "onedrive-reset-required.json";

/// Hidden OneDrive per-folder identity sentinel stored at the root of each
/// OneDrive / SharePoint synced folder.
pub const ONEDRIVE_FOLDER_SENTINEL: &str = ".849C9593-D756-4E56-8D6E-42412F2A707B";

/// Exact sync-state SQLite database files (plus WAL/SHM) to remove when
/// resetting OneDrive's local cache. Account `.ini` files, `SettingsDatabase.db`,
/// `KFM.db`, `CxP.db`, and `ECSConfig.json` are never touched.
const SYNC_DB_NAMES: &[&str] = &[
    "SyncEngineDatabase.db",
    "SyncEngineDatabase.db-wal",
    "SyncEngineDatabase.db-shm",
    "SafeDelete.db",
    "SafeDelete.db-wal",
    "SafeDelete.db-shm",
    "OCSI.db",
    "OCSI.db-wal",
    "OCSI.db-shm",
    "UXDatabase.db",
    "UXDatabase.db-wal",
    "UXDatabase.db-shm",
];

fn default_version() -> u32 {
    1
}

/// Persisted state tracking scrubbed OneDrive roots that require a safe cache
/// reset before OneDrive can be relaunched.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OneDriveResetState {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub scrubbed_folders: Vec<PathBuf>,
    #[serde(default)]
    pub account_keys: Vec<String>,
}

impl OneDriveResetState {
    /// Returns `true` if any scrubbed folder or account key requires reset.
    pub fn is_active(&self) -> bool {
        !self.scrubbed_folders.is_empty() || !self.account_keys.is_empty()
    }
}

/// Summary returned by [`neutralize_onedrive_settings_dir`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NeutralizeReport {
    pub target_accounts: Vec<String>,
    pub removed_files: usize,
}

fn ends_with_ci(s: &str, suffix: &str) -> bool {
    s.len() >= suffix.len()
        && s.as_bytes()
            .get(s.len() - suffix.len()..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(suffix.as_bytes()))
}

fn starts_with_ci(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len()
        && s.as_bytes()
            .get(..prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(prefix.as_bytes()))
}

fn is_sync_state_filename(name: &str) -> bool {
    SYNC_DB_NAMES.iter().any(|k| name.eq_ignore_ascii_case(k))
        || ends_with_ci(name, ".dat")
        || ends_with_ci(name, ".dat.previous")
}

fn is_safe_account_key(key: &str) -> bool {
    let trimmed = key.trim();
    !trimmed.is_empty()
        && trimmed != "."
        && trimmed != ".."
        && trimmed != "*"
        && !trimmed.contains(['/', '\\', ':', '\0'])
        && !trimmed.contains("..")
}

fn same_path_ci(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect()
    };
    norm(a) == norm(b)
}

/// Extracts OneDrive's account key (e.g. `"Business1"`, `"Personal"`) from a
/// Windows Cloud Files `SyncRootId` (`OneDrive!<SID>!<Account>[|<ScopeGuid>]`).
pub fn parse_account_key_from_sync_root_id(sync_root_id: &str) -> Option<String> {
    let mut parts = sync_root_id.splitn(3, '!');
    let provider = parts.next()?.trim();
    let _sid = parts.next()?;
    let account = parts.next()?.trim();
    if !provider.eq_ignore_ascii_case("OneDrive") {
        return None;
    }
    let key = account.split('|').next().unwrap_or("").trim();
    is_safe_account_key(key).then(|| key.to_owned())
}

/// Path to `onedrive-reset-required.json` in BetterDrive's shared data folder.
pub fn state_path(data_dir: &Path) -> PathBuf {
    bd_ffi::profiles::shared_dir(data_dir).join(RESET_STATE_FILE)
}

/// Loads `onedrive-reset-required.json`.
///
/// Fails safe: if the file exists on disk but cannot be read or parsed, returns
/// a wildcard state (`account_keys = ["*"]`) so OneDrive's cache reset is never
/// silently skipped due to marker corruption.
pub fn load(data_dir: &Path) -> OneDriveResetState {
    let path = state_path(data_dir);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return OneDriveResetState {
                version: default_version(),
                scrubbed_folders: Vec::new(),
                account_keys: Vec::new(),
            };
        }
        Err(e) => {
            tracing::warn!(
                target: "bd::onedrive_win",
                path = %path.display(),
                error = %e,
                "failed to read OneDrive reset marker; failing safe to wildcard reset"
            );
            return OneDriveResetState {
                version: default_version(),
                scrubbed_folders: Vec::new(),
                account_keys: vec!["*".to_owned()],
            };
        }
    };
    match serde_json::from_slice::<OneDriveResetState>(&bytes) {
        Ok(state) => state,
        Err(e) => {
            tracing::warn!(
                target: "bd::onedrive_win",
                path = %path.display(),
                error = %e,
                "corrupt OneDrive reset marker; failing safe to wildcard reset"
            );
            OneDriveResetState {
                version: default_version(),
                scrubbed_folders: Vec::new(),
                account_keys: vec!["*".to_owned()],
            }
        }
    }
}

/// Returns `true` when `onedrive-reset-required.json` is present on disk.
pub fn is_required(data_dir: &Path) -> bool {
    state_path(data_dir).is_file()
}

/// Persists `state` atomically, or removes the marker file when inactive.
pub fn save(data_dir: &Path, state: &OneDriveResetState) -> Result<(), String> {
    let path = state_path(data_dir);
    if !state.is_active() {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
            Ok(()) => Ok(()),
        };
    }
    if let Some(parent) = path.parent() {
        bd_model::private_fs::create_private_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut normalized = state.clone();
    normalized.version = default_version();
    let bytes = serde_json::to_vec_pretty(&normalized).map_err(|e| e.to_string())?;
    bd_model::private_fs::write_private_atomic_synced(&path, &bytes).map_err(|e| e.to_string())
}

/// Records `folder` (and any resolved `account_keys`) in `onedrive-reset-required.json`.
pub fn record_scrubbed_root(data_dir: &Path, folder: &Path, account_keys: &[String]) -> Result<(), String> {
    let mut state = load(data_dir);
    if !state
        .scrubbed_folders
        .iter()
        .any(|existing| same_path_ci(existing, folder))
    {
        state.scrubbed_folders.push(folder.to_path_buf());
    }
    for key in account_keys {
        let trimmed = key.trim();
        if is_safe_account_key(trimmed) && !state.account_keys.iter().any(|k| k.eq_ignore_ascii_case(trimmed)) {
            state.account_keys.push(trimmed.to_owned());
        }
    }
    save(data_dir, &state)?;
    tracing::info!(
        target: "bd::onedrive_win",
        folder = %folder.display(),
        folders = state.scrubbed_folders.len(),
        accounts = ?state.account_keys,
        "recorded OneDrive root requiring cache reset"
    );
    Ok(())
}

/// Removes `folder` from `onedrive-reset-required.json` ONLY when a takeover
/// preflight aborted before `SyncRootId::unregister()` ever ran.
///
/// Clears `account_keys` (and removes the marker file) only once `scrubbed_folders`
/// becomes empty; while other scrubbed roots remain, `account_keys` is preserved
/// so no other root loses protection.
pub fn unrecord_scrubbed_root(data_dir: &Path, folder: &Path, _added_account_keys: &[String]) -> Result<(), String> {
    let path = state_path(data_dir);
    if !path.is_file() {
        return Ok(());
    }
    let mut state = load(data_dir);
    let had_folder = state
        .scrubbed_folders
        .iter()
        .any(|existing| same_path_ci(existing, folder));
    if !had_folder {
        return Ok(());
    }
    state
        .scrubbed_folders
        .retain(|existing| !same_path_ci(existing, folder));
    if state.scrubbed_folders.is_empty() {
        state.account_keys.clear();
    }
    save(data_dir, &state)
}

/// Removes `onedrive-reset-required.json` after a verified cache reset.
pub fn clear(data_dir: &Path) -> Result<(), String> {
    match std::fs::remove_file(state_path(data_dir)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
        Ok(()) => Ok(()),
    }
}

#[allow(clippy::permissions_set_readonly_false)]
fn remove_file_clearing_readonly(path: &Path) -> std::io::Result<bool> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            if let Ok(meta) = std::fs::symlink_metadata(path) {
                let mut perms = meta.permissions();
                if perms.readonly() {
                    perms.set_readonly(false);
                    let _ = std::fs::set_permissions(path, perms);
                }
            }
            match std::fs::remove_file(path) {
                Ok(()) => Ok(true),
                Err(e2) if e2.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(e2) => Err(e2),
            }
        }
        Err(e) => Err(e),
    }
}

/// Removes OneDrive's hidden folder identity sentinel (`.849C9593-D756-4E56-8D6E-42412F2A707B`)
/// from `folder`, clearing a read-only attribute if needed and verifying the file is gone.
/// Returns `Ok(true)` if removed, `Ok(false)` if absent, or `Err` if removal failed.
pub fn remove_folder_sentinel(folder: &Path) -> Result<bool, String> {
    let sentinel = folder.join(ONEDRIVE_FOLDER_SENTINEL);
    let removed = remove_file_clearing_readonly(&sentinel)
        .map_err(|e| format!("failed to remove OneDrive sentinel {}: {e}", sentinel.display()))?;
    if sentinel.exists() {
        return Err(format!(
            "OneDrive folder sentinel still exists after removal attempt: {}",
            sentinel.display()
        ));
    }
    Ok(removed)
}

/// Removes OneDrive's stale sync-state SQLite databases (and legacy `.dat` sync
/// state files) inside `settings_root` while preserving `.ini` account configuration,
/// `SettingsDatabase.db`, `KFM.db`, and `CxP.db`.
///
/// Fails closed: performs a verification pass afterwards and returns `Err` if any
/// matching sync-state database could not be deleted or remains on disk.
pub fn neutralize_onedrive_settings_dir(
    settings_root: &Path,
    account_keys: &[String],
) -> Result<NeutralizeReport, String> {
    if !settings_root.is_dir() {
        return Ok(NeutralizeReport::default());
    }

    let wildcard = account_keys.is_empty() || account_keys.iter().any(|k| k.trim() == "*");
    let safe_keys: Vec<String> = account_keys
        .iter()
        .map(|k| k.trim())
        .filter(|k| is_safe_account_key(k))
        .map(str::to_owned)
        .collect();
    if !wildcard && safe_keys.is_empty() && !account_keys.is_empty() {
        return Err(format!("invalid OneDrive account key(s) in {account_keys:?}"));
    }

    let entries = std::fs::read_dir(settings_root).map_err(|e| {
        format!(
            "failed to read OneDrive settings directory {}: {e}",
            settings_root.display()
        )
    })?;

    let mut target_dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let matched = if wildcard {
            name.eq_ignore_ascii_case("personal") || starts_with_ci(&name, "business")
        } else {
            safe_keys.iter().any(|k| name.eq_ignore_ascii_case(k))
        };
        if matched {
            target_dirs.push((name, path));
        }
    }
    target_dirs.sort_by_key(|(name, _)| name.to_ascii_lowercase());

    let mut report = NeutralizeReport::default();
    let mut errors: Vec<String> = Vec::new();

    for (dir_name, dir_path) in target_dirs {
        report.target_accounts.push(dir_name);
        let dir_entries = match std::fs::read_dir(&dir_path) {
            Ok(entries) => entries,
            Err(e) => {
                errors.push(format!("{}: read_dir failed: {e}", dir_path.display()));
                continue;
            }
        };
        for entry_res in dir_entries {
            let entry = match entry_res {
                Ok(entry) => entry,
                Err(e) => {
                    errors.push(format!("{}: read_dir entry failed: {e}", dir_path.display()));
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_sync_state_filename(&name) {
                continue;
            }
            let file_path = entry.path();
            match remove_file_clearing_readonly(&file_path) {
                Ok(true) => report.removed_files += 1,
                Ok(false) => {}
                Err(e) => errors.push(format!("{}: {e}", file_path.display())),
            }
        }

        // Fail-closed verification pass: ensure no sync-state database remains on disk.
        match std::fs::read_dir(&dir_path) {
            Ok(verify_entries) => {
                for entry in verify_entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if is_sync_state_filename(&name) {
                        let still_there = entry.path();
                        let msg = format!("{}: still exists on disk", still_there.display());
                        if !errors
                            .iter()
                            .any(|existing| existing.starts_with(still_there.to_string_lossy().as_ref()))
                        {
                            errors.push(msg);
                        }
                    }
                }
            }
            Err(e) => errors.push(format!("{}: verification read_dir failed: {e}", dir_path.display())),
        }
    }

    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_temp_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("bd-od-reset-{label}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp test dir");
        path
    }

    #[test]
    fn parses_onedrive_account_key_from_sync_root_id() {
        assert_eq!(
            parse_account_key_from_sync_root_id(
                "OneDrive!S-1-5-21-1941290926-254080793-1971173701-1000!Business1|34e7653267ad44229f6c732c8cb40220"
            )
            .as_deref(),
            Some("Business1")
        );
        assert_eq!(
            parse_account_key_from_sync_root_id("OneDrive!S-1-5-21-123!Personal").as_deref(),
            Some("Personal")
        );
        assert_eq!(
            parse_account_key_from_sync_root_id("BetterDrive!S-1-5-21-123!user@example.com"),
            None
        );
        assert_eq!(parse_account_key_from_sync_root_id("OneDrive!S-1-5-21!../escape"), None);
        assert_eq!(parse_account_key_from_sync_root_id("OneDrive!S-1-5-21!a\\b"), None);
        assert_eq!(parse_account_key_from_sync_root_id("OneDrive!S-1-5-21!"), None);
    }

    #[test]
    fn record_deduplicates_and_unrecord_rolls_back_only_when_last_root() {
        let root = unique_temp_dir("record-unrecord");
        let od1 = root.join("OneDrive - Acme");
        let od2 = root.join("ACME/Site - Documents");

        record_scrubbed_root(&root, &od1, &["Business1".into()]).unwrap();
        assert!(is_required(&root));

        // Recording again with different casing/duplicate key deduplicates cleanly.
        record_scrubbed_root(
            &root,
            &root.join("onedrive - acme"),
            &["business1".into(), "Business2".into()],
        )
        .unwrap();
        let st = load(&root);
        assert_eq!(st.scrubbed_folders.len(), 1);
        assert_eq!(st.account_keys, vec!["Business1", "Business2"]);

        // Add second root.
        record_scrubbed_root(&root, &od2, &["Business1".into()]).unwrap();
        assert_eq!(load(&root).scrubbed_folders.len(), 2);

        // Unrecording first root leaves second root and account_keys intact.
        unrecord_scrubbed_root(&root, &od1, &["Business1".into()]).unwrap();
        let after_first = load(&root);
        assert_eq!(after_first.scrubbed_folders, vec![od2.clone()]);
        assert_eq!(after_first.account_keys, vec!["Business1", "Business2"]);
        assert!(is_required(&root));

        // Unrecording last root removes the file cleanly.
        unrecord_scrubbed_root(&root, &od2, &[]).unwrap();
        assert!(!is_required(&root));
        assert!(!load(&root).is_active());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_reset_file_fails_safe_to_wildcard_reset() {
        let root = unique_temp_dir("corrupt-marker");
        std::fs::write(state_path(&root), b"{not valid json!!!").unwrap();

        assert!(is_required(&root));
        let st = load(&root);
        assert!(st.is_active());
        assert_eq!(st.account_keys, vec!["*"]);

        // Unrecording a folder when the marker is corrupt must not clear the wildcard flag.
        unrecord_scrubbed_root(&root, &root.join("SomeFolder"), &[]).unwrap();
        assert!(is_required(&root));
        assert_eq!(load(&root).account_keys, vec!["*"]);

        clear(&root).unwrap();
        assert!(!is_required(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn neutralizes_only_sync_dbs_and_preserves_account_config() {
        let settings = unique_temp_dir("neutralize-selective");
        let personal = settings.join("Personal");
        let business1 = settings.join("Business1");
        let unrelated = settings.join("OtherTool");
        std::fs::create_dir_all(&personal).unwrap();
        std::fs::create_dir_all(&business1).unwrap();
        std::fs::create_dir_all(&unrelated).unwrap();

        let sync_files = [
            "SyncEngineDatabase.db",
            "SyncEngineDatabase.db-wal",
            "SyncEngineDatabase.db-shm",
            "SafeDelete.db",
            "SafeDelete.db-wal",
            "SafeDelete.db-shm",
            "OCSI.db",
            "OCSI.db-wal",
            "OCSI.db-shm",
            "UXDatabase.db",
            "1234abcd.dat",
            "1234abcd.dat.previous",
        ];
        let preserved_files = [
            "global.ini",
            "cid.ini",
            "ClientPolicy.ini",
            "SettingsDatabase.db",
            "KFM.db",
            "CxP.db",
            "ECSConfig.json",
        ];

        for dir in [&personal, &business1] {
            for f in sync_files {
                std::fs::write(dir.join(f), b"stale sync state").unwrap();
            }
            for f in preserved_files {
                std::fs::write(dir.join(f), b"account config").unwrap();
            }
        }
        std::fs::write(unrelated.join("SyncEngineDatabase.db"), b"leave untouched").unwrap();

        // Targeted account reset touches ONLY Business1.
        let report = neutralize_onedrive_settings_dir(&settings, &["business1".into()]).unwrap();
        assert_eq!(report.target_accounts, vec!["Business1"]);
        assert_eq!(report.removed_files, sync_files.len());
        for f in sync_files {
            assert!(!business1.join(f).exists(), "{f} should be deleted in Business1");
            assert!(personal.join(f).exists(), "{f} should stay untouched in Personal");
        }
        for f in preserved_files {
            assert!(business1.join(f).exists(), "{f} config must be preserved in Business1");
        }

        // Wildcard/empty reset neutralizes Personal as well while leaving unrelated dirs untouched.
        let wildcard_report = neutralize_onedrive_settings_dir(&settings, &[]).unwrap();
        assert_eq!(wildcard_report.target_accounts, vec!["Business1", "Personal"]);
        assert_eq!(wildcard_report.removed_files, sync_files.len());
        for f in sync_files {
            assert!(!personal.join(f).exists(), "{f} should be deleted in Personal");
        }
        for f in preserved_files {
            assert!(personal.join(f).exists(), "{f} config must be preserved in Personal");
        }
        assert!(unrelated.join("SyncEngineDatabase.db").exists());

        let _ = std::fs::remove_dir_all(&settings);
    }

    #[test]
    fn neutralize_fails_closed_when_db_cannot_be_deleted() {
        let settings = unique_temp_dir("fail-closed");
        let business1 = settings.join("Business1");
        std::fs::create_dir_all(&business1).unwrap();

        // A non-empty directory named SyncEngineDatabase.db cannot be removed by remove_file.
        let blocking_dir = business1.join("SyncEngineDatabase.db");
        std::fs::create_dir_all(&blocking_dir).unwrap();
        std::fs::write(blocking_dir.join("child"), b"locked").unwrap();

        let err = neutralize_onedrive_settings_dir(&settings, &["Business1".into()]).unwrap_err();
        assert!(
            err.contains("SyncEngineDatabase.db"),
            "error should name blocking file: {err}"
        );
        assert!(blocking_dir.exists());

        let _ = std::fs::remove_dir_all(&settings);
    }

    #[test]
    fn remove_folder_sentinel_removes_readonly_marker_and_preserves_other_files() {
        let folder = unique_temp_dir("sentinel");
        let sentinel = folder.join(ONEDRIVE_FOLDER_SENTINEL);
        let desktop_ini = folder.join("desktop.ini");
        let user_doc = folder.join("doc.txt");

        std::fs::write(&sentinel, b"sentinel").unwrap();
        let mut perms = std::fs::metadata(&sentinel).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&sentinel, perms).unwrap();

        std::fs::write(&desktop_ini, b"[.ShellClassInfo]").unwrap();
        std::fs::write(&user_doc, b"hello").unwrap();

        assert!(remove_folder_sentinel(&folder).unwrap());
        assert!(!sentinel.exists());
        assert!(desktop_ini.exists());
        assert!(user_doc.exists());

        // Missing sentinel returns Ok(false).
        assert!(!remove_folder_sentinel(&folder).unwrap());

        let _ = std::fs::remove_dir_all(&folder);
    }
}
