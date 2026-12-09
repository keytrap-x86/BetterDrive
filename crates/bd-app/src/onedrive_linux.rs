//! Linux: there is no official OneDrive app, but many people run the open
//! source `onedrive` client. This finds it, reads the settings BetterDrive
//! can take over, stops its background service and brings it back. Its
//! folder and its configuration are never touched.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::host::{DetectedDrive, OneDriveDiscovery, OneDriveFound};

/// What was changed, kept to put it back.
const UNDO_FILE: &str = "onedrive-stopped.json";
const TAKEOVER_FILE: &str = "takeover-state.json";

#[derive(Serialize, Deserialize)]
struct Undo {
    /// The service that was stopped, and whether it started at sign-in.
    #[serde(default)]
    unit: String,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    active: bool,
    /// XDG autostart `.desktop` files moved aside (`original -> backup`).
    #[serde(default)]
    disabled_autostart: Vec<(PathBuf, PathBuf)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LinuxTakeoverRecord {
    pub folder: PathBuf,
    pub backup: PathBuf,
}

/// What the client's configuration file says that matters here.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ClientConfig {
    pub sync_dir: Option<String>,
    pub drive_id: Option<String>,
    pub exclude: Vec<String>,
    /// Bytes per second, for downloads and uploads alike. 0: no limit.
    pub rate_limit: u64,
}

/// Reads `key = "value"` lines. `skip_file` and `skip_dir` hold patterns
/// separated by `|`.
pub fn parse_config(text: &str) -> ClientConfig {
    let mut config = ClientConfig::default();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches('"').trim();
        match key.trim() {
            "sync_dir" if !value.is_empty() => config.sync_dir = Some(value.to_owned()),
            "drive_id" if !value.is_empty() => config.drive_id = Some(value.to_owned()),
            "skip_file" | "skip_dir" => config.exclude.extend(
                value
                    .split('|')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned),
            ),
            "rate_limit" => config.rate_limit = value.parse().unwrap_or(0),
            _ => {}
        }
    }
    config
}

/// Encodes a local filesystem path as a read-only, immutable SQLite URI so opening
/// the Linux `onedrive` client's `items.sqlite3` never modifies, locks, or creates
/// `-wal`/`-shm` sidecar files.
fn sqlite_readonly_uri(path: &Path) -> Option<String> {
    let raw = path.to_str()?;
    let mut encoded = String::with_capacity(raw.len() + 32);
    encoded.push_str("file:");
    for b in raw.bytes() {
        match b {
            b'%' => encoded.push_str("%25"),
            b'?' => encoded.push_str("%3F"),
            b'#' => encoded.push_str("%23"),
            _ => encoded.push(b as char),
        }
    }
    encoded.push_str("?mode=ro&immutable=1");
    Some(encoded)
}

/// Reads the local `driveId` from the Linux `onedrive` client's `items.sqlite3`
/// strictly read-only without locking or modifying the database.
/// Returns `None` if the database is absent, unreadable, empty, or ambiguous.
fn read_drive_id_from_sqlite(db_path: &Path) -> Option<String> {
    if !db_path.is_file() {
        return None;
    }
    let uri = sqlite_readonly_uri(db_path)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI;
    let conn = Connection::open_with_flags(uri, flags).ok()?;

    let query_single = |sql: &str| -> Option<String> {
        let mut stmt = conn.prepare(sql).ok()?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .ok()?;
        let mut ids: Vec<String> = Vec::new();
        for row in rows {
            let Ok(raw) = row else { continue };
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !ids.iter().any(|existing| existing == trimmed) {
                ids.push(trimmed.to_owned());
                if ids.len() > 1 {
                    return None;
                }
            }
        }
        (ids.len() == 1).then(|| ids.pop()).flatten()
    };

    // Prefer the root item row so shared/remote items from other drives do not cause ambiguity.
    if let Some(root_id) = query_single(
        "SELECT DISTINCT driveId FROM item WHERE type = 'root' AND driveId IS NOT NULL AND TRIM(driveId) != '' LIMIT 2",
    ) {
        return Some(root_id);
    }

    query_single("SELECT DISTINCT driveId FROM item WHERE driveId IS NOT NULL AND TRIM(driveId) != '' LIMIT 2")
}

