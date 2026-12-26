//! Idle TTL expiry and startup orphan sweeping.

use std::time::Duration;

use memcage_core::{MemcageError, MemoryBudget, Result};

use crate::store::LeaseStore;

/// Reports whether a lease idle for `idle_for` has used up its idle TTL.
#[must_use]
pub fn is_expired(budget: &MemoryBudget, idle_for: Duration) -> bool {
    idle_for >= Duration::from_secs(budget.idle_ttl_secs)
}

/// Reaps leases left behind by a previous run and returns how many there were.
///
/// # Errors
///
/// Currently always returns [`MemcageError::NotImplemented`].
pub fn sweep_orphans(_store: &mut dyn LeaseStore) -> Result<usize> {
    Err(MemcageError::NotImplemented("orphan sweep"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expires_exactly_at_ttl() {
        let budget = MemoryBudget {
            soft_limit_mb: 1,
            hard_limit_mb: 2,
            idle_ttl_secs: 60,
        };
        assert!(!is_expired(&budget, Duration::from_millis(59_999)));
        assert!(is_expired(&budget, Duration::from_secs(60)));
    }
}
