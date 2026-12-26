//! Tier 0 sandbox for `memcage`: native processes confined by macOS Seatbelt.
//!
//! [`policy`] compiles a sandbox spec to policy text on any platform; [`ffi`]
//! applies that text to the current process and is macOS-only.

pub mod ffi;
pub mod policy;
