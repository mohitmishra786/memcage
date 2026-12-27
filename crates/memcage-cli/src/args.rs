//! Command-line definition.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use memcage_core::{
    CriticalPressureAction, HardLimitAction, MachineProfile, NetworkMode, SandboxProfile,
};

use crate::units::{parse_bytes, parse_duration, parse_machine, parse_memory_mb};

/// Run commands in a sandbox with enforced memory limits.
#[derive(Debug, Parser)]
#[command(name = "memcage", version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run a command inside a sandbox.
    Run(RunArgs),
    /// Limit the memory of a command without a sandbox, change the limits of a
    /// running lease, or save default limits.
    Cap(CapArgs),
    /// List leases.
    Ps,
    /// Terminate leases.
    Kill(KillArgs),
    /// Terminate orphaned leases and trim the shared caches.
    Gc(GcArgs),
}

/// Limits that `run` and `cap` have in common.
#[derive(Debug, Clone, Default, Args)]
#[command(next_help_heading = "Limits")]
pub struct LimitArgs {
    /// Hard limit of the memory footprint, such as 4g or 512m [default: half of
    /// the physical memory].
    #[arg(long, value_name = "SIZE", value_parser = parse_memory_mb)]
    pub mem: Option<u64>,
    /// Footprint that triggers a warning [default: 80 % of the hard limit].
    #[arg(long, value_name = "SIZE", value_parser = parse_memory_mb)]
    pub soft_mem: Option<u64>,
    /// Terminate the command after it used no CPU time for this long, such as
    /// 90s or 30m; 0 disables this [default: 30m].
    #[arg(long, value_name = "TIME", value_parser = parse_duration)]
    pub idle_ttl: Option<Duration>,
}

/// Behaviour of the supervisor that `run` and `cap` have in common.
#[derive(Debug, Clone, Default, Args)]
#[command(next_help_heading = "Limits")]
pub struct ActionArgs {
    /// Time between SIGTERM and SIGKILL [default: 100ms].
    #[arg(long, value_name = "TIME", value_parser = parse_duration)]
    pub grace: Option<Duration>,
    /// Response to the hard limit: terminate, or stop to suspend the command
    /// until its limit is raised [default: terminate].
    #[arg(long, value_name = "ACTION")]
    pub on_hard_limit: Option<HardLimitAction>,
    /// Response to critical memory pressure of the whole system: notify, stop,
    /// or kill [default: notify].
    #[arg(long, value_name = "ACTION")]
    pub on_critical_pressure: Option<CriticalPressureAction>,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Permissions to start from: workspace, build, or gui-tier4.
    #[arg(long, value_name = "NAME", default_value = "workspace")]
    pub profile: SandboxProfile,
    /// Network access: deny, localhost, or allow [default: deny for workspace
    /// and for virtual machines, localhost for build and gui-tier4]. With
    /// localhost, a server that listens on 0.0.0.0 is reachable from other
    /// machines, because macOS cannot prevent that.
    #[arg(long, value_name = "MODE")]
    pub net: Option<NetworkMode>,
    /// Directory tree the command works on [default: the current directory].
    #[arg(long, value_name = "DIR")]
    pub workspace: Option<PathBuf>,
    /// Work on a copy-on-write clone of the workspace that is deleted
    /// afterwards.
    #[arg(long)]
    pub clone: bool,
    /// Additional path the command may read.
    #[arg(long, value_name = "PATH")]
    pub allow_read: Vec<PathBuf>,
    /// Additional path the command may read and write.
    #[arg(long, value_name = "PATH")]
    pub allow_write: Vec<PathBuf>,
    #[command(flatten)]
    pub limits: LimitArgs,
    #[command(flatten)]
    pub actions: ActionArgs,
    #[command(flatten)]
    pub vm: VmArgs,
    /// Command to run.
    #[arg(
        last = true,
        required = true,
        value_name = "COMMAND",
        help_heading = "Arguments"
    )]
    pub command: Vec<String>,
}

#[derive(Debug, Args)]
#[command(next_help_heading = "Virtual machine")]
pub struct VmArgs {
    /// Run in a virtual machine instead of a native sandbox. Needs `msb`.
    #[arg(long, requires = "image", conflicts_with = "profile")]
    pub sandbox: bool,
    /// OCI image with the Linux userland of the machine.
    #[arg(long, value_name = "IMAGE", requires = "sandbox")]
    pub image: Option<String>,
    /// Memory the machine starts with [default: the hard limit].
    #[arg(long, value_name = "SIZE", requires = "sandbox", value_parser = parse_memory_mb)]
    pub initial_mem: Option<u64>,
    /// Number of virtual CPUs.
    #[arg(long, value_name = "COUNT", requires = "sandbox")]
    pub cpus: Option<u8>,
}

