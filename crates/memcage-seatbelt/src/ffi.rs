//! Wrapper around the macOS Seatbelt C API.
//!
//! `sandbox_init` allocates memory and loads libraries. POSIX allows neither in
//! a child of a multi-threaded process between `fork` and `exec`. The reliable
//! way to start a confined command is therefore a small single-threaded helper
//! process that calls [`exec`], and [`launcher`](crate::launcher) provides one.
//! [`confine_on_exec`] exists for callers that can guarantee that they are
//! single-threaded themselves.

use std::process::Command;

use memcage_core::Result;

/// Irrevocably confines the calling process and its future children to `policy`.
///
/// # Errors
///
/// Returns [`MemcageError::InvalidSpec`](memcage_core::MemcageError::InvalidSpec)
/// when the kernel rejects the policy, and
/// [`MemcageError::UnsupportedPlatform`](memcage_core::MemcageError::UnsupportedPlatform)
/// on systems other than macOS.
pub fn apply(policy: &str) -> Result<()> {
    sys::apply(policy)
}

/// Confines the calling process to `policy` and replaces it with `command`.
///
/// # Errors
///
/// Returns only on failure, with the reason. The process may already be
/// confined at that point, so it should exit.
pub fn exec(policy: &str, command: &mut Command) -> Result<std::convert::Infallible> {
    use std::os::unix::process::CommandExt;

    apply(policy)?;
    Err(command.exec().into())
}

/// Makes the child of `command` confine itself to `policy` before it executes.
///
/// # Safety
///
/// The calling process must have a single thread whenever `command` is spawned.
/// Otherwise another thread may hold a lock of the allocator or the dynamic
/// loader during the `fork`, and the child deadlocks or corrupts its memory.
/// Prefer [`Launcher`](crate::launcher::Launcher).
///
/// # Errors
///
/// Returns an error when `policy` cannot be passed to the kernel, or on systems
/// other than macOS.
pub unsafe fn confine_on_exec(command: &mut Command, policy: &str) -> Result<()> {
    // SAFETY: the caller upholds the requirement of this function.
    unsafe { sys::confine_on_exec(command, policy) }
}

#[cfg(target_os = "macos")]
mod sys {
    use std::ffi::{CStr, CString, c_char, c_int};
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    use std::ptr;

    use memcage_core::{MemcageError, Result};

    // Exported by libSystem. The header marks both functions as deprecated, but
    // no public replacement can confine a process to a custom policy.
    unsafe extern "C" {
        fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> c_int;
        fn sandbox_free_error(errorbuf: *mut c_char);
    }

    fn c_policy(policy: &str) -> Result<CString> {
        CString::new(policy)
            .map_err(|_| MemcageError::InvalidSpec("policy contains a NUL byte".to_owned()))
    }

    /// Applies `policy`. On failure, passes the message of the kernel to `fail`.
    fn init<E>(policy: &CStr, fail: impl FnOnce(&CStr) -> E) -> std::result::Result<(), E> {
        let mut message: *mut c_char = ptr::null_mut();
        // With flags of zero the first argument is policy text, not a name.
        // SAFETY: `policy` is a C string and `message` is valid for writes.
        let status = unsafe { sandbox_init(policy.as_ptr(), 0, &raw mut message) };
        if status == 0 {
            return Ok(());
        }
        if message.is_null() {
            return Err(fail(c"unknown error"));
        }
        // SAFETY: on failure, `message` is a C string owned by the library.
        let error = fail(unsafe { CStr::from_ptr(message) });
        // SAFETY: `message` came from `sandbox_init` and is freed once.
        unsafe { sandbox_free_error(message) };
        Err(error)
    }

    pub fn apply(policy: &str) -> Result<()> {
        init(&c_policy(policy)?, |message| {
            MemcageError::InvalidSpec(format!(
                "Seatbelt rejected the policy: {}",
                message.to_string_lossy()
            ))
        })
    }

    pub unsafe fn confine_on_exec(command: &mut Command, policy: &str) -> Result<()> {
        let policy = c_policy(policy)?;
        // SAFETY: the hook only calls `sandbox_init`, which the caller promised
        // to be sound by spawning from a single-threaded process.
        unsafe {
            command.pre_exec(move || {
                init(&policy, |_| {
                    io::Error::from(io::ErrorKind::PermissionDenied)
                })
            });
        }
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
mod sys {
    use std::process::Command;

    use memcage_core::{MemcageError, Result};

    pub fn apply(_policy: &str) -> Result<()> {
        Err(MemcageError::UnsupportedPlatform)
    }

    pub unsafe fn confine_on_exec(_command: &mut Command, _policy: &str) -> Result<()> {
        Err(MemcageError::UnsupportedPlatform)
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;
    use memcage_core::MemcageError;

    #[test]
    fn unsupported_off_macos() {
        let policy = "(version 1)";
        assert!(matches!(
            apply(policy),
            Err(MemcageError::UnsupportedPlatform)
        ));
        let mut command = Command::new("true");
        assert!(matches!(
            exec(policy, &mut command),
            Err(MemcageError::UnsupportedPlatform)
        ));
        // SAFETY: nothing is spawned.
        let result = unsafe { confine_on_exec(&mut command, policy) };
        assert!(matches!(result, Err(MemcageError::UnsupportedPlatform)));
    }
}
