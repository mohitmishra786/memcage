//! Job control: lends the terminal to the process group of the command.
//!
//! The command runs in a process group of its own. The terminal sends Ctrl-C and
//! Ctrl-Z only to its foreground group and lets only that group read, so the
//! group of the command has to be in the foreground whenever `memcage` would be.

use std::fs::File;
use std::io::{self, IsTerminal};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use memcage_core::Result;
use memcage_lease::process_group::Lease;

/// The controlling terminal of a program that started in its foreground.
///
/// Dropping it takes the terminal back from the command.
#[derive(Debug)]
pub struct Terminal(Arc<Shared>);

/// Gives the terminal to the command again. For the thread that learns when the
/// shell resumes this program.
#[derive(Debug, Clone)]
pub struct Resumer(Arc<Shared>);

#[derive(Debug)]
struct Shared {
    device: File,
    own_group: i32,
    /// Settings before the command started.
    settings: Option<libc::termios>,
    command: Mutex<Option<Borrower>>,
}

/// The command that uses the terminal.
#[derive(Debug)]
struct Borrower {
    group: i32,
    /// Its settings when it was last suspended.
    settings: Option<libc::termios>,
}

impl Terminal {
    /// Returns the terminal if the user interacts with this program through it.
    pub fn foreground() -> Option<Self> {
        if !io::stdin().is_terminal() {
            return None;
        }
        let device = File::open("/dev/tty").ok()?;
        // SAFETY: `getpgrp` has no preconditions.
        let own_group = unsafe { libc::getpgrp() };
        let shared = Shared {
            settings: read_settings(device.as_raw_fd()),
            device,
            own_group,
            command: Mutex::new(None),
        };
        (shared.foreground() == own_group).then(|| Self(Arc::new(shared)))
    }

    /// Makes the group of `command` the foreground group before it executes, so
    /// that it can read from the terminal right away.
    pub fn lend_on_exec(&self, command: &mut Command) {
        let device = self.0.device.as_raw_fd();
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

    /// Remembers the group that [`Terminal::lend_on_exec`] lent the terminal to.
    pub fn lent_to(&self, group: i32) {
        *self.0.command() = Some(Borrower {
            group,
            settings: None,
        });
    }

    /// See [`Resumer`].
    pub fn resumer(&self) -> Resumer {
        Resumer(Arc::clone(&self.0))
    }

    /// Suspends this program after the command was suspended with `signal`, so
    /// that the shell takes over. Resumes the command when the shell resumes this
    /// program.
    pub fn suspend_with(&self, lease: &mut Lease, signal: i32) -> Result<()> {
        // After `bg` and `fg`, the command may have asked for the terminal just
        // before it got it.
        let wants_terminal = matches!(signal, libc::SIGTTIN | libc::SIGTTOU);
        if !(wants_terminal && self.0.lend_again()) {
            // Only a part of the command may have been suspended, and nobody
            // enforces its limits while this program is.
            lease.signal(libc::SIGSTOP)?;
            self.0.take_back(true);
            // The whole group, like Ctrl-Z would without `memcage`.
            // SAFETY: `kill` has no memory-safety preconditions.
            unsafe { libc::kill(0, libc::SIGSTOP) };
            // Execution continues here after `fg` or `bg`.
            self.0.lend_again();
        }
        lease.signal(libc::SIGCONT)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.0.take_back(false);
        // From now on, nothing may give it away again.
        *self.0.command() = None;
    }
}

impl Resumer {
    /// Lends the terminal to the command if this program is in the foreground.
    pub fn resume(&self) {
        self.0.lend_again();
    }
}

impl Shared {
    fn command(&self) -> MutexGuard<'_, Option<Borrower>> {
        self.command.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn foreground(&self) -> i32 {
        // SAFETY: `tcgetpgrp` has no memory-safety preconditions.
        unsafe { libc::tcgetpgrp(self.device.as_raw_fd()) }
    }

    /// Lends the terminal to the command unless another job is using it. Returns
    /// whether the command has it.
    fn lend_again(&self) -> bool {
        let command = self.command();
        let Some(command) = command.as_ref() else {
            return false;
        };
        let device = self.device.as_raw_fd();
        let foreground = self.foreground();
        if foreground == self.own_group {
            write_settings(device, command.settings.as_ref());
            set_foreground(device, command.group);
        }
        foreground == self.own_group || foreground == command.group
    }

    /// Takes the terminal back and restores its settings, which a command that
    /// was killed may have left in raw mode. Does nothing when another job is
    /// using it. With `keep_settings`, the command gets its settings back later.
    fn take_back(&self, keep_settings: bool) {
        let device = self.device.as_raw_fd();
        let mut command = self.command();
        let foreground = self.foreground();
        let lent = command.as_ref().is_none_or(|it| it.group == foreground);
        if foreground != self.own_group && !lent && group_exists(foreground) {
            return;
        }
        if let Some(command) = command.as_mut().filter(|_| keep_settings) {
            command.settings = read_settings(device);
        }
        set_foreground(device, self.own_group);
        write_settings(device, self.settings.as_ref());
    }
}

fn group_exists(group: i32) -> bool {
    // Other values do not name a single group.
    if group <= 1 {
        return false;
    }
    // SAFETY: `kill` has no memory-safety preconditions, and the signal zero
    // only checks whether the group exists.
    let status = unsafe { libc::kill(-group, 0) };
    status == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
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
