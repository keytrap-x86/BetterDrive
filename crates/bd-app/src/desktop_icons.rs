//! Explorer replaces item IDs as files move. Keep only the identity and
//! signed view coordinates, including while a progressive move is paused.

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Layout(pub(crate) Vec<(String, i32, i32)>);

#[cfg(any(windows, test))]
pub(crate) fn icon_key(desktop: &std::path::Path, parsing_name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;

    // The user's directory changes. Public Desktop and virtual shell icons
    // keep their own identities, even if they have the same visible label.
    let path = std::path::Path::new(parsing_name);
    if path.parent().is_some_and(|p| crate::profile_import::same(p, desktop)) {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            return format!("user:{}", name.to_lowercase().nfc().collect::<String>());
        }
    }
    format!("shell:{parsing_name}")
}

#[cfg(any(windows, test))]
impl Layout {
    /// Return the number of unambiguous matches and moves indexed into the
    /// *new* view. Explorer can enumerate items in a different order each time.
    pub(crate) fn corrections(&self, current: &Self) -> (usize, Vec<(usize, i32, i32)>) {
        use std::collections::HashMap;

        fn unique(layout: &Layout) -> HashMap<&str, Option<usize>> {
            let mut indices = HashMap::new();
            for (index, (key, _, _)) in layout.0.iter().enumerate() {
                indices
                    .entry(key.as_str())
                    .and_modify(|v| *v = None)
                    .or_insert(Some(index));
            }
            indices
        }

        let live = unique(current);
        let mut matched = 0;
        let mut moves = Vec::new();
        for (key, saved) in unique(self) {
            let (Some(saved), Some(&Some(index))) = (saved, live.get(key)) else {
                continue;
            };
            matched += 1;
            let (_, x, y) = self.0[saved];
            let (_, now_x, now_y) = current.0[index];
            if (now_x, now_y) != (x, y) {
                moves.push((index, x, y));
            }
        }
        (matched, moves)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    #[test]
    fn desktop_keys_survive_redirection_and_keep_extensions_and_public_icons_distinct() {
        let old = Path::new("C:/Users/me/Desktop");
        let new = Path::new("C:/Users/me/OneDrive/Bureau");
        let shortcut = icon_key(old, "C:/Users/me/Desktop/Café.lnk");
        assert_eq!(shortcut, icon_key(new, "C:/users/ME/OneDrive/Bureau/Cafe\u{301}.LNK"));
        assert_ne!(shortcut, icon_key(new, "C:/Users/me/OneDrive/Bureau/Café.url"));
        assert_ne!(shortcut, icon_key(new, "C:/Users/Public/Desktop/Café.lnk"));
        assert_eq!(icon_key(old, "::{RecycleBin}"), icon_key(new, "::{RecycleBin}"));
    }

    #[test]
    fn restores_only_changed_icons_as_they_reappear() {
        let saved = Layout(vec![("a".into(), -900, 0), ("b".into(), 12, 45)]);
        let mut current = Layout(vec![("b".into(), 12, 45), ("new".into(), 0, 0)]);
        assert_eq!(saved.corrections(&current), (1, vec![]));
        current.0.push(("a".into(), 5, 6));
        assert_eq!(saved.corrections(&current), (2, vec![(2, -900, 0)]));
        current.0[2].1 = -900;
        current.0[2].2 = 0;
        assert_eq!(saved.corrections(&current), (2, vec![]));
    }

    #[test]
    fn ambiguous_items_are_left_alone_on_either_side() {
        let single = Layout(vec![("a".into(), 1, 2)]);
        let pair = Layout(vec![("a".into(), 3, 4), ("a".into(), 5, 6)]);
        assert_eq!(single.corrections(&pair), (0, vec![]));
        assert_eq!(pair.corrections(&single), (0, vec![]));
    }
}
