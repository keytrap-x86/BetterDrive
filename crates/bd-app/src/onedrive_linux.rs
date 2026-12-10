//! Linux: there is no official OneDrive app, but many people run the open
//! source `onedrive` client. This finds all configured profiles, reads the
//! settings and `sync_list` BetterDrive can take over, stops its background
//! services and brings them back. Its folders and configuration files are
//! never modified or deleted.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::host::{DetectedDrive, DetectedDriveKind, OneDriveDiscovery, OneDriveFound};

/// What was changed, kept to put it back.
const UNDO_FILE: &str = "onedrive-stopped.json";
const TAKEOVER_FILE: &str = "takeover-state.json";
pub const RESTORE_ON_UNINSTALL_FLAG: &str = "--restore-on-uninstall";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct StoppedUnit {
    unit: String,
    enabled: bool,
    active: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct Undo {
    /// Legacy single-unit fields kept for backward compatibility with older undo files.
    #[serde(default)]
    unit: String,
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    active: bool,
    /// All stopped user systemd units, including template instances (`onedrive@<profile>.service`).
    #[serde(default)]
    units: Vec<StoppedUnit>,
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
    pub skip_file: Vec<String>,
    pub skip_dir: Vec<String>,
    /// Bytes per second, for downloads and uploads alike. 0: no limit.
    pub rate_limit: u64,
}

/// Parsed `<confdir>/sync_list` selective sync rules.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncList {
    /// Normalized positive inclusion rules (e.g. `"Documents"`, `"Work/Projects"`, `"*"`).
    pub include: Vec<String>,
    /// Normalized negative exclusion rules with leading `!` / `-` stripped.
    pub exclude: Vec<String>,
    /// File-level wildcard rules that folder-level `Prefs.hidden_folders` cannot enforce.
    pub unmapped_file_wildcards: Vec<String>,
}

/// Minimal remote folder metadata used when resolving `sync_list` against `state.db`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteChild {
    pub id: String,
    pub name: String,
    pub is_folder: bool,
}

