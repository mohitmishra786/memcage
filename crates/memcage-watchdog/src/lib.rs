//! Memory watchdog for `memcage`.
//!
//! [`footprint`] and [`pressure`] read the state of the system, [`engine`]
//! decides what to do about it without touching the system, [`notifier`] calls
//! back without waiting, and [`supervisor`] ties them to a running lease.

pub mod engine;
pub mod footprint;
mod idle;
pub mod notifier;
pub mod pressure;
pub mod supervisor;
