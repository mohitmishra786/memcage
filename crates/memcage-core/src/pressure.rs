use serde::{Deserialize, Serialize};

use crate::LeaseHandle;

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
}
