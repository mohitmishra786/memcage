//! Starts confined commands from programs with any number of threads.
//!
//! A policy cannot be applied safely between `fork` and `exec` when the parent has
//! several threads, see [`ffi`](crate::ffi). A [`Launcher`] therefore starts a
//! helper process first. The helper waits for permission, confines itself, and
//! then becomes the command. It keeps its process ID, so whoever supervises the
//! helper supervises the command.
//!
//! The helper is the calling program itself, another program that cooperates, or
//! an installed `memcage`:
//!
//! ```no_run
//! use std::process::Stdio;
//!
//! use memcage_seatbelt::launcher::{self, Launcher};
//!
//! fn main() -> memcage_core::Result<()> {
//!     // First, before any thread or runtime starts.
//!     launcher::dispatch();
//!
//!     let policy = "(version 1) (allow default) (deny network*)";
//!     let (mut command, pending) = Launcher::current_exe()?.confined(policy, "make")?;
//!     // Everything set here reaches `make`.
//!     command.arg("-j8").stdout(Stdio::piped());
//!     let child = command.spawn()?;
//!     // Nothing has run yet. This is the time to record the process.
//!     pending.start()?;
//!     child.wait_with_output()?;
//!     Ok(())
//! }
//! ```
//!
//! # What the command inherits
//!
//! The helper hands on everything it was started with: arguments, environment,
//! directory, standard streams, and process group. That has two consequences.
//!
//! - Descriptors that the caller left inheritable reach the command, and a policy
//!   does not apply to files that are already open. Rust opens files
//!   close-on-exec, but other libraries may not.
//! - Variables such as `DYLD_INSERT_LIBRARIES` also load code into the helper,
//!   where it runs before the policy applies. Do not take them from a source that
//!   the command is confined because of.

use std::convert::Infallible;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use memcage_core::{MemcageError, Result};

use crate::ffi;

/// First argument that makes [`dispatch`] run the helper.
const HELPER: &str = "__launch";

/// Version of the exchange between a launcher and its helper. It comes first, so
/// that a helper can refuse a version it does not know before anything happens.
const PROTOCOL: &str = "v1";

/// Start of the greeting. The process ID of the helper follows.
const GREETING: [u8; 8] = *b"memcage1";

/// Longest accepted policy. The compiled ones have a few kilobytes.
const MAX_POLICY: usize = 1 << 20;

/// Longest message about a failure.
const MAX_REPORT: usize = 4096;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Whether this program can be its own helper.
static DISPATCHED: AtomicBool = AtomicBool::new(false);

/// Runs the helper if this process was started as one, and then never returns.
/// Returns at once in any other process.
///
/// Call it first in `main`. What a program does before that, it also does in
/// every helper, and output that it writes is mixed with that of the command. In
/// particular, call it before an attribute or a function starts a runtime.
///
/// The helper is selected by the first argument `__launch`, which the program
/// therefore cannot use for anything else. Use [`run_helper`] to choose another
/// one. Do not call either in a program that runs with the rights of another
/// user, because they execute any command they are given.
pub fn dispatch() {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().is_some_and(|first| first == HELPER) {
        std::process::exit(i32::from(helper(arguments)));
    }
    DISPATCHED.store(true, Ordering::Release);
}

/// Runs the helper in a program that selects it in its own way, for example with
/// a hidden subcommand. `arguments` are those that follow the ones given to
/// [`Launcher::arg`].
///
/// Returns only on failure. The exit code is then the one to end with. The caller
/// of [`PendingLaunch::start`] learns the reason.
pub fn run_helper(arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
    ExitCode::from(helper(arguments.into_iter()))
}

/// Why a command was not started.
#[derive(Debug)]
#[non_exhaustive]
pub enum LaunchError {
    /// The program that should be the helper did not answer like one. It may be
    /// too old, too new, or some other program.
    Incompatible,
    /// The command did not start in time.
    TimedOut,
    /// The kernel rejected the policy.
    Policy(String),
    /// The program could not be executed.
    Execute(io::Error),
    /// The exchange with the helper failed, for example because it was killed.
    Io(io::Error),
}

