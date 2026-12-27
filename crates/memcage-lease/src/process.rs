//! Process table access: identity, ancestry, and CPU time.
//!
//! Every query skips processes that have exited but were not reaped yet, since
//! they hold no memory and cannot run code.

use memcage_core::Result;

/// Identifies one process for as long as the machine stays up.
///
/// Process IDs are reused, so an ID alone may name a different process later.
/// The pair with the start time does not repeat in practice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProcessId {
    /// Numeric process ID.
    pub pid: i32,
    /// Start time in a platform-specific unit. Larger values started later.
    pub started: u64,
}

/// One entry of the process table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessInfo {
    /// Identity of the process.
    pub id: ProcessId,
    /// Process ID of the parent.
    pub parent: i32,
    /// Process group the process belongs to.
    pub pgid: i32,
}

/// Returns every live process that this user may inspect.
///
/// # Errors
///
/// Returns an error when the process table cannot be read.
pub fn snapshot() -> Result<Vec<ProcessInfo>> {
    sys::snapshot()
}

/// Returns the entry of `pid`, or `None` when there is no such live process or
/// this user may not inspect it.
#[must_use]
pub fn lookup(pid: i32) -> Option<ProcessInfo> {
    sys::lookup(pid)
}

/// Reports whether `id` still names a live process.
#[must_use]
pub fn is_alive(id: ProcessId) -> bool {
    lookup(id.pid).is_some_and(|info| info.id == id)
}

/// Returns the CPU time used so far by `pid` in a platform-specific unit, or
/// `None` when the process is gone. Only comparisons are meaningful.
#[must_use]
pub fn cpu_time(pid: i32) -> Option<u64> {
    sys::cpu_time(pid)
}

/// Returns an identifier that changes with every boot of the machine.
///
/// # Errors
///
/// Returns an error when the kernel does not report one.
pub fn boot_id() -> Result<String> {
    sys::boot_id()
}

/// Returns the identity of the calling process.
///
/// # Errors
///
/// Returns an error when the process table cannot be read.
pub fn current() -> Result<ProcessId> {
    let pid = i32::try_from(std::process::id()).map_err(std::io::Error::other)?;
    lookup(pid)
        .map(|info| info.id)
        .ok_or_else(|| std::io::Error::other("cannot read own process entry").into())
}

#[cfg(target_os = "macos")]
mod sys {
    use std::io;
    use std::mem::{MaybeUninit, size_of};
    use std::ptr;

    use super::{ProcessId, ProcessInfo};
    use memcage_core::Result;

    pub fn snapshot() -> Result<Vec<ProcessInfo>> {
        let mut pids: Vec<libc::pid_t> = Vec::new();
        loop {
            // SAFETY: a null buffer of size zero only asks for the count.
            let count = unsafe { libc::proc_listallpids(ptr::null_mut(), 0) };
            let count = usize::try_from(count).map_err(|_| io::Error::last_os_error())?;
            // Leave room for processes that start between the two calls.
            pids.resize(count + 128, 0);
            let bytes = libc::c_int::try_from(pids.len() * size_of::<libc::pid_t>())
                .map_err(io::Error::other)?;
            // SAFETY: the buffer is valid for writes of `bytes` bytes.
            let written = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
            if written <= 0 {
                return Err(io::Error::last_os_error().into());
            }
            let written = written.unsigned_abs() as usize;
            if written < pids.len() {
                pids.truncate(written);
                break;
            }
        }
        Ok(pids.into_iter().filter_map(lookup).collect())
    }

