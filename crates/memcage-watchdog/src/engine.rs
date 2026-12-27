//! Decides how to respond to measurements, without performing the response.
//!
//! The caller passes in the time, so every rule here is deterministic.

use std::time::Duration;

use memcage_core::{
    BudgetStatus, CriticalPressureAction, HardLimitAction, MemcageError, MemoryBudget,
    PressureLevel, Result,
};

const MIB: u64 = 1024 * 1024;

/// Rules that turn measurements into notices and actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineConfig {
    /// Response to reaching the hard limit.
    pub on_hard_limit: HardLimitAction,
    /// Response to critical system-wide pressure.
    pub on_critical_pressure: CriticalPressureAction,
    /// How far the footprint must fall below a limit, in percent of the limit,
    /// before the limit counts as left.
    pub hysteresis_percent: u8,
    /// Shortest time between two soft-limit notices.
    pub cooldown: Duration,
    /// How long pressure must stay lower before the lower level is reported.
    /// Rising pressure is reported at once.
    pub pressure_settle: Duration,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            on_hard_limit: HardLimitAction::default(),
            on_critical_pressure: CriticalPressureAction::default(),
            hysteresis_percent: 5,
            cooldown: Duration::from_secs(30),
            pressure_settle: Duration::from_secs(2),
        }
    }
}

impl EngineConfig {
    /// Checks that the values are usable.
    ///
    /// # Errors
    ///
    /// Returns [`MemcageError::InvalidOption`] when the hysteresis is 100 % or
    /// more, since no footprint could then leave a limit.
    pub fn validate(&self) -> Result<()> {
        if self.hysteresis_percent >= 100 {
            return Err(MemcageError::InvalidOption(format!(
                "hysteresis of {} % must be below 100 %",
                self.hysteresis_percent
            )));
        }
        Ok(())
    }
}

/// One measurement of a lease and of the system.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// Combined physical footprint of the lease in bytes.
    pub footprint_bytes: u64,
    /// System-wide pressure level.
    pub pressure: PressureLevel,
}

/// Something the callback should be told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Notice {
    /// System-wide pressure changed to this level.
    Pressure(PressureLevel),
    /// The footprint reached the soft limit.
    SoftLimit,
    /// The footprint reached the hard limit. Enforcement follows at once.
    HardLimit {
        /// Measured footprint in MiB.
        footprint_mb: u64,
    },
}

/// Why the watchdog acts on a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    /// The lease reached its hard limit.
    HardLimit,
    /// System-wide pressure became critical.
    CriticalPressure,
}

/// What the supervisor has to do to the process group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Suspend it with `SIGSTOP`.
    Suspend(Cause),
    /// Resume it, because the reason for suspending it no longer holds.
    Resume,
    /// Terminate it.
    Terminate(Cause),
}

/// Result of evaluating one [`Sample`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Decision {
    /// Notices to deliver before acting, in order.
    pub notices: Vec<Notice>,
    /// Action to take, if any.
    pub action: Option<Action>,
}

/// Evaluates the samples of one lease.
#[derive(Debug, Clone)]
pub struct Engine {
    config: EngineConfig,
    soft_armed: bool,
    last_soft: Option<Duration>,
    pressure: PressureLevel,
    lower_since: Option<Duration>,
    suspended: Option<Cause>,
}

impl Engine {
    /// Creates an engine that assumes normal pressure and an unused budget.
    #[must_use]
    pub const fn new(config: EngineConfig) -> Self {
        Self {
            config,
            soft_armed: true,
            last_soft: None,
            pressure: PressureLevel::Normal,
            lower_since: None,
            suspended: None,
        }
    }

    /// Reason why the lease is suspended, if the engine asked for that.
    #[must_use]
    pub const fn suspended(&self) -> Option<Cause> {
        self.suspended
    }

