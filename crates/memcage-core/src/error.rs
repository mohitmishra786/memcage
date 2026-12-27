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

    /// An option has a value that `memcage` does not accept.
    #[error("invalid option: {0}")]
    InvalidOption(String),

    /// No lease has the given identifier.
    #[error("no lease with ID {0}")]
    LeaseNotFound(String),

    /// Processes were still alive after every termination attempt.
    #[error("process group {pgid} still has {survivors} live processes after SIGKILL")]
    TerminationFailed {
        /// Process group that was signalled.
        pgid: i32,
        /// Number of processes still running.
        survivors: usize,
    },

    /// Persisted state could not be read or written.
    #[error("state database: {0}")]
    Storage(String),

    /// An external program needed for the operation is missing or failed.
    #[error("{program}: {reason}")]
    ExternalTool {
        /// Program that was invoked or looked up.
        program: String,
        /// What went wrong.
        reason: String,
    },

    /// An underlying I/O operation failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}
