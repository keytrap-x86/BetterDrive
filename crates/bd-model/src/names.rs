//! Names that OneDrive and SharePoint refuse or do not sync.
//!
//! Source: “Restrictions and limitations in OneDrive and SharePoint”
//! (support.microsoft.com, read on 2026-12-05). BetterDrive never renames
//! an item on the user's behalf: a refused name is reported and the item
//! stays where it is, not synced.
//!
//! Left out on purpose: `forms` at the root of a library (SharePoint only)
//! and `#` / `%` (accepted unless an old tenant setting says otherwise). For
//! those, the server's answer decides.

use std::fmt;

/// Maximum length of a name, in UTF-16 units as Windows counts them.
pub const MAX_NAME_UNITS: usize = 255;
/// Maximum length of the path relative to the drive root (SharePoint limit).
pub const MAX_PATH_UNITS: usize = 400;

const FORBIDDEN: &[char] = &['"', '*', ':', '<', '>', '?', '/', '\\', '|'];
const RESERVED_STEMS: &[&str] = &["con", "prn", "aux", "nul"];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum NameProblem {
    /// Forbidden character: `" * : < > ? / \ |` or a control character.
    ForbiddenChar(char),
    /// Leading or trailing space.
    EdgeSpace,
    /// Trailing dot (refused by Windows and SharePoint).
    TrailingDot,
    /// Reserved name: `.lock`, `CON`, `PRN`, `AUX`, `NUL`, `COM0`–`COM9`, `LPT0`–`LPT9` (including with extensions).
    Reserved,
    /// Contains `_vti_`.
    ContainsVti,
    /// Name longer than 255 characters.
    NameTooLong,
    /// Path longer than 400 characters.
    PathTooLong,
    /// Another item of the same folder has this name, ignoring case.
    CaseCollision,
}

impl fmt::Display for NameProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NameProblem::ForbiddenChar(c) if c.is_control() => write!(f, "control character not allowed"),
            NameProblem::ForbiddenChar(c) => write!(f, "character “{c}” not allowed"),
            NameProblem::EdgeSpace => write!(f, "leading or trailing space in the name"),
            NameProblem::TrailingDot => write!(f, "trailing dot in the name"),
            NameProblem::Reserved => write!(f, "reserved name"),
            NameProblem::ContainsVti => write!(f, "the name contains “_vti_”"),
            NameProblem::NameTooLong => write!(f, "name longer than {MAX_NAME_UNITS} characters"),
            NameProblem::PathTooLong => write!(f, "path longer than {MAX_PATH_UNITS} characters"),
            NameProblem::CaseCollision => {
                write!(f, "another item of the folder has the same name, ignoring case")
            }
        }
    }
}

/// Does OneDrive refuse this name? `None` if it is acceptable.
pub fn check_name(name: &str) -> Option<NameProblem> {
    if name.is_empty() {
        return Some(NameProblem::Reserved);
    }
    if let Some(c) = name.chars().find(|c| FORBIDDEN.contains(c) || c.is_control()) {
        return Some(NameProblem::ForbiddenChar(c));
    }
    if name.starts_with(' ') || name.ends_with(' ') {
        return Some(NameProblem::EdgeSpace);
    }
    if name.ends_with('.') {
        return Some(NameProblem::TrailingDot);
    }
    if is_reserved(name) {
        return Some(NameProblem::Reserved);
    }
    if contains_vti_ascii(name) {
        return Some(NameProblem::ContainsVti);
    }
    if name.encode_utf16().count() > MAX_NAME_UNITS {
        return Some(NameProblem::NameTooLong);
    }
    None
}

/// Does the relative path (components joined by `/`) exceed the limit?
pub fn check_path<S: AsRef<str>>(components: &[S]) -> Option<NameProblem> {
    let units: usize = components
        .iter()
        .map(|c| c.as_ref().encode_utf16().count())
        .sum::<usize>()
        + components.len().saturating_sub(1);
    (units > MAX_PATH_UNITS).then_some(NameProblem::PathTooLong)
}

