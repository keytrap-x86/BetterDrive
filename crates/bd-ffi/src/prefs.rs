//! Choices that change what the engine does: pause, files left out, transfer
//! limits, folders not shown on this computer. Stored as `prefs.json` in the
//! data folder and shared by every process that runs the engine (the app, the
//! file manager extension, the command-line tool).

use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

pub const PREFS_FILE: &str = "prefs.json";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    /// Nothing is read from or sent to OneDrive while paused.
    pub paused: bool,
    /// Names never sent to OneDrive: `*.tmp`, `.lnk` (an extension), `Thumbs.db`.
    /// What is already on OneDrive is still shown.
    pub exclude: Vec<String>,
    /// Relative paths or bare directory names never sent to OneDrive:
    /// `node_modules`, `Projects/Build`, `work/*/cache`.
    #[serde(default)]
    pub exclude_paths: Vec<String>,
    /// Kilobytes per second; 0 means no limit.
    pub download_limit_kbps: u64,
    pub upload_limit_kbps: u64,
    /// OneDrive identifiers of the folders left out of this computer.
    pub hidden_folders: Vec<String>,
}

/// The preferences belong to the app, not to one account: every account's
/// data folder leads to the same file.
fn file(data_dir: &Path) -> std::path::PathBuf {
    crate::profiles::shared_dir(data_dir).join(PREFS_FILE)
}

impl Prefs {
    /// Missing or unreadable file: defaults.
    pub fn load(data_dir: &Path) -> Self {
        Self::load_checked(data_dir).unwrap_or_default()
    }

    /// A migration must not silently bypass a user's exclusions if preferences
    /// are corrupt or temporarily unreadable.
    pub fn load_checked(data_dir: &Path) -> std::io::Result<Self> {
        match std::fs::read(file(data_dir)) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    pub fn save(&self, data_dir: &Path) -> std::io::Result<()> {
        let path = file(data_dir);
        if let Some(parent) = path.parent() {
            bd_model::private_fs::create_private_dir_all(parent)?;
        }
        bd_model::private_fs::write_private_atomic(&path, &serde_json::to_vec_pretty(self).unwrap_or_default())
    }

    pub fn excludes(&self, name: &str) -> bool {
        self.exclude.iter().any(|pattern| matches(pattern, name))
    }

    /// Returns `true` if `rel_path` (using `/` or `\`) matches either a basename
    /// rule in `exclude` or a relative-path / directory-name rule in `exclude_paths`.
    pub fn excludes_path(&self, rel_path: &str) -> bool {
        let segments: Vec<&str> = rel_path.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
        let Some(&basename) = segments.last() else {
            return false;
        };
        if self.excludes(basename) {
            return true;
        }
        self.exclude_paths
            .iter()
            .any(|pattern| matches_path_segments(pattern, &segments))
    }

    pub fn hides(&self, id: &str) -> bool {
        self.hidden_folders.iter().any(|hidden| hidden == id)
    }
}

/// Normalizes a relative-path or bare directory name exclusion pattern (such as
/// Linux `onedrive` `skip_dir` entries like `node_modules` or `/Projects/Build/`).
/// Preserves bare directory names without turning them into `*.<name>`.
pub fn normalize_path_pattern(typed: &str) -> Option<String> {
    let normalized = typed.trim().replace('\\', "/");
    let segments: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return None;
    }
    if segments.iter().any(|&s| s == "." || s == "..") {
        return None;
    }
    let joined = segments.join("/");
    // Reject patterns that match every path (e.g. `*`, `**`, `*.*`, `*/*`).
    joined
        .chars()
        .any(|c| !matches!(c, '*' | '?' | '/' | '.'))
        .then_some(joined)
}

/// Matches a normalized `exclude_paths` pattern against relative path segments (case-insensitive).
/// - A single-segment pattern (e.g. `node_modules`, `.git`, `build*`) matches any segment in the path.
/// - A multi-segment pattern (e.g. `Projects/Build`, `work/*/cache`) matches the path or any directory
///   prefix of the path anchored at the drive root (and supports `**` to match zero or more segments).
fn matches_path_segments(pattern: &str, path_segments: &[&str]) -> bool {
    let pat_segments: Vec<&str> = pattern.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    if pat_segments.is_empty() || path_segments.is_empty() {
        return false;
    }
    if pat_segments.len() == 1 {
        let pat = pat_segments[0];
        if pat == "**" {
            return false;
        }
        return path_segments.iter().any(|seg| matches(pat, seg));
    }
    matches_segments_prefix(&pat_segments, path_segments)
}

