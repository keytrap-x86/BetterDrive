#![allow(dead_code)]

//! Cross-platform parsing helpers for discovering synced SharePoint document libraries
//! from OneDrive local metadata (Windows `libraryScope` `.ini` files, registry GUIDs,
//! and macOS `~/Library/CloudStorage/OneDrive-SharedLibraries-*` folder layouts).

/// One `libraryScope` entry parsed from OneDrive's `settings/Business*/*.ini` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryScopeEntry {
    pub scope_id: String,
    pub site_id: Option<String>,
    pub web_id: Option<String>,
    pub list_id: Option<String>,
    pub url_namespace: Option<String>,
    pub site_title: Option<String>,
    pub library_title: Option<String>,
}

/// Normalizes a SharePoint GUID (stripping optional `{...}` braces and lowercasing).
/// Returns `None` if `raw` is not a well-formed 36-char hyphenated UUID or 32-char hex UUID.
pub fn normalize_guid(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_matches('"')
        .trim_start_matches('{')
        .trim_end_matches('}')
        .to_lowercase();
    if trimmed.len() == 36
        && trimmed.chars().enumerate().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
    {
        return Some(trimmed);
    }
    if trimmed.len() == 32 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(format!(
            "{}-{}-{}-{}-{}",
            &trimmed[0..8],
            &trimmed[8..12],
            &trimmed[12..16],
            &trimmed[16..20],
            &trimmed[20..32]
        ));
    }
    None
}

/// Decodes an OneDrive `.ini` file that may be encoded as UTF-16LE (with or without BOM)
/// or UTF-8 (with or without BOM).
pub fn decode_ini_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let u16s: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    // Heuristic for BOM-less UTF-16LE (common in Windows OneDrive settings files).
    if bytes.len() >= 4 && bytes.len().is_multiple_of(2) {
        let odd_zeros = bytes.iter().skip(1).step_by(2).take(64).filter(|&&b| b == 0).count();
        let even_zeros = bytes.iter().step_by(2).take(64).filter(|&&b| b == 0).count();
        if odd_zeros >= 4 && odd_zeros > even_zeros * 2 {
            let u16s: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            return String::from_utf16_lossy(&u16s);
        }
    }
    let s = String::from_utf8_lossy(bytes);
    s.strip_prefix('\u{FEFF}').unwrap_or(&s).to_owned()
}

/// Splits a `libraryScope = ...` value into whitespace-separated tokens while preserving
/// quoted strings (`"..."`).
fn tokenize_ini_value(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut saw_token = false;
    for ch in input.chars() {
        match ch {
            '"' => {
                in_quotes = !in_quotes;
                saw_token = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if saw_token {
                    tokens.push(std::mem::take(&mut cur));
                    saw_token = false;
                }
            }
            c => {
                cur.push(c);
                saw_token = true;
            }
        }
    }
    if saw_token {
        tokens.push(cur);
    }
    tokens
}

/// Parses `libraryScope = ...` lines from a OneDrive `settings/Business*/*.ini` file.
///
/// OneDrive's real-world `libraryScope` format varies slightly across versions, e.g.:
/// `libraryScope = 1 <scopeId> <siteId> <webId> <listId> 0 "https://tenant.sharepoint.com/sites/Eng" "Engineering" "Documents" ...`
/// or with additional numeric flags / `"Site - Library"` titles.
/// We extract GUIDs positionally (`scope_id`, `site_id`, `web_id`, `list_id`), the first
/// `https://` URL as `url_namespace`, and the first non-GUID human title tokens.
pub fn parse_library_scope_ini(content: &str) -> Vec<LibraryScopeEntry> {
    let mut out = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("libraryScope") {
            continue;
        }
        let tokens = tokenize_ini_value(val);
        if tokens.is_empty() {
            continue;
        }
        let mut guids = Vec::new();
        let mut url_namespace = None;
        let mut titles = Vec::new();

        for tok in &tokens {
            let t = tok.trim();
            if t.is_empty() {
                continue;
            }
            if t.starts_with("https://") || t.starts_with("http://") {
                if url_namespace.is_none() {
                    url_namespace = Some(t.trim_end_matches('/').to_owned());
                }
                continue;
            }
            if let Some(g) = normalize_guid(t) {
                guids.push(g);
                continue;
            }
            // Skip purely numeric flags/indices and short hex/placeholder tokens.
            if t.chars().all(|c| c.is_ascii_digit() || c == '-') {
                continue;
            }
            if t.eq_ignore_ascii_case("00000000000000000000000000000000") || t == "null" {
                continue;
            }
            // Titles typically appear after the GUIDs / URL.
            if !guids.is_empty() || url_namespace.is_some() {
                titles.push(t.to_owned());
            }
        }

        // OneDrive writes: <index> <scopeId> <siteId> <webId> <listId> ...
        // Some builds omit scopeId and start directly with siteId/webId/listId.
        let (scope_id, site_id, web_id, list_id) = match guids.len() {
            0 => continue,
            1 => (guids[0].clone(), None, None, None),
            3 => (
                String::new(),
                Some(guids[0].clone()),
                Some(guids[1].clone()),
                Some(guids[2].clone()),
            ),
            _ => (
                guids[0].clone(),
                guids.get(1).cloned(),
                guids.get(2).cloned(),
                guids.get(3).cloned(),
            ),
        };

        let (site_title, library_title) = match titles.len() {
            0 => (None, None),
            1 => {
                let (s, l) = parse_site_and_library_title(&titles[0]);
                (Some(s), l)
            }
            _ => (Some(titles[0].clone()), Some(titles[1].clone())),
        };

        out.push(LibraryScopeEntry {
            scope_id,
            site_id,
            web_id,
            list_id,
            url_namespace,
            site_title,
            library_title,
        });
    }
    out
}

