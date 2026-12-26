//! POSIX process-group creation and termination (`setpgid`, `killpg`).

use memcage_core::{LeaseHandle, MemcageError, Result, SandboxSpec};

/// Spawns `spec` as the leader of a new process group.
///
/// # Errors
///
/// Currently always returns [`MemcageError::NotImplemented`].
pub fn spawn(_spec: &SandboxSpec) -> Result<LeaseHandle> {
    Err(MemcageError::NotImplemented("process group spawn"))
}

/// Terminates every process in the group owned by `lease`.
///
/// # Errors
///
/// Currently always returns [`MemcageError::NotImplemented`].
pub fn terminate(_lease: &LeaseHandle) -> Result<()> {
    Err(MemcageError::NotImplemented("process group termination"))
}
