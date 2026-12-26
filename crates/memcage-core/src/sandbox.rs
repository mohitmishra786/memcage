use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::MemoryBudget;

/// Isolation mechanism used to run a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SandboxTier {
    /// Tier 0: a native process confined by a macOS Seatbelt policy.
    NativeSeatbelt,
    /// Tier 1: a lightweight virtual machine with its own kernel.
    MicroVm,
}

/// Complete description of a sandboxed command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSpec {
    /// Isolation mechanism to use.
    pub tier: SandboxTier,
    /// Program to execute.
    pub command: String,
    /// Arguments passed to `command`.
    pub args: Vec<String>,
    /// Working directory of the command. This does not grant access to it.
    pub workdir: PathBuf,
    /// Directory trees the command may read.
    pub read_only_paths: Vec<PathBuf>,
    /// Directory trees the command may read and write.
    pub read_write_paths: Vec<PathBuf>,
    /// Memory and idle-time limits.
    pub budget: MemoryBudget,
}
