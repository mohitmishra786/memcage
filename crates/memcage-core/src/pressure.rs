use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{LeaseEnd, LeaseHandle};

/// System-wide memory pressure, ordered from least to most severe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PressureLevel {
    /// Memory is readily available.
    Normal,
    /// The system is compressing or reclaiming memory.
    Warning,
    /// The system is close to exhausting memory.
    Critical,
}

/// Receives notifications from the memory watchdog.
///
/// Implementations are called from the watchdog's own thread and should return
/// quickly.
pub trait WatchdogCallback: Send + Sync {
    /// Called when system-wide memory pressure changes to `level`.
    fn on_pressure(&self, level: PressureLevel);

    /// Called when `lease` reaches the soft limit of its budget.
    fn on_soft_limit(&self, lease: &LeaseHandle);

    /// Called when `lease` reaches its hard limit, just before enforcement.
    ///
    /// The watchdog does not wait for this method to return. The default does
    /// nothing.
    fn on_hard_limit(&self, lease: &LeaseHandle, footprint_mb: u64) {
        let _ = (lease, footprint_mb);
    }

    /// Called when `lease` is idle and ends after `remaining` unless it becomes
    /// active again, in which case its next idle period is announced anew.
    ///
    /// Only called when the supervisor was given a warning window. The watchdog
    /// does not wait for this method to return, so it has to finish within
    /// `remaining` whatever it saves. The default does nothing.
    fn on_idle_warning(&self, lease: &LeaseHandle, remaining: Duration) {
        let _ = (lease, remaining);
    }

    /// Called once when the supervision of `lease` is over, after every other
    /// notification and after its processes were terminated, also if some of
    /// them survived that.
    ///
    /// Unlike the other notifications, this one is never dropped because
    /// earlier ones are still waiting. Only a method that never returns, or the
    /// end of the whole program, prevents it. The default does nothing.
    fn on_ended(&self, lease: &LeaseHandle, end: LeaseEnd) {
        let _ = (lease, end);
    }
}
