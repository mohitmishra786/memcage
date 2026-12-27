//! Hidden helper command that applies a Seatbelt policy to itself and then
//! becomes the sandboxed command.
//!
//! It runs in a process of its own with a single thread, which `sandbox_init`
//! needs. See `memcage_seatbelt::ffi`.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::Command;

use memcage_core::{MemcageError, Result};
use memcage_seatbelt::ffi;

use crate::{EXIT_FAILURE, EXIT_NOT_EXECUTABLE, EXIT_NOT_FOUND};

/// First argument that selects the helper.
pub const NAME: &str = "__confine";

/// Builds the command that runs `program` under `policy`.
pub fn command(policy: &str, program: &Path, args: &[String]) -> Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command.arg(NAME).arg(policy).arg(program).args(args);
    Ok(command)
}

/// Runs the helper. Returns an exit status only when it fails.
pub fn main(mut arguments: impl Iterator<Item = OsString>) -> u8 {
    let policy = arguments
        .next()
        .and_then(|policy| policy.into_string().ok());
    let (Some(policy), Some(program)) = (policy, arguments.next()) else {
        eprintln!("memcage: {NAME} is internal; use `memcage run`");
        return EXIT_FAILURE;
    };
    let mut command = Command::new(&program);
    command.args(arguments);
    let Err(error) = ffi::exec(&policy, &mut command);
    eprintln!("memcage: {}: {error}", program.display());
    match error {
        MemcageError::Io(error) if error.kind() == io::ErrorKind::NotFound => EXIT_NOT_FOUND,
        MemcageError::Io(_) => EXIT_NOT_EXECUTABLE,
        _ => EXIT_FAILURE,
    }
}
