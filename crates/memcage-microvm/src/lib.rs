//! Tier 1 sandbox for `memcage`: lightweight virtual machines.
//!
//! The planned backend embeds `libkrun` on top of `Hypervisor.framework`. No
//! native dependency is linked yet; this crate only fixes the interfaces.

pub mod backend;
pub mod workspace;
