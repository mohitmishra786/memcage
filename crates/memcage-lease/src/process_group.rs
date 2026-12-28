//! Process-group creation and termination.
//!
//! A [`Lease`] owns a command that runs in its own process group. Dropping it
//! terminates the group and every descendant that left the group while it was
//! being observed.

use std::io::{self, IsTerminal};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use memcage_core::{LeaseHandle, MemcageError, Result};

use crate::process::{self, ProcessId};
use crate::tracker::Tracker;

/// Time a group gets to exit after `SIGTERM` when the caller sets none.
pub const DEFAULT_GRACE: Duration = Duration::from_millis(100);

/// Time after `SIGKILL` at which surviving processes are reported as an error.
const KILL_TIMEOUT: Duration = Duration::from_secs(5);

/// Time that a terminated session gets to have its last output read.
const DRAIN_TIME: Duration = Duration::from_millis(100);

/// Interval between checks while a group is exiting.
const POLL_INTERVAL: Duration = Duration::from_millis(4);

/// Change in the leader of a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaderEvent {
    /// The leader has exited. Its descendants may still run.
    Exited,
    /// The leader was suspended by the terminal with this signal.
    Suspended(i32),
}

/// Ends of the pipes that connect a caller with the leader of a lease.
///
/// Each is present if the command was configured with [`Stdio::piped`] for that
/// stream. All of them convert to an [`OwnedFd`].
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct LeaseStdio {
    /// Standard input. The command reads its end once this is dropped.
    pub stdin: Option<ChildStdin>,
    /// Standard output.
    pub stdout: Option<ChildStdout>,
    /// Standard error.
    pub stderr: Option<ChildStderr>,
}

/// A running command and all of its descendants.
#[derive(Debug)]
pub struct Lease {
    handle: LeaseHandle,
    leader: ProcessId,
    child: Child,
    tracker: Tracker,
    grace: Duration,
    status: Option<ExitStatus>,
    /// Terminal of a session on macOS, see [`reap`].
    terminal: Option<OwnedFd>,
}

impl Lease {
    /// Spawns `command` as the leader of a new process group.
    ///
    /// # Errors
    ///
    /// Returns an error when the command cannot be started or observed.
    pub fn spawn(command: &mut Command, grace: Duration) -> Result<Self> {
        let lease_id = new_lease_id()?;
        Self::spawn_as(lease_id, command, grace)
    }

    /// Spawns `command` like [`Lease::spawn`], with an ID chosen by the caller.
    ///
    /// # Errors
    ///
    /// Returns an error when `lease_id` is malformed, or when the command
    /// cannot be started or observed.
    pub fn spawn_as(lease_id: String, command: &mut Command, grace: Duration) -> Result<Self> {
        check_lease_id(&lease_id)?;
        Self::own(lease_id, command.process_group(0).spawn()?, grace, None)
    }

