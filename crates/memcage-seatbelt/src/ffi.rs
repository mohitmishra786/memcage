//! Wrapper around the macOS Seatbelt C API.

use memcage_core::{MemcageError, Result};

/// Irrevocably confines the current process to `policy`.
///
/// # Errors
///
/// Currently always returns [`MemcageError::NotImplemented`].
#[cfg(target_os = "macos")]
pub fn apply(_policy: &str) -> Result<()> {
    Err(MemcageError::NotImplemented("Seatbelt policy application"))
}

/// Irrevocably confines the current process to `policy`.
///
/// # Errors
///
/// Always returns [`MemcageError::UnsupportedPlatform`] on this platform.
#[cfg(not(target_os = "macos"))]
pub fn apply(_policy: &str) -> Result<()> {
    Err(MemcageError::UnsupportedPlatform)
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn unsupported_off_macos() {
        assert!(matches!(
            apply("(version 1)"),
            Err(MemcageError::UnsupportedPlatform)
        ));
    }
}