fn build_detected_drive(
    folder: &Path,
    onedrive_config_dir: &Path,
    config: &ClientConfig,
    sys_unit: Option<&str>,
) -> DetectedDrive {
    let (files, bytes) = crate::host::dir_disk_usage(folder);
    let label = folder
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "OneDrive".to_owned());
    let mut warnings = Vec::new();
    if let Some(unit) = sys_unit {
        warnings.push(rust_i18n::t!("wizard.warn_linux_system_service", unit = unit).into_owned());
    }
    let drive_id = config
        .drive_id
        .clone()
        .or_else(|| read_drive_id_from_sqlite(&onedrive_config_dir.join("items.sqlite3")));
    DetectedDrive {
        kind: None,
        label,
        drive_id,
        folder: folder.to_path_buf(),
        hydrated_files: files,
        hydrated_bytes: bytes,
        can_take_over_in_place: sys_unit.is_none(),
        warnings,
        ..DetectedDrive::default()
    }
}

fn expand(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if path == "~" => home.to_owned(),
        None => PathBuf::from(path),
    }
}

fn installed() -> bool {
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("onedrive").is_file()))
}

fn systemctl(args: &[&str]) -> Option<(bool, String)> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    Some((
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).trim().to_owned(),
    ))
}

fn is_active(unit: &str) -> bool {
    systemctl(&["is-active", unit]).is_some_and(|(_, state)| state == "active")
}

/// Parses batched `systemctl --user show --property=Id,UnitFileState,ActiveState` output
/// into `(unit_name, enabled, active)` tuples for units that are enabled or active.
fn parse_systemctl_show(output: &str) -> Vec<(String, bool, bool)> {
    let mut found = Vec::new();
    for block in output.split("\n\n") {
        let mut id = "";
        let mut unit_file_state = "";
        let mut active_state = "";
        for line in block.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            match key.trim() {
                "Id" => id = value.trim(),
                "UnitFileState" => unit_file_state = value.trim(),
                "ActiveState" => active_state = value.trim(),
                _ => {}
            }
        }
        if id.is_empty() {
            continue;
        }
        let enabled = unit_file_state == "enabled";
        let active = active_state == "active";
        if enabled || active {
            found.push((id.to_owned(), enabled, active));
        }
    }
    found
}

/// All matching user systemd units for the Linux `onedrive` client that are enabled or active.
/// Queries all candidate units in a single `systemctl --user show` invocation.
fn units() -> Vec<(String, bool, bool)> {
    let mut candidates = vec!["onedrive.service".to_owned()];
    if let Ok(user) = std::env::var("USER") {
        if !user.is_empty()
            && user
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        {
            candidates.push(format!("onedrive@{user}.service"));
        }
    }
    let mut args = vec!["show", "--property=Id,UnitFileState,ActiveState"];
    for candidate in &candidates {
        args.push(candidate.as_str());
    }
    let Some((ok, stdout)) = systemctl(&args) else {
        return Vec::new();
    };
    if !ok || stdout.is_empty() {
        return Vec::new();
    }
    parse_systemctl_show(&stdout)
}

