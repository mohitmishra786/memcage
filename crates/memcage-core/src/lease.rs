use serde::{Deserialize, Serialize};

/// Identifies a supervised process group.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct LeaseHandle {
    /// Opaque unique identifier of the lease.
    pub lease_id: String,
    /// POSIX process group that contains every process of the lease.
    pub pgid: i32,
    /// Process ID of the group leader.
    pub pid: i32,
}

/// Why the supervision of a lease is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum LeaseEnd {
    /// The command exited by itself or was terminated by somebody else.
    Exited,
    /// The lease reached its hard limit.
    HardLimit {
        /// Footprint in MiB that was measured last.
        footprint_mb: u64,
    },
    /// System-wide memory pressure became critical.
    CriticalPressure,
    /// The lease was idle for as long as its budget allows.
    IdleTtl,
    /// The supervisor was asked to end the lease.
    Requested {
        /// Signal number given as the reason.
        signal: i32,
    },
    /// The lease could not be supervised any longer.
    Failed,
}
