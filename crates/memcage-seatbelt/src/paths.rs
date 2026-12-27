//! Path resolution for Seatbelt rules.
//!
//! Seatbelt compares rules with the resolved path of a file. A rule that names
//! a symlink never matches, and on macOS `/var`, `/tmp`, and `/etc` are symlinks
//! into `/private`.

use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};

use memcage_core::{MemcageError, Result};

/// Top-level directories that macOS redirects to `/private`.
const REDIRECTED: [&str; 3] = ["/var", "/tmp", "/etc"];

/// Rewrites `/var`, `/tmp`, and `/etc` to their location under `/private`.
///
/// This is a pure text operation. It covers paths that were not resolved
/// through the file system, for example because they do not exist yet.
#[must_use]
pub fn redirect_private(path: &Path) -> PathBuf {
    if REDIRECTED.iter().any(|prefix| path.starts_with(prefix)) {
        let mut redirected = OsString::from("/private");
        redirected.push(path);
        redirected.into()
    } else {
        path.to_owned()
    }
}

/// Resolves every symlink in `path`. Trailing components that do not exist yet
/// are kept as they are.
///
/// # Errors
///
/// Returns [`MemcageError::InvalidSpec`] when `path` is relative or a missing
/// part of it contains `..`, and an I/O error when a part cannot be resolved.
pub fn resolve(path: &Path) -> Result<PathBuf> {
    let invalid =
        |reason: &str| MemcageError::InvalidSpec(format!("path {}: {reason}", path.display()));
    if !path.is_absolute() {
        return Err(invalid("must be absolute"));
    }
    let mut existing = path;
    loop {
        match existing.canonicalize() {
            Ok(resolved) => {
                let missing = path
                    .strip_prefix(existing)
                    .map_err(|_| invalid("cannot be resolved"))?;
                if missing
                    .components()
                    .any(|part| !matches!(part, Component::Normal(_)))
                {
                    return Err(invalid("must not leave a directory that does not exist"));
                }
                // Joining an empty path would add a trailing separator.
                let resolved = if missing.as_os_str().is_empty() {
                    resolved
                } else {
                    resolved.join(missing)
                };
                return Ok(redirect_private(&resolved));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // A dangling symlink would let the sandboxed command decide
                // where the rule points to.
                if existing.is_symlink() {
                    return Err(invalid("contains a dangling symlink"));
                }
                existing = existing
                    .parent()
                    .ok_or_else(|| invalid("cannot be resolved"))?;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn redirects_only_whole_components() {
        for (path, expected) in [
            ("/var", "/private/var"),
            ("/var/folders/x", "/private/var/folders/x"),
            ("/tmp/a", "/private/tmp/a"),
            ("/etc/hosts", "/private/etc/hosts"),
            ("/private/tmp/a", "/private/tmp/a"),
            ("/variable", "/variable"),
            ("/Users/var/tmp", "/Users/var/tmp"),
        ] {
            assert_eq!(redirect_private(Path::new(path)), Path::new(expected));
        }
    }

    #[test]
    fn resolves_symlinks_and_keeps_missing_components() {
        let directory = tempfile::tempdir().unwrap();
        let root = redirect_private(&directory.path().canonicalize().unwrap());
        std::fs::create_dir(directory.path().join("real")).unwrap();
        symlink("real", directory.path().join("link")).unwrap();

        let link = directory.path().join("link");
        assert_eq!(resolve(&link).unwrap(), root.join("real"));
        assert_eq!(resolve(&link.join("a/b")).unwrap(), root.join("real/a/b"));
        assert!(
            !resolve(&link)
                .unwrap()
                .as_os_str()
                .to_str()
                .unwrap()
                .ends_with('/')
        );
    }

    #[test]
    fn rejects_paths_with_an_unclear_target() {
        let directory = tempfile::tempdir().unwrap();
        let dangling = directory.path().join("dangling");
        symlink("missing", &dangling).unwrap();
        for bad in [
            PathBuf::from("relative"),
            dangling.join("file"),
            directory.path().join("missing/../../escape"),
        ] {
            assert!(
                matches!(resolve(&bad), Err(MemcageError::InvalidSpec(_))),
                "{}",
                bad.display()
            );
        }
    }
}
