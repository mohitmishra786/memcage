//! Copy-on-write clones of workspaces.
//!
//! On APFS, `clonefile` clones a whole tree at once and shares its disk space
//! with the original until one of the two changes. Other file systems get an
//! ordinary copy.

use std::fs::{self, File, FileTimes};
use std::io;
use std::path::{Path, PathBuf};

use memcage_core::{MemcageError, Result};

/// How a clone was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloneMethod {
    /// The clone shares its disk space with the original.
    CopyOnWrite,
    /// Every file was copied, because the file system cannot clone.
    Copied,
}

/// Clones the directory `source` to `destination`, which must not exist yet.
///
/// Files keep their modification times, which build tools rely on. Directories
/// in a copy-on-write clone do not, because `clonefile` creates them anew.
/// Symlinks inside the tree are kept as they are. Sockets, pipes, and devices
/// are left out of an ordinary copy.
///
/// # Errors
///
/// Returns [`MemcageError::InvalidSpec`] when `source` is not a directory or
/// contains `destination`, and an I/O error when cloning fails. A partial copy
/// may then remain at `destination`.
pub fn clone_workspace(source: &Path, destination: &Path) -> Result<CloneMethod> {
    let source = source.canonicalize()?;
    let invalid = |reason: &str| {
        MemcageError::InvalidSpec(format!("workspace {}: {reason}", source.display()))
    };
    if !source.is_dir() {
        return Err(invalid("is not a directory"));
    }
    let parent = destination
        .parent()
        .ok_or_else(|| invalid("has no place for its clone"))?;
    // The parent of a plain name is empty.
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let parent = parent.canonicalize()?;
    if parent.starts_with(&source) {
        return Err(invalid("contains the directory for its clone"));
    }
    match clone_file(&source, destination) {
        Ok(()) => Ok(CloneMethod::CopyOnWrite),
        Err(MemcageError::UnsupportedPlatform) => {
            copy_tree(&source, destination)?;
            Ok(CloneMethod::Copied)
        }
        Err(error) => Err(error),
    }
}

/// Clones a file or a directory tree with `clonefile`.
///
/// # Errors
///
/// Returns [`MemcageError::UnsupportedPlatform`] when the file system cannot
/// clone, when the two paths are on different volumes, and on systems other than
/// macOS. Returns an I/O error when cloning fails for another reason.
pub fn clone_file(source: &Path, destination: &Path) -> Result<()> {
    sys::clone_file(source, destination)
}

#[cfg(target_os = "macos")]
mod sys {
    use std::ffi::CString;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use memcage_core::{MemcageError, Result};

    /// Do not follow `source` if it is a symlink. From `sys/clonefile.h`.
    const CLONE_NOFOLLOW: u32 = 0x0001;

    pub fn clone_file(source: &Path, destination: &Path) -> Result<()> {
        let c_path = |path: &Path| {
            CString::new(path.as_os_str().as_bytes()).map_err(|_| {
                MemcageError::InvalidSpec(format!("path {} contains NUL", path.display()))
            })
        };
        let (source, destination) = (c_path(source)?, c_path(destination)?);
        // SAFETY: both arguments are C strings.
        let status =
            unsafe { libc::clonefile(source.as_ptr(), destination.as_ptr(), CLONE_NOFOLLOW) };
        if status == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENOTSUP | libc::EXDEV) => Err(MemcageError::UnsupportedPlatform),
            _ => Err(error.into()),
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod sys {
    use std::path::Path;

    use memcage_core::{MemcageError, Result};

    pub fn clone_file(_source: &Path, _destination: &Path) -> Result<()> {
        Err(MemcageError::UnsupportedPlatform)
    }
}

/// Copies a tree with its permissions and modification times. Build tools
/// compare modification times to decide what to rebuild.
fn copy_tree(source: &Path, destination: &Path) -> io::Result<()> {
    let mut pending: Vec<(PathBuf, PathBuf)> = vec![(source.to_owned(), destination.to_owned())];
    let mut directories = Vec::new();
    while let Some((source, destination)) = pending.pop() {
        fs::create_dir(&destination)?;
        for entry in fs::read_dir(&source)? {
            let entry = entry?;
            let (from, to) = (entry.path(), destination.join(entry.file_name()));
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push((from, to));
            } else if kind.is_symlink() {
                std::os::unix::fs::symlink(fs::read_link(&from)?, &to)?;
            } else if kind.is_file() {
                fs::copy(&from, &to)?;
                copy_modified(&from, &to)?;
            }
        }
        directories.push((source, destination));
    }
    // Last, because a directory may be read-only, and filling one changes its
    // modification time. Children come after their parents in the list.
    for (source, destination) in directories.iter().rev() {
        copy_modified(source, destination)?;
        fs::set_permissions(destination, fs::metadata(source)?.permissions())?;
    }
    Ok(())
}