impl LaunchError {
    /// Exit status that a shell would use, and that the helper ended with: 127
    /// when the program was not found, 126 when it could not be executed, and 125
    /// for other failures.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Execute(error) if error.kind() == io::ErrorKind::NotFound => 127,
            Self::Execute(_) => 126,
            _ => 125,
        }
    }

    /// Message from the helper to the launcher.
    fn encode(&self) -> Vec<u8> {
        let (kind, error) = match self {
            Self::Policy(_) => (1, None),
            Self::Execute(error) => (2, Some(error)),
            _ => (3, None),
        };
        let code = error.and_then(io::Error::raw_os_error).unwrap_or(0);
        let text = match self {
            Self::Policy(reason) => reason.clone(),
            Self::Execute(error) | Self::Io(error) => error.to_string(),
            other => other.to_string(),
        };
        let mut message = vec![kind];
        message.extend(code.to_le_bytes());
        message.extend(text.bytes());
        message.truncate(MAX_REPORT);
        message
    }

    fn decode(message: &[u8]) -> Self {
        let Some(([kind, code @ ..], text)) = message.split_first_chunk::<5>() else {
            return Self::Io(io::ErrorKind::UnexpectedEof.into());
        };
        let text = String::from_utf8_lossy(text).into_owned();
        match (kind, i32::from_le_bytes(*code)) {
            (1, _) => Self::Policy(text),
            (2, 0) => Self::Execute(io::Error::other(text)),
            (2, code) => Self::Execute(io::Error::from_raw_os_error(code)),
            _ => Self::Io(io::Error::other(text)),
        }
    }
}

impl fmt::Display for LaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Incompatible => f.write_str("the launch helper did not answer as expected"),
            Self::TimedOut => f.write_str("the command did not start in time"),
            Self::Policy(reason) => f.write_str(reason),
            Self::Execute(error) => write!(f, "cannot execute the command: {error}"),
            Self::Io(error) => write!(f, "launch helper: {error}"),
        }
    }
}

impl std::error::Error for LaunchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Execute(error) | Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<LaunchError> for MemcageError {
    fn from(error: LaunchError) -> Self {
        match error {
            LaunchError::Policy(reason) => Self::InvalidSpec(reason),
            LaunchError::Execute(error) | LaunchError::Io(error) => Self::Io(error),
            LaunchError::TimedOut => {
                Self::Io(io::Error::new(io::ErrorKind::TimedOut, error.to_string()))
            }
            LaunchError::Incompatible => Self::ExternalTool {
                program: "launch helper".to_owned(),
                reason: "did not answer as expected".to_owned(),
            },
        }
    }
}

/// Starts commands through a helper process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launcher {
    program: PathBuf,
    arguments: Vec<OsString>,
    timeout: Duration,
}

impl Launcher {
    /// Uses the calling program as the helper.
    ///
    /// # Errors
    ///
    /// Returns an error when [`dispatch`] was not called in this process. The
    /// helper would then be another copy of this program, which might start
    /// another helper, and so on.
    pub fn current_exe() -> Result<Self> {
        if !DISPATCHED.load(Ordering::Acquire) {
            return Err(MemcageError::InvalidOption(
                "`launcher::dispatch` must be called first in `main` \
                 before a program can be its own launch helper"
                    .to_owned(),
            ));
        }
        Ok(Self::program(std::env::current_exe()?).arg(HELPER))
    }

    /// Uses the `memcage` executable in `$PATH` as the helper. Whoever can
    /// change that path or the executable can prevent the confinement. Relative
    /// entries refer to the current directory of this process.
    ///
    /// # Errors
    ///
    /// Returns [`MemcageError::ExternalTool`] when there is no such program.
    pub fn installed() -> Result<Self> {
        Self::installed_in(&std::env::var_os("PATH").unwrap_or_default())
    }

