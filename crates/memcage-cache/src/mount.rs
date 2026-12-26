//! Host cache directories exposed to sandboxes.

use std::path::PathBuf;

/// Build tool that owns a cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CacheKind {
    /// Cargo registry and git checkouts.
    Cargo,
    /// uv package cache.
    Uv,
    /// pnpm content-addressable store.
    Pnpm,
}

/// Mapping of a host cache directory into a sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheMount {
    /// Tool that owns the cache.
    pub kind: CacheKind,
    /// Cache directory on the host.
    pub host_path: PathBuf,
    /// Location of the cache inside the sandbox.
    pub sandbox_path: PathBuf,
}
