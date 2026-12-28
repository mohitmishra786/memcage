//! Watches one lease until it ends, and enforces its budget meanwhile.

use std::process::ExitStatus;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use memcage_core::{LeaseEnd, MemcageError, MemoryBudget, PressureLevel, Result, WatchdogCallback};
use memcage_lease::process::{self, ProcessId};
use memcage_lease::process_group::{LeaderEvent, Lease};
use memcage_lease::reaper::IdleTracker;
use memcage_lease::state::{LeaseEvent, LeaseState};
use memcage_lease::store::LeaseStore;

use crate::engine::{Action, Cause, Engine, EngineConfig, Sample};
use crate::idle::{IdleCountdown, Step};
use crate::notifier::Notifier;
use crate::{footprint, pressure};

const MIB: u64 = 1024 * 1024;

/// How long the last notifications may delay the end of the supervision. A stuck
/// callback must never keep it from ending.
const CALLBACK_TIMEOUT: Duration = Duration::from_millis(200);

/// Source of memory measurements.
pub trait Collector {
    /// Returns the combined physical footprint of `members` in bytes.
    ///
    /// # Errors
    ///
    /// Returns an error when the footprint cannot be measured.
    fn footprint_bytes(&mut self, members: &[ProcessId]) -> Result<u64>;

    /// Returns the system-wide pressure level.
    ///
    /// # Errors
    ///
    /// Returns an error when the level cannot be read.
    fn pressure(&mut self) -> Result<PressureLevel>;
}

/// Measures the running system. Works on macOS only.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemCollector;

impl Collector for SystemCollector {
    fn footprint_bytes(&mut self, members: &[ProcessId]) -> Result<u64> {
        footprint::of_processes(members)
    }

    fn pressure(&mut self) -> Result<PressureLevel> {
        pressure::current_level()
    }
}

/// Timing of a [`Supervisor`], and the rules it enforces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupervisorConfig {
    /// Limits, actions, hysteresis, and cooldown.
    pub engine: EngineConfig,
    /// Time between two measurements.
    pub sample_interval: Duration,
    /// Time between two checks for CPU activity and for a changed budget.
    pub refresh_interval: Duration,
    /// Time without CPU activity after which a lease is listed as idle.
    pub idle_after: Duration,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            engine: EngineConfig::default(),
            sample_interval: Duration::from_millis(100),
            refresh_interval: Duration::from_millis(500),
            idle_after: Duration::from_secs(10),
        }
    }
}

/// Why a lease ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// The command exited by itself or was terminated by somebody else.
    Exited,
    /// The watchdog enforced a limit.
    Enforced(Cause),
    /// The idle TTL ran out.
    IdleTtl,
    /// [`StopHandle::stop`] was called with this signal number.
    Requested(i32),
}

/// How a lease ended.
#[derive(Debug)]
pub struct Outcome {
    /// Exit status of the command.
    pub status: ExitStatus,
    /// Why the lease ended.
    pub reason: EndReason,
    /// Largest measured footprint in bytes.
    pub peak_footprint_bytes: u64,
    /// Budget in force at the end.
    pub budget: MemoryBudget,
    /// Last failure to update the persisted record. The command was supervised
    /// regardless, but its record may be out of date.
    pub storage_error: Option<MemcageError>,
}

#[derive(Debug, Clone, Copy)]
enum Wake {
    LeaderExited,
    Stop(i32),
}

/// Ends a running [`Supervisor`] from another thread.
#[derive(Debug, Clone)]
pub struct StopHandle(Sender<Wake>);

impl StopHandle {
    /// Asks the supervisor to terminate the lease because of `signal`. Does
    /// nothing when it has already ended.
    pub fn stop(&self, signal: i32) {
        let _ = self.0.send(Wake::Stop(signal));
    }
}

/// Reacts to a leader that the terminal suspended with the given signal.
pub type SuspendHook<'a> = &'a mut dyn FnMut(&mut Lease, i32) -> Result<()>;

/// Supervises one lease in the calling thread.
#[derive(Debug)]
pub struct Supervisor<C> {
    lease: Lease,
    collector: C,
    config: SupervisorConfig,
    engine: Engine,
    notifier: Notifier,
    budget: MemoryBudget,
    state: LeaseState,
    idle: IdleTracker,
    countdown: IdleCountdown,
    peak: u64,
    /// Footprint of the last sample in bytes.
    footprint: u64,
    storage_error: Option<MemcageError>,
    sender: Sender<Wake>,
    wakes: Receiver<Wake>,
}