    fn installed_in(directories: &OsStr) -> Result<Self> {
        std::env::split_paths(directories)
            .filter_map(|directory| std::path::absolute(directory.join("memcage")).ok())
            .find(|program| is_executable(program))
            .map(|program| Self::program(program).arg(HELPER))
            .ok_or_else(|| MemcageError::ExternalTool {
                program: "memcage".to_owned(),
                reason: "not found in PATH".to_owned(),
            })
    }

    /// Uses another program as the helper. It has to call [`dispatch`], which
    /// needs the argument `__launch`, or [`run_helper`].
    #[must_use]
    pub fn program(path: impl Into<PathBuf>) -> Self {
        Self {
            program: path.into(),
            arguments: Vec::new(),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    /// Adds an argument that makes the program run the helper, such as the name
    /// of a subcommand.
    #[must_use]
    pub fn arg(mut self, argument: impl Into<OsString>) -> Self {
        self.arguments.push(argument.into());
        self
    }

    /// Sets how long [`PendingLaunch::start`] waits. The default of 30 s leaves
    /// time for the checks that macOS makes when a program runs for the first
    /// time.
    #[must_use]
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Prepares `program` to run confined to `policy`.
    ///
    /// Configure the returned command as if it ran `program` directly: its
    /// arguments, streams, environment, and directory are those of `program`.
    /// `program` is looked up by the helper, in the environment and the directory
    /// that are set on the command. Spawn the command once, by itself or as a
    /// lease, and then call [`PendingLaunch::start`].
    ///
    /// # Errors
    ///
    /// Returns [`MemcageError::InvalidSpec`] when `policy` is empty, contains a
    /// NUL byte, or is longer than 1 MiB,
    /// [`MemcageError::UnsupportedPlatform`] on systems other than macOS, and an
    /// I/O error when no pipe can be created.
    pub fn confined(
        &self,
        policy: &str,
        program: impl AsRef<OsStr>,
    ) -> Result<(Command, PendingLaunch)> {
        let reason = if policy.trim().is_empty() {
            "policy is empty"
        } else if policy.contains('\0') {
            "policy contains a NUL byte"
        } else if policy.len() > MAX_POLICY {
            "policy is longer than 1 MiB"
        } else if cfg!(not(target_os = "macos")) {
            return Err(MemcageError::UnsupportedPlatform);
        } else {
            return self.prepare(Some(policy), program.as_ref());
        };
        Err(MemcageError::InvalidSpec(reason.to_owned()))
    }

    /// Prepares `program` to run without a policy. This is only useful to hold
    /// it back until [`PendingLaunch::start`].
    ///
    /// # Errors
    ///
    /// Returns an error when no pipe can be created.
    pub fn unconfined(&self, program: impl AsRef<OsStr>) -> Result<(Command, PendingLaunch)> {
        self.prepare(None, program.as_ref())
    }

    fn prepare(&self, policy: Option<&str>, program: &OsStr) -> Result<(Command, PendingLaunch)> {
        let (request, requests) = io::pipe()?;
        let (reports, report) = io::pipe()?;
        let ends = Arc::new(HelperEnds([
            AtomicI32::new(request.into_raw_fd()),
            AtomicI32::new(report.into_raw_fd()),
        ]));
        // The command may start in another directory. A bare name is looked up in
        // `$PATH` instead.
        let helper = if self.program.components().count() > 1 {
            std::path::absolute(&self.program)?
        } else {
            self.program.clone()
        };
        let mut command = Command::new(helper);
        command.args(&self.arguments).arg(PROTOCOL);
        for end in &ends.0 {
            command.arg(end.load(Ordering::Relaxed).to_string());
        }
        command.arg(program);
        let inherited = Arc::clone(&ends);
        // SAFETY: the hook only reads atomics and makes async-signal-safe system
        // calls.
        unsafe {
            command.pre_exec(move || inherited.keep_open());
        }
        let pending = PendingLaunch {
            policy: policy.map(str::to_owned),
            requests,
            reports,
            ends,
            timeout: self.timeout,
        };
        Ok((command, pending))
    }
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    path.metadata()
        .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0)
}

/// Descriptors that belong to the helper. This process closes them as soon as the
/// helper has its own copies, because the helper is only known to have ended or
/// executed when no copy is left.
#[derive(Debug)]
struct HelperEnds([AtomicI32; 2]);

impl HelperEnds {
    /// Lets the descriptors survive `exec`. Called in the new process, so they
    /// are never inheritable in this one, where another thread may start a
    /// process at any time.
    ///
    /// Async-signal-safe.
    fn keep_open(&self) -> io::Result<()> {
        for end in &self.0 {
            let end = end.load(Ordering::Acquire);
            if end < 0 {
                return Err(io::Error::from_raw_os_error(libc::EBADF));
            }
            // SAFETY: `fcntl` has no memory-safety preconditions here.
            if unsafe { libc::fcntl(end, libc::F_SETFD, 0) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn close(&self) {
        for end in &self.0 {
            let end = end.swap(-1, Ordering::AcqRel);
            if end >= 0 {
                // SAFETY: the descriptor belongs to `self`, and nobody else can
                // get it any more.
                drop(unsafe { OwnedFd::from_raw_fd(end) });
            }
        }
    }
}

impl Drop for HelperEnds {
    fn drop(&mut self) {
        self.close();
    }
}

/// A command that is held back. Dropping this ends the helper, and the command
/// never runs. The same happens when this process ends.
#[derive(Debug)]
#[must_use = "the command does not run until it is started"]
pub struct PendingLaunch {
    policy: Option<String>,
    requests: PipeWriter,
    reports: PipeReader,
    ends: Arc<HelperEnds>,
    timeout: Duration,
}

impl PendingLaunch {
    /// Lets the command start, and waits until it replaced the helper.
    ///
    /// Call it after the command was spawned. It blocks the calling thread, so an
    /// asynchronous program should call it where blocking is allowed.
    ///
    /// After [`LaunchError::TimedOut`] or [`LaunchError::Io`] the command may still
    /// start, so terminate the helper. After other errors it never does. The helper
    /// is a child of this process in any case, and has to be waited for.
    ///
    /// # Errors
    ///
    /// See [`LaunchError`]. Systems other than macOS cannot tell a helper that was
    /// killed at the last moment from one that became the command, and report
    /// success for both.
    pub fn start(mut self) -> std::result::Result<(), LaunchError> {
        self.ends.close();
        // Without a representable end, there is no limit.
        let deadline = Instant::now().checked_add(self.timeout);
        let helper = self.greeting(deadline)?;
        // Before the helper can execute anything.
        let transition = exec::Transition::watch(helper);
        self.request(deadline)?;
        transition?.wait(&mut self.reports, deadline)
    }

    /// Reads the greeting and returns the process ID in it.
    fn greeting(&mut self, deadline: Option<Instant>) -> std::result::Result<i32, LaunchError> {
        let mut greeting = [0; GREETING.len() + 4];
        let mut length = 0;
        while length < greeting.len() {
            wait_until(self.reports.as_raw_fd(), libc::POLLIN, deadline)?;
            match self.reports.read(&mut greeting[length..]) {
                Ok(0) => return Err(LaunchError::Incompatible),
                Ok(more) => length += more,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(LaunchError::Io(error)),
            }
        }
        match greeting.split_last_chunk::<4>() {
            Some((start, helper)) if start == GREETING => Ok(i32::from_le_bytes(*helper)),
            _ => Err(LaunchError::Incompatible),
        }
    }

    /// Sends the policy, which is the permission to run.
    fn request(&mut self, deadline: Option<Instant>) -> std::result::Result<(), LaunchError> {
        let requests = self.requests.as_raw_fd();
        // A policy can be longer than a pipe holds.
        set_nonblocking(requests).map_err(LaunchError::Io)?;
        #[cfg(target_os = "macos")]
        // SAFETY: `fcntl` has no memory-safety preconditions here.
        unsafe {
            // Programs that are not written in Rust may be killed by SIGPIPE.
            libc::fcntl(requests, libc::F_SETNOSIGPIPE, 1);
        }
        let message = encode_request(self.policy.as_deref());
        let mut rest = &message[..];
        while !rest.is_empty() {
            wait_until(requests, libc::POLLOUT, deadline)?;
            match self.requests.write(rest) {
                Ok(length) => rest = &rest[length..],
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) => {}
                Err(error) => return Err(LaunchError::Io(error)),
            }
        }
        Ok(())
    }
}

fn encode_request(policy: Option<&str>) -> Vec<u8> {
    let text = policy.unwrap_or_default();
    // `confined` has checked the length.
    let length = u32::try_from(text.len()).unwrap_or(u32::MAX);
    let mut message = vec![u8::from(policy.is_some())];
    message.extend(length.to_le_bytes());
    message.extend(text.bytes());
    message
}

/// Reads what [`encode_request`] wrote. Fails if anything is missing, so that an
/// incomplete policy is never used.
fn read_request(requests: &mut impl Read) -> io::Result<Option<String>> {
    let mut start = [0; 5];
    requests.read_exact(&mut start)?;
    let [confined, length @ ..] = start;
    let length = u32::from_le_bytes(length) as usize;
    if length > MAX_POLICY || confined > 1 || (confined == 0) != (length == 0) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut policy = vec![0; length];
    requests.read_exact(&mut policy)?;
    let policy = String::from_utf8(policy).map_err(io::Error::other)?;
    Ok((confined == 1).then_some(policy))
}

/// Waits until `descriptor` is ready for `events` or was closed at the other end.
fn wait_until(
    descriptor: RawFd,
    events: i16,
    deadline: Option<Instant>,
) -> std::result::Result<(), LaunchError> {
    let mut entry = libc::pollfd {
        fd: descriptor,
        events,
        revents: 0,
    };
    loop {
        let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let milliseconds = left.map_or(-1, |left| {
            // Rounded up, so that this never spins.
            i32::try_from(left.as_nanos().div_ceil(1_000_000)).unwrap_or(i32::MAX)
        });
        // SAFETY: `entry` is valid for one entry.
        match unsafe { libc::poll(&raw mut entry, 1, milliseconds) } {
            1.. => return Ok(()),
            0 if left.is_some_and(|left| left <= Duration::from_millis(i32::MAX as u64)) => {
                return Err(LaunchError::TimedOut);
            }
            0 => {}
            _ => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(LaunchError::Io(error));
                }
            }
        }
    }
}

fn set_nonblocking(descriptor: RawFd) -> io::Result<()> {
    // SAFETY: `fcntl` has no memory-safety preconditions here.
    let status = unsafe {
        let flags = libc::fcntl(descriptor, libc::F_GETFL);
        libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK)
    };
    if status < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Notices when the helper becomes the command.
///
/// The end of the report pipe alone would not do. macOS cannot create a pipe that
/// is close-on-exec from the start, so a process that another thread starts at
/// that moment may keep a copy open for as long as it runs.
#[cfg(target_os = "macos")]
mod exec {
    use std::io::{self, PipeReader, Read};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::ptr;
    use std::time::{Duration, Instant};