#[derive(Debug, Args)]
pub struct CapArgs {
    #[command(flatten)]
    pub limits: LimitArgs,
    #[command(flatten)]
    pub actions: ActionArgs,
    /// Memory of the machine that limits are derived from and checked against:
    /// 8g, 16g, 32g, or another size [default: detected].
    #[arg(long, value_name = "SIZE", value_parser = parse_machine, conflicts_with = "lease")]
    pub profile: Option<MachineProfile>,
    /// Change the limits of this running lease.
    #[arg(
        long,
        value_name = "ID",
        conflicts_with_all = ["command", "grace", "on_hard_limit", "on_critical_pressure"]
    )]
    pub lease: Option<String>,
    /// Save the given limits as defaults for later commands. This is also what
    /// happens without a command and without --lease.
    #[arg(long, conflicts_with_all = ["lease", "command"])]
    pub save_defaults: bool,
    /// Default size of the shared caches that `gc` trims them to.
    #[arg(long, value_name = "SIZE", value_parser = parse_bytes, conflicts_with_all = ["lease", "command"])]
    pub cache_max_bytes: Option<u64>,
    /// Command to run.
    #[arg(last = true, value_name = "COMMAND", help_heading = "Arguments")]
    pub command: Vec<String>,
}

#[derive(Debug, Args)]
pub struct KillArgs {
    /// Leases to terminate, as listed by `ps`.
    #[arg(value_name = "ID", required_unless_present = "all")]
    pub leases: Vec<String>,
    /// Terminate every lease.
    #[arg(long, conflicts_with = "leases")]
    pub all: bool,
    /// Time between SIGTERM and SIGKILL [default: 100ms].
    #[arg(long, value_name = "TIME", value_parser = parse_duration)]
    pub grace: Option<Duration>,
}

#[derive(Debug, Args)]
pub struct GcArgs {
    /// Only report what would be done.
    #[arg(long)]
    pub dry_run: bool,
    /// Size to trim the shared caches to [default: 10g].
    #[arg(long, value_name = "SIZE", value_parser = parse_bytes)]
    pub max_bytes: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn parse(line: &str) -> Result<Command, clap::Error> {
        let words = ["memcage"].into_iter().chain(line.split_whitespace());
        Cli::try_parse_from(words).map(|cli| cli.command)
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn accepts_the_documented_forms() {
        for line in [
            "run -- make",
            "run --profile build --net allow --mem 4g --idle-ttl 10m -- make -j4 --mem 1",
            "run --clone --allow-read /a --allow-read /b --allow-write /c -- make",
            "run --sandbox --image alpine --cpus 2 --initial-mem 512m -- make",
            "run --on-hard-limit stop --on-critical-pressure kill --grace 1s -- make",
            "cap --mem 2g --profile 16g --idle-ttl 0 -- make",
            "cap --lease 0123456789ab --mem 2g",
            "cap --save-defaults --profile 8g",
            "cap --mem 2g",
            "cap",
            "ps",
            "kill 0123456789ab",
            "kill --all --grace 0",
            "gc --dry-run --max-bytes 5g",
        ] {
            parse(line).unwrap_or_else(|error| panic!("{line}: {error}"));
        }
    }

    #[test]
    fn rejects_contradictions() {
        for line in [
            "run",
            "run make",
            "run --sandbox -- make",
            "run --image alpine -- make",
            "run --sandbox --image alpine --profile build -- make",
            "run --net open -- make",
            "run --mem 4 -- make",
            "cap --lease 0123456789ab -- make",
            "cap --lease 0123456789ab --on-hard-limit stop",
            "cap --save-defaults -- make",
            "kill",
            "kill --all 0123456789ab",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn arguments_of_the_command_are_left_alone() {
        let Command::Run(args) = parse("run -- make --help -- --net allow").unwrap() else {
            panic!("not a run");
        };
        assert_eq!(args.command, ["make", "--help", "--", "--net", "allow"]);
        assert_eq!(args.net, None);
    }
}