    /// Spawns `command` like [`Lease::spawn_as`], but in a session of its own,
    /// with `terminal` as its controlling terminal and as its standard input,
    /// output, and error.
    ///
    /// `terminal` is the end of a pseudo-terminal that is meant for the command.
    /// The caller opens the pair and keeps the other end. That end reports the
    /// end of the file, or `EIO`, once every process of the lease has let go of
    /// the terminal.
    ///
    /// Read that end while the command runs. A macOS process does not finish its
    /// exit before its terminal has passed on all output. When the lease is
    /// terminated, output that nobody reads for 100 ms is discarded.
    ///
    /// The leader of the session also leads the process group of the lease, so
    /// everything else works as with [`Lease::spawn_as`]. `command` must not be
    /// configured with a process group and cannot be used again.
    ///
    /// # Errors
    ///
    /// Returns an error when `lease_id` is malformed, `terminal` is not a
    /// terminal, or the command cannot be started or observed.
    pub fn spawn_on_terminal(
        lease_id: String,
        command: &mut Command,
        grace: Duration,
        terminal: OwnedFd,
    ) -> Result<Self> {
        check_lease_id(&lease_id)?;
        if !terminal.is_terminal() {
            return Err(MemcageError::InvalidOption(
                "the descriptor for the command is not a terminal".to_owned(),
            ));
        }
        let own_copy = if cfg!(target_os = "macos") {
            Some(terminal.try_clone()?)
        } else {
            None
        };
        command.stdin(terminal.try_clone()?);
        command.stdout(terminal.try_clone()?);
        command.stderr(terminal);
        // A process that already leads a group cannot start a session, so this
        // replaces `process_group` instead of adding to it.
        // SAFETY: the hook only makes async-signal-safe system calls.
        unsafe {
            command.pre_exec(|| {
                // Standard input is the terminal by now.
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn();
        // `command` still holds the terminal, which would keep it open.
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Self::own(lease_id, child?, grace, own_copy)
    }

    /// Takes charge of a child that leads its own process group.
    fn own(
        lease_id: String,
        mut child: Child,
        grace: Duration,
        terminal: Option<OwnedFd>,
    ) -> Result<Self> {
        let pid = child.id().cast_signed();
        let Some(leader) = started_child(pid) else {
            // It exited before it could be observed. It is unreaped, so its
            // group ID cannot have been reused.
            signal_group(pid, libc::SIGKILL);
            reap(&mut child, terminal.as_ref())?;
            return Err(io::Error::other("the process table has no entry for a new child").into());
        };
        Ok(Self {
            handle: LeaseHandle {
                lease_id,
                pgid: pid,
                pid,
            },
            leader,
            child,
            tracker: Tracker::new(pid, [leader]),
            grace,
            status: None,
            terminal,
        })
    }

    /// Takes the pipes to the standard streams of the leader. Later calls return
    /// none.
    ///
    /// Take them before a supervisor takes over the lease, and read them while
    /// it runs. A command that fills a pipe that nobody reads stops there. It
    /// then uses no CPU time, so an idle TTL ends it.
    pub fn take_stdio(&mut self) -> LeaseStdio {
        LeaseStdio {
            stdin: self.child.stdin.take(),
            stdout: self.child.stdout.take(),
            stderr: self.child.stderr.take(),
        }
    }

    /// Identifiers of the lease.
    #[must_use]
    pub const fn handle(&self) -> &LeaseHandle {
        &self.handle
    }

    /// Identity of the group leader.
    #[must_use]
    pub const fn leader(&self) -> ProcessId {
        self.leader
    }

    /// Looks for new and exited processes and reports whether any were found.
    ///
    /// # Errors
    ///
    /// Returns an error when the process table cannot be read.
    pub fn observe(&mut self) -> Result<bool> {
        // The leader stays unreaped until the group is gone, so the group ID
        // cannot be reused before that.
        if self.status.is_some() {
            return Ok(false);
        }
        Ok(self.tracker.observe(&process::snapshot()?))
    }

    /// Live processes found by the last call to [`Lease::observe`].
    #[must_use]
    pub fn members(&self) -> Vec<ProcessId> {
        self.tracker.members()
    }

    /// Checks, without waiting, whether the leader exited or was suspended.
    ///
    /// # Errors
    ///
    /// Returns an error when the state of the child cannot be read.
    pub fn poll_leader(&self) -> Result<Option<LeaderEvent>> {
        if self.status.is_some() {
            return Ok(Some(LeaderEvent::Exited));
        }
        let id = self.leader.pid.unsigned_abs();
        // Looking for an exit must not reap the leader, see `observe`.
        if has_exited(id)? {
            return Ok(Some(LeaderEvent::Exited));
        }
        match wait_child(id, libc::WSTOPPED) {
            Ok(stopped) => Ok(stopped.map(|(_, signal)| LeaderEvent::Suspended(signal))),
            // Linux reports an unreaped child that can no longer stop as
            // missing. It exited just after the check above.
            Err(MemcageError::Io(error))
                if error.raw_os_error() == Some(libc::ECHILD) && has_exited(id)? =>
            {
                Ok(Some(LeaderEvent::Exited))
            }
            Err(error) => Err(error),
        }
    }

    /// Calls `notify` from another thread as soon as the leader has exited, so
    /// that a supervisor does not need to poll for it.
    ///
    /// `notify` is called once, also when the lease is terminated or dropped.
    ///
    /// # Errors
    ///
    /// Returns an error when the thread cannot be started.
    pub fn on_exit(&self, notify: impl FnOnce() + Send + 'static) -> Result<()> {
        let pid = self.leader.pid;
        // The ID of a leader that was reaped may belong to another process.
        let reaped = self.status.is_some();
        std::thread::Builder::new()
            .name("memcage-wait".to_owned())
            .spawn(move || {
                if !reaped {
                    exit::wait(pid);
                }
                notify();
            })?;
        Ok(())
    }

    /// Sends `signal` to every process of the lease.
    ///
    /// # Errors
    ///
    /// Returns an error when the process table cannot be read.
    pub fn signal(&mut self, signal: i32) -> Result<()> {
        if self.status.is_none() {
            self.observe()?;
            signal_all(&self.tracker, signal);
        }
        Ok(())
    }

    /// Terminates every process of the lease and returns how the leader exited.
    ///
    /// Processes get `SIGTERM` first and `SIGKILL` once the grace period is
    /// over. Calling this again returns the same status.
    ///
    /// # Errors
    ///
    /// Returns [`MemcageError::TerminationFailed`] when processes survive, or
    /// another error when the process table cannot be read.
    pub fn terminate(&mut self) -> Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        self.observe()?;
        terminate_group(self.handle.pgid, &mut self.tracker, self.grace)?;
        let status = reap(&mut self.child, self.terminal.as_ref())?;
        self.status = Some(status);
        Ok(status)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.terminate().is_err() && self.status.is_none() {
            signal_group(self.handle.pgid, libc::SIGKILL);
        }
    }
}

/// Waits for the leader of a group after the group was terminated.
///
/// On macOS, the leader of a session waits in its exit until its terminal has
/// passed on all output, even after `SIGKILL`. If nobody reads it, only discarding
/// it helps. That takes a descriptor, so the lease keeps one. It does not keep the
/// terminal open: the exit of the leader revokes it.
fn reap(leader: &mut Child, terminal: Option<&OwnedFd>) -> Result<ExitStatus> {
    let Some(terminal) = terminal else {
        return Ok(leader.wait()?);
    };
    let start = Instant::now();
    loop {
        if let Some(status) = leader.try_wait()? {
            return Ok(status);
        }
        let elapsed = start.elapsed();
        if elapsed >= KILL_TIMEOUT {
            return Err(MemcageError::TerminationFailed {
                pgid: leader.id().cast_signed(),
                survivors: 1,
            });
        }
        if elapsed >= DRAIN_TIME {
            // SAFETY: `tcflush` has no memory-safety preconditions.
            unsafe { libc::tcflush(terminal.as_raw_fd(), libc::TCOFLUSH) };
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Terminates the processes in `tracker`, first politely and then by force.
///
/// `pgid` only names the lease in an error. The caller must have confirmed that
/// the group in `tracker` is the one it means to signal.
pub(crate) fn terminate_group(pgid: i32, tracker: &mut Tracker, grace: Duration) -> Result<()> {
    let start = Instant::now();
    if tracker.is_empty() {
        return Ok(());
    }
    if !grace.is_zero() {
        signal_all(tracker, libc::SIGTERM);
        // A suspended process handles SIGTERM only after it is resumed.
        signal_all(tracker, libc::SIGCONT);
        while start.elapsed() < grace {
            std::thread::sleep(POLL_INTERVAL);
            tracker.observe(&process::snapshot()?);
            if tracker.is_empty() {
                return Ok(());
            }
        }
    }
    let deadline = Instant::now() + KILL_TIMEOUT;
    loop {
        // Repeated, because a process may have forked just before it died.
        signal_all(tracker, libc::SIGKILL);
        std::thread::sleep(POLL_INTERVAL);
        tracker.observe(&process::snapshot()?);
        if tracker.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(MemcageError::TerminationFailed {
                pgid,
                survivors: tracker.len(),
            });
        }
    }
}

/// Signals the tracked group, then each member that is not in it.
fn signal_all(tracker: &Tracker, signal: i32) {
    let group = tracker.group();
    if let Some(pgid) = group {
        signal_group(pgid, signal);
    }
    for member in tracker.members() {
        // Checked immediately before signalling, because IDs are reused.
        let info = process::lookup(member.pid);
        if info.is_some_and(|info| info.id == member && Some(info.pgid) != group) {
            // SAFETY: `kill` has no memory-safety preconditions.
            unsafe { libc::kill(member.pid, signal) };
        }
    }
}

/// Signals a process group. Failures mean that it is already gone.
fn signal_group(pgid: i32, signal: i32) {
    // SAFETY: these calls have no memory-safety preconditions.
    unsafe {
        // Never signal every process (-1) or the group of the caller (0).
        if pgid > 1 && pgid != libc::getpgrp() {
            libc::kill(-pgid, signal);
        }
    }
}

/// Reads the identity of a child that was just spawned, also if it exited.
fn started_child(pid: i32) -> Option<ProcessId> {
    if let Some(info) = process::lookup(pid) {
        return Some(info.id);
    }
    // The child already exited but is unreaped, so its ID cannot be reused. It
    // may have left descendants in its group.
    let exited = has_exited(pid.unsigned_abs());
    matches!(exited, Ok(true)).then_some(ProcessId { pid, started: 0 })
}

/// Reports whether a child has exited, without reaping it.
fn has_exited(pid: u32) -> Result<bool> {
    let state = wait_child(pid, libc::WEXITED | libc::WNOWAIT)?;
    // macOS also returns a child that is only stopped.
    Ok(state.is_some_and(|(code, _)| code != libc::CLD_STOPPED))
}

/// Queries the state of a child without blocking. When it is in one of the
/// requested states, returns the kind of state change (`CLD_*`) and the exit
/// code or signal number.
fn wait_child(pid: u32, states: i32) -> Result<Option<(i32, i32)>> {
    // SAFETY: an all-zero `siginfo_t` is valid.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is valid for writes.
    let status = unsafe { libc::waitid(libc::P_PID, pid, &raw mut info, states | libc::WNOHANG) };
    if status != 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(None);
        }
        return Err(error.into());
    }
    // SAFETY: `waitid` fills these fields, or leaves them zero if no state
    // matched.
    let (pid, status) = unsafe { (info.si_pid(), info.si_status()) };
    Ok((pid != 0).then_some((info.si_code, status)))
}

/// Waits for the exit of a child without reaping it, so that its ID and its
/// group ID stay reserved.
#[cfg(target_os = "macos")]
mod exit {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::ptr;

    /// Returns once `pid` has exited or was reaped.
    ///
    /// `waitid` cannot do this on macOS: it also returns whenever the child is
    /// stopped, again and again until the child continues.
    pub fn wait(pid: i32) {
        // SAFETY: `kqueue` has no preconditions.
        let queue = unsafe { libc::kqueue() };
        if queue < 0 {
            return;
        }
        // SAFETY: the descriptor is new and owned by nobody else.
        let queue = unsafe { OwnedFd::from_raw_fd(queue) };
        let change = libc::kevent {
            ident: pid.unsigned_abs() as libc::uintptr_t,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT,
            data: 0,
            udata: ptr::null_mut(),
        };
        let mut event = change;
        // Registering fails when the process has already exited.
        // SAFETY: both pointers are valid for one event.
        while unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                &raw const change,
                1,
                &raw mut event,
                1,
                ptr::null(),
            )
        } < 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
    }
}