    use super::{LaunchError, MAX_REPORT, set_nonblocking};

    pub struct Transition {
        queue: OwnedFd,
        /// Whether the helper had ended before it could be watched.
        ended: bool,
    }

    impl Transition {
        pub fn watch(helper: i32) -> Result<Self, LaunchError> {
            // SAFETY: `kqueue` has no preconditions.
            let queue = unsafe { libc::kqueue() };
            if queue < 0 {
                return Err(LaunchError::Io(io::Error::last_os_error()));
            }
            // SAFETY: the descriptor is new and owned by nobody else.
            let queue = unsafe { OwnedFd::from_raw_fd(queue) };
            let change = libc::kevent {
                ident: helper.unsigned_abs() as libc::uintptr_t,
                filter: libc::EVFILT_PROC,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: libc::NOTE_EXEC | libc::NOTE_EXIT,
                data: 0,
                udata: ptr::null_mut(),
            };
            // SAFETY: `change` is valid for one entry, and no events are read.
            let status = unsafe {
                libc::kevent(
                    queue.as_raw_fd(),
                    &raw const change,
                    1,
                    ptr::null_mut(),
                    0,
                    ptr::null(),
                )
            };
            let ended = status < 0 && {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(LaunchError::Io(error));
                }
                true
            };
            Ok(Self { queue, ended })
        }