/// Splits a OneDrive/SharePoint folder title like `"Engineering - Documents"` into
/// `(site_title, Some(library_title))`.
pub fn parse_site_and_library_title(name: &str) -> (String, Option<String>) {
    let trimmed = name.trim();
    if let Some((site, lib)) = trimmed.split_once(" - ") {
        let s = site.trim();
        let l = lib.trim();
        if !s.is_empty() && !l.is_empty() {
            return (s.to_owned(), Some(l.to_owned()));
        }
    }
    (trimmed.to_owned(), None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_braced_and_compact_guids() {
        assert_eq!(
            normalize_guid("{11111111-2222-3333-4444-555555555555}"),
            Some("11111111-2222-3333-4444-555555555555".into())
        );
        assert_eq!(
            normalize_guid("11111111222233334444555555555555"),
            Some("11111111-2222-3333-4444-555555555555".into())
        );
        assert_eq!(normalize_guid("not-a-guid"), None);
    }

    #[test]
    fn decodes_utf16le_and_utf8_ini() {
        let text = "libraryScope = 1 {aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee}\r\n";
        let mut utf16 = vec![0xFFu8, 0xFE];
        for unit in text.encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_ini_bytes(&utf16), text);
        // BOM-less UTF-16LE
        assert_eq!(decode_ini_bytes(&utf16[2..]), text);
        // UTF-8 with BOM
        let mut utf8 = vec![0xEF, 0xBB, 0xBF];
        utf8.extend_from_slice(text.as_bytes());
        assert_eq!(decode_ini_bytes(&utf8), text);
    }

    #[test]
    fn parses_library_scope_ini_entries() {
        let ini = r#"
[General]
version = 1
libraryScope = 1 00000000-0000-0000-0000-000000000001 {11111111-2222-3333-4444-555555555555} {22222222-3333-4444-5555-666666666666} {33333333-4444-5555-6666-777777777777} 0 "https://contoso.sharepoint.com/sites/Engineering/Shared Documents" "Engineering" "Documents"
libraryScope = 2 aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee bbbbbbbb-cccc-dddd-eeee-ffffffffffff cccccccc-dddd-eeee-ffff-000000000000 dddddddd-eeee-ffff-0000-111111111111 1 "https://contoso.sharepoint.com/sites/Finance/Reports/" "Finance - Reports"
"#;
        let entries = parse_library_scope_ini(ini);
        assert_eq!(entries.len(), 2);

        assert_eq!(entries[0].scope_id, "00000000-0000-0000-0000-000000000001");
        assert_eq!(
            entries[0].site_id.as_deref(),
            Some("11111111-2222-3333-4444-555555555555")
        );
        assert_eq!(
            entries[0].web_id.as_deref(),
            Some("22222222-3333-4444-5555-666666666666")
        );
        assert_eq!(
            entries[0].list_id.as_deref(),
            Some("33333333-4444-5555-6666-777777777777")
        );
        assert_eq!(
            entries[0].url_namespace.as_deref(),
            Some("https://contoso.sharepoint.com/sites/Engineering/Shared Documents")
        );
        assert_eq!(entries[0].site_title.as_deref(), Some("Engineering"));
        assert_eq!(entries[0].library_title.as_deref(), Some("Documents"));

        assert_eq!(entries[1].site_title.as_deref(), Some("Finance"));
        assert_eq!(entries[1].library_title.as_deref(), Some("Reports"));
        assert_eq!(
            entries[1].url_namespace.as_deref(),
            Some("https://contoso.sharepoint.com/sites/Finance/Reports")
        );
    }

    #[test]
    fn parses_macos_shared_library_folder_name() {
        assert_eq!(
            parse_site_and_library_title("Contoso Engineering - Design Docs"),
            ("Contoso Engineering".into(), Some("Design Docs".into()))
        );
        assert_eq!(parse_site_and_library_title("Documents"), ("Documents".into(), None));
    }
}