/// Reads `key = "value"` lines. `skip_file` and `skip_dir` hold patterns
/// separated by `|` and are kept distinct.
pub fn parse_config(text: &str) -> ClientConfig {
    let mut config = ClientConfig::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().trim_matches(['"', '\'']).trim();
        match key.trim() {
            "sync_dir" if !value.is_empty() => config.sync_dir = Some(value.to_owned()),
            "drive_id" if !value.is_empty() => config.drive_id = Some(value.to_owned()),
            "skip_file" => config.skip_file.extend(
                value
                    .split('|')
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                    .map(str::to_owned),
            ),
            "skip_dir" => config.skip_dir.extend(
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
        let rows = stmt.query_map([], |row| row.get::<_, String>(0)).ok()?;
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

fn build_detected_drive(folder: &Path, confdir: &Path, config: &ClientConfig, sys_unit: Option<&str>) -> DetectedDrive {
    let (files, bytes) = crate::host::dir_disk_usage(folder);
    let label = folder
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "OneDrive".to_owned());
    let mut warnings = Vec::new();
    if let Some(unit) = sys_unit {
        warnings.push(rust_i18n::t!("wizard.warn_linux_system_service", unit = unit).into_owned());
    }
    let sync_list_path = confdir.join("sync_list");
    let sync_list = sync_list_path.is_file().then_some(sync_list_path);
    if let Some(ref sl_path) = sync_list {
        if let Ok(sl_text) = std::fs::read_to_string(sl_path) {
            let parsed = parse_sync_list(&sl_text);
            if !parsed.unmapped_file_wildcards.is_empty() {
                warnings.push(
                    rust_i18n::t!(
                        "wizard.warn_linux_sync_list_file_wildcards",
                        patterns = parsed.unmapped_file_wildcards.join(", ")
                    )
                    .into_owned(),
                );
            }
        }
    }
    let kind = config.drive_id.as_ref().map(|_| DetectedDriveKind::SharePointLibrary);
    let drive_id = config
        .drive_id
        .clone()
        .or_else(|| read_drive_id_from_sqlite(&confdir.join("items.sqlite3")));
    DetectedDrive {
        kind,
        label,
        drive_id,
        folder: folder.to_path_buf(),
        hydrated_files: files,
        hydrated_bytes: bytes,
        can_take_over_in_place: sys_unit.is_none(),
        warnings,
        confdir: Some(confdir.to_path_buf()),
        sync_list,
        skip_dir: config.skip_dir.clone(),
        skip_file: config.skip_file.clone(),
        rate_limit: config.rate_limit,
        ..DetectedDrive::default()
    }
}

/// Parses an open-source `onedrive` `sync_list` file, ignoring blank lines and
/// `#` / `;` comments, separating inclusions from `!` / `-` exclusions, and
/// flagging file-level wildcard rules that folder-level `hidden_folders` cannot enforce.
pub fn parse_sync_list(text: &str) -> SyncList {
    let mut parsed = SyncList::default();
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let (is_exclude, rest) = if let Some(r) = line.strip_prefix('!').or_else(|| line.strip_prefix('-')) {
            (true, r.trim())
        } else {
            (false, line)
        };
        let normalized = normalize_sync_list_rule(rest);
        if normalized.is_empty() {
            continue;
        }
        // Pure `*` (or `/*`) means include/exclude all; `dir/*` with no other wildcards means `dir`.
        if normalized == "*" {
            if is_exclude {
                parsed.exclude.push(normalized);
            } else {
                parsed.include.push(normalized);
            }
            continue;
        }
        let cleaned = if let Some(prefix) = normalized.strip_suffix("/*") {
            if !prefix.is_empty() && !prefix.contains(['*', '?']) {
                prefix.to_owned()
            } else {
                normalized.clone()
            }
        } else {
            normalized.clone()
        };
        if cleaned.contains(['*', '?']) {
            parsed.unmapped_file_wildcards.push(line.to_owned());
        }
        if is_exclude {
            parsed.exclude.push(cleaned);
        } else {
            parsed.include.push(cleaned);
        }
    }
    parsed
}

fn normalize_sync_list_rule(rule: &str) -> String {
    let replaced = rule.trim().replace('\\', "/");
    replaced
        .split('/')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("/")
}

/// Resolves `sync_list` folder rules against a remote folder tree and returns the
/// OneDrive folder IDs that should be stored in `Prefs.hidden_folders`.
/// Missing remote paths are reported via `warn` and skipped without failing.
pub fn resolve_sync_list_hidden_folders<F, W>(
    root_id: &str,
    sync_list: &SyncList,
    mut list_children: F,
    mut warn: W,
) -> Vec<String>
where
    F: FnMut(&str) -> Result<Vec<RemoteChild>, String>,
    W: FnMut(String),
{
    let include_all = sync_list.include.iter().any(|r| r == "*");
    let folder_includes: Vec<(String, Vec<String>)> = sync_list
        .include
        .iter()
        .filter(|r| *r != "*" && !r.contains(['*', '?']))
        .map(|r| {
            let segs = r.split('/').map(|s| s.to_lowercase()).collect::<Vec<_>>();
            (r.clone(), segs)
        })
        .collect();
    let folder_excludes: Vec<(String, Vec<String>)> = sync_list
        .exclude
        .iter()
        .filter(|r| *r != "*" && !r.contains(['*', '?']))
        .map(|r| {
            let segs = r.split('/').map(|s| s.to_lowercase()).collect::<Vec<_>>();
            (r.clone(), segs)
        })
        .collect();

    if folder_includes.is_empty() && folder_excludes.is_empty() {
        return Vec::new();
    }

    let allowlist_mode = !folder_includes.is_empty() && !include_all;
    let mut matched_includes = vec![false; folder_includes.len()];
    let mut matched_excludes = vec![false; folder_excludes.len()];
    let mut hidden = Vec::new();
    let mut hidden_set = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    fn walk<F, W>(
        folder_id: &str,
        rel_segs: &[String],
        inside_include: bool,
        allowlist_mode: bool,
        folder_includes: &[(String, Vec<String>)],
        folder_excludes: &[(String, Vec<String>)],
        matched_includes: &mut [bool],
        matched_excludes: &mut [bool],
        hidden: &mut Vec<String>,
        hidden_set: &mut HashSet<String>,
        list_children: &mut F,
        warn: &mut W,
        depth: usize,
    ) where
        F: FnMut(&str) -> Result<Vec<RemoteChild>, String>,
        W: FnMut(String),
    {
        if depth > 64 {
            return;
        }
        let children = match list_children(folder_id) {
            Ok(c) => c,
            Err(e) => {
                warn(format!("Could not list remote folder while importing sync_list: {e}"));
                return;
            }
        };
        for child in children {
            if !child.is_folder {
                continue;
            }
            let mut child_segs = rel_segs.to_vec();
            child_segs.push(child.name.to_lowercase());

            // Check exact exclusion match first.
            let mut excluded = false;
            for (i, (_, exc)) in folder_excludes.iter().enumerate() {
                if *exc == child_segs {
                    matched_excludes[i] = true;
                    excluded = true;
                }
            }
            if excluded {
                if hidden_set.insert(child.id.clone()) {
                    hidden.push(child.id);
                }
                continue;
            }

            let mut exact_include = false;
            let mut is_ancestor_of_include = false;
            for (i, (_, inc)) in folder_includes.iter().enumerate() {
                if *inc == child_segs {
                    matched_includes[i] = true;
                    exact_include = true;
                } else if inc.len() > child_segs.len() && inc.starts_with(&child_segs) {
                    is_ancestor_of_include = true;
                }
            }
            let covered_by_include = inside_include || exact_include;
            let has_descendant_exclude = folder_excludes
                .iter()
                .any(|(_, exc)| exc.len() > child_segs.len() && exc.starts_with(&child_segs));

            if allowlist_mode {
                if !covered_by_include && !is_ancestor_of_include {
                    if hidden_set.insert(child.id.clone()) {
                        hidden.push(child.id);
                    }
                } else if is_ancestor_of_include || has_descendant_exclude {
                    walk(
                        &child.id,
                        &child_segs,
                        covered_by_include,
                        allowlist_mode,
                        folder_includes,
                        folder_excludes,
                        matched_includes,
                        matched_excludes,
                        hidden,
                        hidden_set,
                        list_children,
                        warn,
                        depth + 1,
                    );
                }
            } else if has_descendant_exclude {
                walk(
                    &child.id,
                    &child_segs,
                    true,
                    allowlist_mode,
                    folder_includes,
                    folder_excludes,
                    matched_includes,
                    matched_excludes,
                    hidden,
                    hidden_set,
                    list_children,
                    warn,
                    depth + 1,
                );
            }
        }
    }

    walk(
        root_id,
        &[],
        !allowlist_mode,
        allowlist_mode,
        &folder_includes,
        &folder_excludes,
        &mut matched_includes,
        &mut matched_excludes,
        &mut hidden,
        &mut hidden_set,
        &mut list_children,
        &mut warn,
        0,
    );

    for (i, (raw, _)) in folder_includes.iter().enumerate() {
        if !matched_includes[i] {
            warn(format!("sync_list folder not found on remote drive (skipped): {raw}"));
        }
    }
    for (i, (raw, _)) in folder_excludes.iter().enumerate() {
        if !matched_excludes[i] {
            warn(format!(
                "sync_list exclusion not found on remote drive (skipped): {raw}"
            ));
        }
    }

    hidden
}

/// Reads `<sync_list_path>` and resolves its excluded remote folders against
/// `state.db` via `bridge`, logging warnings for missing remote paths.
pub fn resolve_sync_list_from_file(bridge: &bd_ffi::Bridge, sync_list_path: &Path, account_label: &str) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(sync_list_path) else {
        bd_activity::log_warn(
            "migration",
            account_label,
            format!("Could not read sync_list file: {}", sync_list_path.display()),
        );
        return Vec::new();
    };
    let sync_list = parse_sync_list(&text);
    let Some(root_id) = serde_json::from_str::<serde_json::Value>(&bridge.call(r#"{"op":"root"}"#))
        .ok()
        .and_then(|v| v.get("ok")?.get("id")?.as_str().map(str::to_owned))
    else {
        bd_activity::log_warn(
            "migration",
            account_label,
            "Could not resolve sync_list: remote drive root is not indexed yet",
        );
        return Vec::new();
    };
    resolve_sync_list_hidden_folders(
        &root_id,
        &sync_list,
        |folder_id| list_remote_children(bridge, folder_id),
        |msg| bd_activity::log_warn("migration", account_label, msg),
    )
}

fn list_remote_children(bridge: &bd_ffi::Bridge, folder_id: &str) -> Result<Vec<RemoteChild>, String> {
    let mut out = Vec::new();
    let mut cursor: Option<i64> = None;
    loop {
        let req = match cursor {
            Some(c) => serde_json::json!({ "op": "children", "parent": folder_id, "cursor": c, "limit": 500 }),
            None => serde_json::json!({ "op": "children", "parent": folder_id, "limit": 500 }),
        };
        let reply: serde_json::Value =
            serde_json::from_str(&bridge.call(&req.to_string())).map_err(|e| e.to_string())?;
        if let Some(err) = reply.get("error") {
            return Err(err.to_string());
        }
        let Some(ok) = reply.get("ok") else {
            return Err("unexpected bridge reply".into());
        };
        if let Some(items) = ok.get("items").and_then(serde_json::Value::as_array) {
            for item in items {
                let Some(id) = item.get("id").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                let Some(name) = item.get("name").and_then(serde_json::Value::as_str) else {
                    continue;
                };
                let is_folder = item.get("folder").and_then(serde_json::Value::as_bool).unwrap_or(false);
                out.push(RemoteChild {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    is_folder,
                });
            }
        }
        match ok.get("next").and_then(serde_json::Value::as_i64) {
            Some(next) => cursor = Some(next),
            None => return Ok(out),
        }
    }
}

fn expand(path: &str, home: &Path) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None if path == "~" => home.to_owned(),
        None => PathBuf::from(path),
    }
}

fn expand_systemd_arg(raw: &str, home: &Path, instance: Option<&str>) -> PathBuf {
    let mut s = raw.replace("%h", &home.to_string_lossy());
    if let Some(inst) = instance {
        s = s.replace("%i", inst).replace("%I", inst);
    }
    expand(&s, home)
}

/// Extracts `--confdir <path>` or `--confdir=<path>` from an `Exec=` or `ExecStart=` command line.
fn extract_confdir_from_exec(cmd: &str, home: &Path, instance: Option<&str>) -> Option<PathBuf> {
    let tokens = split_shell_words(cmd);
    let mut iter = tokens.into_iter();
    while let Some(tok) = iter.next() {
        if let Some(val) = tok.strip_prefix("--confdir=") {
            if !val.is_empty() {
                return Some(expand_systemd_arg(val, home, instance));
            }
        } else if tok == "--confdir" {
            if let Some(val) = iter.next() {
                if !val.is_empty() {
                    return Some(expand_systemd_arg(&val, home, instance));
                }
            }
        }
    }
    None
}

