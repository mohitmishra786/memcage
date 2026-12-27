//! Physical footprint (`ri_phys_footprint`) of processes and process groups.
//!
//! The footprint is what Activity Monitor shows as "Memory". Unlike resident
//! size it includes compressed and swapped memory, and it leaves out memory that
//! the kernel can take back at any time.

use std::io;

use memcage_core::{MemcageError, Result};
use memcage_lease::process::{self, ProcessId};

/// Returns the physical footprint of `pid` in bytes.
///
/// # Errors
///
/// Returns an I/O error when the process is gone or belongs to another user, and
/// [`MemcageError::UnsupportedPlatform`] on systems other than macOS.
pub fn phys_footprint_bytes(pid: i32) -> Result<u64> {
    sys::phys_footprint_bytes(pid)
}

/// Returns the combined footprint of `members` in bytes.
///
/// Processes that exited since they were listed count as zero, and so do those
/// that now run as another user, which the kernel does not let us inspect.
///
/// # Errors
///
/// Returns an error when a footprint cannot be read for any other reason.
pub fn of_processes(members: &[ProcessId]) -> Result<u64> {
    members.iter().try_fold(0_u64, |total, member| {
        match phys_footprint_bytes(member.pid) {
            Ok(bytes) => Ok(total.saturating_add(bytes)),
            Err(MemcageError::Io(error)) if is_out_of_reach(&error) => Ok(total),
            Err(error) => Err(error),
        }
    })
}

/// Returns the combined footprint of every process in the group `pgid`.
///
/// # Errors
///
/// Returns an error when the process table or a footprint cannot be read.
pub fn of_group(pgid: i32) -> Result<u64> {
    let members: Vec<_> = process::snapshot()?
        .into_iter()
        .filter(|entry| entry.pgid == pgid)
        .map(|entry| entry.id)
        .collect();
    of_processes(&members)
}

fn is_out_of_reach(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EPERM))
}

#[cfg(target_os = "macos")]
mod sys {
    use std::io;
    use std::mem::MaybeUninit;

    use memcage_core::Result;

    pub fn phys_footprint_bytes(pid: i32) -> Result<u64> {
        let mut usage = MaybeUninit::<libc::rusage_info_v4>::uninit();
        // SAFETY: the flavor matches the structure the buffer points to.
        let status =
            unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, usage.as_mut_ptr().cast()) };
        if status != 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: the call succeeded, so the structure is filled.
        Ok(unsafe { usage.assume_init() }.ri_phys_footprint)
    }
}

#[cfg(not(target_os = "macos"))]
mod sys {
    use memcage_core::{MemcageError, Result};

    pub fn phys_footprint_bytes(_pid: i32) -> Result<u64> {
        Err(MemcageError::UnsupportedPlatform)
    }
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn unsupported_off_macos() {
        let own = process::current().unwrap();
        for result in [
            phys_footprint_bytes(own.pid),
            of_processes(&[own]),
            // SAFETY: `getpgrp` has no preconditions.
            of_group(unsafe { libc::getpgrp() }),
        ] {
            assert!(matches!(result, Err(MemcageError::UnsupportedPlatform)));
        }
    }
}