impl<C: Collector> Supervisor<C> {
    /// Takes over `lease`. It is terminated if this fails.
    ///
    /// # Errors
    ///
    /// Returns an error when `config` is invalid or a thread cannot be started.
    pub fn new(
        lease: Lease,
        budget: MemoryBudget,
        config: SupervisorConfig,
        collector: C,
        callback: Arc<dyn WatchdogCallback>,
    ) -> Result<Self> {
        config.engine.validate()?;
        let (sender, wakes) = channel();
        let exited = sender.clone();
        lease.on_exit(move || {
            let _ = exited.send(Wake::LeaderExited);
        })?;
        Ok(Self {
            notifier: Notifier::new(lease.handle().clone(), callback)?,
            lease,
            collector,
            config,
            engine: Engine::new(config.engine),
            budget,
            state: LeaseState::Active,
            idle: IdleTracker::default(),
            countdown: IdleCountdown::default(),
            peak: 0,
            footprint: 0,
            storage_error: None,
            sender,
            wakes,
        })
    }

    /// Calls [`WatchdogCallback::on_idle_warning`] this long before the idle TTL
    /// ends the lease, so that the caller can save what it needs. There is no
    /// warning by default.
    ///
    /// The TTL stays the longest idle time of a lease. A `window` of more than
    /// half of it is shortened to that half, so one as long as the TTL or longer
    /// is fine. When the lease becomes active again the countdown starts over,
    /// and its next idle period causes a new warning.
    ///
    /// An announced end is not moved forward. If somebody lowers the TTL below
    /// the time that the lease has already been idle, it is warned first and
    /// still gets the window. A supervisor that is held up for longer than the
    /// window, for example by a slow [`Collector`], ends the lease at the TTL
    /// without a warning.
    #[must_use]
    pub fn with_idle_warning(mut self, window: Duration) -> Self {
        self.countdown = IdleCountdown::new(window);
        self
    }

    /// Returns a handle that ends the supervision.
    #[must_use]
    pub fn stop_handle(&self) -> StopHandle {
        StopHandle(self.sender.clone())
    }

    /// Supervises the lease until it ends, then removes its record from `store`.
    ///
    /// The budget is read from `store` again while the command runs, so another
    /// process can change it.
    ///
    /// # Errors
    ///
    /// Returns an error when the processes can no longer be observed, measured,
    /// or terminated. The lease is then terminated rather than left without a
    /// limit. Its record stays only if that fails, too.
    ///
    /// # Notifications
    ///
    /// However this ends, [`WatchdogCallback::on_ended`] is called once. This
    /// method waits for callbacks only briefly, so a slow one may get that call
    /// after it returned. The returned [`Outcome::reason`] depends on no
    /// callback.
    pub fn run(
        mut self,
        store: &mut dyn LeaseStore,
        on_suspend: SuspendHook<'_>,
    ) -> Result<Outcome> {
        // Also reported if a collector or a hook panics.
        self.notifier.set_end(LeaseEnd::Failed);
        match self.watch(store, on_suspend) {
            Ok(reason) => self.finish(reason, store),
            Err(error) => {
                if self.lease.terminate().is_ok() {
                    // Not worth hiding the first error for.
                    let _ = store.remove(&self.lease.handle().lease_id);
                }
                self.notifier.finish(CALLBACK_TIMEOUT);
                Err(error)
            }
        }
    }

    /// Enforces the limits until there is a reason to end the lease.
    fn watch(
        &mut self,
        store: &mut dyn LeaseStore,
        on_suspend: SuspendHook<'_>,
    ) -> Result<EndReason> {
        let start = Instant::now();
        let mut next_sample = start;
        let mut next_refresh = start;
        loop {
            let now = Instant::now();
            if now >= next_refresh {
                let Some(pause) = self.refresh(now, start, store) else {
                    return Ok(EndReason::IdleTtl);
                };
                next_refresh = now + pause;
            }
            if now >= next_sample {
                next_sample = now + self.config.sample_interval;
                if let Some(reason) = self.sample(now - start, store, on_suspend)? {
                    return Ok(reason);
                }
            }
            let next = next_sample.min(next_refresh);
            match self
                .wakes
                .recv_timeout(next.saturating_duration_since(Instant::now()))
            {
                // Checked, because the notice also comes if waiting fails.
                Ok(Wake::LeaderExited) if self.has_exited()? => return Ok(EndReason::Exited),
                Ok(Wake::LeaderExited) => {}
                Ok(Wake::Stop(signal)) => return Ok(EndReason::Requested(signal)),
                // The channel stays connected through `self.sender`.
                Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
            }
        }
    }

