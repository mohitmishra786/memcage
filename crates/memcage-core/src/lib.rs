//! Shared types, traits, and errors used by every `memcage` crate.
//!
//! This crate is platform-agnostic and performs no I/O.

mod budget;
mod error;
mod lease;
mod options;
mod pressure;
mod sandbox;

pub use budget::{BudgetStatus, MachineProfile, MemoryBudget};
pub use error::{MemcageError, Result};
pub use lease::{LeaseEnd, LeaseHandle};
pub use options::{CriticalPressureAction, HardLimitAction, NetworkMode, SandboxProfile};
pub use pressure::{PressureLevel, WatchdogCallback};
pub use sandbox::{SandboxSpec, SandboxTier};