fn split_shell_words(input: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            } else if c == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else {
                current.push(c);
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if c.is_whitespace() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
        } else {
            current.push(c);
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn extract_confdirs_from_unit_text(text: &str, home: &Path, instance: Option<&str>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(cmd) = trimmed.strip_prefix("ExecStart=") {
            let cmd = cmd.trim().trim_start_matches(['-', '@', '+', '!', ':']);
            if let Some(dir) = extract_confdir_from_exec(cmd, home, instance) {
                found.push(dir);
            }
        }
    }
    found
}

fn extract_confdirs_from_desktop_text(text: &str, home: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(cmd) = trimmed.strip_prefix("Exec=") {
            if let Some(dir) = extract_confdir_from_exec(cmd.trim(), home, None) {
                found.push(dir);
            }
        }
    }
    found
}

fn unit_instance_name(unit_name: &str) -> Option<&str> {
    unit_name
        .strip_suffix(".service")
        .and_then(|s| s.split_once('@'))
        .map(|(_, inst)| inst)
        .filter(|u| !u.is_empty())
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

fn is_safe_unit_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn is_known_unit(name: &str) -> bool {
    if name.starts_with('-') {
        return false;
    }
    let Some(stem) = name.strip_suffix(".service") else {
        return false;
    };
    if !stem.to_ascii_lowercase().contains("onedrive") {
        return false;
    }
    if let Some((prefix, instance)) = stem.split_once('@') {
        is_safe_unit_segment(prefix) && is_safe_unit_segment(instance)
    } else {
        is_safe_unit_segment(stem)
    }
}

/// Discovers candidate user systemd unit names from `systemctl --user` and `~/.config/systemd/user`.
fn discover_unit_names(systemd_user_dir: Option<&Path>) -> Vec<String> {
    discover_unit_names_with(systemd_user_dir, systemctl)
}

fn discover_unit_names_with(
    systemd_user_dir: Option<&Path>,
    mut run_systemctl: impl FnMut(&[&str]) -> Option<(bool, String)>,
) -> Vec<String> {
    let mut names = BTreeSet::new();
    names.insert("onedrive.service".to_owned());
    if let Ok(user) = std::env::var("USER") {
        let candidate = format!("onedrive@{user}.service");
        if is_known_unit(&candidate) {
            names.insert(candidate);
        }
    }
    for args in [
        &[
            "list-units",
            "--type=service",
            "--all",
            "--no-legend",
            "--plain",
            "*onedrive*.service",
        ][..],
        &[
            "list-unit-files",
            "--type=service",
            "--no-legend",
            "--plain",
            "*onedrive*.service",
        ][..],
    ] {
        if let Some((_, out)) = run_systemctl(args) {
            for line in out.lines() {
                if let Some(unit) = line.split_whitespace().next() {
                    if is_known_unit(unit) {
                        names.insert(unit.to_owned());
                    }
                }
            }
        }
    }
    if let Some(dir) = systemd_user_dir {
        collect_unit_names_in_dir(dir, &mut names);
    }
    names.into_iter().collect()
}

fn collect_unit_names_in_dir(dir: &Path, names: &mut BTreeSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if is_known_unit(name) {
                names.insert(name.to_owned());
            } else if path.is_dir() {
                if let Some(unit_name) = name.strip_suffix(".d") {
                    if is_known_unit(unit_name) {
                        names.insert(unit_name.to_owned());
                    }
                } else if name.ends_with(".wants") {
                    collect_unit_names_in_dir(&path, names);
                }
            }
        }
    }
}

/// All matching user systemd units for the Linux `onedrive` client that are enabled or active.
/// Queries all discovered candidate units in a single `systemctl --user show` invocation.
fn units() -> Vec<StoppedUnit> {
    let systemd_dir = dirs::config_dir().map(|d| d.join("systemd/user"));
    let candidates = discover_unit_names(systemd_dir.as_deref());
    if candidates.is_empty() {
        return Vec::new();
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
        .into_iter()
        .map(|(unit, enabled, active)| StoppedUnit { unit, enabled, active })
        .collect()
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

fn find_autostart_files_in(autostart_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(autostart_dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|ext| ext == "desktop")
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().contains("onedrive"))
        })
        .collect();
    files.sort();
    files
}

fn find_autostart_files() -> Vec<PathBuf> {
    let Some(autostart_dir) = dirs::config_dir().map(|d| d.join("autostart")) else {
        return Vec::new();
    };
    find_autostart_files_in(&autostart_dir)
}

