//! Shared host build caches for `memcage`.
//!
//! Commands use one host-side cache per tool instead of downloading and storing
//! their own copy. [`mount`] says where the caches are and points tools at them,
//! [`usage`] measures them, and [`lru`] keeps their total size under a cap.

pub mod lru;
pub mod mount;
pub mod usage;
