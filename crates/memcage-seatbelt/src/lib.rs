//! Tier 0 sandbox for `memcage`: native processes confined by macOS Seatbelt.
//!
//! [`policy`] compiles a sandbox spec to policy text on any platform, [`paths`]
//! prepares the paths that go into it, and [`ffi`] applies the text to a process
//! and is macOS-only. [`launcher`] starts confined commands from programs with any
//! number of threads.

pub mod ffi;
pub mod launcher;
pub mod paths;
pub mod policy;
