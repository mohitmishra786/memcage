//! Hidden helper command that waits for permission, applies a Seatbelt policy to
//! itself if there is one, and then becomes the command to run.
//!
//! It waits until its lease is recorded. If `memcage` is killed before that, the
//! command never starts, so no process is left behind that nobody knows about.
//!
//! It runs in a process of its own with a single thread, which `sandbox_init`
//! needs. See `memcage_seatbelt::ffi`.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, PipeWriter, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::process::CommandExt;
use std::process::Command;

use memcage_core::{MemcageError, Result};
use memcage_seatbelt::ffi;

use crate::{EXIT_FAILURE, EXIT_NOT_EXECUTABLE, EXIT_NOT_FOUND};

/// First argument that selects the helper.
pub const NAME: &str = "__launch";

/// Lets a prepared command start. Dropping it ends the helper instead.
#[derive(Debug)]
pub struct Gate(PipeWriter);

impl Gate {
    /// Starts the command.
    pub fn open(mut self) -> Result<()> {
        match self.0.write_all(&[1]) {
            // The helper was terminated, which the supervisor will notice.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
            result => Ok(result?),
        }
    }
}

/// Wraps `command`, so that it starts under `policy` once the gate is opened.
pub fn prepare(command: &Command, policy: Option<&str>) -> Result<(Command, Gate)> {
    let (reader, writer) = io::pipe()?;
    let mut helper = Command::new(std::env::current_exe()?);
    helper
        .arg(NAME)
        .arg(reader.as_raw_fd().to_string())
        .arg(policy.unwrap_or_default())
        .arg(command.get_program())
        .args(command.get_args());
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => helper.env(name, value),
            None => helper.env_remove(name),
        };
    }
    if let Some(directory) = command.get_current_dir() {
        helper.current_dir(directory);
    }
    // SAFETY: the hook only makes an async-signal-safe system call. It owns the
    // descriptor, which is therefore open whenever the helper is started.
    unsafe {
        helper.pre_exec(move || {
            // Keep the descriptor open in the helper.
            if libc::fcntl(reader.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((helper, Gate(writer)))
}

/// Runs the helper. Returns an exit status only when it fails.
pub fn main(mut arguments: impl Iterator<Item = OsString>) -> u8 {
    let mut text = || arguments.next()?.into_string().ok();
    let gate = text().and_then(|gate| gate.parse().ok());
    let policy = text();
    let (Some(gate @ 3..), Some(policy), Some(program)) = (gate, policy, arguments.next()) else {
        eprintln!("memcage: {NAME} is internal; use `memcage run`");
        return EXIT_FAILURE;
    };
    // SAFETY: `prepare` passes a descriptor for this purpose alone.
    let mut gate = unsafe { File::from_raw_fd(gate) };
    if gate.read_exact(&mut [0]).is_err() {
        // `memcage` has ended.
        return EXIT_FAILURE;
    }
    drop(gate);

    let mut command = Command::new(&program);
    command.args(arguments);
    let error = if policy.is_empty() {
        command.exec().into()
    } else {
        let Err(error) = ffi::exec(&policy, &mut command);
        error
    };
    eprintln!("memcage: {}: {error}", program.display());
    match error {
        MemcageError::Io(error) if error.kind() == io::ErrorKind::NotFound => EXIT_NOT_FOUND,
        MemcageError::Io(_) => EXIT_NOT_EXECUTABLE,
        _ => EXIT_FAILURE,
    }
}
