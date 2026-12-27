//! Measures how much disk space a directory tree takes and when it was used.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use memcage_core::Result;

/// Number of files with several names that are remembered, so that each counts
/// once. Beyond that, sizes may be too large, but memory use stays bounded.
const MAX_LINKED_FILES: usize = 65_536;

/// Size and last use of a directory tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeUsage {
    /// Allocated disk space in bytes. Space that is shared with copy-on-write
    /// clones or with links from elsewhere counts fully.
    pub size_bytes: u64,
    /// Latest time a file in the tree was read, written, or linked to.
    pub last_used: SystemTime,
}

/// Measures the tree at `root` without following symlinks.
///
/// Files that disappear meanwhile are skipped, because tools may be running.
///
/// # Errors
///
/// Returns an error when a part of the tree cannot be read.
pub fn measure(root: &Path) -> Result<TreeUsage> {
    let mut size_bytes = 0_u64;
    let mut last_used = None;
    let mut linked = HashSet::new();
    let mut pending: Vec<PathBuf> = vec![root.to_owned()];
    // For an entry without files, its own age has to do.
    let fallback = modified(&fs::symlink_metadata(root)?);
    while let Some(path) = pending.pop() {
        let Some(metadata) = present(fs::symlink_metadata(&path))? else {
            continue;
        };
        if metadata.is_dir() {
            let Some(entries) = present(fs::read_dir(&path))? else {
                continue;
            };
            for entry in entries {
                if let Some(entry) = present(entry)? {
                    pending.push(entry.path());
                }
            }
        } else {
            // Reading a tree changes the access times of its directories, so
            // only files count. Linking to a file changes only its status time.
            last_used = last_used.max(Some(used(&metadata)));
            if metadata.nlink() > 1 {
                let id = (metadata.dev(), metadata.ino());
                if linked.contains(&id) {
                    continue;
                }
                if linked.len() < MAX_LINKED_FILES {
                    linked.insert(id);
                }
            }
        }
        size_bytes = size_bytes.saturating_add(metadata.blocks().saturating_mul(512));
    }
    Ok(TreeUsage {
        size_bytes,
        last_used: last_used.unwrap_or(fallback),
    })
}

/// Turns the absence of a file into `None`.
fn present<T>(result: io::Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn used(metadata: &fs::Metadata) -> SystemTime {
    let read = time(metadata.atime(), metadata.atime_nsec());
    let changed = time(metadata.ctime(), metadata.ctime_nsec());
    modified(metadata).max(read).max(changed)
}

fn modified(metadata: &fs::Metadata) -> SystemTime {
    time(metadata.mtime(), metadata.mtime_nsec())
}

fn time(seconds: i64, nanoseconds: i64) -> SystemTime {
    // Times before 1970 only occur on damaged files.
    let seconds = u64::try_from(seconds).unwrap_or(0);
    let nanoseconds = u32::try_from(nanoseconds).unwrap_or(0);
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::new(seconds, nanoseconds))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn counts_every_file_once_and_ignores_symlink_targets() {
        let directory = tempfile::tempdir().unwrap();
        let outside = directory.path().join("outside");
        fs::write(&outside, vec![1; 1 << 20]).unwrap();
        let root = directory.path().join("root");
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/b/file"), vec![1; 100_000]).unwrap();
        let before = measure(&root).unwrap();
        assert!((100_000..200_000).contains(&before.size_bytes));

        fs::hard_link(root.join("a/b/file"), root.join("a/again")).unwrap();
        symlink(&outside, root.join("link")).unwrap();
        symlink(directory.path(), root.join("loop")).unwrap();
        let after = measure(&root).unwrap();
        assert!(after.size_bytes < 200_000, "{after:?}");
        assert!(after.last_used >= before.last_used);
    }

    #[test]
    fn measuring_does_not_count_as_use() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join("sub")).unwrap();
        fs::write(directory.path().join("sub/file"), "x").unwrap();
        let first = measure(directory.path()).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(measure(directory.path()).unwrap(), first);
        fs::write(directory.path().join("sub/file"), "y").unwrap();
        assert!(measure(directory.path()).unwrap().last_used > first.last_used);
    }
}