fn copy_modified(source: &Path, destination: &Path) -> io::Result<()> {
    let modified = fs::metadata(source)?.modified()?;
    File::open(destination)?.set_times(FileTimes::new().set_modified(modified))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    struct Tree {
        directory: tempfile::TempDir,
        source: PathBuf,
    }

    impl Tree {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let source = directory.path().join("source");
            fs::create_dir_all(source.join("sub/sealed")).unwrap();
            fs::write(source.join("sub/file"), "original").unwrap();
            fs::write(source.join("sub/sealed/file"), "sealed").unwrap();
            symlink("sub/file", source.join("link")).unwrap();
            symlink("/nonexistent", source.join("dangling")).unwrap();
            let mode = |name: &str, mode| {
                let path = source.join(name);
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            };
            mode("sub/file", 0o755);
            mode("sub/sealed", 0o555);
            let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
            let times = FileTimes::new().set_modified(old);
            let file = File::open(source.join("sub/file")).unwrap();
            file.set_times(times).unwrap();
            Self { directory, source }
        }

        fn check(&self, clone: &Path) {
            let file = clone.join("sub/file");
            assert_eq!(fs::read_to_string(&file).unwrap(), "original");
            assert_eq!(
                fs::read_link(clone.join("link")).unwrap(),
                Path::new("sub/file")
            );
            assert!(clone.join("dangling").is_symlink());
            for name in ["sub", "sub/file", "sub/sealed", "sub/sealed/file"] {
                let of = |root: &Path| {
                    let metadata = fs::metadata(root.join(name)).unwrap();
                    let modified = metadata.is_file().then(|| metadata.modified().unwrap());
                    (metadata.permissions(), modified)
                };
                assert_eq!(of(clone), of(&self.source), "{name}");
            }
            fs::write(file, "changed").unwrap();
            let original = fs::read_to_string(self.source.join("sub/file")).unwrap();
            assert_eq!(original, "original");
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            // Lets the temporary directory be deleted.
            for name in ["source", "clone"] {
                let path = self.directory.path().join(name).join("sub/sealed");
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
            }
        }
    }

    #[test]
    fn a_clone_is_complete_and_independent() {
        let tree = Tree::new();
        let clone = tree.directory.path().join("clone");
        let method = clone_workspace(&tree.source, &clone).unwrap();
        // Every macOS machine that memcage supports uses APFS.
        let expected = if cfg!(target_os = "macos") {
            CloneMethod::CopyOnWrite
        } else {
            CloneMethod::Copied
        };
        assert_eq!(method, expected);
        tree.check(&clone);
    }

    #[test]
    fn the_fallback_makes_an_equal_copy() {
        let tree = Tree::new();
        let clone = tree.directory.path().join("clone");
        copy_tree(&tree.source, &clone).unwrap();
        tree.check(&clone);
    }

    #[test]
    fn the_destination_can_be_a_plain_name() {
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("file"), "original").unwrap();
        let name = format!("clone-test-{}", std::process::id());
        // Relative to the directory of this crate, where the tests run.
        let result = clone_workspace(source.path(), Path::new(&name));
        let copied = Path::new(&name).join("file").exists();
        fs::remove_dir_all(&name).unwrap();
        assert!(result.is_ok() && copied);
    }

    #[test]
    fn impossible_clones_are_refused() {
        let tree = Tree::new();
        let inside = tree.source.join("sub/clone");
        let file = tree.source.join("sub/file");
        let beside = tree.directory.path().join("clone");
        for (source, destination) in [(&tree.source, &inside), (&file, &beside)] {
            assert!(matches!(
                clone_workspace(source, destination),
                Err(MemcageError::InvalidSpec(_))
            ));
        }
        // An existing directory is never merged into.
        fs::create_dir(&beside).unwrap();
        assert!(clone_workspace(&tree.source, &beside).is_err());
        assert_eq!(fs::read_dir(&beside).unwrap().count(), 0);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn cloning_is_unsupported_off_macos() {
        assert!(matches!(
            clone_file(Path::new("/a"), Path::new("/b")),
            Err(MemcageError::UnsupportedPlatform)
        ));
    }
}
