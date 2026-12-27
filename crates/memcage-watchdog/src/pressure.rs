//! System-wide VM pressure (`kern.memorystatus_vm_pressure_level`).

use memcage_core::{PressureLevel, Result};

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
/// Reading it is a single cheap system call, so the watchdog polls it together
/// with the footprint instead of keeping a second event source.
///
/// # Errors
///
/// Returns an error when the kernel does not report a documented level, and
/// [`MemcageError::UnsupportedPlatform`](memcage_core::MemcageError::UnsupportedPlatform)
/// on systems other than macOS.
pub fn current_level() -> Result<PressureLevel> {
    sys::current_level()
}

#[cfg(target_os = "macos")]
mod sys {
    use std::io;
    use std::ptr;

    use memcage_core::{PressureLevel, Result};

    pub fn current_level() -> Result<PressureLevel> {
        let mut raw = 0_u32;
        let mut length = size_of::<u32>();
        // SAFETY: the name is a C string and `raw` is valid for `length` bytes.
        let status = unsafe {
            libc::sysctlbyname(
                c"kern.memorystatus_vm_pressure_level".as_ptr(),
                (&raw mut raw).cast(),
                &raw mut length,
                ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error().into());
        }
        super::decode_level(raw)
            .ok_or_else(|| io::Error::other(format!("unknown memory pressure level {raw}")).into())
    }
}

#[cfg(not(target_os = "macos"))]
mod sys {
    use memcage_core::{MemcageError, PressureLevel, Result};

    pub fn current_level() -> Result<PressureLevel> {
        Err(MemcageError::UnsupportedPlatform)
    }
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

    #[cfg(target_os = "macos")]
    #[test]
    fn the_kernel_reports_a_documented_level() {
        current_level().unwrap();
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn unsupported_off_macos() {
        assert!(matches!(
            current_level(),
            Err(memcage_core::MemcageError::UnsupportedPlatform)
        ));
    }
}