        pub fn wait(
            self,
            reports: &mut PipeReader,
            deadline: Option<Instant>,
        ) -> Result<(), LaunchError> {
            if !self.ended && self.next(deadline)? & libc::NOTE_EXEC != 0 {
                return Ok(());
            }
            // It has exited, and wrote its report before that. The end of the pipe
            // may never come, if another process holds a copy.
            set_nonblocking(reports.as_raw_fd()).map_err(LaunchError::Io)?;
            let mut report = Vec::new();
            match reports.take(MAX_REPORT as u64).read_to_end(&mut report) {
                Err(error) if error.kind() != io::ErrorKind::WouldBlock => {
                    return Err(LaunchError::Io(error));
                }
                _ => {}
            }
            Err(if report.is_empty() {
                LaunchError::Io(io::Error::other("terminated before the command started"))
            } else {
                LaunchError::decode(&report)
            })
        }

        /// Waits for the next change and returns its flags.
        fn next(&self, deadline: Option<Instant>) -> Result<u32, LaunchError> {
            loop {
                let left = deadline.map(|deadline| {
                    // Longer times are rejected by the kernel.
                    let left = deadline.saturating_duration_since(Instant::now());
                    left.min(Duration::from_secs(1 << 24))
                });
                let limit = left.map(|left| libc::timespec {
                    tv_sec: left.as_secs().cast_signed(),
                    tv_nsec: left.subsec_nanos().into(),
                });
                // SAFETY: an all-zero `kevent` is valid.
                let mut event: libc::kevent = unsafe { std::mem::zeroed() };
                // SAFETY: `event` is valid for one entry, and the limit is null or
                // valid.
                let count = unsafe {
                    libc::kevent(
                        self.queue.as_raw_fd(),
                        ptr::null(),
                        0,
                        &raw mut event,
                        1,
                        limit.as_ref().map_or(ptr::null(), ptr::from_ref),
                    )
                };
                if count > 0 {
                    return Ok(event.fflags);
                }
                if count == 0 {
                    if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        return Err(LaunchError::TimedOut);
                    }
                    continue;
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(LaunchError::Io(error));
                }
            }
        }
    }
}