fn matches_segments_prefix(pat: &[&str], path: &[&str]) -> bool {
    if pat.is_empty() {
        // Pattern matched a directory prefix (or the entire path).
        return true;
    }
    if pat[0] == "**" {
        if matches_segments_prefix(&pat[1..], path) {
            return true;
        }
        return !path.is_empty() && matches_segments_prefix(pat, &path[1..]);
    }
    if path.is_empty() {
        return false;
    }
    matches(pat[0], path[0]) && matches_segments_prefix(&pat[1..], &path[1..])
}

/// Cleans what the person typed: `lnk` and `.lnk` mean `*.lnk`. `None` when
/// nothing usable is left.
pub fn normalize_pattern(typed: &str) -> Option<String> {
    let typed = typed.trim();
    if typed.is_empty() || typed.contains(['/', '\\']) {
        return None;
    }
    let pattern = if typed.contains(['*', '?']) {
        typed.to_owned()
    } else if let Some(extension) = typed.strip_prefix('.') {
        format!("*.{extension}")
    } else if typed.contains('.') {
        typed.to_owned()
    } else {
        format!("*.{typed}")
    };
    // A pattern that matches every name would stop all sending.
    (pattern.chars().any(|c| c != '*' && c != '.')).then_some(pattern)
}

/// `*` stands for any run of characters, `?` for one. Case is ignored.
pub fn matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.to_lowercase().chars().collect();
    let name: Vec<char> = name.to_lowercase().chars().collect();
    let (mut p, mut n) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if p < pattern.len() && (pattern[p] == '?' || pattern[p] == name[n]) {
            p += 1;
            n += 1;
        } else if p < pattern.len() && pattern[p] == '*' {
            star = Some((p, n));
            p += 1;
        } else if let Some((star_p, star_n)) = star {
            p = star_p + 1;
            n = star_n + 1;
            star = Some((star_p, star_n + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&c| c == '*')
}

type StampKey = (PathBuf, Option<(SystemTime, u64)>);

struct SyncState {
    key: StampKey,
    checked_at: Instant,
}

/// Minimum monotonic interval between filesystem `stat()` checks in [`sync`].
/// Explicit mutations (`store`, `invalidate`) bypass this window immediately.
const SYNC_THROTTLE_INTERVAL: Duration = Duration::from_millis(500);

static CURRENT: RwLock<Option<Arc<Prefs>>> = RwLock::new(None);
static STAMP: Mutex<Option<SyncState>> = Mutex::new(None);
#[cfg(test)]
static STAT_CALLS: AtomicU64 = AtomicU64::new(0);

/// The preferences this process last read.
pub fn current() -> Arc<Prefs> {
    CURRENT.read().ok().and_then(|slot| slot.clone()).unwrap_or_default()
}

/// What tells one saved file from the next: its time and its size. The time
/// alone is not enough, two saves can land on the same clock tick.
fn stamp_of(path: &Path) -> Option<(SystemTime, u64)> {
    #[cfg(test)]
    STAT_CALLS.fetch_add(1, Ordering::Relaxed);
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn adopt(prefs: Prefs) {
    let prefs = Arc::new(prefs);
    bd_graph::limits::set(
        prefs.download_limit_kbps.saturating_mul(1024),
        prefs.upload_limit_kbps.saturating_mul(1024),
    );
    if let Ok(mut slot) = CURRENT.write() {
        *slot = Some(prefs);
    }
}

/// Forces the next [`sync`] call to re-stat `prefs.json` immediately.
pub fn invalidate() {
    let mut stamp = STAMP.lock().unwrap_or_else(|p| p.into_inner());
    *stamp = None;
}

/// Saves the preferences and applies them to this process at once.
pub fn store(data_dir: &Path, prefs: Prefs) -> std::io::Result<Arc<Prefs>> {
    let path = file(data_dir);
    let mut stamp = STAMP.lock().unwrap_or_else(|p| p.into_inner());
    prefs.save(data_dir)?;
    *stamp = Some(SyncState {
        key: (path.clone(), stamp_of(&path)),
        checked_at: Instant::now(),
    });
    adopt(prefs);
    Ok(current())
}

/// Reads the preferences again if the file changed, and applies the transfer
/// limits. Throttled by a short monotonic interval so hot metadata lookups do
/// not repeat `std::fs::metadata` on every call.
pub fn sync(data_dir: &Path) -> Arc<Prefs> {
    let path = file(data_dir);
    let mut stamp = STAMP.lock().unwrap_or_else(|p| p.into_inner());
    let has_current = CURRENT.read().is_ok_and(|slot| slot.is_some());
    if has_current {
        if let Some(state) = stamp.as_ref() {
            if state.key.0 == path && state.checked_at.elapsed() < SYNC_THROTTLE_INTERVAL {
                return current();
            }
        }
    }
    let seen = (path.clone(), stamp_of(&path));
    let now = Instant::now();
    let unchanged = stamp.as_ref().is_some_and(|state| state.key == seen) && has_current;
    if unchanged {
        if let Some(state) = stamp.as_mut() {
            state.checked_at = now;
        }
        return current();
    }
    // Hold STAMP across load + adopt so concurrent callers never observe stale
    // preferences, and preserve existing prefs on transient read failures.
    match std::fs::read(&path) {
        Ok(bytes) => {
            if let Ok(parsed) = serde_json::from_slice::<Prefs>(&bytes) {
                adopt(parsed);
                *stamp = Some(SyncState {
                    key: seen,
                    checked_at: now,
                });
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            adopt(Prefs::default());
            *stamp = Some(SyncState {
                key: seen,
                checked_at: now,
            });
        }
        Err(_) => {}
    }
    current()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patterns_match_like_a_file_manager() {
        assert!(matches("*.tmp", "Report.TMP"));
        assert!(matches("*.db-wal", "state.db-wal"));
        assert!(matches("~$*", "~$budget.xlsx"));
        assert!(matches("Thumbs.db", "thumbs.db"));
        assert!(matches("a?c*", "abcdef"));
        assert!(!matches("*.tmp", "tmp"));
        assert!(!matches("*.tmp", "report.tmp.txt"));
        assert!(!matches("a?c", "ac"));
    }

    #[test]
    fn typed_extensions_become_patterns() {
        assert_eq!(normalize_pattern(" .lnk "), Some("*.lnk".into()));
        assert_eq!(normalize_pattern("lnk"), Some("*.lnk".into()));
        assert_eq!(normalize_pattern("*.db-wal"), Some("*.db-wal".into()));
        assert_eq!(normalize_pattern("Thumbs.db"), Some("Thumbs.db".into()));
        assert_eq!(normalize_pattern("*"), None);
        assert_eq!(normalize_pattern("*.*"), None);
        assert_eq!(normalize_pattern("a/b"), None);
        assert_eq!(normalize_pattern(""), None);
    }

    #[test]
    fn versions_compare_by_their_numbers() {
        assert!(crate::is_newer("0.2.0", "0.1.9"));
        assert!(crate::is_newer("0.10.0", "0.9.0 (dev)"));
        assert!(crate::is_newer("1.0", "0.9.5 (12)"));
        assert!(!crate::is_newer("0.1.0", "0.1.0"));
        assert!(!crate::is_newer("0.0.9", "0.1.0"));
        assert!(!crate::is_newer("", "0.1.0"));
    }

    #[test]
    fn saved_preferences_are_read_back() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Prefs::load(dir.path()), Prefs::default());
        let prefs = Prefs {
            paused: true,
            exclude: vec!["*.tmp".into()],
            upload_limit_kbps: 125,
            ..Prefs::default()
        };
        prefs.save(dir.path()).unwrap();
        assert_eq!(Prefs::load(dir.path()), prefs);
        assert!(prefs.excludes("a.TMP") && !prefs.excludes("a.txt"));
    }

    #[test]
    fn sync_throttles_metadata_stats_and_respects_invalidate() {
        let dir = tempfile::tempdir().unwrap();
        invalidate();
        let before = STAT_CALLS.load(Ordering::Relaxed);
        let _ = sync(dir.path());
        let after_first = STAT_CALLS.load(Ordering::Relaxed);
        assert!(after_first > before, "first sync must stat prefs.json");

        // Rapid repeated syncs within the monotonic window must not re-stat.
        for _ in 0..20 {
            let _ = sync(dir.path());
        }
        assert_eq!(
            STAT_CALLS.load(Ordering::Relaxed),
            after_first,
            "throttled sync must skip std::fs::metadata"
        );

        // Explicit invalidation forces a fresh stat on the next sync.
        invalidate();
        let _ = sync(dir.path());
        assert!(
            STAT_CALLS.load(Ordering::Relaxed) > after_first,
            "invalidate must bypass the throttle window"
        );
    }

    #[cfg(unix)]
    #[test]
    fn saved_prefs_file_and_dir_are_private() {
        use std::os::unix::fs::PermissionsExt as _;

        let parent = tempfile::tempdir().unwrap();
        std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let data_dir = parent.path().join("BetterDrive");

        Prefs::default().save(&data_dir).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode(parent.path()),
            0o755,
            "parent dir above data_dir must not be modified"
        );
        assert_eq!(mode(&data_dir) & 0o077, 0);
        assert_eq!(mode(&data_dir.join(PREFS_FILE)) & 0o077, 0);
    }

    #[test]
    fn path_patterns_normalize_and_preserve_bare_directory_names() {
        assert_eq!(normalize_path_pattern("node_modules"), Some("node_modules".into()));
        assert_eq!(normalize_path_pattern(" .git/ "), Some(".git".into()));
        assert_eq!(
            normalize_path_pattern("/Projects/Build/"),
            Some("Projects/Build".into())
        );
        assert_eq!(
            normalize_path_pattern(r"\Work\\Temp\Cache\"),
            Some("Work/Temp/Cache".into())
        );
        assert_eq!(normalize_path_pattern("work/*/cache"), Some("work/*/cache".into()));
        assert_eq!(normalize_path_pattern("*"), None);
        assert_eq!(normalize_path_pattern("**"), None);
        assert_eq!(normalize_path_pattern("*.*"), None);
        assert_eq!(normalize_path_pattern("*/*"), None);
        assert_eq!(normalize_path_pattern("../secret"), None);
        assert_eq!(normalize_path_pattern("./dir"), None);
        assert_eq!(normalize_path_pattern(""), None);
    }

    #[test]
    fn relative_path_exclusions_match_case_insensitively() {
        let prefs = Prefs {
            exclude: vec!["*.tmp".into()],
            exclude_paths: vec![
                "node_modules".into(),
                "Projects/Build".into(),
                "work/*/cache".into(),
                "**/target".into(),
            ],
            ..Prefs::default()
        };
        // Bare directory name matches at root or any nested depth, case-insensitively.
        assert!(prefs.excludes_path("node_modules"));
        assert!(prefs.excludes_path("app/NODE_MODULES/pkg/index.js"));
        assert!(!prefs.excludes_path("app/my_node_modules/index.js"));

        // Relative path matches exact dir and nested files, case-insensitively, anchored at root.
        assert!(prefs.excludes_path("Projects/Build"));
        assert!(prefs.excludes_path("projects/build/out.o"));
        assert!(prefs.excludes_path("PROJECTS\\BUILD\\sub\\file.txt"));
        assert!(!prefs.excludes_path("Projects/Builder/out.o"));
        assert!(!prefs.excludes_path("Archive/Projects/Build/out.o"));

        // Wildcard segment matching.
        assert!(prefs.excludes_path("Work/Alpha/Cache/data.bin"));
        assert!(!prefs.excludes_path("Work/Alpha/Other/data.bin"));
        assert!(prefs.excludes_path("rust/crate/TARGET/debug/app"));

        // Basename exclusions still apply via excludes_path.
        assert!(prefs.excludes_path("Docs/report.TMP"));
        assert!(!prefs.excludes_path("Docs/report.txt"));
    }

    #[test]
    fn older_prefs_json_without_exclude_paths_deserializes() {
        let legacy = r#"{"paused":false,"exclude":["*.tmp"],"download_limit_kbps":0,"upload_limit_kbps":0,"hidden_folders":["F1"]}"#;
        let parsed: Prefs = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.exclude, vec!["*.tmp"]);
        assert!(parsed.exclude_paths.is_empty());
        assert_eq!(parsed.hidden_folders, vec!["F1"]);
    }
}
