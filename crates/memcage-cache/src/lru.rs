//! Least-recently-used eviction under a disk cap.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use memcage_core::{MemcageError, Result};

/// One evictable item in a cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheEntry {
    /// Location of the entry on the host.
    pub path: PathBuf,
    /// Disk space used by the entry in bytes.
    pub size_bytes: u64,
    /// Time the entry was last used.
    pub last_used: SystemTime,
}

/// Selects the entries to evict, oldest first, so the rest fit in `cap_bytes`.
#[must_use]
pub fn plan_eviction(entries: &[CacheEntry], cap_bytes: u64) -> Vec<&CacheEntry> {
    let mut total = entries
        .iter()
        .fold(0_u64, |sum, entry| sum.saturating_add(entry.size_bytes));
    let mut oldest_first: Vec<_> = entries.iter().collect();
    oldest_first.sort_by_key(|entry| entry.last_used);

    oldest_first
        .into_iter()
        .take_while(|entry| {
            let over_cap = total > cap_bytes;
            total = total.saturating_sub(entry.size_bytes);
            over_cap
        })
        .collect()
}

/// Evicts entries under `root` until it fits in `cap_bytes`; returns the number
/// of bytes freed.
///
/// # Errors
///
/// Currently always returns [`MemcageError::NotImplemented`].
pub fn sweep(_root: &Path, _cap_bytes: u64) -> Result<u64> {
    Err(MemcageError::NotImplemented("cache sweep"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn entry(name: &str, size_bytes: u64, age_rank: u64) -> CacheEntry {
        CacheEntry {
            path: name.into(),
            size_bytes,
            last_used: SystemTime::UNIX_EPOCH + Duration::from_secs(age_rank),
        }
    }

    fn evicted(entries: &[CacheEntry], cap_bytes: u64) -> Vec<&str> {
        plan_eviction(entries, cap_bytes)
            .iter()
            .map(|entry| entry.path.to_str().unwrap())
            .collect()
    }

    #[test]
    fn evicts_oldest_until_under_cap() {
        let entries = [
            entry("new", 40, 3),
            entry("old", 40, 1),
            entry("mid", 40, 2),
        ];
        assert_eq!(evicted(&entries, 120), Vec::<&str>::new());
        assert_eq!(evicted(&entries, 119), ["old"]);
        assert_eq!(evicted(&entries, 40), ["old", "mid"]);
        assert_eq!(evicted(&entries, 0), ["old", "mid", "new"]);
    }

    #[test]
    fn empty_cache_needs_no_eviction() {
        assert!(plan_eviction(&[], 0).is_empty());
    }
}