/// Notices when the helper becomes the command: executing closes its end of the
/// report pipe.
#[cfg(not(target_os = "macos"))]
mod exec {
    use std::io::{PipeReader, Read};
    use std::os::fd::AsRawFd;
    use std::time::Instant;

    use super::{LaunchError, MAX_REPORT, wait_until};

    pub struct Transition;

    impl Transition {
        pub const fn watch(_helper: i32) -> Result<Self, LaunchError> {
            Ok(Self)
        }

        pub fn wait(
            self,
            reports: &mut PipeReader,
            deadline: Option<Instant>,
        ) -> Result<(), LaunchError> {
            wait_until(reports.as_raw_fd(), libc::POLLIN, deadline)?;
            // Linux keeps a report of this length in one piece, so nothing waits
            // for the end of the pipe after the deadline.
            let mut report = [0; MAX_REPORT];
            match reports.read(&mut report).map_err(LaunchError::Io)? {
                0 => Ok(()),
                length => Err(LaunchError::decode(&report[..length])),
            }
        }
    }
}

/// Runs the helper. Returns an exit status only when it fails.
fn helper(mut arguments: impl Iterator<Item = OsString>) -> u8 {
    const REFUSED: u8 = 125;

    let known = arguments.next().is_some_and(|version| version == PROTOCOL);
    let mut number = || arguments.next()?.to_str()?.parse::<RawFd>().ok();
    // Two owners of one descriptor would both close it.
    let numbers = number().zip(number()).filter(|(one, other)| one != other);
    let pipes = numbers.and_then(|(one, other)| {
        let requests = take_descriptor(one)?;
        Some((requests, take_descriptor(other)?))
    });
    let (true, Some((requests, reports)), Some(program)) = (known, pipes, arguments.next()) else {
        eprintln!("the launch helper is started by other programs only");
        return REFUSED;
    };
    let (mut requests, mut reports) = (PipeReader::from(requests), PipeWriter::from(reports));

    let mut greeting = GREETING.to_vec();
    greeting.extend(std::process::id().to_le_bytes());
    if reports.write_all(&greeting).is_err() {
        return REFUSED;
    }
    let policy = match read_request(&mut requests) {
        Ok(policy) => policy,
        // Whoever started this has ended or changed its mind. There is nobody
        // to tell in either case.
        Err(_) => return REFUSED,
    };
    drop(requests);

    let mut command = Command::new(program);
    command.args(arguments);
    let Err(error) = become_command(policy.as_deref(), &mut command);
    let _ = reports.write_all(&error.encode());
    error.exit_code()
}

