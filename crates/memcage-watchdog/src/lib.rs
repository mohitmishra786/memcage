//! Memory watchdog for `memcage`.
//!
//! Tracks the physical footprint of leased process groups and the system-wide
//! VM pressure level.

pub mod footprint;
pub mod pressure;
