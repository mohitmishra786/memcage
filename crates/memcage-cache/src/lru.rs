//! Least-recently-used eviction under a disk cap.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use memcage_core::{MemcageError, Result};

use crate::mount::{CacheKind, CacheRoot};
use crate::usage::{TreeUsage, measure};

/// Cap on the total size of all caches when the user sets none: 10 GiB.
pub const DEFAULT_CAP_BYTES: u64 = 10 << 30;

/// Directory below the cache root that evicted entries are moved to.
const TRASH: &str = ".trash";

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
    let mut total = total_size(entries);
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

/// Result of a [`sweep`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheReport {
    /// Total size of all entries before the sweep in bytes.
    pub total_bytes: u64,
    /// Entries that were evicted, or would be with `dry_run`, oldest first.
    pub evicted: Vec<CacheEntry>,
    /// Entries that a running command uses. They are never evicted.
    pub in_use: Vec<CacheEntry>,
}

impl CacheReport {
    /// Combined size of the evicted entries in bytes.
    #[must_use]
    pub fn freed_bytes(&self) -> u64 {
        total_size(&self.evicted)
    }
}

/// Evicts the least recently used entries until the rest fit in `cap_bytes`.
/// With `dry_run`, only reports what would be evicted.
///
/// Entries in use count towards the cap but are skipped, so the caches can stay
/// above it while commands run. An entry disappears in one step: it is renamed
/// out of the way before it is deleted, so no tool ever sees half of it. Only one
/// sweep runs at a time, and the others wait for it.
///
/// # Errors
///
/// Returns an error when an entry cannot be measured or deleted.
pub fn sweep(root: &CacheRoot, cap_bytes: u64, dry_run: bool) -> Result<CacheReport> {
    let trash = root.path().join(TRASH);
    // Two sweeps at once would each evict enough to get below the cap.
    let _only = if dry_run {
        None
    } else {
        Some(root.lock_sweep()?)
    };
    if !dry_run {
        // Left behind by a sweep that was interrupted.
        remove_tree(&trash)?;
    }
    let mut report = CacheReport::default();
    let mut idle = Vec::new();
    for (path, lock) in entries(root)? {
        let Some(usage) = measure_if_present(&path)? else {
            continue;
        };
        report.total_bytes = report.total_bytes.saturating_add(usage.size_bytes);
        let entry = CacheEntry {
            path,
            size_bytes: usage.size_bytes,
            last_used: usage.last_used,
        };
        // Released again at once: measuring takes long, and must not hold up a
        // command that wants to start.
        if root.try_lock(&lock)?.is_some() {
            idle.push((entry, lock));
        } else {
            report.in_use.push(entry);
        }
    }

    let evictable: Vec<_> = idle.iter().map(|(entry, _)| entry.clone()).collect();
    let cap_bytes = cap_bytes.saturating_sub(total_size(&report.in_use));
    for entry in plan_eviction(&evictable, cap_bytes) {
        if !dry_run {
            let lock = idle.iter().find(|(idle, _)| idle.path == entry.path);
            let Some((_, lock)) = lock else { continue };
            // A command may have started to use it since it was measured.
            let Some(_guard) = root.try_lock(lock)? else {
                report.in_use.push(entry.clone());
                continue;
            };
            discard(&entry.path, &trash)?;
        }
        report.evicted.push(entry.clone());
    }
    if !dry_run {
        remove_tree(&trash)?;
    }
    Ok(report)
}

/// Lists everything that can be evicted, with the name of the lock it needs.
fn entries(root: &CacheRoot) -> Result<Vec<(PathBuf, PathBuf)>> {
    let mut entries = Vec::new();
    for kind in CacheKind::ALL {
        let name = Path::new(kind.directory());
        let path = root.path().join(name);
        if !kind.is_divisible() {
            entries.push((path, name.to_owned()));
            continue;
        }
        // Following a symlink would evict directories that are not caches.
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        }
        for child in fs::read_dir(&path)? {
            let child = child?;
            let lock = if kind == CacheKind::CargoTarget {
                name.join(child.file_name())
            } else {
                name.to_owned()
            };
            entries.push((child.path(), lock));
        }
    }
    Ok(entries)
}

fn measure_if_present(path: &Path) -> Result<Option<TreeUsage>> {
    match measure(path) {
        Ok(usage) => Ok(Some(usage)),
        Err(MemcageError::Io(error)) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Moves `path` into `trash` under a name that is not taken.
fn discard(path: &Path, trash: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(trash)?;
    let process = std::process::id();
    for number in 0_u32.. {
        let target = trash.join(format!("{process}-{number}"));
        // Only this process creates names that start with its ID.
        if fs::symlink_metadata(&target).is_err() {
            fs::rename(path, target)?;
            break;
        }
    }
    Ok(())
}

/// Deletes a tree. Read-only directories, which some tools create, are made
/// writable first.
fn remove_tree(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            make_writable(path)?;
            Ok(fs::remove_dir_all(path)?)
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error.into()),
        _ => Ok(()),
    }
}

fn make_writable(root: &Path) -> Result<()> {
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            // The type of the entry itself, so symlinks are not followed.
            if entry.file_type()?.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(())
}