fn become_command(
    policy: Option<&str>,
    command: &mut Command,
) -> std::result::Result<Infallible, LaunchError> {
    if let Some(policy) = policy {
        ffi::apply(policy).map_err(|error| match error {
            MemcageError::InvalidSpec(reason) => LaunchError::Policy(reason),
            MemcageError::Io(error) => LaunchError::Io(error),
            other => LaunchError::Io(io::Error::other(other.to_string())),
        })?;
    }
    Err(LaunchError::Execute(command.exec()))
}

/// Takes ownership of a descriptor that this process was started with, and keeps
/// it from the command.
fn take_descriptor(number: RawFd) -> Option<OwnedFd> {
    // The standard streams belong to the command.
    if number <= 2 {
        return None;
    }
    // Fails when the descriptor is not open.
    // SAFETY: `fcntl` has no memory-safety preconditions here.
    if unsafe { libc::fcntl(number, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return None;
    }
    // SAFETY: the descriptor is open. The launcher passed it for this purpose
    // alone.
    Some(unsafe { OwnedFd::from_raw_fd(number) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_round_trip() {
        for policy in [None, Some("(version 1)"), Some(&*"x".repeat(MAX_POLICY))] {
            let message = encode_request(policy);
            let read = read_request(&mut &message[..]).unwrap();
            assert_eq!(read.as_deref(), policy);
        }
    }

    #[test]
    fn an_incomplete_or_malformed_request_is_an_error() {
        let message = encode_request(Some("(version 1)"));
        for length in 0..message.len() {
            read_request(&mut &message[..length]).unwrap_err();
        }
        // A policy that is announced but empty must not mean "no policy".
        for bad in [[1, 0, 0, 0, 0], [0, 1, 0, 0, 0], [2, 0, 0, 0, 0], [1; 5]] {
            read_request(&mut &bad[..]).unwrap_err();
        }
    }

    #[test]
    fn errors_reach_the_launcher() {
        let missing = LaunchError::Execute(io::Error::from_raw_os_error(libc::ENOENT));
        let decoded = LaunchError::decode(&missing.encode());
        assert!(matches!(&decoded, LaunchError::Execute(error)
            if error.raw_os_error() == Some(libc::ENOENT)));
        assert_eq!((missing.exit_code(), decoded.exit_code()), (127, 127));

        let denied = LaunchError::Execute(io::Error::from_raw_os_error(libc::EACCES));
        assert_eq!(LaunchError::decode(&denied.encode()).exit_code(), 126);

        let rejected = LaunchError::Policy("bad policy".repeat(1000));
        let decoded = LaunchError::decode(&rejected.encode());
        assert!(matches!(&decoded, LaunchError::Policy(reason)
            if reason.starts_with("bad policy") && reason.len() < MAX_REPORT));
        assert_eq!(decoded.exit_code(), 125);
        assert!(matches!(LaunchError::decode(&[1]), LaunchError::Io(_)));
    }

    #[test]
    fn errors_convert_to_the_shared_type() {
        for (error, text) in [
            (LaunchError::Policy("reason".to_owned()), "reason"),
            (LaunchError::TimedOut, "in time"),
            (LaunchError::Incompatible, "launch helper"),
            (LaunchError::Io(io::Error::other("broken")), "broken"),
        ] {
            let converted = MemcageError::from(error).to_string();
            assert!(converted.contains(text), "{converted}");
        }
    }

    #[test]
    fn unusable_policies_are_rejected_before_anything_starts() {
        let launcher = Launcher::program("/bin/sh");
        for policy in ["", " \n", "(version 1)\0", &"x".repeat(MAX_POLICY + 1)] {
            let result = launcher.confined(policy, "true");
            assert!(matches!(result, Err(MemcageError::InvalidSpec(_))));
        }
    }

    #[test]
    fn a_program_without_dispatch_is_not_its_own_helper() {
        // The test harness never calls `dispatch`.
        let error = Launcher::current_exe().unwrap_err().to_string();
        assert!(error.contains("launcher::dispatch"), "{error}");
    }

    #[test]
    fn an_installed_helper_is_found_in_the_path() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("memcage");
        std::fs::write(&program, "").unwrap();
        let path = std::env::join_paths([Path::new("/no-such-directory"), directory.path()]);
        let path = path.unwrap();
        assert!(matches!(
            Launcher::installed_in(&path),
            Err(MemcageError::ExternalTool { .. })
        ));
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let expected = Launcher::program(program).arg(HELPER);
        assert_eq!(Launcher::installed_in(&path).unwrap(), expected);

        // An entry relative to the current directory, which is the package.
        let up = std::env::current_dir().unwrap().components().count();
        let mut relative: PathBuf = std::iter::repeat_n("..", up).collect();
        relative.push(directory.path().strip_prefix("/").unwrap());
        let launcher = Launcher::installed_in(relative.as_os_str()).unwrap();
        assert!(launcher.program.is_absolute());
        assert!(is_executable(&launcher.program));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn a_helper_that_stops_after_its_report_delays_nobody() {
        let (mut reports, mut report) = io::pipe().unwrap();
        let error = LaunchError::Execute(io::Error::from_raw_os_error(libc::ENOENT));
        report.write_all(&error.encode()).unwrap();
        let start = Instant::now();
        let deadline = start.checked_add(Duration::from_secs(60));
        let result = exec::Transition::watch(0)
            .unwrap()
            .wait(&mut reports, deadline);
        // `report` is still open.
        assert!(matches!(result, Err(LaunchError::Execute(_))));
        assert!(start.elapsed() < Duration::from_secs(30));
        drop(report);
    }

    #[test]
    fn a_helper_that_is_started_by_hand_refuses() {
        let words = |words: &[&str]| words.iter().map(OsString::from).collect::<Vec<_>>();
        for arguments in [
            &[][..],
            &["v1"],
            &["v1", "x", "y", "true"],
            &["v1", "0", "1", "true"],
            &["v1", "-1", "-1", "true"],
            &["v1", "9998", "9999", "true"],
            &["v1", "9998", "9998", "true"],
            // The arguments of version 0.1.0, and of a later one.
            &["5", "(version 1)", "true"],
            &["v2", "9998", "9999", "true"],
        ] {
            assert_eq!(helper(words(arguments).into_iter()), 125, "{arguments:?}");
        }
    }
}
