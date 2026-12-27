//! Tier 1 sandbox for `memcage`: commands in lightweight virtual machines.
//!
//! [`backend`] turns a description of a machine into a command that runs it, and
//! [`workspace`] makes copy-on-write clones of directory trees. The hypervisor
//! itself is a separate program, so building this crate needs no C toolchain.

pub mod backend;
pub mod workspace;
