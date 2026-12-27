//! Supervises real processes with scripted measurements.

use std::collections::{HashSet, VecDeque};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use memcage_core::{
    CriticalPressureAction, HardLimitAction, LeaseHandle, MemoryBudget, PressureLevel, Result,
    WatchdogCallback,
};
use memcage_lease::process::{self, ProcessId};
use memcage_lease::process_group::{DEFAULT_GRACE, Lease, shell_exit_code};
use memcage_lease::state::LeaseState;
use memcage_lease::store::{LeaseRecord, LeaseStore, SqliteStore, StateDir};
use memcage_watchdog::engine::{Cause, EngineConfig};
use memcage_watchdog::supervisor::{Collector, EndReason, Outcome, Supervisor, SupervisorConfig};

const MIB: u64 = 1024 * 1024;

/// Replays footprints in MiB, then repeats the last one.
struct Script {
    footprints: VecDeque<u64>,
    pressure: PressureLevel,
    /// Number of processes to wait for before the replay starts.
    processes: usize,
    /// Every process that was ever measured.
    seen: Seen,
}

type Seen = Arc<Mutex<HashSet<ProcessId>>>;

impl Script {
    fn new(footprints: impl IntoIterator<Item = u64>) -> Self {
        Self {
            footprints: footprints.into_iter().collect(),
            pressure: PressureLevel::Normal,
            processes: 1,
            seen: Seen::default(),
        }
    }
}

impl Collector for Script {
    fn footprint_bytes(&mut self, members: &[ProcessId]) -> Result<u64> {
        assert!(!members.is_empty() || self.footprints.len() <= 1);
        let mut seen = self.seen.lock().unwrap();
        seen.extend(members);
        if seen.len() < self.processes {
            return Ok(MIB);
        }
        let next = match self.footprints.len() {
            0 | 1 => self.footprints.front().copied(),
            _ => self.footprints.pop_front(),
        };
        Ok(next.unwrap_or(0) * MIB)
    }

    fn pressure(&mut self) -> Result<PressureLevel> {
        Ok(self.pressure)
    }
}

/// Records notifications, and whether the leader was alive during them.
#[derive(Default)]
struct Log(Mutex<Vec<String>>);

impl Log {
    fn lines(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl WatchdogCallback for Log {
    fn on_pressure(&self, level: PressureLevel) {
        self.0.lock().unwrap().push(format!("{level:?}"));
    }

    fn on_soft_limit(&self, _lease: &LeaseHandle) {
        self.0.lock().unwrap().push("soft".to_owned());
    }

    fn on_hard_limit(&self, _lease: &LeaseHandle, footprint_mb: u64) {
        self.0.lock().unwrap().push(format!("hard {footprint_mb}"));
    }
}

fn config(engine: EngineConfig) -> SupervisorConfig {
    SupervisorConfig {
        engine,
        sample_interval: Duration::from_millis(5),
        refresh_interval: Duration::from_millis(10),
        idle_after: Duration::from_millis(100),
    }
}

const BUDGET: MemoryBudget = MemoryBudget {
    soft_limit_mb: 80,
    hard_limit_mb: 100,
    idle_ttl_secs: 0,
};

fn record(lease: &Lease, budget: MemoryBudget, command: &str) -> LeaseRecord {
    LeaseRecord {
        handle: lease.handle().clone(),
        state: LeaseState::Active,
        budget,
        boot_id: process::boot_id().unwrap(),
        owner: process::current().unwrap(),
        members: vec![lease.leader()],
        command: command.to_owned(),
        created_at: 0,
    }
}

struct Case {
    _directory: tempfile::TempDir,
    state: StateDir,
    store: SqliteStore,
    log: Arc<Log>,
    seen: Seen,
}

impl Case {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let state = StateDir::open(directory.path().join("state")).unwrap();
        Self {
            _directory: directory,
            store: state.store().unwrap(),
            state,
            log: Arc::default(),
            seen: Seen::default(),
        }
    }

    fn supervise(
        &mut self,
        script: &str,
        budget: MemoryBudget,
        config: SupervisorConfig,
        mut collector: Script,
    ) -> Supervisor<Script> {
        collector.seen = Arc::clone(&self.seen);
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]).stdin(Stdio::null());
        let lease = Lease::spawn(&mut command, DEFAULT_GRACE).unwrap();
        self.store.upsert(&record(&lease, budget, script)).unwrap();
        Supervisor::new(lease, budget, config, collector, self.log.clone()).unwrap()
    }

    fn finish(&mut self, supervisor: Supervisor<Script>) -> Outcome {
        let outcome = supervisor
            .run(&mut self.store, &mut |_, signal| {
                panic!("unexpected suspension by {signal}")
            })
            .unwrap();
        assert!(outcome.storage_error.is_none());
        assert_eq!(self.store.list().unwrap(), []);
        for &member in self.seen.lock().unwrap().iter() {
            assert!(!process::is_alive(member), "{member:?}");
        }
        outcome
    }
}

