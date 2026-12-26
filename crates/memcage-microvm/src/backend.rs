//! MicroVM lifecycle.

use memcage_core::{LeaseHandle, MemcageError, Result, SandboxSpec};

/// Boots sandboxed commands inside virtual machines.
pub trait MicroVmBackend {
    /// Boots a virtual machine that runs `spec`.
    ///
    /// # Errors
    ///
    /// Returns an error when the machine cannot be configured or started.
    fn boot(&self, spec: &SandboxSpec) -> Result<LeaseHandle>;
}

/// Backend that will embed `libkrun`.
#[derive(Debug, Default, Clone, Copy)]
pub struct LibkrunBackend;

impl MicroVmBackend for LibkrunBackend {
    #[cfg(target_os = "macos")]
    fn boot(&self, _spec: &SandboxSpec) -> Result<LeaseHandle> {
        Err(MemcageError::NotImplemented("libkrun microVM boot"))
    }

    #[cfg(not(target_os = "macos"))]
    fn boot(&self, _spec: &SandboxSpec) -> Result<LeaseHandle> {
        Err(MemcageError::UnsupportedPlatform)
    }
}
