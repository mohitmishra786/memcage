//! Process-group leases for `memcage`.
//!
//! A lease ties a POSIX process group to a memory budget and a persisted
//! record, so that no supervised process outlives its owner unnoticed.

pub mod process;
pub mod process_group;
pub mod reaper;
pub mod state;
pub mod store;
pub mod tracker;
