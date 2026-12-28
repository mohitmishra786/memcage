//! Runs one command under supervision, from its first process to its last.

use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use memcage_core::{LeaseHandle, MemcageError, PressureLevel, Result, WatchdogCallback};
use memcage_lease::process;
use memcage_lease::process_group::{DEFAULT_GRACE, Lease, shell_exit_code};
use memcage_lease::reaper::sweep_orphans;
use memcage_lease::state::LeaseState;
use memcage_lease::store::{LeaseRecord, LeaseStore, SqliteStore, StateDir};
use memcage_seatbelt::launcher::{Launcher, PendingLaunch};
use memcage_watchdog::engine::Cause;
use memcage_watchdog::pressure;
use memcage_watchdog::supervisor::{
    EndReason, Outcome, Supervisor, SupervisorConfig, SystemCollector,
};

use crate::limits::Limits;
use crate::signals::Signals;
use crate::terminal::Terminal;
use crate::units::{format_bytes, format_mb};

/// Longest command line that is recorded for `ps`.
const DESCRIPTION_LENGTH: usize = 200;

/// Opens the state directory after checking that this machine can supervise a
/// command, and cleans up after supervisors that crashed.
pub fn prepare() -> Result<(StateDir, SqliteStore)> {
    pressure::current_level()?;
    let state = StateDir::open(StateDir::default_path()?)?;
    let mut store = state.store()?;
    // An orphan that cannot be cleaned up must not prevent new work.
    match sweep_orphans(&mut store, DEFAULT_GRACE, false) {
        Ok(report) if !report.reaped.is_empty() => {
            eprintln!(
                "memcage: terminated orphaned leases: {}",
                report.reaped.join(", ")
            );
        }
        Ok(_) => {}
        Err(error) => eprintln!("memcage: cannot clean up orphaned leases: {error}"),
    }
    Ok((state, store))
}

/// Runs `command` as the lease `lease_id`, confined to `policy` if there is one,
/// and returns its exit status.
///
/// `words` is the command line to show in listings.
pub fn supervise(
    store: &mut SqliteStore,
    lease_id: String,
    command: &Command,
    policy: Option<&str>,
    words: &[String],
    limits: &Limits,
) -> Result<u8> {
    let signals = Signals::collect()?;
    let terminal = Terminal::foreground();
    let (mut helper, pending) = held_back(command, policy)?;
    if let Some(terminal) = &terminal {
        terminal.lend_on_exec(&mut helper);
    }
    let lease = Lease::spawn_as(lease_id, &mut helper, limits.grace)?;
    if let Some(terminal) = &terminal {
        terminal.lent_to(lease.handle().pgid);
    }
    store.upsert(&LeaseRecord {
        handle: lease.handle().clone(),
        state: LeaseState::Active,
        budget: limits.budget,
        boot_id: process::boot_id()?,
        owner: process::current()?,
        members: vec![lease.leader()],
        command: describe(words),
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs()),
    })?;
    // From here on, the next command can clean up if this process is killed.
    // In a thread, because the limits and Ctrl-C apply to the start, too. A start
    // may take long when macOS checks a new program, but no longer than its lease.
    let launch = thread::Builder::new()
        .name("memcage-launch".to_owned())
        .spawn(move || pending.start())?;
    let config = SupervisorConfig {
        engine: limits.engine,
        ..SupervisorConfig::default()
    };
    let supervisor = Supervisor::new(
        lease,
        limits.budget,
        config,
        SystemCollector,
        Arc::new(Reporter),
    )?;
    signals.forward(
        supervisor.stop_handle(),
        terminal.as_ref().map(Terminal::resumer),
    )?;
    let outcome = supervisor.run(store, &mut |lease, signal| match &terminal {
        Some(terminal) => terminal.suspend_with(lease, signal),
        // Somebody else suspended it, and is expected to resume it.
        None => Ok(()),
    })?;
    // Before anything is printed.
    drop(terminal);
    let failure = launch.join().ok().and_then(std::result::Result::err);
    // The helper ends with a status of its own only if it could not start the
    // command. It may also have been terminated before it got that far.
    if let Some(error) = failure.filter(|error| {
        outcome.reason == EndReason::Exited
            && outcome.status.code() == Some(error.exit_code().into())
    }) {
        let code = error.exit_code();
        let program = command.get_program().display();
        eprintln!("memcage: {program}: {}", MemcageError::from(error));
        return Ok(code);
    }
    Ok(finish(&outcome))
}