#[test]
fn a_command_within_its_budget_is_left_alone() {
    let mut case = Case::new();
    let script = Script::new([1, 70, 30]);
    let config = config(EngineConfig::default());
    let supervisor = case.supervise("sleep 0.1; exit 3", BUDGET, config, script);
    let outcome = case.finish(supervisor);
    assert_eq!(outcome.reason, EndReason::Exited);
    assert_eq!(shell_exit_code(outcome.status), 3);
    assert_eq!(outcome.peak_footprint_bytes, 70 * MIB);
    assert_eq!(case.log.lines(), Vec::<String>::new());
}

#[test]
fn a_short_command_ends_without_waiting_for_a_sample() {
    let mut case = Case::new();
    let config = SupervisorConfig {
        sample_interval: Duration::from_secs(60),
        refresh_interval: Duration::from_secs(60),
        ..SupervisorConfig::default()
    };
    let supervisor = case.supervise("sleep 0.05", BUDGET, config, Script::new([]));
    let start = Instant::now();
    assert_eq!(case.finish(supervisor).reason, EndReason::Exited);
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn both_limits_are_announced_before_the_group_is_terminated() {
    let mut case = Case::new();
    let mut script = Script::new([1, 85, 90, 120]);
    script.processes = 3;
    let config = config(EngineConfig::default());
    let supervisor = case.supervise("sleep 60 & sleep 60 & wait", BUDGET, config, script);
    let outcome = case.finish(supervisor);
    assert!(case.seen.lock().unwrap().len() >= 3);
    assert_eq!(outcome.reason, EndReason::Enforced(Cause::HardLimit));
    assert_eq!(shell_exit_code(outcome.status), 143);
    assert_eq!(case.log.lines(), ["soft", "hard 120"]);
}

#[test]
fn critical_pressure_terminates_only_on_request() {
    for (action, reason) in [
        (CriticalPressureAction::Notify, EndReason::Exited),
        (
            CriticalPressureAction::Kill,
            EndReason::Enforced(Cause::CriticalPressure),
        ),
    ] {
        let mut case = Case::new();
        let engine = EngineConfig {
            on_critical_pressure: action,
            ..EngineConfig::default()
        };
        let mut script = Script::new([1]);
        script.pressure = PressureLevel::Critical;
        let supervisor = case.supervise("sleep 0.3", BUDGET, config(engine), script);
        assert_eq!(case.finish(supervisor).reason, reason);
        assert_eq!(case.log.lines(), ["Critical"]);
    }
}

#[test]
fn a_stopped_group_continues_after_its_budget_was_raised() {
    let mut case = Case::new();
    let engine = EngineConfig {
        on_hard_limit: HardLimitAction::Stop,
        ..EngineConfig::default()
    };
    let marker = case.state.path().join("marker");
    let script = format!("sleep 0.2; : > '{}'; exit 5", marker.display());
    let collector = Script::new([1, 1, 120]);
    let supervisor = case.supervise(&script, BUDGET, config(engine), collector);
    let id = case.store.list().unwrap()[0].handle.lease_id.clone();
    let mut other = case.state.store().unwrap();
    let raise = thread::spawn(move || {
        thread::sleep(Duration::from_millis(600));
        assert!(!marker.exists(), "the group was not stopped");
        other
            .set_budget(&id, &MemoryBudget::with_hard_limit(400, 0))
            .unwrap();
    });
    let outcome = case.finish(supervisor);
    assert_eq!(outcome.reason, EndReason::Exited);
    raise.join().unwrap();
    assert_eq!(shell_exit_code(outcome.status), 5);
    assert_eq!(outcome.budget.hard_limit_mb, 400);
    assert_eq!(case.log.lines(), ["soft", "hard 120"]);
}

#[test]
fn the_idle_ttl_ends_a_lease_that_uses_no_cpu() {
    let mut case = Case::new();
    let budget = MemoryBudget {
        idle_ttl_secs: 1,
        ..BUDGET
    };
    let config = config(EngineConfig::default());
    let supervisor = case.supervise("sleep 60 & wait", budget, config, Script::new([1]));
    let mut other = case.state.store().unwrap();
    let start = Instant::now();
    let watch = thread::spawn(move || {
        while other.list().unwrap()[0].state != LeaseState::Idle {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(10));
        }
        // Keeps the handle in use until the state was seen.
        other.save_settings(&[]).unwrap();
    });
    let outcome = case.finish(supervisor);
    watch.join().unwrap();
    assert_eq!(outcome.reason, EndReason::IdleTtl);
    assert!(case.seen.lock().unwrap().len() >= 2);
    assert!(start.elapsed() >= Duration::from_secs(1));
}