fn total_size(entries: &[CacheEntry]) -> u64 {
    entries
        .iter()
        .fold(0, |sum, entry| sum.saturating_add(entry.size_bytes))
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

    struct Caches {
        _directory: tempfile::TempDir,
        root: CacheRoot,
    }

    impl Caches {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = CacheRoot::open(&directory.path().join("cache")).unwrap();
            Self {
                _directory: directory,
                root,
            }
        }

        /// Creates an entry of 100 kB that is newer than all earlier ones.
        fn fill(&self, name: &str) {
            std::thread::sleep(Duration::from_millis(15));
            let path = self.root.path().join(name).join("nested");
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("data"), vec![7; 100_000]).unwrap();
        }

        fn exists(&self, name: &str) -> bool {
            self.root.path().join(name).exists()
        }

        fn sweep(&self, cap_bytes: u64, dry_run: bool) -> CacheReport {
            sweep(&self.root, cap_bytes, dry_run).unwrap()
        }

        fn names(&self, entries: &[CacheEntry]) -> Vec<String> {
            let relative = |entry: &CacheEntry| {
                let path = entry.path.strip_prefix(self.root.path()).unwrap();
                path.to_str().unwrap().to_owned()
            };
            entries.iter().map(relative).collect()
        }
    }

    #[test]
    fn a_dry_run_reports_the_same_and_deletes_nothing() {
        let caches = Caches::new();
        for name in ["cargo-target/a", "uv", "cargo-target/b", "app-bundles/x"] {
            caches.fill(name);
        }
        let planned = caches.sweep(250_000, true);
        assert_eq!(caches.names(&planned.evicted), ["cargo-target/a", "uv"]);
        assert!(planned.total_bytes >= 400_000);
        assert!(caches.exists("cargo-target/a") && caches.exists("uv"));

        assert_eq!(caches.sweep(250_000, false), planned);
        assert!(planned.freed_bytes() >= 200_000);
        assert!(!caches.exists("cargo-target/a") && !caches.exists("uv"));
        assert!(caches.exists("cargo-target/b/nested/data"));
        assert!(caches.exists("app-bundles/x/nested/data"));
        assert!(!caches.exists(TRASH));
        assert_eq!(caches.sweep(250_000, false).evicted, []);
    }

    #[test]
    fn entries_of_a_running_command_are_kept() {
        let caches = Caches::new();
        let workspace = Path::new("/work/app");
        let lease = caches.root.acquire(workspace, None).unwrap();
        let own = format!("cargo-target/{}", crate::mount::workspace_key(workspace));
        for name in [&own, "uv", "app-bundles/x", "cargo-target/other"] {
            caches.fill(name);
        }
        let report = caches.sweep(0, false);
        assert_eq!(caches.names(&report.evicted), ["cargo-target/other"]);
        for name in [&own, "uv", "app-bundles/x"] {
            assert!(caches.exists(&format!("{name}/nested/data")), "{name}");
            assert!(caches.names(&report.in_use).contains(&name.to_owned()));
        }
        drop(lease);
        caches.sweep(0, false);
        assert!(!caches.exists(&own) && !caches.exists("uv"));
    }

    #[test]
    fn symlinks_are_removed_without_touching_their_targets() {
        let caches = Caches::new();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("precious"), "x").unwrap();
        fs::create_dir(caches.root.path().join("app-bundles")).unwrap();
        let link = |name: &str| {
            let link = caches.root.path().join(name);
            std::os::unix::fs::symlink(outside.path(), link).unwrap();
        };
        // The older entry first: an empty newest entry is never worth evicting.
        link("app-bundles/link");
        caches.fill("cargo-target/a");
        link("cargo-target/a/link");
        caches.sweep(0, false);
        let bundles = caches.root.path().join("app-bundles");
        assert_eq!(fs::read_dir(bundles).unwrap().count(), 0);
        assert!(!caches.exists("cargo-target/a"));
        assert!(outside.path().join("precious").exists());
    }

    #[test]
    fn a_symlink_in_place_of_a_cache_is_not_followed() {
        let caches = Caches::new();
        let outside = tempfile::tempdir().unwrap();
        fs::create_dir(outside.path().join("project")).unwrap();
        fs::write(outside.path().join("project/precious"), "x").unwrap();
        for name in ["cargo-target", "app-bundles"] {
            let link = caches.root.path().join(name);
            std::os::unix::fs::symlink(outside.path(), link).unwrap();
        }
        assert_eq!(caches.sweep(0, false), CacheReport::default());
        assert!(outside.path().join("project/precious").exists());
    }

    #[test]
    fn sweeps_run_one_at_a_time() {
        let caches = Caches::new();
        caches.fill("uv");
        let running = caches.root.lock_sweep().unwrap();
        std::thread::scope(|scope| {
            let second = scope.spawn(|| caches.sweep(0, false));
            std::thread::sleep(Duration::from_millis(50));
            assert!(caches.exists("uv") && !second.is_finished());
            // A dry run changes nothing, so it need not wait.
            assert_eq!(caches.sweep(0, true).evicted.len(), 1);
            drop(running);
            assert_eq!(second.join().unwrap().evicted.len(), 1);
        });
    }

    #[test]
    fn read_only_directories_and_old_trash_are_deleted() {
        let caches = Caches::new();
        caches.fill("uv");
        caches.fill(".trash/1-0");
        for name in ["uv/nested", ".trash/1-0/nested"] {
            let path = caches.root.path().join(name);
            fs::set_permissions(path, fs::Permissions::from_mode(0o500)).unwrap();
        }
        assert_eq!(caches.names(&caches.sweep(0, false).evicted), ["uv"]);
        assert!(!caches.exists("uv") && !caches.exists(TRASH));
    }

    #[test]
    fn unknown_directories_are_not_touched() {
        let caches = Caches::new();
        caches.fill("something-else");
        assert_eq!(caches.sweep(0, false), CacheReport::default());
        assert!(caches.exists("something-else/nested/data"));
    }
}