    /// Evaluates `sample` against `budget`, which may differ between calls.
    ///
    /// `now` is the time since an arbitrary fixed point and must not decrease.
    pub fn step(&mut self, now: Duration, sample: Sample, budget: &MemoryBudget) -> Decision {
        let mut decision = Decision::default();
        let footprint_mb = sample.footprint_bytes / MIB;
        let status = budget.status(footprint_mb);

        let became_critical = self.track_pressure(now, sample.pressure, &mut decision.notices);
        self.track_soft_limit(now, footprint_mb, budget, &mut decision.notices);

        let reached_hard =
            status == BudgetStatus::HardLimit && self.suspended != Some(Cause::HardLimit);
        if reached_hard {
            decision.notices.push(Notice::HardLimit { footprint_mb });
        }
        decision.action = self.respond(reached_hard, became_critical).or_else(|| {
            self.may_resume(footprint_mb, budget).then(|| {
                self.suspended = None;
                Action::Resume
            })
        });
        decision
    }

    /// Picks the strictest response, because an event is reported only once.
    fn respond(&mut self, reached_hard: bool, became_critical: bool) -> Option<Action> {
        let on_critical = became_critical.then_some(self.config.on_critical_pressure);
        // Terminating is the safe response, also for actions added later.
        if reached_hard && self.config.on_hard_limit != HardLimitAction::Stop {
            Some(Action::Terminate(Cause::HardLimit))
        } else if on_critical == Some(CriticalPressureAction::Kill) {
            Some(Action::Terminate(Cause::CriticalPressure))
        } else if reached_hard {
            Some(self.suspend(Cause::HardLimit))
        } else if on_critical == Some(CriticalPressureAction::Stop) && self.suspended.is_none() {
            Some(self.suspend(Cause::CriticalPressure))
        } else {
            None
        }
    }

    const fn suspend(&mut self, cause: Cause) -> Action {
        self.suspended = Some(cause);
        Action::Suspend(cause)
    }

    /// Reports a changed level and returns whether it just became critical.
    fn track_pressure(
        &mut self,
        now: Duration,
        level: PressureLevel,
        notices: &mut Vec<Notice>,
    ) -> bool {
        if level < self.pressure {
            let since = *self.lower_since.get_or_insert(now);
            if now.saturating_sub(since) < self.config.pressure_settle {
                return false;
            }
        }
        self.lower_since = None;
        if level == self.pressure {
            return false;
        }
        self.pressure = level;
        notices.push(Notice::Pressure(level));
        level == PressureLevel::Critical
    }

    fn track_soft_limit(
        &mut self,
        now: Duration,
        footprint_mb: u64,
        budget: &MemoryBudget,
        notices: &mut Vec<Notice>,
    ) {
        if self.has_left(footprint_mb, budget.soft_limit_mb) {
            self.soft_armed = true;
        }
        let cooling = self
            .last_soft
            .is_some_and(|last| now.saturating_sub(last) < self.config.cooldown);
        if self.soft_armed && !cooling && footprint_mb >= budget.soft_limit_mb {
            self.soft_armed = false;
            self.last_soft = Some(now);
            notices.push(Notice::SoftLimit);
        }
    }

    fn may_resume(&self, footprint_mb: u64, budget: &MemoryBudget) -> bool {
        let critical = self.pressure == PressureLevel::Critical;
        let keeps_stopped = self.config.on_critical_pressure == CriticalPressureAction::Stop;
        match self.suspended {
            Some(Cause::HardLimit) => {
                self.has_left(footprint_mb, budget.hard_limit_mb) && !(critical && keeps_stopped)
            }
            Some(Cause::CriticalPressure) => !critical,
            None => false,
        }
    }

