//! Decides when an idle lease is warned and when it ends, without measuring
//! anything.
//!
//! Every time here is the length of the current idle period, which starts again
//! at zero whenever the lease is active.

use std::time::Duration;

/// What to do about an idle period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Check again, after this time at the latest if there is one.
    Wait(Option<Duration>),
    /// Announce that the lease ends after this time, and check again then.
    Warn(Duration),
    /// End the lease.
    Expire,
}

/// Follows the idle periods of one lease.
#[derive(Debug, Clone, Default)]
pub struct IdleCountdown {
    /// Time between the warning and the end. Zero disables the warning.
    window: Duration,
    /// Length of the idle period at which the lease ends, once announced.
    announced: Option<Duration>,
    /// TTL at the last evaluation.
    ttl: Option<Duration>,
}

impl IdleCountdown {
    pub const fn new(window: Duration) -> Self {
        Self {
            window,
            announced: None,
            ttl: None,
        }
    }

    /// Evaluates an idle period that has lasted for `idle_for`.
    ///
    /// The lease ends at `ttl`, and never if that is zero. It is announced
    /// earlier by the window, but by no more than half the TTL: otherwise a
    /// command that pauses briefly would cause a warning every time.
    ///
    /// The TTL may change between calls. An announced end is never moved
    /// forward, and a lease whose TTL is lowered below `idle_for` still gets its
    /// warning first. In all other cases nothing is idle for longer than the TTL,
    /// not even if this is called too late for a warning.
    pub fn step(&mut self, idle_for: Duration, ttl: Duration) -> Step {
        let previous = self.ttl.replace(ttl);
        let lowered = previous.is_some_and(|previous| previous.is_zero() || ttl < previous);
        if ttl.is_zero() {
            self.announced = None;
            return Step::Wait(None);
        }
        let window = self.window.min(ttl / 2);
        if window.is_zero() {
            return if idle_for >= ttl {
                Step::Expire
            } else {
                Step::Wait(None)
            };
        }
        let warn_at = ttl - window;
        if idle_for < warn_at {
            // The lease was active, or its TTL was raised.
            self.announced = None;
            return Step::Wait(Some(warn_at - idle_for));
        }
        let Some(announced) = self.announced else {
            let end = if idle_for < ttl {
                ttl
            } else if lowered {
                idle_for.saturating_add(window)
            } else {
                return Step::Expire;
            };
            self.announced = Some(end);
            return Step::Warn(end - idle_for);
        };
        let end = announced.max(ttl);
        if idle_for >= end {
            Step::Expire
        } else {
            Step::Wait(Some(end - idle_for))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn secs(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn wait(seconds: u64) -> Step {
        Step::Wait(Some(secs(seconds)))
    }

    #[test]
    fn warns_before_the_ttl_and_ends_at_it() {
        let mut idle = IdleCountdown::new(secs(10));
        assert_eq!(idle.step(secs(0), secs(60)), wait(50));
        assert_eq!(idle.step(secs(49), secs(60)), wait(1));
        assert_eq!(idle.step(secs(50), secs(60)), Step::Warn(secs(10)));
        assert_eq!(idle.step(secs(51), secs(60)), wait(9));
        assert_eq!(idle.step(secs(59), secs(60)), wait(1));
        assert_eq!(idle.step(secs(60), secs(60)), Step::Expire);
    }

    #[test]
    fn a_late_check_does_not_move_the_end() {
        let mut idle = IdleCountdown::new(secs(10));
        assert_eq!(idle.step(secs(57), secs(60)), Step::Warn(secs(3)));
        assert_eq!(idle.step(secs(60), secs(60)), Step::Expire);
        // Too late for a warning.
        let mut idle = IdleCountdown::new(secs(10));
        assert_eq!(idle.step(secs(0), secs(60)), wait(50));
        assert_eq!(idle.step(secs(60), secs(60)), Step::Expire);
        assert_eq!(
            IdleCountdown::new(secs(10)).step(secs(61), secs(60)),
            Step::Expire
        );
    }

    #[test]
    fn activity_cancels_the_countdown_and_the_next_period_warns_again() {
        let mut idle = IdleCountdown::new(secs(10));
        assert_eq!(idle.step(secs(55), secs(60)), Step::Warn(secs(5)));
        assert_eq!(idle.step(secs(0), secs(60)), wait(50));
        assert_eq!(idle.step(secs(50), secs(60)), Step::Warn(secs(10)));
        assert_eq!(idle.step(secs(60), secs(60)), Step::Expire);
    }

    #[test]
    fn a_window_as_long_as_the_ttl_or_longer_covers_half_of_it() {
        for window in [secs(30), secs(60), secs(61), Duration::MAX] {
            let mut idle = IdleCountdown::new(window);
            assert_eq!(idle.step(secs(0), secs(60)), wait(30));
            assert_eq!(idle.step(secs(29), secs(60)), wait(1));
            assert_eq!(idle.step(secs(30), secs(60)), Step::Warn(secs(30)));
            assert_eq!(idle.step(secs(60), secs(60)), Step::Expire);
        }
    }

    #[test]
    fn a_raised_ttl_withdraws_or_extends_the_countdown() {
        let mut idle = IdleCountdown::new(secs(10));
        assert_eq!(idle.step(secs(50), secs(60)), Step::Warn(secs(10)));
        assert_eq!(idle.step(secs(55), secs(100)), wait(35));
        assert_eq!(idle.step(secs(90), secs(100)), Step::Warn(secs(10)));
        // Still inside the window, so the lease only gets more time.
        assert_eq!(idle.step(secs(95), secs(105)), wait(10));
        assert_eq!(idle.step(secs(105), secs(105)), Step::Expire);
    }

    #[test]
    fn a_lowered_ttl_keeps_what_was_announced() {
        let mut idle = IdleCountdown::new(secs(10));
        assert_eq!(idle.step(secs(50), secs(60)), Step::Warn(secs(10)));
        assert_eq!(idle.step(secs(52), secs(20)), wait(8));
        assert_eq!(idle.step(secs(60), secs(20)), Step::Expire);
        // Without an announcement, it comes first.
        let mut idle = IdleCountdown::new(secs(10));
        assert_eq!(idle.step(secs(30), secs(60)), wait(20));
        assert_eq!(idle.step(secs(31), secs(20)), Step::Warn(secs(10)));
        assert_eq!(idle.step(secs(41), secs(20)), Step::Expire);
    }

    #[test]
    fn no_ttl_means_no_warning_and_no_end() {
        let mut idle = IdleCountdown::new(secs(10));
        assert_eq!(idle.step(secs(50), secs(60)), Step::Warn(secs(10)));
        assert_eq!(idle.step(secs(500), secs(0)), Step::Wait(None));
        // Setting one again is like lowering it.
        assert_eq!(idle.step(secs(501), secs(60)), Step::Warn(secs(10)));
        assert_eq!(idle.step(secs(511), secs(60)), Step::Expire);
    }

    #[test]
    fn without_a_window_only_the_ttl_counts() {
        let mut idle = IdleCountdown::default();
        assert_eq!(idle.step(secs(59), secs(60)), Step::Wait(None));
        assert_eq!(idle.step(secs(60), secs(60)), Step::Expire);
        assert_eq!(idle.step(Duration::MAX, secs(60)), Step::Expire);
    }
}
