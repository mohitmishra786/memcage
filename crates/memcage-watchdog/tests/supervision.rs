//! Supervises real processes with scripted measurements.

use std::collections::{HashSet, VecDeque};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use memcage_core::{
    CriticalPressureAction, HardLimitAction, LeaseEnd, LeaseHandle, MemoryBudget, PressureLevel,
    Result, WatchdogCallback,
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

    fn on_idle_warning(&self, _lease: &LeaseHandle, _remaining: Duration) {
        self.0.lock().unwrap().push("idle".to_owned());
    }

    fn on_ended(&self, _lease: &LeaseHandle, end: LeaseEnd) {
        self.0.lock().unwrap().push(format!("{end:?}"));
    }
}

/// Waits for the last notification, which may come after the supervision ended.
/// The watchdog lets go of the callback after that.
fn settle<T>(callback: &Arc<T>) {
    let start = Instant::now();
    while Arc::strong_count(callback) > 1 {
        assert!(start.elapsed() < Duration::from_secs(10), "still in use");
        thread::sleep(Duration::from_millis(2));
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
        settle(&self.log);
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
    assert_eq!(case.log.lines(), ["Exited"]);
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
    let end = "HardLimit { footprint_mb: 120 }";
    assert_eq!(case.log.lines(), ["soft", "hard 120", end]);
}

#[test]
fn critical_pressure_terminates_only_on_request() {
    for (action, reason, end) in [
        (CriticalPressureAction::Notify, EndReason::Exited, "Exited"),
        (
            CriticalPressureAction::Kill,
            EndReason::Enforced(Cause::CriticalPressure),
            "CriticalPressure",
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
        assert_eq!(case.log.lines(), ["Critical", end]);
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
    assert_eq!(case.log.lines(), ["soft", "hard 120", "Exited"]);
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
    // Nobody asked for a warning.
    assert_eq!(case.log.lines(), ["IdleTtl"]);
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
    assert_eq!(case.log.lines(), ["Requested { signal: 15 }"]);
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
    let supervisor = Supervisor::new(lease, BUDGET, config, Broken, log.clone()).unwrap();
    let error = supervisor.run(&mut store, &mut |_, _| Ok(())).unwrap_err();
    assert!(error.to_string().contains("broken"), "{error}");
    assert!(!process::is_alive(leader));
    assert_eq!(store.list().unwrap(), []);
    settle(&log);
    assert_eq!(log.lines(), ["Failed"]);
}

#[test]
fn a_panicking_collector_ends_the_lease_and_is_reported() {
    struct Faulty;
    impl Collector for Faulty {
        fn footprint_bytes(&mut self, _members: &[ProcessId]) -> Result<u64> {
            panic!("expected by the test");
        }
        fn pressure(&mut self) -> Result<PressureLevel> {
            Ok(PressureLevel::Normal)
        }
    }
    let mut command = Command::new("/bin/sleep");
    command.arg("60");
    let lease = Lease::spawn(&mut command, DEFAULT_GRACE).unwrap();
    let leader = lease.leader();
    let log: Arc<Log> = Arc::default();
    let config = SupervisorConfig::default();
    let supervisor = Supervisor::new(lease, BUDGET, config, Faulty, log.clone()).unwrap();
    let run = thread::spawn(move || {
        let mut store = SqliteStore::open_in_memory().unwrap();
        supervisor.run(&mut store, &mut |_, _| Ok(()))
    });
    run.join().unwrap_err();
    assert!(!process::is_alive(leader));
    settle(&log);
    assert_eq!(log.lines(), ["Failed"]);
}

/// Reacts badly to every notification except the last.
struct Difficult {
    log: Log,
    react: fn(),
}

impl WatchdogCallback for Difficult {
    fn on_pressure(&self, _level: PressureLevel) {
        (self.react)();
    }

    fn on_soft_limit(&self, _lease: &LeaseHandle) {
        (self.react)();
    }

    fn on_hard_limit(&self, _lease: &LeaseHandle, _footprint_mb: u64) {
        (self.react)();
    }

    fn on_ended(&self, lease: &LeaseHandle, end: LeaseEnd) {
        self.log.on_ended(lease, end);
    }
}

/// Changes the pressure in every sample, until the footprint jumps.
struct Restless(u64);

impl Collector for Restless {
    fn footprint_bytes(&mut self, _members: &[ProcessId]) -> Result<u64> {
        self.0 += 1;
        Ok(if self.0 > 40 { 500 * MIB } else { MIB })
    }

    fn pressure(&mut self) -> Result<PressureLevel> {
        Ok(if self.0.is_multiple_of(2) {
            PressureLevel::Normal
        } else {
            PressureLevel::Warning
        })
    }
}

#[test]
fn the_end_is_reported_despite_slow_and_panicking_callbacks() {
    let slow: fn() = || thread::sleep(Duration::from_millis(40));
    let faulty: fn() = || panic!("expected by the test");
    for react in [slow, faulty] {
        let mut command = Command::new("/bin/sleep");
        command.arg("60");
        let lease = Lease::spawn(&mut command, DEFAULT_GRACE).unwrap();
        let leader = lease.leader();
        let mut store = SqliteStore::open_in_memory().unwrap();
        let engine = EngineConfig {
            pressure_settle: Duration::ZERO,
            ..EngineConfig::default()
        };
        let difficult = Arc::new(Difficult {
            log: Log::default(),
            react,
        });
        let config = config(engine);
        let supervisor =
            Supervisor::new(lease, BUDGET, config, Restless(0), difficult.clone()).unwrap();
        let start = Instant::now();
        let outcome = supervisor.run(&mut store, &mut |_, _| Ok(())).unwrap();
        // More notices than fit in the queue never delay the enforcement.
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(outcome.reason, EndReason::Enforced(Cause::HardLimit));
        assert!(!process::is_alive(leader));
        settle(&difficult);
        let lines = difficult.log.lines();
        assert_eq!(lines, ["HardLimit { footprint_mb: 500 }"]);
    }
}

#[test]
fn an_idle_lease_is_warned_before_its_ttl() {
    // The second window is longer than the TTL, and counts as half of it.
    for window in [Duration::from_millis(300), Duration::from_secs(60)] {
        #[derive(Default)]
        struct Times(Mutex<Vec<(Instant, Option<Duration>)>>);
        impl WatchdogCallback for Times {
            fn on_pressure(&self, _level: PressureLevel) {}
            fn on_soft_limit(&self, _lease: &LeaseHandle) {}
            fn on_idle_warning(&self, _lease: &LeaseHandle, remaining: Duration) {
                let entry = (Instant::now(), Some(remaining));
                self.0.lock().unwrap().push(entry);
            }
            fn on_ended(&self, _lease: &LeaseHandle, end: LeaseEnd) {
                assert_eq!(end, LeaseEnd::IdleTtl);
                self.0.lock().unwrap().push((Instant::now(), None));
            }
        }
        let budget = MemoryBudget {
            idle_ttl_secs: 1,
            ..BUDGET
        };
        let mut command = Command::new("/bin/sleep");
        command.arg("60");
        let lease = Lease::spawn(&mut command, DEFAULT_GRACE).unwrap();
        let mut store = SqliteStore::open_in_memory().unwrap();
        let times: Arc<Times> = Arc::default();
        // Longer than both windows, which must not make it miss them.
        let config = SupervisorConfig {
            refresh_interval: Duration::from_millis(700),
            ..config(EngineConfig::default())
        };
        let supervisor = Supervisor::new(lease, budget, config, Script::new([1]), times.clone())
            .unwrap()
            .with_idle_warning(window);
        let outcome = supervisor.run(&mut store, &mut |_, _| Ok(())).unwrap();
        assert_eq!(outcome.reason, EndReason::IdleTtl);
        settle(&times);
        let times = times.0.lock().unwrap();
        let [(warned, Some(remaining)), (ended, None)] = times[..] else {
            panic!("{times:?}");
        };
        let effective = window.min(Duration::from_millis(500));
        assert!(remaining <= effective, "{remaining:?}");
        assert!(ended - warned >= remaining, "{times:?}");
    }
}

#[test]
fn activity_after_a_warning_keeps_the_lease() {
    let mut case = Case::new();
    let budget = MemoryBudget {
        idle_ttl_secs: 3,
        ..BUDGET
    };
    // Idle for longer than the time until the warning, but not for the TTL.
    let script = "sleep 2.2; n=0; while [ $n -lt 20000 ]; do n=$((n+1)); done; sleep 2.2";
    let supervisor = case
        .supervise(
            script,
            budget,
            config(EngineConfig::default()),
            Script::new([1]),
        )
        .with_idle_warning(Duration::from_millis(1500));
    assert_eq!(case.finish(supervisor).reason, EndReason::Exited);
    assert_eq!(case.log.lines(), ["idle", "idle", "Exited"]);
}