/// Wraps `command`, so that it starts under `policy` once it is allowed to.
fn held_back(command: &Command, policy: Option<&str>) -> Result<(Command, PendingLaunch)> {
    let launcher = Launcher::current_exe()?.timeout(Duration::MAX);
    let program = command.get_program();
    let (mut helper, pending) = match policy {
        Some(policy) => launcher.confined(policy, program)?,
        None => launcher.unconfined(program)?,
    };
    helper.args(command.get_args());
    // Commands set nothing else that would have to be carried over.
    for (name, value) in command.get_envs() {
        match value {
            Some(value) => helper.env(name, value),
            None => helper.env_remove(name),
        };
    }
    if let Some(directory) = command.get_current_dir() {
        helper.current_dir(directory);
    }
    Ok((helper, pending))
}

/// Explains why the command ended and returns the exit status to use.
fn finish(outcome: &Outcome) -> u8 {
    if let Some(error) = &outcome.storage_error {
        eprintln!("memcage: the record of this lease was not kept up to date: {error}");
    }
    let code = shell_exit_code(outcome.status);
    let budget = outcome.budget;
    let reason = match outcome.reason {
        EndReason::Exited => return code,
        EndReason::Requested(signal) => {
            return u8::try_from(128 + signal).unwrap_or(code);
        }
        EndReason::Enforced(Cause::HardLimit) => format!(
            "its footprint of {} reached the hard limit of {}",
            format_bytes(outcome.peak_footprint_bytes),
            format_mb(budget.hard_limit_mb)
        ),
        EndReason::Enforced(Cause::CriticalPressure) => {
            "the memory pressure of the system became critical".to_owned()
        }
        EndReason::IdleTtl => format!("it used no CPU time for {} s", budget.idle_ttl_secs),
    };
    eprintln!("memcage: terminated the command, because {reason}");
    // A command may exit successfully on SIGTERM, but it did not finish.
    if code == 0 { 143 } else { code }
}

/// Command line for display: one line, without control characters.
fn describe(words: &[String]) -> String {
    let line = words.join(" ");
    let mut characters = line.chars().map(|c| if c.is_control() { ' ' } else { c });
    let mut text: String = characters.by_ref().take(DESCRIPTION_LENGTH).collect();
    if characters.next().is_some() {
        text.push('…');
    }
    text
}

/// Tells the user about limits while the command is still running.
struct Reporter;

impl WatchdogCallback for Reporter {
    fn on_pressure(&self, level: PressureLevel) {
        // Elevated pressure is normal on a small machine.
        if level == PressureLevel::Critical {
            eprintln!("memcage: the memory pressure of the system is critical");
        }
    }

    fn on_soft_limit(&self, lease: &LeaseHandle) {
        eprintln!("memcage: lease {} reached its soft limit", lease.lease_id);
    }

    fn on_hard_limit(&self, lease: &LeaseHandle, footprint_mb: u64) {
        eprintln!(
            "memcage: lease {} reached its hard limit with a footprint of {}",
            lease.lease_id,
            format_mb(footprint_mb)
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_are_short_single_lines() {
        let words = |text: &str| vec!["echo".to_owned(), text.to_owned()];
        assert_eq!(describe(&words("a\n\u{1b}[31mb")), "echo a  [31mb");
        let long = describe(&words(&"é".repeat(500)));
        assert_eq!(long.chars().count(), DESCRIPTION_LENGTH + 1);
        assert!(long.ends_with('…'));
    }
}
