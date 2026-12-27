//! `memcage` command-line interface.

mod args;
mod confine;
mod housekeeping;
mod job;
mod limits;
mod run;
mod signals;
mod terminal;
mod units;

use std::process::ExitCode;

use clap::Parser;
use memcage_core::Result;

use args::{Cli, Command};

/// Exit status when `memcage` itself fails. The statuses 126 and 127 mean that
/// the command could not be executed or was not found, as in a shell.
const EXIT_FAILURE: u8 = 125;
const EXIT_NOT_EXECUTABLE: u8 = 126;
const EXIT_NOT_FOUND: u8 = 127;

fn main() -> ExitCode {
    let mut arguments = std::env::args_os().skip(1);
    if arguments.next().is_some_and(|first| first == confine::NAME) {
        return ExitCode::from(confine::main(arguments));
    }
    let result = match Cli::parse().command {
        Command::Run(args) => run::run(args),
        Command::Cap(args) => run::cap(args),
        Command::Ps => housekeeping::ps(),
        Command::Kill(args) => housekeeping::kill(&args),
        Command::Gc(args) => housekeeping::gc(&args),
    };
    ExitCode::from(result.unwrap_or_else(|error| {
        eprintln!("memcage: {error}");
        EXIT_FAILURE
    }))
}

/// Writes `text` to standard output. A reader that has gone away, as in
/// `memcage ps | head`, is not an error.
fn print(text: &str) -> Result<()> {
    use std::io::Write;

    match std::io::stdout().write_all(text.as_bytes()) {
        Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => Err(error.into()),
        _ => Ok(()),
    }
}