fn has_windows_drive_prefix(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Returns `true` only if `name` is a single safe local path component
/// (not empty, not `.` or `..`, no Windows drive prefix like `C:foo`,
/// and containing no path separators or NUL bytes).
pub fn is_safe_filename(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['/', '\\', '\0'])
        || has_windows_drive_prefix(name)
    {
        return false;
    }
    let mut comps = std::path::Path::new(name).components();
    matches!(comps.next(), Some(std::path::Component::Normal(_))) && comps.next().is_none()
}

/// Returns `true` only if `rel` contains no NUL bytes and every non-empty
/// segment (split on `/` or `\`) satisfies [`is_safe_filename`].
pub fn is_safe_relative_path(rel: &str) -> bool {
    if rel.contains('\0') {
        return false;
    }
    rel.split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .all(is_safe_filename)
}

/// Joins a validated relative path `rel` onto `base`, returning `None` if `rel`
/// contains a NUL byte or any non-empty segment (split on `/` or `\`) fails
/// [`is_safe_filename`].
pub fn safe_join(base: &std::path::Path, rel: &str) -> Option<std::path::PathBuf> {
    if rel.contains('\0') {
        return None;
    }
    let mut path = base.to_path_buf();
    for part in rel.split(['/', '\\']).filter(|part| !part.is_empty()) {
        if !is_safe_filename(part) {
            return None;
        }
        path.push(part);
    }
    Some(path)
}

/// Files the official client does not sync either: they are left in place
/// without any report (temporary files, system files, Office locks).
pub fn is_ignored(name: &str) -> bool {
    name.eq_ignore_ascii_case("desktop.ini")
        || name.eq_ignore_ascii_case(".ds_store")
        || name.eq_ignore_ascii_case("thumbs.db")
        || (name.len() >= 4 && name.as_bytes()[name.len() - 4..].eq_ignore_ascii_case(b".tmp"))
        || (name.len() >= 5
            && (name.as_bytes()[name.len() - 5..].eq_ignore_ascii_case(b".$tmp")
                || name.as_bytes()[name.len() - 5..].eq_ignore_ascii_case(b".~tmp")))
        || name.starts_with("~$")
        || name.starts_with(".~")
        || name.starts_with(".sb-")
        || name.starts_with(".dat.nosync")
        || name.starts_with("(A Document Being Saved")
        || is_dot_uuid(name)
}

/// Internal marker the official OneDrive client puts at the root of the folder
/// on macOS: a dot followed by a UUID (seen on a real account on 2026-12-05).
fn is_dot_uuid(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('.') else {
        return false;
    };
    rest.len() == 36
        && rest.char_indices().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => c == '-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn is_reserved(name: &str) -> bool {
    if name.eq_ignore_ascii_case(".lock") {
        return true;
    }
    // Windows/OneDrive also refuse reserved device names with extensions (`CON.txt`, `nul.docx`).
    let stem = name.split('.').next().unwrap_or(name);
    RESERVED_STEMS.iter().any(|&r| stem.eq_ignore_ascii_case(r)) || is_numbered_device(stem)
}

fn contains_vti_ascii(name: &str) -> bool {
    name.as_bytes().windows(5).any(|w| w.eq_ignore_ascii_case(b"_vti_"))
}

fn is_numbered_device(stem: &str) -> bool {
    let b = stem.as_bytes();
    b.len() == 4
        && (b[..3].eq_ignore_ascii_case(b"com") || b[..3].eq_ignore_ascii_case(b"lpt"))
        && b[3].is_ascii_digit()
}

/// Modern Microsoft Office OOXML extensions eligible for co-authoring, AutoSave,
/// and Office lock-file handling.
pub const OOXML_EXTENSIONS: &[&str] = &[
    "docx", "docm", "dotx", "dotm", "xlsx", "xlsm", "xlsb", "xltx", "xltm", "pptx", "pptm", "ppsx", "ppsm", "potx",
    "potm",
];

/// Returns `true` if `name` has a modern Microsoft Office OOXML extension (case-insensitive).
pub fn is_ooxml_filename(name: &str) -> bool {
    let Some(ext) = std::path::Path::new(name).extension().and_then(|e| e.to_str()) else {
        return false;
    };
    OOXML_EXTENSIONS.iter().any(|allowed| ext.eq_ignore_ascii_case(allowed))
}

