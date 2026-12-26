//! `memcage` command-line interface.

use clap::{Parser, Subcommand};

/// Run commands in a sandbox with enforced memory limits.
#[derive(Debug, Parser)]
#[command(name = "memcage", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run a command inside a sandbox.
    Run,
    /// Apply a memory cap to a process group.
    Cap,
    /// List active leases.
    Ps,
    /// Reap orphaned leases and trim shared caches.
    Gc,
}

fn main() {
    match Cli::parse().command {
        Command::Run | Command::Cap | Command::Ps | Command::Gc => {
            println!("not yet implemented");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_every_subcommand() {
        for name in ["run", "cap", "ps", "gc"] {
            assert!(Cli::try_parse_from(["memcage", name]).is_ok(), "{name}");
        }
    }
}
