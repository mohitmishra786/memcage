use thiserror::Error;

/// Convenience alias for results carrying a [`MemcageError`].
pub type Result<T> = std::result::Result<T, MemcageError>;

/// Errors shared by all `memcage` crates.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MemcageError {
    /// The operation relies on an API that this operating system lacks.
    #[error("operation is not supported on this platform")]
    UnsupportedPlatform,

    /// The operation is planned but has no implementation yet.
    #[error("not yet implemented: {0}")]
    NotImplemented(&'static str),

    /// A memory budget is internally inconsistent.
    #[error("invalid memory budget: {0}")]
    InvalidBudget(String),

    /// A sandbox specification cannot be honoured.
    #[error("invalid sandbox spec: {0}")]
    InvalidSpec(String),

    /// A lease was asked to make a transition its current state forbids.
    #[error("invalid lease transition: {0}")]
    InvalidLeaseTransition(String),

    /// An underlying I/O operation failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