/// Returns `true` if `name` is an Office temp/lock artifact that must stay local
/// and never participate in co-authoring or conflict generation.
pub fn is_office_temp_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("~$") || lower.starts_with(".~") || lower.ends_with(".tmp") || lower.starts_with("~wrl")
}

/// Returns `true` if `name` is a non-temporary Office OOXML document eligible for co-authoring.
pub fn is_coauth_supported_filename(name: &str) -> bool {
    !name.is_empty() && !is_office_temp_file(name) && is_ooxml_filename(name)
}

/// Returns `true` when `target_name` looks like a temporary backup filename created by
/// Windows `ReplaceFileW` or Microsoft Office's atomic safe-save (in addition to
/// names already covered by [`is_ignored`], such as `*.tmp`, `*.$tmp`, `*.~tmp`).
///
/// Covers:
/// - Excel's 8-hex-character extensionless backup names (e.g. `8F3A12B0`)
/// - Office tilde-prefixed swap backups (e.g. `~WRL0002.tmp`, `~WRD0001`)
pub fn is_atomic_swap_backup(source_name: &str, target_name: &str) -> bool {
    if target_name.is_empty() {
        return false;
    }
    if source_name.contains('.') && target_name.len() == 8 && target_name.bytes().all(|b| b.is_ascii_hexdigit()) {
        return true;
    }
    if target_name.starts_with('~') && is_ooxml_filename(source_name) {
        return true;
    }
    false
}

/// Returns `true` when `path` is a Microsoft Office OOXML document that currently has a
/// sibling `~$` lock file in the same directory (meaning Word/Excel/PowerPoint has
/// the file open and may be actively co-authoring / AutoSaving directly to SharePoint).
pub fn has_office_lock_file(path: &std::path::Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !is_ooxml_filename(name) {
        return false;
    }
    let Some(dir) = path.parent() else {
        return false;
    };
    // Excel and short Word/PowerPoint names always use `~$<filename>`.
    if dir.join(format!("~${name}")).exists() {
        return true;
    }
    // Word and PowerPoint strip 1 or 2 leading characters from longer stems
    // (e.g. `presentation.pptx` → `~$esentation.pptx`).
    let mut chars = name.chars();
    for _ in 0..2 {
        if chars.next().is_none() {
            break;
        }
        let tail = chars.as_str();
        if !tail.is_empty() && dir.join(format!("~${tail}")).exists() {
            return true;
        }
    }
    false
}

/// Returns `true` if `name` is a working/scratch file that editors or desktop
/// environments create beside an edited file (lock files, swap files, atomic
/// save staging files, trash/hidden FUSE artifacts). Such files stay local.
pub fn is_scratch_file(name: &str) -> bool {
    name.starts_with(".goutputstream-")
        || name.starts_with(".~lock.")
        || name.starts_with(".#")
        || name.starts_with(".nfs")
        || name.starts_with(".fuse_hidden")
        || name.starts_with(".Trash-")
        || name.starts_with(".trash-")
        || name.ends_with('~')
        || name.ends_with(".swp")
        || name.ends_with(".swx")
        || name.ends_with(".swo")
        || name.ends_with(".part")
        || name.ends_with(".crdownload")
        || name.ends_with(".betterdrive-move")
        || name == "4913"
        || name == ".directory"
}

/// Returns `true` if `name` must always stay local regardless of user exclusion rules
/// (ignored system/temporary/Office lock files and macOS AppleDouble `._*` sidecars).
pub fn is_local_only(name: &str) -> bool {
    is_ignored(name) || name.starts_with("._")
}

/// Sanitizes a computer/device label so it is safe to embed in a OneDrive filename.
fn sanitize_conflict_label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !FORBIDDEN.contains(c) && !c.is_control())
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.');
    if trimmed.is_empty() || contains_vti_ascii(trimmed) {
        "PC".to_owned()
    } else {
        let mut out = String::new();
        let mut units = 0usize;
        for ch in trimmed.chars() {
            let u = ch.len_utf16();
            if units + u > 48 {
                break;
            }
            out.push(ch);
            units += u;
        }
        let out = out.trim().trim_end_matches('.');
        if out.is_empty() {
            "PC".to_owned()
        } else {
            out.to_owned()
        }
    }
}

