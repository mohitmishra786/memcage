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
