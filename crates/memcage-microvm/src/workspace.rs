//! Copy-on-write workspaces backed by APFS `clonefile`.

use std::path::Path;

use memcage_core::{MemcageError, Result};

/// Creates a copy-on-write clone of `source` at `destination`.
///
/// # Errors
///
/// Currently always returns [`MemcageError::NotImplemented`].
#[cfg(target_os = "macos")]
pub fn clone_workspace(_source: &Path, _destination: &Path) -> Result<()> {
    Err(MemcageError::NotImplemented("APFS clonefile workspace"))
}

/// Creates a copy-on-write clone of `source` at `destination`.
///
/// # Errors
///
/// Always returns [`MemcageError::UnsupportedPlatform`] on this platform.
#[cfg(not(target_os = "macos"))]
pub fn clone_workspace(_source: &Path, _destination: &Path) -> Result<()> {
    Err(MemcageError::UnsupportedPlatform)
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn unsupported_off_macos() {
        assert!(matches!(
            clone_workspace(Path::new("/a"), Path::new("/b")),
            Err(MemcageError::UnsupportedPlatform)
        ));
    }
}