/// Returns a sanitized short computer name for conflict copy filenames.
pub fn computer_name() -> String {
    let raw = std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok().filter(|s| !s.trim().is_empty()))
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "PC".to_owned());
    let short = raw.split('.').next().unwrap_or(&raw);
    sanitize_conflict_label(short)
}

/// Formats a conflict-copy filename following `{stem} (conflict {label}){ext}`
/// (or `{stem} (conflict {label} {n}){ext}` for `n >= 2`), trimming `stem` if
/// needed so the result stays within OneDrive's `MAX_NAME_UNITS` limit.
pub fn conflict_name(name: &str, label: &str, n: u32) -> String {
    let label = sanitize_conflict_label(label);
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    let suffix = if n <= 1 {
        format!(" (conflict {label}){ext}")
    } else {
        format!(" (conflict {label} {n}){ext}")
    };
    let suffix_units = suffix.encode_utf16().count();
    let max_stem_units = MAX_NAME_UNITS.saturating_sub(suffix_units);
    if stem.encode_utf16().count() <= max_stem_units {
        return format!("{stem}{suffix}");
    }
    let mut trimmed = String::new();
    let mut units = 0usize;
    for ch in stem.chars() {
        let u = ch.len_utf16();
        if units + u > max_stem_units {
            break;
        }
        trimmed.push(ch);
        units += u;
    }
    let trimmed = trimmed.trim_end();
    if trimmed.is_empty() {
        format!("file{suffix}")
    } else {
        format!("{trimmed}{suffix}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_names_follow_convention_and_respect_limits() {
        assert_eq!(
            conflict_name("report.docx", "MacBook", 1),
            "report (conflict MacBook).docx"
        );
        assert_eq!(
            conflict_name("report.docx", "MacBook", 2),
            "report (conflict MacBook 2).docx"
        );
        assert_eq!(conflict_name("Makefile", "PC", 1), "Makefile (conflict PC)");
        assert_eq!(conflict_name(".profile", "PC", 3), ".profile (conflict PC 3)");
        assert_eq!(
            conflict_name("archive.tar.gz", "My:PC/1.", 1),
            "archive.tar (conflict MyPC1).gz"
        );
        let long = format!("{}.txt", "a".repeat(250));
        let candidate = conflict_name(&long, "Workstation", 1);
        assert!(candidate.ends_with(" (conflict Workstation).txt"));
        assert_eq!(check_name(&candidate), None);
    }

    #[test]
    fn ordinary_names_pass() {
        for ok in [
            "rapport.docx",
            "Été 2026",
            "a",
            ".gitignore",
            "com10",
            "console",
            "été #1 100%.txt",
            "forms",
        ] {
            assert_eq!(check_name(ok), None, "{ok}");
        }
    }

    #[test]
    fn refused_names_are_explained() {
        assert_eq!(check_name("a:b"), Some(NameProblem::ForbiddenChar(':')));
        assert_eq!(check_name("quoi?.txt"), Some(NameProblem::ForbiddenChar('?')));
        assert_eq!(check_name("tab\tulation"), Some(NameProblem::ForbiddenChar('\t')));
        assert_eq!(check_name(" début"), Some(NameProblem::EdgeSpace));
        assert_eq!(check_name("fin "), Some(NameProblem::EdgeSpace));
        assert_eq!(check_name("fin."), Some(NameProblem::TrailingDot));
        assert_eq!(check_name(""), Some(NameProblem::Reserved));
        for reserved in [
            "CON",
            "nul",
            "Com1",
            "LPT9",
            ".lock",
            "CON.txt",
            "nul.docx",
            "com1.tar.gz",
        ] {
            assert_eq!(check_name(reserved), Some(NameProblem::Reserved), "{reserved}");
        }
        assert_eq!(check_name("mon_VTI_dossier"), Some(NameProblem::ContainsVti));
        assert_eq!(check_name(&"x".repeat(256)), Some(NameProblem::NameTooLong));
        assert_eq!(check_name(&"x".repeat(255)), None);
    }

    #[test]
    fn safe_filename_rejects_traversal_and_separators() {
        for bad in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "../../canary.txt",
            "..\\canary.txt",
            "/etc/passwd",
            "C:canary.txt",
            "c:foo",
            "C:",
            "foo\0bar",
        ] {
            assert!(!is_safe_filename(bad), "expected unsafe: {bad:?}");
        }
        for ok in ["report.docx", ".gitignore", "Été 2026", "hello world.txt"] {
            assert!(is_safe_filename(ok), "expected safe: {ok:?}");
        }
    }

    #[test]
    fn safe_relative_path_and_join_validate_every_segment() {
        let base = std::path::Path::new("/sync/root");
        for bad in [
            "..",
            ".",
            "../../canary.txt",
            "..\\canary.txt",
            "docs/../secret.txt",
            "docs/./secret.txt",
            "docs\\..\\secret.txt",
            "C:canary.txt",
            "C:\\Windows\\System32",
            "docs/C:canary.txt",
            "docs/file\0.txt",
            "\0",
        ] {
            assert!(!is_safe_relative_path(bad), "expected unsafe rel: {bad:?}");
            assert_eq!(safe_join(base, bad), None, "expected None for rel: {bad:?}");
        }

        assert!(is_safe_relative_path(""));
        assert_eq!(safe_join(base, ""), Some(base.to_path_buf()));
        assert!(is_safe_relative_path("/"));
        assert_eq!(safe_join(base, "/"), Some(base.to_path_buf()));
        assert!(is_safe_relative_path("Documents/report.docx"));
        assert_eq!(
            safe_join(base, "Documents/report.docx"),
            Some(base.join("Documents").join("report.docx"))
        );
        assert!(is_safe_relative_path("Documents\\Été 2026\\notes.txt"));
        assert_eq!(
            safe_join(base, "Documents\\Été 2026\\notes.txt"),
            Some(base.join("Documents").join("Été 2026").join("notes.txt"))
        );
    }

    #[test]
    fn path_length_counts_separators() {
        let parts = vec!["a".repeat(199), "b".repeat(200)];
        assert_eq!(check_path(&parts), None, "199 + 1 + 200 = 400");
        let parts = vec!["a".repeat(200), "b".repeat(200)];
        assert_eq!(check_path(&parts), Some(NameProblem::PathTooLong));
    }

    #[test]
    fn system_and_temporary_files_are_ignored() {
        for name in [
            "desktop.ini",
            ".DS_Store",
            "Thumbs.db",
            "x.TMP",
            "pres.pptx.$tmp",
            "pres.pptx.~tmp",
            ".~lock.pres.pptx#",
            "~$rapport.docx",
            ".sb-12345678-abcdef",
            ".dat.nosync1234.abc",
            "(A Document Being Saved By TextEdit)",
            ".849C9593-D756-4E56-8D6E-42412F2A707B",
        ] {
            assert!(is_ignored(name), "{name}");
        }
        assert!(!is_ignored("rapport.docx"));
        assert!(!is_ignored(".gitignore"));
    }

    #[test]
    fn local_only_includes_apple_double_and_ignored() {
        assert!(is_local_only("._report.docx"));
        assert!(is_local_only(".DS_Store"));
        assert!(is_local_only("~$budget.xlsx"));
        assert!(!is_local_only("report.docx"));
        assert!(!is_local_only(".gitignore"));
    }

    #[test]
    fn ooxml_and_office_temp_and_coauth_predicates_match_expected_files() {
        for ext in OOXML_EXTENSIONS {
            let lower = format!("doc.{ext}");
            let upper = format!("DOC.{}", ext.to_ascii_uppercase());
            assert!(is_ooxml_filename(&lower), "{lower}");
            assert!(is_ooxml_filename(&upper), "{upper}");
            assert!(is_coauth_supported_filename(&lower), "{lower}");
            assert!(is_coauth_supported_filename(&upper), "{upper}");
        }
        for non_ooxml in ["notes.txt", "README", ".docx", "archive.zip", "photo.png"] {
            assert!(!is_ooxml_filename(non_ooxml), "{non_ooxml}");
            assert!(!is_coauth_supported_filename(non_ooxml), "{non_ooxml}");
        }
        for temp in [
            "~$Report.docx",
            ".~lock.report.docx#",
            "save.tmp",
            "SAVE.TMP",
            "~WRL0001.tmp",
            "~wrl0002",
        ] {
            assert!(is_office_temp_file(temp), "{temp}");
            assert!(!is_coauth_supported_filename(temp), "{temp}");
        }
        assert!(!is_office_temp_file("Report.docx"));
        assert!(!is_coauth_supported_filename(""));
    }

    #[test]
    fn atomic_swap_backups_are_recognised() {
        assert!(is_atomic_swap_backup("Budget.xlsx", "8F3A12B0"));
        assert!(is_atomic_swap_backup("Budget.xlsx", "a1b2c3d4"));
        assert!(is_atomic_swap_backup("Doc.docx", "~WRL0002.tmp"));
        assert!(is_atomic_swap_backup("Doc.docx", "~WRD0001"));
        assert!(!is_atomic_swap_backup("Budget.xlsx", "Budget2.xlsx"));
        assert!(!is_atomic_swap_backup("Budget.xlsx", "1234567"));
        assert!(!is_atomic_swap_backup("README", "8F3A12B0"));
        assert!(!is_atomic_swap_backup("notes.txt", "~notes.txt"));
        assert!(!is_atomic_swap_backup("Budget.xlsx", ""));
    }

    #[test]
    fn all_sixteen_scratch_patterns_match_with_parity() {
        let scratch_samples = [
            ".goutputstream-AB12CD",
            ".~lock.report.odt#",
            ".#notes.md",
            ".nfs0000000001",
            ".fuse_hidden000123",
            ".Trash-1000",
            ".trash-1000",
            "notes.txt~",
            ".notes.txt.swp",
            ".notes.txt.swx",
            ".notes.txt.swo",
            "download.zip.part",
            "archive.tar.gz.crdownload",
            "file.docx.betterdrive-move",
            "4913",
            ".directory",
        ];
        assert_eq!(scratch_samples.len(), 16);
        for name in scratch_samples {
            assert!(is_scratch_file(name), "expected scratch: {name}");
        }
        for normal in [
            "report.odt",
            "swp",
            "part",
            "a~b.txt",
            "49130",
            ".gitignore",
            "directory",
            "notes.txt",
        ] {
            assert!(!is_scratch_file(normal), "expected non-scratch: {normal}");
        }
    }

    #[test]
    fn office_lock_file_detection_covers_exact_and_stripped_word_powerpoint_locks() {
        let dir = std::env::temp_dir().join(format!("bd-model-office-lock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Exact `~$<name>` lock (Excel and short names).
        let budget = dir.join("Budget.xlsx");
        std::fs::write(&budget, b"").unwrap();
        assert!(!has_office_lock_file(&budget));
        std::fs::write(dir.join("~$Budget.xlsx"), b"lock").unwrap();
        assert!(has_office_lock_file(&budget));

        // 1-char stripped lock.
        let deck = dir.join("Q1Deck.pptx");
        std::fs::write(&deck, b"").unwrap();
        assert!(!has_office_lock_file(&deck));
        std::fs::write(dir.join("~$1Deck.pptx"), b"lock").unwrap();
        assert!(has_office_lock_file(&deck));

        // 2-char stripped lock (Word/PowerPoint long names).
        let pres = dir.join("presentation.pptx");
        std::fs::write(&pres, b"").unwrap();
        assert!(!has_office_lock_file(&pres));
        std::fs::write(dir.join("~$esentation.pptx"), b"lock").unwrap();
        assert!(has_office_lock_file(&pres));

        // Non-OOXML files are never treated as Office-locked even with a `~$` sibling.
        let note = dir.join("notes.txt");
        std::fs::write(&note, b"").unwrap();
        std::fs::write(dir.join("~$notes.txt"), b"lock").unwrap();
        assert!(!has_office_lock_file(&note));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