fn onedrive_process_running() -> bool {
    // SAFETY: `libc::getuid()` is always safe to call and has no preconditions.
    let uid = unsafe { libc::getuid() }.to_string();
    Command::new("pgrep")
        .args(["-u", &uid, "-x", "onedrive"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn stop_onedrive_processes() -> bool {
    if !onedrive_process_running() {
        return true;
    }
    // SAFETY: `libc::getuid()` is always safe to call and has no preconditions.
    let uid = unsafe { libc::getuid() }.to_string();
    let _ = Command::new("pkill")
        .args(["-TERM", "-u", &uid, "-x", "onedrive"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    for _ in 0..20 {
        if !onedrive_process_running() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    let _ = Command::new("pkill")
        .args(["-KILL", "-u", &uid, "-x", "onedrive"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    std::thread::sleep(std::time::Duration::from_millis(200));
    !onedrive_process_running()
}

fn is_known_unit(name: &str) -> bool {
    name == "onedrive.service"
        || name
            .strip_prefix("onedrive@")
            .and_then(|s| s.strip_suffix(".service"))
            .is_some_and(|u| !u.is_empty() && u.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
}

fn find_autostart_files() -> Vec<PathBuf> {
    let Some(autostart_dir) = dirs::config_dir().map(|d| d.join("autostart")) else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(autostart_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|ext| ext == "desktop")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().contains("onedrive"))
        })
        .collect()
}

fn system_onedrive_unit() -> Option<String> {
    let user = std::env::var("USER").ok()?;
    if user.is_empty() || !user.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) {
        return None;
    }
    let unit = format!("onedrive@{user}.service");
    let active = Command::new("systemctl")
        .args(["is-active", &unit])
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "active");
    active.then_some(unit)
}

pub fn find() -> Option<OneDriveFound> {
    find_with_scope(OneDriveDiscovery::WithDriveAudit)
}

pub fn find_status() -> Option<OneDriveFound> {
    find_with_scope(OneDriveDiscovery::StatusOnly)
}

fn build_found(
    home: &Path,
    onedrive_config_dir: &Path,
    config: ClientConfig,
    services: &[(String, bool, bool)],
    autostart_files: &[PathBuf],
    sys_unit: Option<&str>,
    proc_running: bool,
    scope: OneDriveDiscovery,
) -> OneDriveFound {
    let folder = expand(config.sync_dir.as_deref().unwrap_or("~/OneDrive"), home);
    let mut drives = Vec::new();
    let mut folders = Vec::new();
    if folder.is_dir() {
        if scope == OneDriveDiscovery::WithDriveAudit {
            drives.push(build_detected_drive(
                &folder,
                onedrive_config_dir,
                &config,
                sys_unit,
            ));
        }
        folders.push(folder);
    }
    OneDriveFound {
        running: services.iter().any(|(_, _, active)| *active) || sys_unit.is_some() || proc_running,
        autostart: services.iter().any(|(_, enabled, _)| *enabled) || !autostart_files.is_empty(),
        accounts: Vec::new(),
        folders,
        drives,
        redirected: Vec::new(),
        redirected_folders: Vec::new(),
        gpo_policies: Vec::new(),
        open_office_apps: Vec::new(),
        download_limit_kbps: config.rate_limit.saturating_add(1023) / 1024,
        upload_limit_kbps: config.rate_limit.saturating_add(1023) / 1024,
        exclude: config.exclude,
        selective_sync_exclusions: Vec::new(),
        ..OneDriveFound::default()
    }
}

fn find_with_scope(scope: OneDriveDiscovery) -> Option<OneDriveFound> {
    let home = dirs::home_dir()?;
    let onedrive_config_dir = dirs::config_dir()?.join("onedrive");
    let config_file = onedrive_config_dir.join("config");
    let text = std::fs::read_to_string(&config_file).ok();
    let services = units();
    let autostart_files = find_autostart_files();
    let sys_unit = system_onedrive_unit();
    let proc_running = onedrive_process_running();
    if !installed()
        && text.is_none()
        && services.is_empty()
        && autostart_files.is_empty()
        && sys_unit.is_none()
        && !proc_running
    {
        return None;
    }
    let config = parse_config(text.as_deref().unwrap_or(""));
    Some(build_found(
        &home,
        &onedrive_config_dir,
        config,
        &services,
        &autostart_files,
        sys_unit.as_deref(),
        proc_running,
        scope,
    ))
}

pub fn stopped(data_dir: &Path) -> bool {
    data_dir.join(UNDO_FILE).exists()
}

pub fn takeover_active(account_data_dir: &Path) -> bool {
    account_data_dir.join(TAKEOVER_FILE).is_file()
}

pub fn load_takeover_record(account_data_dir: &Path) -> Option<LinuxTakeoverRecord> {
    std::fs::read(account_data_dir.join(TAKEOVER_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
}

pub fn save_takeover_record(account_data_dir: &Path, rec: &LinuxTakeoverRecord) -> Result<(), String> {
    let text = serde_json::to_vec_pretty(rec).map_err(|e| e.to_string())?;
    bd_model::private_fs::write_private_atomic(&account_data_dir.join(TAKEOVER_FILE), &text).map_err(|e| e.to_string())
}

pub fn clear_takeover_record(account_data_dir: &Path) {
    let _ = std::fs::remove_file(account_data_dir.join(TAKEOVER_FILE));
}

/// Stops the client's service(s), disables any XDG autostart entries, and terminates
/// any lingering user `onedrive` monitor process.
pub fn stop(data_dir: &Path) -> Result<(), String> {
    if let Some(sys_unit) = system_onedrive_unit() {
        return Err(rust_i18n::t!("wizard.err_linux_system_service_active", unit = sys_unit).into_owned());
    }
    let undo_path = data_dir.join(UNDO_FILE);
    let mut undo = std::fs::read_to_string(&undo_path)
        .ok()
        .and_then(|t| serde_json::from_str::<Undo>(&t).ok())
        .unwrap_or(Undo {
            unit: String::new(),
            enabled: false,
            active: false,
            disabled_autostart: Vec::new(),
        });
    for (u, enabled, active) in units() {
        let (ok, _) = systemctl(&["disable", "--now", &u])
            .ok_or_else(|| rust_i18n::t!("wizard.err_linux_systemctl_missing").into_owned())?;
        if !ok || is_active(&u) {
            return Err(rust_i18n::t!("error.onedrive_running").into_owned());
        }
        if undo.unit.is_empty() {
            undo.unit = u;
            undo.enabled = enabled;
            undo.active = active;
        }
    }
    let backup_dir = data_dir.join("disabled-autostart");
    for file in find_autostart_files() {
        if let Some(name) = file.file_name() {
            let _ = std::fs::create_dir_all(&backup_dir);
            let dst = backup_dir.join(name);
            if std::fs::rename(&file, &dst).is_ok()
                && !undo.disabled_autostart.iter().any(|(orig, _)| orig == &file)
            {
                undo.disabled_autostart.push((file, dst));
            }
        }
    }
    if !undo.unit.is_empty() || !undo.disabled_autostart.is_empty() {
        let note = serde_json::to_string(&undo).map_err(|e| e.to_string())?;
        std::fs::write(&undo_path, note).map_err(|e| e.to_string())?;
    }
    if !stop_onedrive_processes() {
        return Err(rust_i18n::t!("error.onedrive_running").into_owned());
    }
    Ok(())
}

/// Undoes [`stop`].
pub fn restore(data_dir: &Path) -> Result<(), String> {
    let file = data_dir.join(UNDO_FILE);
    let text = std::fs::read_to_string(&file).map_err(|e| e.to_string())?;
    let undo: Undo = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    if !undo.unit.is_empty() {
        if !is_known_unit(&undo.unit) {
            return Err(rust_i18n::t!("wizard.err_linux_unknown_service").into_owned());
        }
        if undo.enabled {
            let (ok, _) = systemctl(&["enable", &undo.unit])
                .ok_or_else(|| rust_i18n::t!("wizard.err_linux_systemctl_missing").into_owned())?;
            if !ok {
                return Err(rust_i18n::t!("wizard.err_linux_reenable_failed").into_owned());
            }
        }
        if undo.active {
            let (ok, _) = systemctl(&["start", &undo.unit])
                .ok_or_else(|| rust_i18n::t!("wizard.err_linux_systemctl_missing").into_owned())?;
            if !ok {
                return Err(rust_i18n::t!("wizard.err_linux_restart_failed").into_owned());
            }
        }
    }
    for (orig, backup) in &undo.disabled_autostart {
        if backup.exists() {
            if let Some(parent) = orig.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::rename(backup, orig);
        }
    }
    std::fs::remove_file(file).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_settings_worth_taking_over_are_read() {
        let config = parse_config(
            "# OneDrive client\nsync_dir = \"~/Cloud\"\ndrive_id = \"b!abc123\"\nskip_file = \"~*|.~*|*.tmp\"\nskip_dir = \"node_modules\"\nrate_limit = \"131072\"\nmonitor_interval = \"300\"\n",
        );
        assert_eq!(config.sync_dir.as_deref(), Some("~/Cloud"));
        assert_eq!(config.drive_id.as_deref(), Some("b!abc123"));
        assert_eq!(config.exclude, ["~*", ".~*", "*.tmp", "node_modules"]);
        assert_eq!(config.rate_limit, 131072);
        assert_eq!(parse_config(""), ClientConfig::default());
        assert_eq!(parse_config("drive_id = \"\"").drive_id, None);
    }

    #[test]
    fn the_home_folder_is_spelled_out() {
        let home = Path::new("/home/sam");
        assert_eq!(expand("~/Cloud", home), Path::new("/home/sam/Cloud"));
        assert_eq!(expand("/srv/drive", home), Path::new("/srv/drive"));
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "bd-onedrive-linux-test-{}-{}-{}",
                std::process::id(),
                n,
                label
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn reads_drive_id_from_sqlite_strictly_read_only() {
        let tmp = TempDir::new("sqlite-ro");
        let db_path = tmp.0.join("items.sqlite3");
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE item (driveId TEXT, id TEXT, type TEXT);
                 INSERT INTO item (driveId, id, type) VALUES ('b!business-drive-1', 'root-1', 'root');
                 INSERT INTO item (driveId, id, type) VALUES ('b!shared-drive-2', 'remote-1', 'remote');",
            )
            .unwrap();
        }
        let mtime_before = std::fs::metadata(&db_path).unwrap().modified().unwrap();

        assert_eq!(
            read_drive_id_from_sqlite(&db_path).as_deref(),
            Some("b!business-drive-1")
        );
        assert!(!tmp.0.join("items.sqlite3-wal").exists());
        assert!(!tmp.0.join("items.sqlite3-shm").exists());
        assert_eq!(
            std::fs::metadata(&db_path).unwrap().modified().unwrap(),
            mtime_before
        );

        // Missing or ambiguous (multiple drives without a root row) must fail closed.
        assert_eq!(read_drive_id_from_sqlite(&tmp.0.join("missing.sqlite3")), None);
        let ambig_path = tmp.0.join("ambig.sqlite3");
        {
            let conn = Connection::open(&ambig_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE item (driveId TEXT, id TEXT, type TEXT);
                 INSERT INTO item (driveId, id, type) VALUES ('drive-a', '1', 'file');
                 INSERT INTO item (driveId, id, type) VALUES ('drive-b', '2', 'file');",
            )
            .unwrap();
        }
        assert_eq!(read_drive_id_from_sqlite(&ambig_path), None);
    }

    #[test]
    fn linux_drive_without_local_drive_id_fails_closed_and_matching_drive_id_qualifies() {
        let tmp = TempDir::new("takeover-match");
        let sync_dir = tmp.0.join("OneDrive");
        let cfg_dir = tmp.0.join("config");
        std::fs::create_dir_all(&sync_dir).unwrap();
        std::fs::create_dir_all(&cfg_dir).unwrap();

        let account = crate::state::Account {
            name: "Sam".into(),
            email: "sam@contoso.com".into(),
            personal: false,
            drive_id: Some("b!linux-drive-42".into()),
            web_url: Some("https://contoso-my.sharepoint.com/personal/sam_contoso_com/Documents".into()),
            tenant_id: Some("72f988bf-86f1-41af-91ab-2d7cd011db47".into()),
            ..crate::state::Account::default()
        };

        // No config drive_id and no items.sqlite3 -> kind is None, drive_id is None -> fails closed.
        let unknown_drive = build_detected_drive(&sync_dir, &cfg_dir, &ClientConfig::default(), None);
        assert_eq!(unknown_drive.kind, None);
        assert_eq!(unknown_drive.drive_id, None);
        let found_unknown = OneDriveFound {
            drives: vec![unknown_drive],
            ..OneDriveFound::default()
        };
        assert!(crate::state::select_matching_takeover_drive(
            Some(&account),
            Some(&found_unknown),
            false,
            false,
            true,
        )
        .is_none());

        // Matching drive_id from items.sqlite3 -> kind remains None and drive qualifies for takeover.
        {
            let conn = Connection::open(cfg_dir.join("items.sqlite3")).unwrap();
            conn.execute_batch(
                "CREATE TABLE item (driveId TEXT, id TEXT, type TEXT);
                 INSERT INTO item (driveId, id, type) VALUES ('b!linux-drive-42', 'root-id', 'root');",
            )
            .unwrap();
        }
        let verified_drive = build_detected_drive(&sync_dir, &cfg_dir, &ClientConfig::default(), None);
        assert_eq!(verified_drive.kind, None);
        assert_eq!(verified_drive.drive_id.as_deref(), Some("b!linux-drive-42"));
        let found_verified = OneDriveFound {
            drives: vec![verified_drive.clone()],
            ..OneDriveFound::default()
        };
        assert_eq!(
            crate::state::select_matching_takeover_drive(
                Some(&account),
                Some(&found_verified),
                false,
                false,
                true,
            ),
            Some(verified_drive)
        );

        // Mismatched drive_id from config -> fails closed.
        let wrong_cfg = parse_config("drive_id = \"b!other-drive-99\"\n");
        let wrong_drive = build_detected_drive(&sync_dir, &cfg_dir, &wrong_cfg, None);
        assert_eq!(wrong_drive.drive_id.as_deref(), Some("b!other-drive-99"));
        let found_wrong = OneDriveFound {
            drives: vec![wrong_drive],
            ..OneDriveFound::default()
        };
        assert!(crate::state::select_matching_takeover_drive(
            Some(&account),
            Some(&found_wrong),
            false,
            false,
            true,
        )
        .is_none());
    }

    #[test]
    fn batched_systemctl_show_output_is_parsed() {
        let output = "\
Id=onedrive.service
ActiveState=inactive
UnitFileState=disabled

Id=onedrive@sam.service
ActiveState=active
UnitFileState=enabled
";
        assert_eq!(
            parse_systemctl_show(output),
            vec![("onedrive@sam.service".to_owned(), true, true)]
        );
        assert!(parse_systemctl_show("").is_empty());
    }

    #[test]
    fn status_only_skips_drive_audit_while_full_audit_counts_files() {
        let tmp = std::env::temp_dir().join(format!("bd-linux-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let od_dir = tmp.join("OneDrive");
        let sub = od_dir.join("Docs");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("notes.txt"), b"hello world").unwrap();

        let status = build_found(
            &tmp,
            &tmp,
            ClientConfig::default(),
            &[("onedrive.service".to_owned(), true, true)],
            &[],
            None,
            false,
            OneDriveDiscovery::StatusOnly,
        );
        assert!(status.running);
        assert!(status.autostart);
        assert_eq!(status.folders, vec![od_dir.clone()]);
        assert!(status.drives.is_empty());

        let full = build_found(
            &tmp,
            &tmp,
            ClientConfig::default(),
            &[("onedrive.service".to_owned(), true, true)],
            &[],
            None,
            false,
            OneDriveDiscovery::WithDriveAudit,
        );
        assert_eq!(full.drives.len(), 1);
        assert_eq!(full.drives[0].hydrated_files, 1);
        assert_eq!(full.drives[0].hydrated_bytes, 11);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
