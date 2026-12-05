//! Noms que OneDrive et SharePoint refusent ou ne synchronisent pas.
//!
//! Source : « Restrictions and limitations in OneDrive and SharePoint »
//! (support.microsoft.com, relu le 2026-12-05). BetterDrive ne renomme jamais
//! un élément à la place de l'utilisateur : un nom refusé est signalé et
//! l'élément reste où il est, non synchronisé.
//!
//! Volontairement absent : `forms` à la racine d'une bibliothèque (ne vaut que
//! pour SharePoint) et `#` / `%` (acceptés sauf réglage ancien du tenant). Pour
//! ceux-là, c'est la réponse du serveur qui décide.

use std::fmt;

/// Longueur maximale d'un nom, en unités UTF-16 comme les compte Windows.
pub const MAX_NAME_UNITS: usize = 255;
/// Longueur maximale du chemin relatif à la racine du drive (limite SharePoint).
pub const MAX_PATH_UNITS: usize = 400;

const FORBIDDEN: &[char] = &['"', '*', ':', '<', '>', '?', '/', '\\', '|'];
const RESERVED: &[&str] = &[".lock", "con", "prn", "aux", "nul"];

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum NameProblem {
    /// Caractère interdit : `" * : < > ? / \ |` ou caractère de contrôle.
    ForbiddenChar(char),
    /// Espace au début ou à la fin.
    EdgeSpace,
    /// Point à la fin (refusé par Windows et SharePoint).
    TrailingDot,
    /// Nom réservé : `.lock`, `CON`, `PRN`, `AUX`, `NUL`, `COM0`–`COM9`, `LPT0`–`LPT9`.
    Reserved,
    /// Contient `_vti_`.
    ContainsVti,
    /// Nom de plus de 255 caractères.
    NameTooLong,
    /// Chemin de plus de 400 caractères.
    PathTooLong,
    /// Un autre élément du même dossier porte ce nom à la casse près.
    CaseCollision,
}

impl fmt::Display for NameProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NameProblem::ForbiddenChar(c) if c.is_control() => write!(f, "caractère de contrôle interdit"),
            NameProblem::ForbiddenChar(c) => write!(f, "caractère interdit « {c} »"),
            NameProblem::EdgeSpace => write!(f, "espace au début ou à la fin du nom"),
            NameProblem::TrailingDot => write!(f, "point à la fin du nom"),
            NameProblem::Reserved => write!(f, "nom réservé"),
            NameProblem::ContainsVti => write!(f, "le nom contient « _vti_ »"),
            NameProblem::NameTooLong => write!(f, "nom de plus de {MAX_NAME_UNITS} caractères"),
            NameProblem::PathTooLong => write!(f, "chemin de plus de {MAX_PATH_UNITS} caractères"),
            NameProblem::CaseCollision => {
                write!(f, "un autre élément du dossier porte le même nom, aux majuscules près")
            }
        }
    }
}

/// Le nom est-il refusé par OneDrive ? `None` s'il est acceptable.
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

/// Le chemin relatif (composants joints par `/`) dépasse-t-il la limite ?
pub fn check_path<S: AsRef<str>>(components: &[S]) -> Option<NameProblem> {
    let units: usize = components.iter().map(|c| c.as_ref().encode_utf16().count()).sum::<usize>()
        + components.len().saturating_sub(1);
    (units > MAX_PATH_UNITS).then_some(NameProblem::PathTooLong)
}

/// Fichiers que le client officiel ne synchronise pas non plus : on les laisse
/// en place sans rien signaler (temporaires, fichiers système, verrous Office).
pub fn is_ignored(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower == "desktop.ini"
        || lower == ".ds_store"
        || lower == "thumbs.db"
        || lower.ends_with(".tmp")
        || name.starts_with("~$")
        || is_dot_uuid(name)
}

/// Marqueur interne que le client OneDrive officiel pose à la racine du dossier
/// sous macOS : un point suivi d'un UUID (vu sur un vrai compte le 2026-12-05).
fn is_dot_uuid(name: &str) -> bool {
    let Some(rest) = name.strip_prefix('.') else { return false };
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
        for ok in ["rapport.docx", "Été 2026", "a", ".gitignore", "com10", "console", "été #1 100%.txt", "forms"] {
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
        for name in ["desktop.ini", ".DS_Store", "Thumbs.db", "x.TMP", "~$rapport.docx", ".849C9593-D756-4E56-8D6E-42412F2A707B"] {
            assert!(is_ignored(name), "{name}");
        }
        assert!(!is_ignored("rapport.docx"));
        assert!(!is_ignored(".gitignore"));
    }
}