    pub fn lookup(pid: i32) -> Option<ProcessInfo> {
        if pid <= 0 {
            return None;
        }
        let mut info = MaybeUninit::<libc::proc_bsdinfo>::uninit();
        let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // An argument of zero leaves out exited processes.
        // SAFETY: the buffer is valid for writes of `size` bytes.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if written != size {
            return None;
        }
        // SAFETY: the kernel filled the whole structure.
        let info = unsafe { info.assume_init() };
        if info.pbi_status == libc::SZOMB {
            return None;
        }
        Some(ProcessInfo {
            id: ProcessId {
                pid,
                started: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
            },
            parent: info.pbi_ppid.cast_signed(),
            pgid: info.pbi_pgid.cast_signed(),
        })
    }

    pub fn cpu_time(pid: i32) -> Option<u64> {
        let mut usage = MaybeUninit::<libc::rusage_info_v4>::uninit();
        // SAFETY: the flavor matches the structure the buffer points to.
        let status =
            unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, usage.as_mut_ptr().cast()) };
        if status != 0 {
            return None;
        }
        // SAFETY: the call succeeded, so the structure is filled.
        let usage = unsafe { usage.assume_init() };
        Some(usage.ri_user_time.saturating_add(usage.ri_system_time))
    }

    pub fn boot_id() -> Result<String> {
        let mut buffer = [0_u8; 64];
        let mut length = buffer.len();
        // SAFETY: the name is a C string and the buffer holds `length` bytes.
        let status = unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buffer.as_mut_ptr().cast(),
                &raw mut length,
                ptr::null_mut(),
                0,
            )
        };
        if status != 0 {
            return Err(io::Error::last_os_error().into());
        }
        let text = String::from_utf8_lossy(&buffer[..length]);
        Ok(text.trim_end_matches('\0').to_owned())
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use std::fs;

    use super::{ProcessId, ProcessInfo};
    use memcage_core::Result;

    pub fn snapshot() -> Result<Vec<ProcessInfo>> {
        Ok(fs::read_dir("/proc")?
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .filter_map(lookup)
            .collect())
    }

    /// Fields of `/proc/<pid>/stat` that follow the command name.
    fn stat(pid: i32) -> Option<Vec<String>> {
        let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The name is in parentheses and may itself contain any character.
        let (_, fields) = text.rsplit_once(')')?;
        let fields: Vec<_> = fields.split_whitespace().map(str::to_owned).collect();
        (!matches!(fields.first()?.as_str(), "Z" | "X")).then_some(fields)
    }

    pub fn lookup(pid: i32) -> Option<ProcessInfo> {
        let fields = stat(pid)?;
        Some(ProcessInfo {
            id: ProcessId {
                pid,
                started: fields.get(19)?.parse().ok()?,
            },
            parent: fields.get(1)?.parse().ok()?,
            pgid: fields.get(2)?.parse().ok()?,
        })
    }

    pub fn cpu_time(pid: i32) -> Option<u64> {
        let fields = stat(pid)?;
        let ticks = |index: usize| fields.get(index)?.parse::<u64>().ok();
        Some(ticks(11)? + ticks(12)?)
    }

    pub fn boot_id() -> Result<String> {
        let text = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
        Ok(text.trim().to_owned())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod sys {
    use super::ProcessInfo;
    use memcage_core::{MemcageError, Result};

    pub fn snapshot() -> Result<Vec<ProcessInfo>> {
        Err(MemcageError::UnsupportedPlatform)
    }

    pub fn lookup(_pid: i32) -> Option<ProcessInfo> {
        None
    }

    pub fn cpu_time(_pid: i32) -> Option<u64> {
        None
    }

    pub fn boot_id() -> Result<String> {
        Err(MemcageError::UnsupportedPlatform)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_itself() {
        let own = current().unwrap();
        assert!(is_alive(own));
        assert!(!is_alive(ProcessId {
            started: own.started + 1,
            ..own
        }));
        let table = snapshot().unwrap();
        let entry = table.iter().find(|entry| entry.id == own).unwrap();
        // SAFETY: these calls have no preconditions.
        let (parent, group) = unsafe { (libc::getppid(), libc::getpgrp()) };
        assert_eq!((entry.parent, entry.pgid), (parent, group));
    }

    #[test]
    fn cpu_time_grows_with_work() {
        let own = current().unwrap().pid;
        let before = cpu_time(own).unwrap();
        let start = std::time::Instant::now();
        while start.elapsed().as_millis() < 100 {
            std::hint::black_box(start.elapsed());
        }
        assert!(cpu_time(own).unwrap() > before);
    }

    #[test]
    fn exited_children_are_not_listed() {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id().cast_signed();
        let start = std::time::Instant::now();
        while lookup(pid).is_some() {
            assert!(start.elapsed().as_secs() < 5);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        child.wait().unwrap();
    }

    #[test]
    fn boot_id_is_stable() {
        let id = boot_id().unwrap();
        assert!(!id.is_empty());
        assert_eq!(id, boot_id().unwrap());
    }
}
