//! Per-process physical footprint (`ri_phys_footprint`).

use memcage_core::{MemcageError, Result};

/// Returns the physical footprint of `pid` in bytes.
///
/// Will read `ri_phys_footprint` through `proc_pid_rusage`.
///
/// # Errors
///
/// Currently always returns [`MemcageError::NotImplemented`].
#[cfg(target_os = "macos")]
pub fn phys_footprint_bytes(_pid: i32) -> Result<u64> {
    Err(MemcageError::NotImplemented("proc_pid_rusage footprint"))
}

/// Returns the physical footprint of `pid` in bytes.
///
/// # Errors
///
/// Always returns [`MemcageError::UnsupportedPlatform`] on this platform.
#[cfg(not(target_os = "macos"))]
pub fn phys_footprint_bytes(_pid: i32) -> Result<u64> {
    Err(MemcageError::UnsupportedPlatform)
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn unsupported_off_macos() {
        assert!(matches!(
            phys_footprint_bytes(1),
            Err(MemcageError::UnsupportedPlatform)
        ));
    }
}