    /// Reports whether a footprint is far enough below `limit_mb`.
    fn has_left(&self, footprint_mb: u64, limit_mb: u64) -> bool {
        let margin = u128::from(limit_mb) * u128::from(self.config.hysteresis_percent) / 100;
        u128::from(footprint_mb) + margin < u128::from(limit_mb)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use PressureLevel::{Critical, Normal, Warning};

    const BUDGET: MemoryBudget = MemoryBudget {
        soft_limit_mb: 800,
        hard_limit_mb: 1000,
        idle_ttl_secs: 0,
    };

    const SOFT: Notice = Notice::SoftLimit;

    const fn hard(footprint_mb: u64) -> Notice {
        Notice::HardLimit { footprint_mb }
    }

    /// Feeds samples at the given seconds and returns the decisions.
    struct Run(Engine);

    impl Run {
        fn new(config: EngineConfig) -> Self {
            config.validate().unwrap();
            Self(Engine::new(config))
        }

        fn at(&mut self, seconds: u64, footprint_mb: u64, pressure: PressureLevel) -> Decision {
            self.with(seconds, footprint_mb, pressure, &BUDGET)
        }

        fn with(
            &mut self,
            seconds: u64,
            footprint_mb: u64,
            pressure: PressureLevel,
            budget: &MemoryBudget,
        ) -> Decision {
            let sample = Sample {
                footprint_bytes: footprint_mb * MIB,
                pressure,
            };
            self.0.step(Duration::from_secs(seconds), sample, budget)
        }
    }

    fn decision(notices: &[Notice], action: Option<Action>) -> Decision {
        Decision {
            notices: notices.to_vec(),
            action,
        }
    }

    #[test]
    fn stays_quiet_within_the_budget() {
        let mut run = Run::new(EngineConfig::default());
        for second in 0..100 {
            assert_eq!(run.at(second, 799, Normal), Decision::default());
        }
    }

    #[test]
    fn a_footprint_around_the_soft_limit_is_reported_once() {
        let mut run = Run::new(EngineConfig::default());
        assert_eq!(run.at(0, 800, Normal), decision(&[SOFT], None));
        for (second, footprint) in [(1, 850), (50, 799), (51, 800), (90, 760), (91, 800)] {
            assert_eq!(run.at(second, footprint, Normal), Decision::default());
        }
        // 759 is more than 5 % below the limit.
        assert_eq!(run.at(100, 759, Normal), Decision::default());
        assert_eq!(run.at(101, 800, Normal), decision(&[SOFT], None));
    }

    #[test]
    fn the_cooldown_delays_the_next_soft_limit_notice() {
        let mut run = Run::new(EngineConfig::default());
        assert_eq!(run.at(0, 800, Normal), decision(&[SOFT], None));
        run.at(1, 100, Normal);
        assert_eq!(run.at(2, 900, Normal), Decision::default());
        assert_eq!(run.at(29, 900, Normal), Decision::default());
        assert_eq!(run.at(30, 900, Normal), decision(&[SOFT], None));
    }

    #[test]
    fn critical_pressure_terminates_a_lease_at_its_hard_limit() {
        let mut run = Run::new(EngineConfig {
            on_hard_limit: HardLimitAction::Stop,
            on_critical_pressure: CriticalPressureAction::Kill,
            ..EngineConfig::default()
        });
        assert_eq!(
            run.at(0, 1000, Critical),
            decision(
                &[Notice::Pressure(Critical), SOFT, hard(1000)],
                Some(Action::Terminate(Cause::CriticalPressure))
            )
        );
    }

    #[test]
    fn critical_pressure_delays_leaving_the_hard_limit() {
        let mut run = Run::new(EngineConfig {
            on_hard_limit: HardLimitAction::Stop,
            on_critical_pressure: CriticalPressureAction::Stop,
            ..EngineConfig::default()
        });
        let suspended = run.at(0, 1000, Normal).action;
        assert_eq!(suspended, Some(Action::Suspend(Cause::HardLimit)));
        assert_eq!(run.at(1, 1000, Critical).action, None);
        assert_eq!(run.at(2, 100, Critical).action, None);
        assert_eq!(run.at(3, 100, Normal).action, None);
        assert_eq!(run.at(5, 100, Normal).action, Some(Action::Resume));
    }

    #[test]
    fn the_hard_limit_terminates_after_both_notices() {
        let mut run = Run::new(EngineConfig::default());
        assert_eq!(
            run.at(0, 1000, Normal),
            decision(
                &[SOFT, hard(1000)],
                Some(Action::Terminate(Cause::HardLimit))
            )
        );
    }

    #[test]
    fn a_cooldown_never_delays_enforcement() {
        let mut run = Run::new(EngineConfig::default());
        run.at(0, 800, Normal);
        let expected = decision(&[hard(1200)], Some(Action::Terminate(Cause::HardLimit)));
        assert_eq!(run.at(1, 1200, Normal), expected);
    }

    #[test]
    fn a_stopped_group_resumes_when_its_limit_is_raised() {
        let mut run = Run::new(EngineConfig {
            on_hard_limit: HardLimitAction::Stop,
            ..EngineConfig::default()
        });
        let stopped = run.at(0, 1000, Normal);
        assert_eq!(stopped.action, Some(Action::Suspend(Cause::HardLimit)));
        assert_eq!(run.0.suspended(), Some(Cause::HardLimit));
        // Still at the limit, then barely below it: nothing is repeated.
        assert_eq!(run.at(1, 1000, Normal), Decision::default());
        assert_eq!(run.at(2, 990, Normal), Decision::default());
        let raised = MemoryBudget::with_hard_limit(4000, 0);
        let resumed = run.with(3, 1000, Normal, &raised);
        assert_eq!(resumed, decision(&[], Some(Action::Resume)));
        assert_eq!(run.0.suspended(), None);
        // The new limit is enforced like the old one.
        let again = run.with(4, 4000, Normal, &raised);
        assert_eq!(again.action, Some(Action::Suspend(Cause::HardLimit)));
    }

    #[test]
    fn rising_pressure_is_reported_at_once_and_falling_pressure_later() {
        let mut run = Run::new(EngineConfig::default());
        let reported = |level| decision(&[Notice::Pressure(level)], None);
        assert_eq!(run.at(0, 1, Warning), reported(Warning));
        assert_eq!(run.at(1, 1, Critical), reported(Critical));
        // A short dip is not reported.
        assert_eq!(run.at(2, 1, Warning), Decision::default());
        assert_eq!(run.at(3, 1, Critical), Decision::default());
        assert_eq!(run.at(4, 1, Warning), Decision::default());
        assert_eq!(run.at(5, 1, Normal), Decision::default());
        assert_eq!(run.at(6, 1, Normal), reported(Normal));
    }

    #[test]
    fn critical_pressure_only_notifies_by_default() {
        let mut run = Run::new(EngineConfig::default());
        let expected = decision(&[Notice::Pressure(Critical)], None);
        assert_eq!(run.at(0, 999, Critical).action, None);
        assert_eq!(
            Run::new(EngineConfig::default()).at(0, 1, Critical),
            expected
        );
    }

    #[test]
    fn critical_pressure_can_kill() {
        let mut run = Run::new(EngineConfig {
            on_critical_pressure: CriticalPressureAction::Kill,
            ..EngineConfig::default()
        });
        assert_eq!(run.at(0, 1, Warning).action, None);
        let killed = run.at(1, 1, Critical);
        assert_eq!(
            killed.action,
            Some(Action::Terminate(Cause::CriticalPressure))
        );
    }

    #[test]
    fn a_group_stopped_by_pressure_resumes_when_the_pressure_settles() {
        let mut run = Run::new(EngineConfig {
            on_critical_pressure: CriticalPressureAction::Stop,
            ..EngineConfig::default()
        });
        let stopped = run.at(0, 1, Critical);
        assert_eq!(
            stopped.action,
            Some(Action::Suspend(Cause::CriticalPressure))
        );
        assert_eq!(run.at(1, 1, Critical), Decision::default());
        assert_eq!(run.at(2, 1, Warning), Decision::default());
        let resumed = decision(&[Notice::Pressure(Warning)], Some(Action::Resume));
        assert_eq!(run.at(4, 1, Warning), resumed);
    }

    #[test]
    fn the_hard_limit_also_applies_to_a_group_stopped_by_pressure() {
        let mut run = Run::new(EngineConfig {
            on_critical_pressure: CriticalPressureAction::Stop,
            ..EngineConfig::default()
        });
        run.at(0, 1, Critical);
        let killed = run.at(1, 1000, Critical);
        assert_eq!(killed.action, Some(Action::Terminate(Cause::HardLimit)));
    }

    #[test]
    fn extreme_values_do_not_overflow() {
        let mut engine = Engine::new(EngineConfig::default());
        let budget = MemoryBudget::with_hard_limit(u64::MAX, 0);
        let sample = Sample {
            footprint_bytes: u64::MAX,
            pressure: Normal,
        };
        assert_eq!(
            engine.step(Duration::MAX, sample, &budget),
            Decision::default()
        );
    }

    #[test]
    fn a_hysteresis_of_the_whole_limit_is_rejected() {
        let config = EngineConfig {
            hysteresis_percent: 100,
            ..EngineConfig::default()
        };
        assert!(matches!(
            config.validate(),
            Err(MemcageError::InvalidOption(_))
        ));
    }
}
