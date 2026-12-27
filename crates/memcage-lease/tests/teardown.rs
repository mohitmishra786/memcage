//! Runs real process trees and checks that none of their processes survive.

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use memcage_core::{LeaseHandle, MemoryBudget};
use memcage_lease::process::{self, ProcessId};
use memcage_lease::process_group::{DEFAULT_GRACE, LeaderEvent, Lease, shell_exit_code};
use memcage_lease::reaper::{Termination, sweep_orphans, terminate_record};
use memcage_lease::state::LeaseState;
use memcage_lease::store::{LeaseRecord, LeaseStore, SqliteStore};

/// Upper bound for a complete teardown with the default grace period.
const TEARDOWN_LIMIT: Duration = Duration::from_millis(200);

/// Spawns a shell script that prints one line per process it started, and waits
/// for `count` such lines, each holding a process ID.
fn spawn_tree(script: &str, count: usize) -> (Lease, Vec<ProcessId>) {
    let (mut reader, writer) = std::io::pipe().unwrap();
    let mut command = Command::new("/bin/sh");
    command.args(["-c", script]).stdin(Stdio::null());
    command.stdout(writer);
    let lease = Lease::spawn(&mut command, DEFAULT_GRACE).unwrap();
    drop(command);
    let started = BufReader::new(&mut reader)
        .lines()
        .take(count)
        .map(|line| process::lookup(line.unwrap().trim().parse().unwrap()))
        .map(|info| info.expect("a started process is alive").id)
        .collect::<Vec<_>>();
    assert_eq!(started.len(), count);
    (lease, started)
}

fn survivors(processes: &[ProcessId]) -> Vec<ProcessId> {
    let is_alive = |id: &ProcessId| process::is_alive(*id);
    processes.iter().copied().filter(is_alive).collect()
}

fn record(lease: &Lease, owner: ProcessId) -> LeaseRecord {
    LeaseRecord {
        handle: lease.handle().clone(),
        state: LeaseState::Active,
        budget: MemoryBudget::with_hard_limit(100, 60),
        boot_id: process::boot_id().unwrap(),
        owner,
        members: lease.members(),
        command: "test".to_owned(),
        created_at: 0,
    }
}

/// A child, a grandchild, and a great-grandchild in one group.
const NESTED: &str =
    "echo $$; sh -c 'echo $$; sh -c \"echo \\$\\$; sleep 60 & wait\" & wait' & wait";

/// The same tree, with every shell ignoring `SIGTERM`.
const STUBBORN: &str = "trap '' TERM; echo $$; \
    sh -c 'trap \"\" TERM; echo $$; sh -c \"echo \\$\\$; sleep 60; sleep 60\" & wait; sleep 60' & \
    wait; sleep 60";

#[test]
fn releasing_a_lease_leaves_no_descendants() {
    let (mut lease, tree) = spawn_tree(NESTED, 3);
    let start = Instant::now();
    let status = lease.terminate().unwrap();
    let elapsed = start.elapsed();
    assert_eq!(survivors(&tree), []);
    assert!(elapsed < TEARDOWN_LIMIT, "took {elapsed:?}");
    assert_eq!(shell_exit_code(status), 143);
    assert_eq!(lease.terminate().unwrap(), status);
}

#[test]
fn processes_that_ignore_sigterm_are_killed_in_time() {
    let (mut lease, tree) = spawn_tree(STUBBORN, 3);
    let start = Instant::now();
    let status = lease.terminate().unwrap();
    let elapsed = start.elapsed();
    assert_eq!(survivors(&tree), []);
    assert!(elapsed < TEARDOWN_LIMIT, "took {elapsed:?}");
    assert_eq!(shell_exit_code(status), 137);
}

#[test]
fn dropping_a_lease_terminates_it() {
    let (lease, tree) = spawn_tree(STUBBORN, 3);
    let start = Instant::now();
    drop(lease);
    let elapsed = start.elapsed();
    assert_eq!(survivors(&tree), []);
    assert!(elapsed < TEARDOWN_LIMIT, "took {elapsed:?}");
}

#[test]
fn suspended_processes_are_terminated() {
    let (mut lease, tree) = spawn_tree(NESTED, 3);
    lease.signal(libc::SIGSTOP).unwrap();
    lease.terminate().unwrap();
    assert_eq!(survivors(&tree), []);
}

#[test]
fn processes_that_leave_the_group_are_terminated() {
    let script = "echo $$; perl -MPOSIX -e \
        '$| = 1; POSIX::setsid(); $SIG{TERM} = \"IGNORE\"; print \"$$\\n\"; sleep 60' & wait";
    // The leader is not the parent of itself, so the perl process may call
    // `setsid`, which fails for a group leader only.
    let (mut lease, tree) = spawn_tree(script, 2);
    let escaped = process::lookup(tree[1].pid).unwrap();
    assert_ne!(escaped.pgid, lease.handle().pgid);

    lease.observe().unwrap();
    assert!(lease.members().contains(&tree[1]));
    let start = Instant::now();
    lease.terminate().unwrap();
    let elapsed = start.elapsed();
    assert_eq!(survivors(&tree), []);
    assert!(elapsed < TEARDOWN_LIMIT, "took {elapsed:?}");
}