fn system_onedrive_unit() -> Option<String> {
    let user = std::env::var("USER").ok()?;
    if user.is_empty()
        || !user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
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

/// Discovers all Linux `onedrive` config directories by scanning:
/// 1. `<config_dir>/onedrive` and sibling `<config_dir>/onedrive*` directories containing `config`
/// 2. `--confdir` arguments in user systemd units (`<systemd_user_dir>`) and `extra_unit_texts`
/// 3. `--confdir` arguments in XDG autostart `.desktop` files (`<autostart_dir>`)
fn discover_confdirs_in(
    home: &Path,
    config_dir: &Path,
    autostart_dir: &Path,
    systemd_user_dir: &Path,
    extra_unit_texts: &[(String, String)],
) -> Vec<PathBuf> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut push_unique = |path: PathBuf| {
        let key = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.insert(key) {
            result.push(path);
        }
    };

    // 1. Default `~/.config/onedrive` and sibling `~/.config/onedrive*` with a `config` file.
    if let Ok(entries) = std::fs::read_dir(config_dir) {
        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("onedrive"))
                    && p.join("config").is_file()
            })
            .collect();
        dirs.sort();
        for dir in dirs {
            push_unique(dir);
        }
    }

    // 2. User systemd unit files and drop-ins under `~/.config/systemd/user`.
    if let Ok(entries) = std::fs::read_dir(systemd_user_dir) {
        let mut unit_files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        unit_files.sort();
        for path in unit_files {
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if path.is_file() && name.ends_with(".service") && name.to_ascii_lowercase().contains("onedrive") {
                if let Ok(text) = std::fs::read_to_string(&path) {
                    let instance = unit_instance_name(name);
                    for dir in extract_confdirs_from_unit_text(&text, home, instance) {
                        push_unique(dir);
                    }
                }
            } else if path.is_dir() && name.ends_with(".service.d") && name.to_ascii_lowercase().contains("onedrive") {
                let unit_name = name.trim_end_matches(".d");
                let instance = unit_instance_name(unit_name);
                if let Ok(dropins) = std::fs::read_dir(&path) {
                    let mut confs: Vec<PathBuf> = dropins.flatten().map(|e| e.path()).collect();
                    confs.sort();
                    for conf in confs {
                        if conf.extension().is_some_and(|ext| ext == "conf") {
                            if let Ok(text) = std::fs::read_to_string(&conf) {
                                for dir in extract_confdirs_from_unit_text(&text, home, instance) {
                                    push_unique(dir);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 2b. Systemd units inspected via `systemctl --user cat <unit>`.
    for (unit_name, text) in extra_unit_texts {
        let instance = unit_instance_name(unit_name);
        for dir in extract_confdirs_from_unit_text(text, home, instance) {
            push_unique(dir);
        }
    }

    // 3. XDG autostart `.desktop` files.
    for file in find_autostart_files_in(autostart_dir) {
        if let Ok(text) = std::fs::read_to_string(&file) {
            for dir in extract_confdirs_from_desktop_text(&text, home) {
                push_unique(dir);
            }
        }
    }

    result
}

#[allow(clippy::too_many_arguments)]
fn find_in(
    home: &Path,
    config_dir: &Path,
    autostart_dir: &Path,
    systemd_user_dir: &Path,
    extra_unit_texts: &[(String, String)],
    is_installed: bool,
    services: &[StoppedUnit],
    sys_unit: Option<&str>,
    proc_running: bool,
    scope: OneDriveDiscovery,
) -> Option<OneDriveFound> {
    let autostart_files = find_autostart_files_in(autostart_dir);
    let mut confdirs = discover_confdirs_in(home, config_dir, autostart_dir, systemd_user_dir, extra_unit_texts);

    if confdirs.is_empty()
        && !is_installed
        && services.is_empty()
        && autostart_files.is_empty()
        && sys_unit.is_none()
        && !proc_running
    {
        return None;
    }

    if confdirs.is_empty() {
        confdirs.push(config_dir.join("onedrive"));
    }

    let mut drives = Vec::new();
    let mut folders = Vec::new();
    let mut seen_folders = HashSet::new();
    let mut single_config_settings: Option<(u64, u64, Vec<String>)> = None;
    let mut matched_profiles = 0usize;

    for confdir in confdirs {
        let config_file = confdir.join("config");
        let text = std::fs::read_to_string(&config_file).ok();
        let config = parse_config(text.as_deref().unwrap_or(""));
        let folder = expand(config.sync_dir.as_deref().unwrap_or("~/OneDrive"), home);
        if !folder.is_dir() {
            continue;
        }
        let folder_key = std::fs::canonicalize(&folder).unwrap_or_else(|_| folder.clone());
        if !seen_folders.insert(folder_key) {
            continue;
        }
        matched_profiles += 1;
        if matched_profiles == 1 {
            let kbps = config.rate_limit.saturating_add(1023) / 1024;
            let mut excl = config.skip_file.clone();
            excl.extend(config.skip_dir.iter().cloned());
            single_config_settings = Some((kbps, kbps, excl));
        } else {
            single_config_settings = None;
        }
        if scope == OneDriveDiscovery::WithDriveAudit {
            drives.push(build_detected_drive(&folder, &confdir, &config, sys_unit));
        }
        folders.push(folder);
    }

    // Populate top-level settings only when a single profile is unambiguously detected;
    // multi-profile setups read settings directly from the selected `DetectedDrive`.
    let (download_limit_kbps, upload_limit_kbps, exclude) =
        single_config_settings.unwrap_or_else(|| (0, 0, Vec::new()));

    Some(OneDriveFound {
        running: services.iter().any(|u| u.active) || sys_unit.is_some() || proc_running,
        autostart: services.iter().any(|u| u.enabled) || !autostart_files.is_empty(),
        accounts: Vec::new(),
        folders,
        drives,
        redirected: Vec::new(),
        redirected_folders: Vec::new(),
        gpo_policies: Vec::new(),
        open_office_apps: Vec::new(),
        download_limit_kbps,
        upload_limit_kbps,
        exclude,
        ..OneDriveFound::default()
    })
}

pub fn find() -> Option<OneDriveFound> {
    find_with_scope(OneDriveDiscovery::WithDriveAudit)
}

pub fn find_status() -> Option<OneDriveFound> {
    find_with_scope(OneDriveDiscovery::StatusOnly)
}

fn find_with_scope(scope: OneDriveDiscovery) -> Option<OneDriveFound> {
    let home = dirs::home_dir()?;
    let config_dir = dirs::config_dir()?;
    let autostart_dir = config_dir.join("autostart");
    let systemd_user_dir = config_dir.join("systemd/user");
    let services = units();
    let mut extra_unit_texts = Vec::new();
    for unit_name in discover_unit_names(Some(&systemd_user_dir)) {
        if let Some((true, text)) = systemctl(&["cat", &unit_name]) {
            if !text.is_empty() {
                extra_unit_texts.push((unit_name, text));
            }
        }
    }
    let sys_unit = system_onedrive_unit();
    let proc_running = onedrive_process_running();
    find_in(
        &home,
        &config_dir,
        &autostart_dir,
        &systemd_user_dir,
        &extra_unit_texts,
        installed(),
        &services,
        sys_unit.as_deref(),
        proc_running,
        scope,
    )
}

fn undo_path(data_dir: &Path) -> PathBuf {
    bd_ffi::profiles::shared_dir(data_dir).join(UNDO_FILE)
}

/// Returns the shared `onedrive-stopped.json` path (if present) plus any legacy
/// per-account `onedrive-stopped.json` files from earlier versions.
fn undo_paths(data_dir: &Path) -> Vec<PathBuf> {
    let shared_root = bd_ffi::profiles::shared_dir(data_dir);
    let mut paths = Vec::new();
    for dir in bd_ffi::profiles::all(&shared_root) {
        let candidate = dir.join(UNDO_FILE);
        if candidate.is_file() {
            paths.push(candidate);
        }
    }
    paths
}

pub fn stopped(data_dir: &Path) -> bool {
    !undo_paths(data_dir).is_empty()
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

fn remove_empty_mount_dir_with_retries(folder: &Path) -> Result<(), String> {
    let mut removed = !folder.exists();
    for _ in 0..30 {
        if removed {
            break;
        }
        match std::fs::remove_dir(folder) {
            Ok(()) => {
                removed = true;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                removed = true;
                break;
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
        }
    }
    if !removed {
        return Err(format!(
            "could not remove mount directory {} (still busy); close terminals/files using it and retry",
            folder.display()
        ));
    }
    Ok(())
}

/// Headless Linux uninstall rollback (`betterdrive-app --restore-on-uninstall`).
///
/// Reverts any active in-place OneDrive takeovers across all profiles, clears
/// `takeover-journal.json`, and restores stopped `onedrive` user services and
/// XDG autostart files once all recorded backup folders move back cleanly.
///
/// If a mount directory is still busy, its `takeover-state.json` is preserved
/// and `onedrive` is NOT restarted so the client never syncs an empty folder.
pub fn restore_on_uninstall(shared_root: &Path) -> Result<bool, String> {
    let home = dirs::home_dir();
    restore_on_uninstall_with(
        shared_root,
        home.as_deref(),
        bd_mount::unregister,
        remove_empty_mount_dir_with_retries,
        restore,
    )
}

fn restore_on_uninstall_with(
    shared_root: &Path,
    home: Option<&Path>,
    mut unregister: impl FnMut(&Path) -> Result<(), String>,
    mut remove_mount_dir: impl FnMut(&Path) -> Result<(), String>,
    mut restore_onedrive: impl FnMut(&Path) -> Result<(), String>,
) -> Result<bool, String> {
    let mut restored_anything = false;
    let mut had_takeovers = false;
    let mut errors = Vec::new();

    for account_dir in bd_ffi::profiles::all(shared_root) {
        let Some(record) = load_takeover_record(&account_dir) else {
            continue;
        };
        had_takeovers = true;
        if let Err(e) = unregister(&account_dir) {
            eprintln!(
                "BetterDrive: uninstall unregister failed for {}: {e}",
                account_dir.display()
            );
        }
        if record.backup.is_dir() {
            if let Err(e) = remove_mount_dir(&record.folder) {
                errors.push(e);
                continue;
            }
            if let Err(e) = std::fs::rename(&record.backup, &record.folder) {
                errors.push(format!(
                    "could not restore {} from backup {}: {e}",
                    record.folder.display(),
                    record.backup.display()
                ));
                continue;
            }
        }
        if let Some(home) = home {
            let _ = bd_mount::reset_folder_location(&account_dir, home);
        }
        clear_takeover_record(&account_dir);
        let _ = crate::takeover_journal::remove_root(shared_root, &account_dir);
        restored_anything = true;
    }

    if !errors.is_empty() {
        return Err(errors.join("; "));
    }

    if had_takeovers {
        crate::takeover_journal::clear_journal(shared_root);
    }

    if stopped(shared_root) {
        restore_onedrive(shared_root)?;
        restored_anything = true;
    }

    Ok(restored_anything)
}

/// Stops all discovered user `onedrive` systemd units (including template
/// instances like `onedrive@<profile>.service` and custom `*onedrive*.service`
/// units), disables any XDG autostart entries, and terminates any lingering
/// user `onedrive` monitor process.
pub fn stop(data_dir: &Path) -> Result<(), String> {
    let started = std::time::Instant::now();
    if let Some(sys_unit) = system_onedrive_unit() {
        tracing::warn!(target: "bd::onedrive_linux", unit = %sys_unit, "system OneDrive unit active; cannot stop");
        return Err(rust_i18n::t!("wizard.err_linux_system_service_active", unit = sys_unit).into_owned());
    }
    let shared_root = bd_ffi::profiles::shared_dir(data_dir);
    let undo_file = undo_path(data_dir);
    let mut undo = std::fs::read_to_string(&undo_file)
        .ok()
        .and_then(|t| serde_json::from_str::<Undo>(&t).ok())
        .unwrap_or_default();
    if undo.units.is_empty() && !undo.unit.is_empty() {
        undo.units.push(StoppedUnit {
            unit: std::mem::take(&mut undo.unit),
            enabled: undo.enabled,
            active: undo.active,
        });
    }
    for u in units() {
        let (ok, _) = systemctl(&["disable", "--now", &u.unit])
            .ok_or_else(|| rust_i18n::t!("wizard.err_linux_systemctl_missing").into_owned())?;
        if !ok || is_active(&u.unit) {
            return Err(rust_i18n::t!("error.onedrive_running").into_owned());
        }
        if !undo.units.iter().any(|existing| existing.unit == u.unit) {
            undo.units.push(u);
        }
    }
    let backup_dir = shared_root.join("disabled-autostart");
    for file in find_autostart_files() {
        if let Some(name) = file.file_name() {
            let _ = std::fs::create_dir_all(&backup_dir);
            let dst = backup_dir.join(name);
            if std::fs::rename(&file, &dst).is_ok() && !undo.disabled_autostart.iter().any(|(orig, _)| orig == &file) {
                undo.disabled_autostart.push((file, dst));
            }
        }
    }
    if !undo.units.is_empty() || !undo.disabled_autostart.is_empty() {
        std::fs::create_dir_all(&shared_root).map_err(|e| e.to_string())?;
        let note = serde_json::to_string(&undo).map_err(|e| e.to_string())?;
        std::fs::write(&undo_file, note).map_err(|e| e.to_string())?;
    }
    if !stop_onedrive_processes() {
        tracing::warn!(target: "bd::onedrive_linux", "Linux OneDrive process still running after stop");
        return Err(rust_i18n::t!("error.onedrive_running").into_owned());
    }
    tracing::info!(
        target: "bd::onedrive_linux",
        units = undo.units.len(),
        autostart = undo.disabled_autostart.len(),
        duration_ms = started.elapsed().as_millis() as u64,
        "stopped Linux OneDrive"
    );
    Ok(())
}

/// Undoes [`stop`], restoring all recorded user systemd units and XDG autostart files.
pub fn restore(data_dir: &Path) -> Result<(), String> {
    let started = std::time::Instant::now();
    let res = restore_with(data_dir, systemctl);
    match &res {
        Ok(()) => {
            tracing::info!(target: "bd::onedrive_linux", duration_ms = started.elapsed().as_millis() as u64, "restored Linux OneDrive")
        }
        Err(err) => {
            tracing::warn!(target: "bd::onedrive_linux", duration_ms = started.elapsed().as_millis() as u64, err = %err, "restore Linux OneDrive failed")
        }
    }
    res
}

fn restore_with(
    data_dir: &Path,
    mut run_systemctl: impl FnMut(&[&str]) -> Option<(bool, String)>,
) -> Result<(), String> {
    let files = undo_paths(data_dir);
    if files.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("no undo file found under {}", undo_path(data_dir).display()),
        )
        .to_string());
    }

    let mut to_restore: Vec<StoppedUnit> = Vec::new();
    let mut autostart_to_restore: Vec<(PathBuf, PathBuf)> = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
        let undo: Undo = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let mut units = undo.units;
        if units.is_empty() && !undo.unit.is_empty() {
            units.push(StoppedUnit {
                unit: undo.unit,
                enabled: undo.enabled,
                active: undo.active,
            });
        }
        for u in units {
            if let Some(existing) = to_restore.iter_mut().find(|e| e.unit == u.unit) {
                existing.enabled |= u.enabled;
                existing.active |= u.active;
            } else {
                to_restore.push(u);
            }
        }
        for pair in undo.disabled_autostart {
            if !autostart_to_restore.contains(&pair) {
                autostart_to_restore.push(pair);
            }
        }
    }

    for u in &to_restore {
        if !is_known_unit(&u.unit) {
            return Err(rust_i18n::t!("wizard.err_linux_unknown_service").into_owned());
        }
        if u.enabled {
            let (ok, _) = run_systemctl(&["enable", &u.unit])
                .ok_or_else(|| rust_i18n::t!("wizard.err_linux_systemctl_missing").into_owned())?;
            if !ok {
                return Err(rust_i18n::t!("wizard.err_linux_reenable_failed").into_owned());
            }
        }
        if u.active {
            let (ok, _) = run_systemctl(&["start", &u.unit])
                .ok_or_else(|| rust_i18n::t!("wizard.err_linux_systemctl_missing").into_owned())?;
            if !ok {
                return Err(rust_i18n::t!("wizard.err_linux_restart_failed").into_owned());
            }
        }
    }
    for (orig, backup) in &autostart_to_restore {
        if backup.exists() {
            if let Some(parent) = orig.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::rename(backup, orig);
        }
    }
    for file in files {
        std::fs::remove_file(file).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    #[test]
    fn the_settings_worth_taking_over_are_read() {
        let config = parse_config(
            "# OneDrive client\n\
             sync_dir = \"~/Cloud\"\n\
             drive_id = \"b!abc123\"\n\
             skip_file = \"~*|.~*|*.tmp\"\n\
             skip_dir = \"node_modules|/Projects/Build\"\n\
             rate_limit = \"131072\"\n\
             monitor_interval = \"300\"\n",
        );
        assert_eq!(config.sync_dir.as_deref(), Some("~/Cloud"));
        assert_eq!(config.drive_id.as_deref(), Some("b!abc123"));
        assert_eq!(config.skip_file, ["~*", ".~*", "*.tmp"]);
        assert_eq!(config.skip_dir, ["node_modules", "/Projects/Build"]);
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

    #[test]
    fn reads_drive_id_from_sqlite_strictly_read_only() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("items.sqlite3");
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
        assert!(!tmp.path().join("items.sqlite3-wal").exists());
        assert!(!tmp.path().join("items.sqlite3-shm").exists());
        assert_eq!(std::fs::metadata(&db_path).unwrap().modified().unwrap(), mtime_before);

        // Missing or ambiguous (multiple drives without a root row) must fail closed.
        assert_eq!(read_drive_id_from_sqlite(&tmp.path().join("missing.sqlite3")), None);
        let ambig_path = tmp.path().join("ambig.sqlite3");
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
        let tmp = tempfile::tempdir().unwrap();
        let sync_dir = tmp.path().join("OneDrive");
        let cfg_dir = tmp.path().join("config");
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
        assert!(
            crate::state::select_matching_takeover_drive(Some(&account), Some(&found_unknown), false, false, true,)
                .is_none()
        );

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
            crate::state::select_matching_takeover_drive(Some(&account), Some(&found_verified), false, false, true,),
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
        assert!(
            crate::state::select_matching_takeover_drive(Some(&account), Some(&found_wrong), false, false, true,)
                .is_none()
        );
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
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let config_dir = home.join(".config");
        let autostart_dir = config_dir.join("autostart");
        let systemd_dir = config_dir.join("systemd/user");
        let od_dir = home.join("OneDrive");
        let sub = od_dir.join("Docs");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&autostart_dir).unwrap();
        std::fs::create_dir_all(&systemd_dir).unwrap();
        std::fs::write(sub.join("notes.txt"), b"hello world").unwrap();
        let svc = [StoppedUnit {
            unit: "onedrive.service".to_owned(),
            enabled: true,
            active: true,
        }];

        let status = find_in(
            home,
            &config_dir,
            &autostart_dir,
            &systemd_dir,
            &[],
            false,
            &svc,
            None,
            false,
            OneDriveDiscovery::StatusOnly,
        )
        .unwrap();
        assert!(status.running);
        assert!(status.autostart);
        assert_eq!(status.folders, vec![od_dir.clone()]);
        assert!(status.drives.is_empty());

        let full = find_in(
            home,
            &config_dir,
            &autostart_dir,
            &systemd_dir,
            &[],
            false,
            &svc,
            None,
            false,
            OneDriveDiscovery::WithDriveAudit,
        )
        .unwrap();
        assert_eq!(full.drives.len(), 1);
        assert_eq!(full.drives[0].hydrated_files, 1);
        assert_eq!(full.drives[0].hydrated_bytes, 11);
    }

    #[test]
    fn multi_profile_discovery_finds_siblings_systemd_and_autostart_and_classifies_drive_id() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let config_dir = home.join(".config");
        let autostart_dir = config_dir.join("autostart");
        let systemd_dir = config_dir.join("systemd/user");
        std::fs::create_dir_all(&autostart_dir).unwrap();
        std::fs::create_dir_all(&systemd_dir).unwrap();

        // Profile 1: default ~/.config/onedrive (no drive_id -> kind: None)
        let dir_personal = home.join("OneDrive");
        std::fs::create_dir_all(&dir_personal).unwrap();
        let conf_default = config_dir.join("onedrive");
        std::fs::create_dir_all(&conf_default).unwrap();
        std::fs::write(
            conf_default.join("config"),
            "sync_dir = \"~/OneDrive\"\nskip_file = \"*.tmp\"\nskip_dir = \"node_modules\"\nrate_limit = \"65536\"\n",
        )
        .unwrap();

        // Profile 2: sibling ~/.config/onedrive-sharepoint (has drive_id -> SharePointLibrary)
        let dir_sp = home.join("SharePointDocs");
        std::fs::create_dir_all(&dir_sp).unwrap();
        let conf_sp = config_dir.join("onedrive-sharepoint");
        std::fs::create_dir_all(&conf_sp).unwrap();
        std::fs::write(
            conf_sp.join("config"),
            "sync_dir = \"~/SharePointDocs\"\ndrive_id = \"b!sharepoint-lib\"\nskip_dir = \"/Archive/Old\"\n",
        )
        .unwrap();
        std::fs::write(conf_sp.join("sync_list"), "Docs\n!Docs/*.iso\n").unwrap();

        // Profile 3: custom confdir referenced via systemd unit --confdir with %h and %i
        let dir_work = home.join("WorkDrive");
        std::fs::create_dir_all(&dir_work).unwrap();
        let conf_work = home.join("custom-conf-work");
        std::fs::create_dir_all(&conf_work).unwrap();
        std::fs::write(conf_work.join("config"), "sync_dir = \"~/WorkDrive\"\n").unwrap();
        std::fs::write(
            systemd_dir.join("onedrive@work.service"),
            "[Service]\nExecStart=/usr/bin/onedrive --monitor --confdir=%h/custom-conf-%i\n",
        )
        .unwrap();

        // Profile 4: custom confdir referenced via XDG autostart .desktop --confdir
        let dir_extra = home.join("ExtraDrive");
        std::fs::create_dir_all(&dir_extra).unwrap();
        let conf_extra = home.join("autostart-conf");
        std::fs::create_dir_all(&conf_extra).unwrap();
        std::fs::write(conf_extra.join("config"), "sync_dir = \"~/ExtraDrive\"\n").unwrap();
        std::fs::write(
            autostart_dir.join("onedrive-extra.desktop"),
            format!(
                "[Desktop Entry]\nExec=/usr/bin/onedrive --monitor --confdir \"{}\"\n",
                conf_extra.display()
            ),
        )
        .unwrap();

        let found = find_in(
            &home,
            &config_dir,
            &autostart_dir,
            &systemd_dir,
            &[],
            false,
            &[],
            None,
            false,
            OneDriveDiscovery::WithDriveAudit,
        )
        .expect("should discover Linux profiles");

        assert_eq!(found.drives.len(), 4);

        let d_default = found.drives.iter().find(|d| d.folder == dir_personal).unwrap();
        assert_eq!(d_default.kind, None);
        assert_eq!(d_default.confdir.as_deref(), Some(conf_default.as_path()));
        assert_eq!(d_default.skip_file, vec!["*.tmp"]);
        assert_eq!(d_default.skip_dir, vec!["node_modules"]);
        assert_eq!(d_default.rate_limit, 65536);

        let d_sp = found.drives.iter().find(|d| d.folder == dir_sp).unwrap();
        assert_eq!(d_sp.kind, Some(DetectedDriveKind::SharePointLibrary));
        assert_eq!(d_sp.drive_id.as_deref(), Some("b!sharepoint-lib"));
        assert_eq!(d_sp.skip_dir, vec!["/Archive/Old"]);
        assert_eq!(d_sp.sync_list.as_deref(), Some(conf_sp.join("sync_list").as_path()));
        assert!(
            d_sp.warnings.iter().any(|w| w.contains("!Docs/*.iso")),
            "expected wildcard warning, got {:?}",
            d_sp.warnings
        );

        let d_work = found.drives.iter().find(|d| d.folder == dir_work).unwrap();
        assert_eq!(d_work.kind, None);
        assert_eq!(d_work.confdir.as_deref(), Some(conf_work.as_path()));

        let d_extra = found.drives.iter().find(|d| d.folder == dir_extra).unwrap();
        assert_eq!(d_extra.kind, None);
        assert_eq!(d_extra.confdir.as_deref(), Some(conf_extra.as_path()));
    }

    #[test]
    fn sync_list_parsing_separates_inclusions_exclusions_and_file_wildcards() {
        let text = "\
            # Comment line\n\
            ; Semicolon comment\n\
            \n\
            /Documents/\n\
            Work/Projects/*\n\
            !Work/Projects/Archive\n\
            -Photos/Raw\n\
            !*.mp4\n\
            Documents/*.pdf\n";
        let parsed = parse_sync_list(text);
        assert_eq!(parsed.include, vec!["Documents", "Work/Projects", "Documents/*.pdf"]);
        assert_eq!(parsed.exclude, vec!["Work/Projects/Archive", "Photos/Raw", "*.mp4"]);
        assert_eq!(parsed.unmapped_file_wildcards, vec!["!*.mp4", "Documents/*.pdf"]);
    }

    #[test]
    fn sync_list_resolution_maps_excluded_and_unlisted_folders_to_hidden_ids() {
        let mut tree: HashMap<&str, Vec<RemoteChild>> = HashMap::new();
        tree.insert(
            "root",
            vec![
                RemoteChild {
                    id: "d_docs".into(),
                    name: "Documents".into(),
                    is_folder: true,
                },
                RemoteChild {
                    id: "d_photos".into(),
                    name: "Photos".into(),
                    is_folder: true,
                },
                RemoteChild {
                    id: "d_work".into(),
                    name: "Work".into(),
                    is_folder: true,
                },
                RemoteChild {
                    id: "f_readme".into(),
                    name: "README.md".into(),
                    is_folder: false,
                },
            ],
        );
        tree.insert(
            "d_work",
            vec![
                RemoteChild {
                    id: "d_proj".into(),
                    name: "Projects".into(),
                    is_folder: true,
                },
                RemoteChild {
                    id: "d_hr".into(),
                    name: "HR".into(),
                    is_folder: true,
                },
            ],
        );
        tree.insert(
            "d_proj",
            vec![
                RemoteChild {
                    id: "d_active".into(),
                    name: "Active".into(),
                    is_folder: true,
                },
                RemoteChild {
                    id: "d_arch".into(),
                    name: "Archive".into(),
                    is_folder: true,
                },
            ],
        );

        let sync_list = parse_sync_list("Documents\nWork/Projects\n!Work/Projects/Archive\n!Missing/Path\n");
        let mut warnings = Vec::new();
        let mut hidden = resolve_sync_list_hidden_folders(
            "root",
            &sync_list,
            |id| Ok(tree.get(id).cloned().unwrap_or_default()),
            |w| warnings.push(w),
        );
        hidden.sort();

        assert_eq!(hidden, vec!["d_arch", "d_hr", "d_photos"]);
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("Missing/Path"));
    }

    #[test]
    fn undo_format_supports_multiple_units_and_legacy_single_unit() {
        let legacy = r#"{"unit":"onedrive.service","enabled":true,"active":true,"disabled_autostart":[]}"#;
        let parsed: Undo = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.unit, "onedrive.service");
        assert!(parsed.units.is_empty());

        let multi = Undo {
            units: vec![
                StoppedUnit {
                    unit: "onedrive.service".into(),
                    enabled: true,
                    active: true,
                },
                StoppedUnit {
                    unit: "onedrive@work.service".into(),
                    enabled: true,
                    active: false,
                },
            ],
            ..Undo::default()
        };
        let json = serde_json::to_string(&multi).unwrap();
        let roundtrip: Undo = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip.units, multi.units);
        assert!(is_known_unit("onedrive@work.service"));
        assert!(!is_known_unit("onedrive@.service"));
    }

    #[test]
    fn resolve_sync_list_from_file_resolves_against_state_db_and_persists_hidden_folders() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        {
            let mut store = bd_store::Store::open(&data_dir.join("state.db")).unwrap();
            let account_id = store
                .upsert_account(bd_model::AccountKind::Personal, None, "user@example.com")
                .unwrap();
            let drive_id = store.upsert_drive(account_id, "drive-1").unwrap();
            let folder = |id: &str, parent_id: Option<&str>, name: &str| {
                bd_model::RemoteChange::Upsert(bd_model::RemoteItem {
                    id: id.into(),
                    parent_id: parent_id.map(str::to_owned),
                    name: name.into(),
                    is_folder: true,
                    size: 0,
                    etag: None,
                    ctag: None,
                    quick_xor_hash: None,
                    modified: None,
                    package: false,
                    shared: false,
                    checked_out_by: None,
                    remote_drive_id: None,
                    remote_item_id: None,
                })
            };
            let changes = vec![
                folder("root", None, "root"),
                folder("d_docs", Some("root"), "Documents"),
                folder("d_private", Some("d_docs"), "Private"),
                folder("d_videos", Some("root"), "Videos"),
            ];
            store.apply_delta_page(drive_id, &changes, None, None).unwrap();
        }
        let sync_list_file = tmp.path().join("sync_list");
        std::fs::write(&sync_list_file, "Documents\n!Documents/Private\n").unwrap();

        let bridge = bd_ffi::Bridge::open(&data_dir).unwrap();
        let mut hidden = resolve_sync_list_from_file(&bridge, &sync_list_file, "user@example.com");
        hidden.sort();
        assert_eq!(hidden, vec!["d_private", "d_videos"]);
    }

    #[test]
    fn custom_onedrive_units_are_validated_and_discovered() {
        // Accepted units (standard, template instances, custom names, mixed case).
        assert!(is_known_unit("onedrive.service"));
        assert!(is_known_unit("onedrive@work.service"));
        assert!(is_known_unit("onedrive-work.service"));
        assert!(is_known_unit("OneDrive-Personal.service"));
        assert!(is_known_unit("custom_onedrive@alice.service"));

        // Rejected units (empty templates, non-service, unrelated, unsafe characters).
        assert!(!is_known_unit("onedrive@.service"));
        assert!(!is_known_unit("onedrive-work@.service"));
        assert!(!is_known_unit("@onedrive.service"));
        assert!(!is_known_unit("onedrive@a@b.service"));
        assert!(!is_known_unit("-onedrive.service"));
        assert!(!is_known_unit("../onedrive.service"));
        assert!(!is_known_unit("onedrive.timer"));
        assert!(!is_known_unit("unrelated.service"));

        let tmp = tempfile::tempdir().unwrap();
        let systemd_dir = tmp.path().join("systemd/user");
        std::fs::create_dir_all(systemd_dir.join("default.target.wants")).unwrap();
        std::fs::create_dir_all(systemd_dir.join("onedrive-dropin.service.d")).unwrap();
        std::fs::create_dir_all(systemd_dir.join("onedrive@.service.d")).unwrap();
        std::fs::write(systemd_dir.join("onedrive-work.service"), "[Unit]\n").unwrap();
        std::fs::write(systemd_dir.join("default.target.wants/OneDrive-SharePoint.service"), "").unwrap();

        let mut seen_patterns = Vec::new();
        let discovered = discover_unit_names_with(Some(&systemd_dir), |args| {
            if let Some(pat) = args.last() {
                seen_patterns.push((*pat).to_owned());
            }
            if args.first() == Some(&"list-units") {
                Some((
                    true,
                    "onedrive-cli.service loaded active running OneDrive\n\
                     onedrive@.service loaded inactive dead Template\n\
                     other.service loaded active running Other\n"
                        .to_owned(),
                ))
            } else {
                Some((
                    true,
                    "onedrive-personal.service enabled\n\
                     onedrive@.service static\n"
                        .to_owned(),
                ))
            }
        });

        assert_eq!(seen_patterns, vec!["*onedrive*.service", "*onedrive*.service"]);
        assert!(discovered.contains(&"onedrive.service".to_owned()));
        assert!(discovered.contains(&"onedrive-work.service".to_owned()));
        assert!(discovered.contains(&"onedrive-dropin.service".to_owned()));
        assert!(discovered.contains(&"OneDrive-SharePoint.service".to_owned()));
        assert!(discovered.contains(&"onedrive-cli.service".to_owned()));
        assert!(discovered.contains(&"onedrive-personal.service".to_owned()));
        assert!(!discovered.contains(&"onedrive@.service".to_owned()));
        assert!(!discovered.contains(&"other.service".to_owned()));
    }

    #[test]
    fn undo_state_normalizes_to_shared_dir_and_restores_legacy_per_account_files() {
        let tmp = tempfile::tempdir().unwrap();
        let shared = tmp.path().join("BetterDrive");
        let secondary = bd_ffi::profiles::dir_for_number(&shared, 2);
        std::fs::create_dir_all(&secondary).unwrap();

        assert_eq!(undo_path(&shared), shared.join(UNDO_FILE));
        assert_eq!(undo_path(&secondary), shared.join(UNDO_FILE));
        assert!(!stopped(&shared));
        assert!(!stopped(&secondary));

        // Simulate a legacy undo file written under a secondary account directory.
        let autostart_orig = tmp.path().join("autostart/onedrive.desktop");
        let autostart_backup = secondary.join("disabled-autostart/onedrive.desktop");
        std::fs::create_dir_all(autostart_backup.parent().unwrap()).unwrap();
        std::fs::write(&autostart_backup, "[Desktop Entry]\n").unwrap();

        let legacy_undo = Undo {
            units: vec![StoppedUnit {
                unit: "onedrive-work.service".into(),
                enabled: true,
                active: true,
            }],
            disabled_autostart: vec![(autostart_orig.clone(), autostart_backup.clone())],
            ..Undo::default()
        };
        std::fs::write(secondary.join(UNDO_FILE), serde_json::to_string(&legacy_undo).unwrap()).unwrap();

        // Both primary and secondary hosts see `stopped == true`.
        assert!(stopped(&shared));
        assert!(stopped(&secondary));

        let mut calls: Vec<Vec<String>> = Vec::new();
        restore_with(&shared, |args| {
            calls.push(args.iter().map(|s| (*s).to_owned()).collect());
            Some((true, String::new()))
        })
        .unwrap();

        assert_eq!(
            calls,
            vec![
                vec!["enable".to_owned(), "onedrive-work.service".to_owned()],
                vec!["start".to_owned(), "onedrive-work.service".to_owned()],
            ]
        );
        assert!(autostart_orig.is_file());
        assert!(!autostart_backup.exists());
        assert!(!secondary.join(UNDO_FILE).exists());
        assert!(!stopped(&shared));
    }

    #[test]
    fn restore_on_uninstall_reverts_single_and_multi_account_takeovers_and_services() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let shared = tmp.path().join("data/BetterDrive");
        let secondary = bd_ffi::profiles::dir_for_number(&shared, 2);
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&secondary).unwrap();

        // No-op when no takeover or undo files exist.
        let mut restored_services = false;
        let noop = restore_on_uninstall_with(
            &shared,
            Some(&home),
            |_| Ok(()),
            |_| Ok(()),
            |_| {
                restored_services = true;
                Ok(())
            },
        )
        .unwrap();
        assert!(!noop);
        assert!(!restored_services);

        // Set up primary + secondary takeovers, shared journal, and shared undo file.
        let folder1 = home.join("OneDrive");
        let backup1 = home.join("OneDrive.onedrive-backup");
        let folder2 = home.join("OneDriveWork");
        let backup2 = home.join("OneDriveWork.onedrive-backup");
        std::fs::create_dir_all(&folder1).unwrap();
        std::fs::create_dir_all(&backup1).unwrap();
        std::fs::write(backup1.join("personal.txt"), "p").unwrap();
        std::fs::create_dir_all(&folder2).unwrap();
        std::fs::create_dir_all(&backup2).unwrap();
        std::fs::write(backup2.join("work.txt"), "w").unwrap();

        save_takeover_record(
            &shared,
            &LinuxTakeoverRecord {
                folder: folder1.clone(),
                backup: backup1.clone(),
            },
        )
        .unwrap();
        save_takeover_record(
            &secondary,
            &LinuxTakeoverRecord {
                folder: folder2.clone(),
                backup: backup2.clone(),
            },
        )
        .unwrap();
        crate::takeover_journal::upsert_root(
            &shared,
            crate::takeover_journal::TakenOverRoot {
                account_data_dir: shared.clone(),
                folder: folder1.clone(),
                backup: Some(backup1.clone()),
                kind: None,
                phase: "mounted".into(),
            },
        )
        .unwrap();
        crate::takeover_journal::upsert_root(
            &shared,
            crate::takeover_journal::TakenOverRoot {
                account_data_dir: secondary.clone(),
                folder: folder2.clone(),
                backup: Some(backup2.clone()),
                kind: None,
                phase: "mounted".into(),
            },
        )
        .unwrap();
        std::fs::write(undo_path(&shared), r#"{"units":[]}"#).unwrap();

        let mut unregistered = Vec::new();
        let mut restored_root: Option<PathBuf> = None;
        let restored = restore_on_uninstall_with(
            &shared,
            Some(&home),
            |dir| {
                unregistered.push(dir.to_path_buf());
                Ok(())
            },
            |dir| std::fs::remove_dir(dir).map_err(|e| e.to_string()),
            |root| {
                restored_root = Some(root.to_path_buf());
                std::fs::remove_file(undo_path(root)).map_err(|e| e.to_string())
            },
        )
        .unwrap();

        assert!(restored);
        assert_eq!(unregistered, vec![shared.clone(), secondary.clone()]);
        assert_eq!(restored_root.as_deref(), Some(shared.as_path()));
        assert!(folder1.join("personal.txt").is_file());
        assert!(folder2.join("work.txt").is_file());
        assert!(!backup1.exists());
        assert!(!backup2.exists());
        assert!(!takeover_active(&shared));
        assert!(!takeover_active(&secondary));
        assert!(!crate::takeover_journal::journal_path(&shared).exists());
        assert!(!stopped(&shared));
    }

    #[test]
    fn restore_on_uninstall_keeps_state_and_skips_service_restart_when_mount_is_busy() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let shared = tmp.path().join("data/BetterDrive");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&shared).unwrap();

        let folder = home.join("OneDrive");
        let backup = home.join("OneDrive.onedrive-backup");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&backup).unwrap();
        std::fs::write(backup.join("important.txt"), "keep").unwrap();

        save_takeover_record(
            &shared,
            &LinuxTakeoverRecord {
                folder: folder.clone(),
                backup: backup.clone(),
            },
        )
        .unwrap();
        crate::takeover_journal::upsert_root(
            &shared,
            crate::takeover_journal::TakenOverRoot {
                account_data_dir: shared.clone(),
                folder: folder.clone(),
                backup: Some(backup.clone()),
                kind: None,
                phase: "mounted".into(),
            },
        )
        .unwrap();
        std::fs::write(undo_path(&shared), r#"{"units":[]}"#).unwrap();

        let mut service_restarted = false;
        let err = restore_on_uninstall_with(
            &shared,
            Some(&home),
            |_| Ok(()),
            |dir| Err(format!("{} is busy", dir.display())),
            |_| {
                service_restarted = true;
                Ok(())
            },
        )
        .unwrap_err();

        assert!(err.contains("busy"), "unexpected error: {err}");
        assert!(!service_restarted, "onedrive must not restart on an empty mountpoint");
        assert!(takeover_active(&shared), "takeover-state.json must be preserved");
        assert!(
            crate::takeover_journal::journal_path(&shared).exists(),
            "takeover-journal.json must be preserved"
        );
        assert!(backup.join("important.txt").is_file(), "backup must stay intact");
        assert!(stopped(&shared), "undo file must remain for retry");
    }
}