#[cfg(not(target_os = "macos"))]
mod exit {
    use std::io;

    /// Returns once `pid` has exited or was reaped.
    pub fn wait(pid: i32) {
        // SAFETY: an all-zero `siginfo_t` is valid.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let options = libc::WEXITED | libc::WNOWAIT;
        // Any error except an interruption means that it was reaped.
        // SAFETY: `info` is valid for writes.
        while unsafe { libc::waitid(libc::P_PID, pid.unsigned_abs(), &raw mut info, options) } != 0
            && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        {}
    }
}

/// Converts an exit status to the code a shell would report.
#[must_use]
pub fn shell_exit_code(status: ExitStatus) -> u8 {
    let code = status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal));
    code.and_then(|code| u8::try_from(code & 0xff).ok())
        .unwrap_or(1)
}

/// Creates a random lease ID of twelve hexadecimal digits.
///
/// # Errors
///
/// Returns an error when the system has no random source.
pub fn new_lease_id() -> Result<String> {
    use std::io::Read;

    let mut bytes = [0_u8; 6];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn check_lease_id(lease_id: &str) -> Result<()> {
    if is_valid_lease_id(lease_id) {
        Ok(())
    } else {
        Err(MemcageError::InvalidOption(format!(
            "malformed lease ID {lease_id:?}"
        )))
    }
}

/// Reports whether `text` has the form of a lease ID.
///
/// IDs are used as directory names, so nothing else may be accepted.
#[must_use]
pub fn is_valid_lease_id(text: &str) -> bool {
    text.len() == 12
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_ids_are_unique_and_valid() {
        let (a, b) = (new_lease_id().unwrap(), new_lease_id().unwrap());
        assert_ne!(a, b);
        assert!(is_valid_lease_id(&a) && is_valid_lease_id(&b));
        for bad in ["", "../../../etc", "ABCDEF012345", "0123456789abc"] {
            assert!(!is_valid_lease_id(bad), "{bad}");
        }
    }

    #[test]
    fn exit_codes_follow_the_shell() {
        assert_eq!(shell_exit_code(ExitStatus::from_raw(3 << 8)), 3);
        assert_eq!(shell_exit_code(ExitStatus::from_raw(libc::SIGKILL)), 137);
    }
}