#[test]
fn background_processes_do_not_outlive_the_leader() {
    let (mut lease, tree) = spawn_tree("sleep 60 & echo $!; exit 7", 1);
    let start = Instant::now();
    while lease.poll_leader().unwrap() != Some(LeaderEvent::Exited) {
        assert!(start.elapsed().as_secs() < 5);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(survivors(&tree), tree);
    assert_eq!(shell_exit_code(lease.terminate().unwrap()), 7);
    assert_eq!(survivors(&tree), []);
}

#[test]
fn the_exit_of_the_leader_is_announced() {
    let (sender, exited) = std::sync::mpsc::channel();
    let (mut lease, tree) = spawn_tree("echo $$; sleep 60", 1);
    let notify = sender.clone();
    lease.on_exit(move || notify.send(1).unwrap()).unwrap();
    // Being suspended is not an exit, neither here nor when polling.
    assert_eq!(lease.poll_leader().unwrap(), None);
    lease.signal(libc::SIGSTOP).unwrap();
    let suspended = Some(LeaderEvent::Suspended(libc::SIGSTOP));
    let start = Instant::now();
    while lease.poll_leader().unwrap() != suspended {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(exited.recv_timeout(Duration::from_millis(50)).is_err());
    lease.signal(libc::SIGCONT).unwrap();
    assert!(exited.recv_timeout(Duration::from_millis(50)).is_err());
    assert_eq!(lease.poll_leader().unwrap(), None);
    lease.signal(libc::SIGKILL).unwrap();
    assert_eq!(exited.recv_timeout(Duration::from_secs(5)), Ok(1));
    lease.terminate().unwrap();
    // The leader is reaped by now, and waiting for it still ends.
    lease.on_exit(move || sender.send(2).unwrap()).unwrap();
    assert_eq!(exited.recv_timeout(Duration::from_secs(5)), Ok(2));
    assert_eq!(survivors(&tree), []);
}

#[test]
fn a_missing_program_is_an_error() {
    assert!(Lease::spawn(&mut Command::new("/nonexistent"), DEFAULT_GRACE).is_err());
}

#[test]
fn the_sweep_kills_only_confirmed_orphans() {
    let own = process::current().unwrap();
    let dead = ProcessId {
        started: own.started + 1,
        ..own
    };
    let (mut orphan, orphan_tree) = spawn_tree(NESTED, 3);
    let (mut supervised, supervised_tree) = spawn_tree(NESTED, 3);
    let (mut unverified, unverified_tree) = spawn_tree(NESTED, 3);
    for lease in [&mut orphan, &mut supervised, &mut unverified] {
        lease.observe().unwrap();
    }

    let mut store = SqliteStore::open_in_memory().unwrap();
    store.upsert(&record(&orphan, dead)).unwrap();
    store.upsert(&record(&supervised, own)).unwrap();
    let mut stranger = record(&unverified, dead);
    for member in &mut stranger.members {
        member.started += 1;
    }
    store.upsert(&stranger).unwrap();
    let mut gone = record(&supervised, dead);
    gone.handle = LeaseHandle {
        lease_id: "ffffffffffff".to_owned(),
        ..gone.handle
    };
    gone.boot_id = "an earlier boot".to_owned();
    store.upsert(&gone).unwrap();

    let id = |lease: &Lease| vec![lease.handle().lease_id.clone()];
    for dry_run in [true, false] {
        assert_eq!(survivors(&orphan_tree), orphan_tree);
        let report = sweep_orphans(&mut store, DEFAULT_GRACE, dry_run).unwrap();
        assert_eq!(report.reaped, id(&orphan));
        assert_eq!(report.supervised, id(&supervised));
        assert_eq!(report.unverified, id(&unverified));
        assert_eq!(report.gone, ["ffffffffffff"]);
    }
    assert_eq!(survivors(&orphan_tree), []);
    assert_eq!(survivors(&supervised_tree), supervised_tree);
    assert_eq!(survivors(&unverified_tree), unverified_tree);
    assert_eq!(store.list().unwrap().len(), 2);
}

#[test]
fn a_lease_can_be_terminated_from_outside() {
    let (mut lease, tree) = spawn_tree(NESTED, 3);
    lease.observe().unwrap();
    let record = record(&lease, process::current().unwrap());
    let terminate = |record| terminate_record(record, DEFAULT_GRACE).unwrap();
    let mut stranger = record.clone();
    for member in &mut stranger.members {
        member.started += 1;
    }
    let untouched = terminate(&stranger);
    assert!(matches!(
        untouched,
        Termination::Unverified { processes: 3.. }
    ));
    assert_eq!(survivors(&tree), tree);
    assert_eq!(terminate(&record), Termination::Terminated);
    assert_eq!(survivors(&tree), []);
    assert_eq!(terminate(&record), Termination::Gone);
    assert_eq!(lease.poll_leader().unwrap(), Some(LeaderEvent::Exited));
}