#[test]
fn a_busy_command_outlives_its_idle_ttl() {
    let mut case = Case::new();
    let budget = MemoryBudget {
        idle_ttl_secs: 1,
        ..BUDGET
    };
    let script = "end=$(($(date +%s) + 3)); while [ $(date +%s) -lt $end ]; do :; done";
    let config = config(EngineConfig::default());
    let supervisor = case.supervise(script, budget, config, Script::new([1]));
    assert_eq!(case.finish(supervisor).reason, EndReason::Exited);
}

#[test]
fn supervision_can_be_ended_from_another_thread() {
    let mut case = Case::new();
    let config = SupervisorConfig::default();
    let supervisor = case.supervise("sleep 60", BUDGET, config, Script::new([1]));
    let handle = supervisor.stop_handle();
    let stop = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        handle.stop(libc::SIGTERM);
    });
    let outcome = case.finish(supervisor);
    stop.join().unwrap();
    assert_eq!(outcome.reason, EndReason::Requested(libc::SIGTERM));
}

#[test]
fn a_failing_measurement_ends_the_lease() {
    struct Broken;
    impl Collector for Broken {
        fn footprint_bytes(&mut self, _members: &[ProcessId]) -> Result<u64> {
            Err(std::io::Error::other("broken").into())
        }
        fn pressure(&mut self) -> Result<PressureLevel> {
            Ok(PressureLevel::Normal)
        }
    }
    let mut command = Command::new("/bin/sleep");
    command.arg("60");
    let lease = Lease::spawn(&mut command, DEFAULT_GRACE).unwrap();
    let leader = lease.leader();
    let mut store = SqliteStore::open_in_memory().unwrap();
    store.upsert(&record(&lease, BUDGET, "sleep 60")).unwrap();
    let config = SupervisorConfig::default();
    let log: Arc<Log> = Arc::default();
    let supervisor = Supervisor::new(lease, BUDGET, config, Broken, log).unwrap();
    let error = supervisor.run(&mut store, &mut |_, _| Ok(())).unwrap_err();
    assert!(error.to_string().contains("broken"), "{error}");
    assert!(!process::is_alive(leader));
    assert_eq!(store.list().unwrap(), []);
}
