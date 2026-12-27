//! Job control: lends the terminal to the process group of the command.
//!
//! The command runs in a process group of its own. The terminal sends Ctrl-C and
//! Ctrl-Z only to its foreground group and lets only that group read, so the
//! group of the command has to be in the foreground.

use std::fs::File;
use std::io::{self, IsTerminal};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

use memcage_core::Result;
use memcage_lease::process_group::Lease;

/// The controlling terminal, while this program is in its foreground.
#[derive(Debug)]
pub struct Terminal {
    device: File,
    own_group: i32,
    settings: Option<libc::termios>,
}

impl Terminal {
    /// Returns the terminal if the user interacts with this program through it.
    pub fn foreground() -> Option<Self> {
        if !io::stdin().is_terminal() {
            return None;
        }
        let device = File::open("/dev/tty").ok()?;
        // SAFETY: these calls have no memory-safety preconditions.
        let (own_group, foreground) =
            unsafe { (libc::getpgrp(), libc::tcgetpgrp(device.as_raw_fd())) };
        (own_group == foreground).then(|| Self {
            settings: read_settings(device.as_raw_fd()),
            device,
            own_group,
        })
    }

    /// Makes the group of `command` the foreground group before it executes, so
    /// that it can read from the terminal right away.
    pub fn lend_on_exec(&self, command: &mut Command) {
        let device = self.device.as_raw_fd();
        // SAFETY: the hook only makes async-signal-safe system calls. The
        // descriptor stays open until the command executes.
        unsafe {
            command.pre_exec(move || {
                // Not fatal: the command then stops when it reads.
                set_foreground(device, libc::getpid());
                Ok(())
            });
        }
    }

    /// Takes the terminal back and restores its settings, which a command that
    /// was killed may have left in raw mode.
    pub fn take_back(&self) {
        let device = self.device.as_raw_fd();
        set_foreground(device, self.own_group);
        write_settings(device, self.settings.as_ref());
    }

    /// Suspends this program after the command was suspended, so that the shell
    /// takes over. Resumes the command when the shell resumes this program.
    pub fn suspend_with(&self, lease: &mut Lease) -> Result<()> {
        let device = self.device.as_raw_fd();
        let settings = read_settings(device);
        self.take_back();
        // The whole group, like Ctrl-Z would without `memcage`.
        // SAFETY: `kill` has no memory-safety preconditions.
        unsafe { libc::kill(0, libc::SIGSTOP) };
        // Execution continues here after `fg` or `bg`.
        // SAFETY: `tcgetpgrp` has no memory-safety preconditions.
        if unsafe { libc::tcgetpgrp(device) } == self.own_group {
            write_settings(device, settings.as_ref());
            set_foreground(device, lease.handle().pgid);
        }
        lease.signal(libc::SIGCONT)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.take_back();
    }
}

fn read_settings(device: RawFd) -> Option<libc::termios> {
    let mut settings = MaybeUninit::uninit();
    // SAFETY: `settings` is valid for writes, and filled if the call succeeds.
    unsafe { (libc::tcgetattr(device, settings.as_mut_ptr()) == 0).then(|| settings.assume_init()) }
}

/// Applies settings at once. Waiting for pending output first, which is the usual
/// choice, would block while the terminal is paused or nobody reads from it.
fn write_settings(device: RawFd, settings: Option<&libc::termios>) {
    if let Some(settings) = settings {
        // SAFETY: `settings` is valid.
        unsafe { libc::tcsetattr(device, libc::TCSANOW, settings) };
    }
}

/// Changes the foreground group. The kernel would suspend a background process
/// that does this, unless it blocks SIGTTOU.
///
/// Async-signal-safe.
fn set_foreground(device: RawFd, group: i32) {
    // SAFETY: the signal sets are initialised before use.
    unsafe {
        let mut blocked = MaybeUninit::uninit();
        let mut previous = MaybeUninit::uninit();
        libc::sigemptyset(blocked.as_mut_ptr());
        libc::sigaddset(blocked.as_mut_ptr(), libc::SIGTTOU);
        let changed =
            libc::pthread_sigmask(libc::SIG_BLOCK, blocked.as_ptr(), previous.as_mut_ptr()) == 0;
        libc::tcsetpgrp(device, group);
        if changed {
            libc::pthread_sigmask(libc::SIG_SETMASK, previous.as_ptr(), std::ptr::null_mut());
        }
    }
}
