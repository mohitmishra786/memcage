//! Lease persistence.
//!
//! The planned implementation is backed by SQLite in WAL mode. The trait keeps
//! the lifecycle logic testable without a database.

use memcage_core::{LeaseHandle, Result};

use crate::state::LeaseState;

/// A persisted lease and its lifecycle state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseRecord {
    /// Process group the record describes.
    pub handle: LeaseHandle,
    /// Last persisted lifecycle state.
    pub state: LeaseState,
}

/// Durable storage for lease records.
pub trait LeaseStore {
    /// Inserts `record`, replacing any record with the same lease ID.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be written.
    fn upsert(&mut self, record: &LeaseRecord) -> Result<()>;

    /// Returns every persisted record.
    ///
    /// # Errors
    ///
    /// Returns an error when the records cannot be read.
    fn list(&self) -> Result<Vec<LeaseRecord>>;

    /// Deletes the record with the given lease ID, if it exists.
    ///
    /// # Errors
    ///
    /// Returns an error when the record cannot be deleted.
    fn remove(&mut self, lease_id: &str) -> Result<()>;
}
