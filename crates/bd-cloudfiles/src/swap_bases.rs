//! Bounded in-memory cache of last-known synced file `(id, base_version)` pairs
//! for atomic safe-save swaps and `CREATE_ALWAYS` overwrites.
//!
//! Only hydrated, uploaded, or swapped files belong in this cache so large
//! on-demand SharePoint/OneDrive drives keep bounded memory usage.

use std::collections::{HashMap, HashSet};

pub(crate) const MAX_SWAP_BASES: usize = 4_096;
pub(crate) const EVICT_TARGET: usize = 3_072;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SwapBase {
    pub(crate) id: String,
    pub(crate) base_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SwapBaseEntry {
    base: SwapBase,
    seq: u64,
    protected: bool,
}

/// Bounded map from normalized path keys to [`SwapBase`] with oldest-entry
/// eviction that never evicts protected atomic-swap entries.
#[derive(Default)]
pub(crate) struct SwapBaseStore {
    entries: HashMap<String, SwapBaseEntry>,
    next_seq: u64,
}

impl SwapBaseStore {
    pub(crate) fn insert(&mut self, key: String, base: SwapBase) -> Option<SwapBase> {
        self.insert_with_protection(key, base, None)
    }

    pub(crate) fn insert_protected(&mut self, key: String, base: SwapBase, protected: bool) -> Option<SwapBase> {
        self.insert_with_protection(key, base, Some(protected))
    }

    /// Restores a previous `(SwapBase, protected)` snapshot (used for `SwapUndo`).
    pub(crate) fn restore_entry(&mut self, key: String, prev: Option<(SwapBase, bool)>) {
        match prev {
            Some((base, protected)) => {
                let _ = self.insert_with_protection(key, base, Some(protected));
            }
            None => {
                let _ = self.remove(&key);
            }
        }
    }

    pub(crate) fn get_entry(&self, key: &str) -> Option<(SwapBase, bool)> {
        self.entries.get(key).map(|entry| (entry.base.clone(), entry.protected))
    }

    fn insert_with_protection(&mut self, key: String, base: SwapBase, protected: Option<bool>) -> Option<SwapBase> {
        self.next_seq = self.next_seq.wrapping_add(1);
        let seq = self.next_seq;
        let was_protected = self.entries.get(&key).is_some_and(|e| e.protected);
        let next_protected = protected.unwrap_or(was_protected);
        let prev = self
            .entries
            .insert(
                key.clone(),
                SwapBaseEntry {
                    base,
                    seq,
                    protected: next_protected,
                },
            )
            .map(|old| old.base);
        self.evict_excess(&key);
        prev
    }

    fn evict_excess(&mut self, keep_key: &str) {
        if self.entries.len() <= MAX_SWAP_BASES {
            return;
        }
        let excess = self.entries.len().saturating_sub(EVICT_TARGET);
        let mut evictable: Vec<(u64, String)> = self
            .entries
            .iter()
            .filter(|(k, entry)| !entry.protected && k.as_str() != keep_key)
            .map(|(k, entry)| (entry.seq, k.clone()))
            .collect();
        if evictable.is_empty() {
            return;
        }
        evictable.sort_unstable_by_key(|(seq, _)| *seq);
        for (_, old_key) in evictable.into_iter().take(excess) {
            self.entries.remove(&old_key);
        }
        self.shrink_if_oversized();
    }

    pub(crate) fn set_protected(&mut self, key: &str, protected: bool) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.protected = protected;
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<&SwapBase> {
        self.entries.get(key).map(|entry| &entry.base)
    }

    pub(crate) fn remove(&mut self, key: &str) -> Option<SwapBase> {
        let removed = self.entries.remove(key).map(|entry| entry.base);
        if removed.is_some() {
            self.shrink_if_oversized();
        }
        removed
    }

    pub(crate) fn clear_if_unprotected(&mut self, key: &str) -> Option<SwapBase> {
        if self.entries.get(key).is_some_and(|e| e.protected) {
            return None;
        }
        self.remove(key)
    }

    pub(crate) fn keys_with_prefix(&self, prefix: &str) -> Vec<String> {
        self.entries.keys().filter(|k| k.starts_with(prefix)).cloned().collect()
    }

    pub(crate) fn candidate_prune_keys(&self, active_keys: &HashSet<&str>) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(k, entry)| !entry.protected && !active_keys.contains(k.as_str()))
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub(crate) fn remove_keys_if_not_active(&mut self, missing: &[String], active_keys: &HashSet<&str>) {
        let mut removed_any = false;
        for key in missing {
            if !active_keys.contains(key.as_str()) && !self.entries.get(key).is_some_and(|e| e.protected) {
                removed_any |= self.entries.remove(key).is_some();
            }
        }
        if removed_any {
            self.shrink_if_oversized();
        }
    }

    fn shrink_if_oversized(&mut self) {
        let cap = self.entries.capacity();
        if cap > 512 && self.entries.len().saturating_mul(4) < cap {
            self.entries.shrink_to(self.entries.len().max(128));
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_capacity_evicts_oldest_unprotected_entries() {
        let mut store = SwapBaseStore::default();
        store.insert_protected(
            "c:\\sync\\protected.docx".into(),
            SwapBase {
                id: "prot-1".into(),
                base_version: "v1".into(),
            },
            true,
        );

        let total = MAX_SWAP_BASES + 250;
        for idx in 0..total {
            store.insert(
                format!("c:\\sync\\file-{idx}.txt"),
                SwapBase {
                    id: format!("id-{idx}"),
                    base_version: "v1".into(),
                },
            );
        }

        assert!(
            store.len() <= MAX_SWAP_BASES,
            "store len {} exceeded MAX_SWAP_BASES {}",
            store.len(),
            MAX_SWAP_BASES
        );
        // Protected swap-backup entry must survive heavy churn.
        assert_eq!(
            store.get("c:\\sync\\protected.docx"),
            Some(&SwapBase {
                id: "prot-1".into(),
                base_version: "v1".into(),
            })
        );
        // Oldest unprotected entries were evicted while newest entries remain.
        assert!(store.get("c:\\sync\\file-0.txt").is_none());
        assert!(store.get(&format!("c:\\sync\\file-{}.txt", total - 1)).is_some());
    }

    #[test]
    fn candidate_prune_keys_and_remove_respect_active_backups_and_shrink() {
        let mut store = SwapBaseStore::default();
        for idx in 0..600 {
            store.insert(
                format!("c:\\sync\\item-{idx}.txt"),
                SwapBase {
                    id: format!("id-{idx}"),
                    base_version: "v1".into(),
                },
            );
        }
        store.insert_protected(
            "c:\\sync\\protected.txt".into(),
            SwapBase {
                id: "prot".into(),
                base_version: "v1".into(),
            },
            true,
        );

        let active_key = "c:\\sync\\item-5.txt";
        let mut active = HashSet::new();
        active.insert(active_key);

        let candidates = store.candidate_prune_keys(&active);
        assert!(!candidates.iter().any(|k| k == active_key));
        assert!(!candidates.iter().any(|k| k == "c:\\sync\\protected.txt"));
        assert_eq!(candidates.len(), 599);

        store.remove_keys_if_not_active(&candidates, &active);
        assert_eq!(store.len(), 2);
        assert!(store.get(active_key).is_some());
        assert!(store.get("c:\\sync\\protected.txt").is_some());
        assert!(store.get("c:\\sync\\item-0.txt").is_none());

        // Clear protected bit and verify remove cleans up cleanly.
        store.set_protected("c:\\sync\\protected.txt", false);
        assert!(store.clear_if_unprotected("c:\\sync\\protected.txt").is_some());
        assert_eq!(store.len(), 1);
    }
}
