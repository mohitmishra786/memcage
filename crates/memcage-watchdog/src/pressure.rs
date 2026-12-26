//! System-wide VM pressure (`kern.memorystatus_vm_pressure_level`).

use memcage_core::{MemcageError, PressureLevel, Result};

/// Decodes a raw `kern.memorystatus_vm_pressure_level` value.
///
/// Returns `None` for values the kernel does not document.
#[must_use]
pub const fn decode_level(raw: u32) -> Option<PressureLevel> {
    match raw {
        1 => Some(PressureLevel::Normal),
        2 => Some(PressureLevel::Warning),
        4 => Some(PressureLevel::Critical),
        _ => None,
    }
}

/// Returns the current system-wide memory pressure level.
///
/// Will read `kern.memorystatus_vm_pressure_level` through `sysctlbyname`.
///
/// # Errors
///
/// Currently always returns [`MemcageError::NotImplemented`].
#[cfg(target_os = "macos")]
pub fn current_level() -> Result<PressureLevel> {
    Err(MemcageError::NotImplemented("VM pressure sysctl"))
}

/// Returns the current system-wide memory pressure level.
///
/// # Errors
///
/// Always returns [`MemcageError::UnsupportedPlatform`] on this platform.
#[cfg(not(target_os = "macos"))]
pub fn current_level() -> Result<PressureLevel> {
    Err(MemcageError::UnsupportedPlatform)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_documented_values_only() {
        assert_eq!(decode_level(1), Some(PressureLevel::Normal));
        assert_eq!(decode_level(2), Some(PressureLevel::Warning));
        assert_eq!(decode_level(4), Some(PressureLevel::Critical));
        assert_eq!(decode_level(0), None);
        assert_eq!(decode_level(3), None);
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn unsupported_off_macos() {
        assert!(matches!(
            current_level(),
            Err(MemcageError::UnsupportedPlatform)
        ));
    }
}
