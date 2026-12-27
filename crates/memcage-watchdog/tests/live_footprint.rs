//! Measures and limits real memory use on macOS.
#![cfg(target_os = "macos")]

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use memcage_core::{LeaseHandle, MemoryBudget, PressureLevel, WatchdogCallback};
use memcage_lease::process;
use memcage_lease::process_group::{DEFAULT_GRACE, Lease};
use memcage_lease::store::SqliteStore;
use memcage_watchdog::engine::Cause;
use memcage_watchdog::footprint::{of_group, of_processes, phys_footprint_bytes};
use memcage_watchdog::supervisor::{EndReason, Supervisor, SupervisorConfig, SystemCollector};

const MIB: u64 = 1024 * 1024;

/// Fills `megabytes` of memory, prints a line, and waits. The size comes from
/// an argument, so that perl cannot compute the string at compile time.
const ALLOCATE: &str = "$| = 1; my $x = 'x'; $x x= ($ARGV[0] << 20); print \"ready\\n\"; sleep 60";

struct Silent;

impl WatchdogCallback for Silent {
    fn on_pressure(&self, _level: PressureLevel) {}
    fn on_soft_limit(&self, _lease: &LeaseHandle) {}
}

fn allocating(command: &mut Command) -> Lease {
    let (reader, writer) = std::io::pipe().unwrap();
    command.stdin(Stdio::null()).stdout(writer);
    let lease = Lease::spawn(command, DEFAULT_GRACE).unwrap();
    command.stdout(Stdio::null());
    let line = BufReader::new(reader).lines().next().unwrap().unwrap();
    assert_eq!(line, "ready");
    lease
}

#[test]
fn the_footprint_of_a_child_includes_its_allocations() {
    let mut command = Command::new("/usr/bin/perl");
    let mut lease = allocating(command.args(["-e", ALLOCATE, "200"]));
    let footprint = phys_footprint_bytes(lease.leader().pid).unwrap() / MIB;
    assert!((200..450).contains(&footprint), "{footprint} MiB");
    let own = phys_footprint_bytes(process::current().unwrap().pid).unwrap() / MIB;
    assert!((1..200).contains(&own), "{own} MiB");

    lease.observe().unwrap();
    let members = lease.members();
    lease.terminate().unwrap();
    assert!(phys_footprint_bytes(members[0].pid).is_err());
    assert_eq!(of_processes(&members).unwrap(), 0);
}

#[test]
fn a_group_adds_up_its_processes() {
    let script = format!(
        "/usr/bin/perl -e '{}' 100 & wait",
        ALLOCATE.replace("'x'", "chr 120")
    );
    let mut command = Command::new("/bin/sh");
    let mut lease = allocating(command.args(["-c", &script]));
    let leader = phys_footprint_bytes(lease.leader().pid).unwrap() / MIB;
    let group = of_group(lease.handle().pgid).unwrap() / MIB;
    assert!(leader < 50, "{leader} MiB");
    assert!((100..350).contains(&group), "{group} MiB");
    lease.observe().unwrap();
    assert!(of_processes(&lease.members()).unwrap() / MIB >= 100);
}

#[test]
fn a_process_that_exceeds_its_limit_is_terminated() {
    let mut command = Command::new("/usr/bin/perl");
    command.args(["-e", ALLOCATE, "400"]);
    let lease = Lease::spawn(&mut command, DEFAULT_GRACE).unwrap();
    let leader = lease.leader();
    let budget = MemoryBudget::with_hard_limit(150, 0);
    let supervisor = Supervisor::new(
        lease,
        budget,
        SupervisorConfig::default(),
        SystemCollector,
        Arc::new(Silent),
    )
    .unwrap();
    let start = Instant::now();
    let mut store = SqliteStore::open_in_memory().unwrap();
    let outcome = supervisor.run(&mut store, &mut |_, _| Ok(())).unwrap();
    assert_eq!(outcome.reason, EndReason::Enforced(Cause::HardLimit));
    assert!(outcome.peak_footprint_bytes >= 150 * MIB);
    assert!(start.elapsed() < Duration::from_secs(20));
    assert!(!process::is_alive(leader));
}