    fn sample(
        &mut self,
        now: Duration,
        store: &mut dyn LeaseStore,
        on_suspend: SuspendHook<'_>,
    ) -> Result<Option<EndReason>> {
        match self.lease.poll_leader()? {
            Some(LeaderEvent::Exited) => return Ok(Some(EndReason::Exited)),
            // A group that the engine suspended is supposed to be stopped.
            Some(LeaderEvent::Suspended(signal)) if self.engine.suspended().is_none() => {
                on_suspend(&mut self.lease, signal)?;
                self.idle.reset();
            }
            _ => {}
        }
        if self.lease.observe()? {
            self.persist(store);
        }
        let sample = Sample {
            footprint_bytes: self.collector.footprint_bytes(&self.lease.members())?,
            pressure: self.collector.pressure()?,
        };
        self.footprint = sample.footprint_bytes;
        self.peak = self.peak.max(sample.footprint_bytes);
        let decision = self.engine.step(now, sample, &self.budget);
        for notice in decision.notices {
            self.notifier.send(notice);
        }
        match decision.action {
            None => {}
            Some(Action::Suspend(_)) => self.lease.signal(libc::SIGSTOP)?,
            Some(Action::Resume) => {
                self.lease.signal(libc::SIGCONT)?;
                self.idle.reset();
            }
            Some(Action::Terminate(cause)) => return Ok(Some(EndReason::Enforced(cause))),
        }
        Ok(None)
    }

    fn has_exited(&self) -> Result<bool> {
        Ok(self.lease.poll_leader()? == Some(LeaderEvent::Exited))
    }

    /// Reloads the budget and measures idleness. Returns the time until the next
    /// call, or `None` when the idle TTL has run out.
    fn refresh(
        &mut self,
        now: Instant,
        start: Instant,
        store: &mut dyn LeaseStore,
    ) -> Option<Duration> {
        match store.budget(&self.lease.handle().lease_id) {
            Ok(Some(budget)) => self.budget = budget,
            // The record was deleted. The last known budget stays in force.
            Ok(None) => {}
            Err(error) => self.storage_error = Some(error),
        }
        let usage = self
            .lease
            .members()
            .into_iter()
            .filter_map(|member| Some((member, process::cpu_time(member.pid)?)));
        let idle_for = self.idle.record(now - start, usage);
        let ttl = Duration::from_secs(self.budget.idle_ttl_secs);
        let due = match self.countdown.step(idle_for, ttl) {
            Step::Expire => return None,
            Step::Warn(remaining) => {
                // Counted from `now`, because reading the budget takes time.
                if let Some(end) = now.checked_add(remaining) {
                    self.notifier.warn_idle(end);
                }
                Some(remaining)
            }
            Step::Wait(due) => due,
        };
        let event = match (self.state, idle_for >= self.config.idle_after) {
            (LeaseState::Active, true) => Some(LeaseEvent::WentIdle),
            (LeaseState::Idle, false) => Some(LeaseEvent::Resumed),
            _ => None,
        };
        if let Some(event) = event {
            self.advance(event, store);
        }
        let interval = self.config.refresh_interval;
        Some(due.map_or(interval, |due| due.min(interval)))
    }

    fn advance(&mut self, event: LeaseEvent, store: &mut dyn LeaseStore) {
        if let Ok(state) = self.state.apply(event) {
            self.state = state;
            self.persist(store);
        }
    }

    fn persist(&mut self, store: &mut dyn LeaseStore) {
        let id = &self.lease.handle().lease_id;
        if let Err(error) = store.record_progress(id, self.state, &self.lease.members()) {
            self.storage_error = Some(error);
        }
    }

    fn finish(mut self, reason: EndReason, store: &mut dyn LeaseStore) -> Result<Outcome> {
        if reason != EndReason::Exited {
            self.advance(LeaseEvent::ReapRequested, store);
        }
        let end = match reason {
            EndReason::Exited => LeaseEnd::Exited,
            EndReason::Enforced(Cause::HardLimit) => LeaseEnd::HardLimit {
                footprint_mb: self.footprint / MIB,
            },
            EndReason::Enforced(Cause::CriticalPressure) => LeaseEnd::CriticalPressure,
            EndReason::IdleTtl => LeaseEnd::IdleTtl,
            EndReason::Requested(signal) => LeaseEnd::Requested { signal },
        };
        self.notifier.set_end(end);
        let status = match self.lease.terminate() {
            Ok(status) => status,
            Err(error) => {
                self.notifier.finish(CALLBACK_TIMEOUT);
                return Err(error);
            }
        };
        if let Err(error) = store.remove(&self.lease.handle().lease_id) {
            self.storage_error = Some(error);
        }
        self.notifier.finish(CALLBACK_TIMEOUT);
        Ok(Outcome {
            status,
            reason,
            peak_footprint_bytes: self.peak,
            budget: self.budget,
            storage_error: self.storage_error,
        })
    }
}
