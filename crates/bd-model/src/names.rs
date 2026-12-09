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
}
