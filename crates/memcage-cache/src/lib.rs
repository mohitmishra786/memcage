//! Shared host build caches for `memcage`.
//!
//! Sandboxes mount one host-side cache per tool instead of downloading and
//! storing their own copy. An LRU sweep keeps the total size under a cap.

pub mod lru;
pub mod mount;
