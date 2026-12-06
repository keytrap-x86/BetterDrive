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
const RESERVED: &[&str] = &[".lock", "con", "prn", "aux", "nul"];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum NameProblem {
    /// Forbidden character: `" * : < > ? / \ |` or a control character.
    ForbiddenChar(char),
    /// Leading or trailing space.
    EdgeSpace,
    /// Trailing dot (refused by Windows and SharePoint).
    TrailingDot,
    /// Reserved name: `.lock`, `CON`, `PRN`, `AUX`, `NUL`, `COM0`–`COM9`, `LPT0`–`LPT9`.
    Reserved,
    /// Contient `_vti_`.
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
    if let Some(c) = name.chars().find(|c| FORBIDDEN.contains(c) || c.is_control()) {
        return Some(NameProblem::ForbiddenChar(c));
    }
    if name.starts_with(' ') || name.ends_with(' ') {
        return Some(NameProblem::EdgeSpace);
    }
    if name.ends_with('.') {
        return Some(NameProblem::TrailingDot);
    }
    let lower = name.to_lowercase();
    if RESERVED.contains(&lower.as_str()) || is_numbered_device(&lower) {
        return Some(NameProblem::Reserved);
    }
    if lower.contains("_vti_") {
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

/// Files the official client does not sync either: they are left in place
/// without any report (temporary files, system files, Office locks).
pub fn is_ignored(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower == "desktop.ini"
        || lower == ".ds_store"
        || lower == "thumbs.db"
        || lower.ends_with(".tmp")
        || name.starts_with("~$")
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

fn is_numbered_device(lower: &str) -> bool {
    let b = lower.as_bytes();
    b.len() == 4 && (lower.starts_with("com") || lower.starts_with("lpt")) && b[3].is_ascii_digit()
}

#[cfg(test)]
mod tests {
    use super::*;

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
        for reserved in ["CON", "nul", "Com1", "LPT9", ".lock"] {
            assert_eq!(check_name(reserved), Some(NameProblem::Reserved), "{reserved}");
        }
        assert_eq!(check_name("mon_VTI_dossier"), Some(NameProblem::ContainsVti));
        assert_eq!(check_name(&"x".repeat(256)), Some(NameProblem::NameTooLong));
        assert_eq!(check_name(&"x".repeat(255)), None);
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
            "~$rapport.docx",
            ".849C9593-D756-4E56-8D6E-42412F2A707B",
        ] {
            assert!(is_ignored(name), "{name}");
        }
        assert!(!is_ignored("rapport.docx"));
        assert!(!is_ignored(".gitignore"));
    }
}
