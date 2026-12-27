//! Lease lifecycle state machine, independent of storage and platform.

use memcage_core::{MemcageError, Result};

/// Lifecycle state of a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeaseState {
    /// The process group is running and in use.
    Active,
    /// The process group is running but unused; its idle TTL is counting down.
    Idle,
    /// The process group is being terminated.
    Reaping,
    /// The process group is gone. This state is final.
    Released,
}

/// Something that happens to a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeaseEvent {
    /// The lease became unused.
    WentIdle,
    /// The lease was used again.
    Resumed,
    /// Termination was requested by a limit, the idle TTL, or the user.
    ReapRequested,
    /// Every process in the group has exited.
    Exited,
}

impl LeaseState {
    /// Name used in storage and in listings.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Idle => "idle",
            Self::Reaping => "reaping",
            Self::Released => "released",
        }
    }

    /// Parses a name produced by [`LeaseState::as_str`].
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Active, Self::Idle, Self::Reaping, Self::Released]
            .into_iter()
            .find(|state| state.as_str() == name)
    }

    /// Returns the state that follows `self` after `event`.
    ///
    /// # Errors
    ///
    /// Returns [`MemcageError::InvalidLeaseTransition`] when `event` cannot
    /// occur in the current state.
    pub fn apply(self, event: LeaseEvent) -> Result<Self> {
        match (self, event) {
            (Self::Active, LeaseEvent::WentIdle) => Ok(Self::Idle),
            (Self::Idle, LeaseEvent::Resumed) => Ok(Self::Active),
            (Self::Active | Self::Idle, LeaseEvent::ReapRequested) => Ok(Self::Reaping),
            (Self::Active | Self::Idle | Self::Reaping, LeaseEvent::Exited) => Ok(Self::Released),
            (state, event) => Err(MemcageError::InvalidLeaseTransition(format!(
                "{event:?} while {state:?}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_lifecycle() {
        let mut state = LeaseState::Active;
        for (event, expected) in [
            (LeaseEvent::WentIdle, LeaseState::Idle),
            (LeaseEvent::Resumed, LeaseState::Active),
            (LeaseEvent::ReapRequested, LeaseState::Reaping),
            (LeaseEvent::Exited, LeaseState::Released),
        ] {
            state = state.apply(event).unwrap();
            assert_eq!(state, expected);
        }
    }

    #[test]
    fn names_round_trip() {
        for state in [
            LeaseState::Active,
            LeaseState::Idle,
            LeaseState::Reaping,
            LeaseState::Released,
        ] {
            assert_eq!(LeaseState::from_name(state.as_str()), Some(state));
        }
        assert_eq!(LeaseState::from_name("Active"), None);
    }

    #[test]
    fn released_is_final() {
        for event in [
            LeaseEvent::WentIdle,
            LeaseEvent::Resumed,
            LeaseEvent::ReapRequested,
            LeaseEvent::Exited,
        ] {
            assert!(LeaseState::Released.apply(event).is_err());
        }
    }

    #[test]
    fn reaping_cannot_be_undone() {
        assert!(LeaseState::Reaping.apply(LeaseEvent::Resumed).is_err());
    }
}
