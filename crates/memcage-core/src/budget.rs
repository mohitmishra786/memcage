use serde::{Deserialize, Serialize};

use crate::{MemcageError, Result};

/// Physical memory class of the host machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MachineProfile {
    /// 8 GB of unified memory.
    Ram8Gb,
    /// 16 GB of unified memory; the primary design target.
    Ram16Gb,
    /// 32 GB of unified memory.
    Ram32Gb,
    /// Any other memory size.
    Custom {
        /// Total physical memory in MiB.
        total_mb: u64,
    },
}

impl MachineProfile {
    /// Total physical memory in MiB.
    #[must_use]
    pub const fn total_mb(self) -> u64 {
        match self {
            Self::Ram8Gb => 8 * 1024,
            Self::Ram16Gb => 16 * 1024,
            Self::Ram32Gb => 32 * 1024,
            Self::Custom { total_mb } => total_mb,
        }
    }

    /// Selects the profile for a machine with `total_mb` MiB of memory.
    #[must_use]
    pub const fn from_total_mb(total_mb: u64) -> Self {
        match total_mb {
            8_192 => Self::Ram8Gb,
            16_384 => Self::Ram16Gb,
            32_768 => Self::Ram32Gb,
            _ => Self::Custom { total_mb },
        }
    }

    /// Budget used when the caller sets no limits: a hard limit of half the
    /// physical memory, a soft limit at 80 % of that, and 30 idle minutes.
    #[must_use]
    pub const fn default_budget(self) -> MemoryBudget {
        MemoryBudget::with_hard_limit(self.total_mb() / 2, 30 * 60)
    }
}

/// Memory and idle-time limits applied to one lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryBudget {
    /// Footprint in MiB at which the supervisor is notified.
    pub soft_limit_mb: u64,
    /// Footprint in MiB at which the process group is terminated.
    pub hard_limit_mb: u64,
    /// Seconds a lease may stay idle before it is reaped; zero disables this.
    pub idle_ttl_secs: u64,
}

impl MemoryBudget {
    /// Creates a budget whose soft limit is 80 % of `hard_limit_mb`.
    #[must_use]
    pub const fn with_hard_limit(hard_limit_mb: u64, idle_ttl_secs: u64) -> Self {
        let fifth = hard_limit_mb / 5;
        Self {
            soft_limit_mb: hard_limit_mb - fifth,
            hard_limit_mb,
            idle_ttl_secs,
        }
    }

    /// Checks that the limits are non-zero, ordered, and fit on `machine`.
    ///
    /// # Errors
    ///
    /// Returns [`MemcageError::InvalidBudget`] when any of those checks fail.
    pub fn validate(&self, machine: MachineProfile) -> Result<()> {
        let reason = if self.soft_limit_mb == 0 {
            "soft limit must be greater than zero".to_owned()
        } else if self.soft_limit_mb > self.hard_limit_mb {
            format!(
                "soft limit ({} MiB) exceeds hard limit ({} MiB)",
                self.soft_limit_mb, self.hard_limit_mb
            )
        } else if self.hard_limit_mb > machine.total_mb() {
            format!(
                "hard limit ({} MiB) exceeds physical memory ({} MiB)",
                self.hard_limit_mb,
                machine.total_mb()
            )
        } else {
            return Ok(());
        };
        Err(MemcageError::InvalidBudget(reason))
    }

    /// Classifies a measured footprint against the limits.
    #[must_use]
    pub const fn status(&self, footprint_mb: u64) -> BudgetStatus {
        if footprint_mb >= self.hard_limit_mb {
            BudgetStatus::HardLimit
        } else if footprint_mb >= self.soft_limit_mb {
            BudgetStatus::SoftLimit
        } else {
            BudgetStatus::Within
        }
    }
}

/// Position of a measured footprint relative to a [`MemoryBudget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetStatus {
    /// Below the soft limit.
    Within,
    /// At or above the soft limit, below the hard limit.
    SoftLimit,
    /// At or above the hard limit.
    HardLimit,
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn budget(soft_limit_mb: u64, hard_limit_mb: u64) -> MemoryBudget {
        MemoryBudget {
            soft_limit_mb,
            hard_limit_mb,
            idle_ttl_secs: 300,
        }
    }

    #[test]
    fn profiles_report_total_memory() {
        assert_eq!(MachineProfile::Ram16Gb.total_mb(), 16_384);
        assert_eq!(
            MachineProfile::Custom { total_mb: 24_576 }.total_mb(),
            24_576
        );
    }

    #[test]
    fn default_budgets_are_valid_on_their_machine() {
        for total_mb in [8_192, 16_384, 32_768, 49_152] {
            let machine = MachineProfile::from_total_mb(total_mb);
            assert_eq!(machine.total_mb(), total_mb);
            machine.default_budget().validate(machine).unwrap();
        }
        let default = MachineProfile::Ram16Gb.default_budget();
        assert_eq!((default.soft_limit_mb, default.hard_limit_mb), (6554, 8192));
    }

    #[test]
    fn validation_accepts_ordered_limits_that_fit() {
        assert!(budget(4096, 6144).validate(MachineProfile::Ram16Gb).is_ok());
        assert!(budget(8192, 8192).validate(MachineProfile::Ram8Gb).is_ok());
    }

    #[test]
    fn validation_rejects_zero_inverted_and_oversized_limits() {
        for bad in [budget(0, 1024), budget(2048, 1024), budget(4096, 16_384)] {
            assert!(matches!(
                bad.validate(MachineProfile::Ram8Gb),
                Err(MemcageError::InvalidBudget(_))
            ));
        }
    }

    #[test]
    fn limits_are_inclusive() {
        let b = budget(100, 200);
        assert_eq!(b.status(99), BudgetStatus::Within);
        assert_eq!(b.status(100), BudgetStatus::SoftLimit);
        assert_eq!(b.status(199), BudgetStatus::SoftLimit);
        assert_eq!(b.status(200), BudgetStatus::HardLimit);
    }
}
