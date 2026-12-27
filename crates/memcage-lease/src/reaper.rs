//! Idle TTL expiry and startup orphan sweeping.

use std::collections::HashMap;
use std::time::Duration;

use memcage_core::{MemoryBudget, Result};

use crate::process::{self, ProcessId, ProcessInfo};
use crate::process_group::terminate_group;
use crate::store::{LeaseRecord, LeaseStore};
use crate::tracker::Tracker;

/// Reports whether a lease idle for `idle_for` has used up its idle TTL.
///
/// A TTL of zero never expires.
#[must_use]
pub fn is_expired(budget: &MemoryBudget, idle_for: Duration) -> bool {
    budget.idle_ttl_secs != 0 && idle_for >= Duration::from_secs(budget.idle_ttl_secs)
}

/// Measures how long a set of processes has used no CPU time at all.
#[derive(Debug, Clone, Default)]
pub struct IdleTracker {
    usage: HashMap<ProcessId, u64>,
    idle_since: Option<Duration>,
}

impl IdleTracker {
    /// Records the CPU time of every member at time `now` and returns how long
    /// the set has been idle. Members that started or exited count as activity.
    ///
    /// `now` is the time since an arbitrary fixed point and must not decrease.
    pub fn record(
        &mut self,
        now: Duration,
        usage: impl IntoIterator<Item = (ProcessId, u64)>,
    ) -> Duration {
        let usage: HashMap<_, _> = usage.into_iter().collect();
        if usage != self.usage {
            self.usage = usage;
            self.idle_since = Some(now);
        }
        now.saturating_sub(*self.idle_since.get_or_insert(now))
    }

    /// Starts counting from zero again.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Decision about a persisted lease.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The supervisor is running and takes care of the lease.
    Supervised,
    /// No process of the lease is left. Only the record remains.
    Gone,
    /// The supervisor is gone, but these confirmed processes still run.
    Orphaned(Vec<ProcessId>),
    /// The process group exists, but none of its processes were recorded, so
    /// the group may belong to somebody else.
    Unverified {
        /// Number of live processes in the group.
        processes: usize,
    },
}

/// Decides what to do about `record`, given the current boot and process table.
#[must_use]
pub fn classify(record: &LeaseRecord, boot_id: &str, table: &[ProcessInfo]) -> Verdict {
    if record.boot_id != boot_id {
        return Verdict::Gone;
    }
    let is_live = |id: ProcessId| table.iter().any(|entry| entry.id == id);
    if is_live(record.owner) {
        return Verdict::Supervised;
    }
    let confirmed: Vec<_> = record
        .members
        .iter()
        .copied()
        .filter(|&member| is_live(member))
        .collect();
    let in_group = table
        .iter()
        .filter(|entry| entry.pgid == record.handle.pgid)
        .count();
    if !confirmed.is_empty() {
        Verdict::Orphaned(confirmed)
    } else if in_group > 0 {
        Verdict::Unverified {
            processes: in_group,
        }
    } else {
        Verdict::Gone
    }
}

/// What a sweep found, as lease IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Leases whose processes were terminated.
    pub reaped: Vec<String>,
    /// Leases whose processes had already exited.
    pub gone: Vec<String>,
    /// Leases left alone because their processes could not be confirmed.
    pub unverified: Vec<String>,
    /// Leases that still have a supervisor.
    pub supervised: Vec<String>,
}

/// Terminates processes left behind by supervisors that are gone, and deletes
/// their records. With `dry_run`, only reports what it would do.
///
/// # Errors
///
/// Returns an error when the process table or the store cannot be used, or when
/// processes survive termination.
pub fn sweep_orphans(
    store: &mut dyn LeaseStore,
    grace: Duration,
    dry_run: bool,
) -> Result<SweepReport> {
    let mut report = SweepReport::default();
    let records = store.list()?;
    if records.is_empty() {
        return Ok(report);
    }
    let boot_id = process::boot_id()?;
    for record in records {
        // Read again for every lease, because termination takes time.
        let table = process::snapshot()?;
        let id = record.handle.lease_id.clone();
        let list = match classify(&record, &boot_id, &table) {
            Verdict::Supervised => &mut report.supervised,
            Verdict::Unverified { .. } => &mut report.unverified,
            Verdict::Gone => {
                if !dry_run {
                    store.remove(&id)?;
                }
                &mut report.gone
            }
            Verdict::Orphaned(confirmed) => {
                if !dry_run {
                    terminate_confirmed(&record, &confirmed, &table, grace)?;
                    store.remove(&id)?;
                }
                &mut report.reaped
            }
        };
        list.push(id);
    }
    Ok(report)
}

/// Result of [`terminate_record`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Termination {
    /// The recorded processes were terminated.
    Terminated,
    /// None of them was alive any more.
    Gone,
    /// Nothing was signalled: the process group exists, but none of its
    /// processes was recorded.
    Unverified {
        /// Number of live processes in the group.
        processes: usize,
    },
}

/// Terminates the recorded processes of a lease from outside its supervisor.
///
/// # Errors
///
/// Returns an error when the process table cannot be read or processes survive.
pub fn terminate_record(record: &LeaseRecord, grace: Duration) -> Result<Termination> {
    let table = process::snapshot()?;
    let mut unowned = record.clone();
    // The supervisor may be alive: it notices that the leader exited.
    unowned.owner = ProcessId { pid: 0, started: 0 };
    match classify(&unowned, &process::boot_id()?, &table) {
        Verdict::Orphaned(confirmed) => {
            terminate_confirmed(record, &confirmed, &table, grace)?;
            Ok(Termination::Terminated)
        }
        Verdict::Unverified { processes } => Ok(Termination::Unverified { processes }),
        // Without an owner, no lease is supervised.
        Verdict::Gone | Verdict::Supervised => Ok(Termination::Gone),
    }
}

fn terminate_confirmed(
    record: &LeaseRecord,
    confirmed: &[ProcessId],
    table: &[ProcessInfo],
    grace: Duration,
) -> Result<()> {
    let pgid = record.handle.pgid;
    // A group ID is not reused while the group exists, so one confirmed member
    // inside the group proves that the group is still the recorded one.
    let group_confirmed = table
        .iter()
        .any(|entry| entry.pgid == pgid && confirmed.contains(&entry.id));
    let group = group_confirmed.then_some(pgid);
    let mut tracker = Tracker::unreserved(group, confirmed.iter().copied());
    tracker.observe(table);
    terminate_group(pgid, &mut tracker, grace)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::LeaseState;
    use memcage_core::LeaseHandle;

    const fn id(pid: i32, started: u64) -> ProcessId {
        ProcessId { pid, started }
    }

    const fn entry(pid: i32, started: u64, parent: i32, pgid: i32) -> ProcessInfo {
        ProcessInfo {
            id: id(pid, started),
            parent,
            pgid,
        }
    }

    fn record() -> LeaseRecord {
        LeaseRecord {
            handle: LeaseHandle {
                lease_id: "a".to_owned(),
                pgid: 50,
                pid: 50,
            },
            state: LeaseState::Active,
            budget: MemoryBudget::with_hard_limit(10, 60),
            boot_id: "now".to_owned(),
            owner: id(40, 1),
            members: vec![id(50, 2), id(51, 3)],
            command: String::new(),
            created_at: 0,
        }
    }

    #[test]
    fn expires_exactly_at_ttl() {
        let mut budget = MemoryBudget::with_hard_limit(10, 60);
        assert!(!is_expired(&budget, Duration::from_millis(59_999)));
        assert!(is_expired(&budget, Duration::from_secs(60)));
        budget.idle_ttl_secs = 0;
        assert!(!is_expired(&budget, Duration::MAX));
    }

    #[test]
    fn idle_time_restarts_with_any_activity() {
        let at = Duration::from_secs;
        let mut idle = IdleTracker::default();
        assert_eq!(idle.record(at(10), [(id(1, 1), 5)]), at(0));
        assert_eq!(idle.record(at(14), [(id(1, 1), 5)]), at(4));
        // CPU time used.
        assert_eq!(idle.record(at(15), [(id(1, 1), 6)]), at(0));
        // A process started, then exited.
        assert_eq!(idle.record(at(16), [(id(1, 1), 6), (id(2, 1), 0)]), at(0));
        assert_eq!(idle.record(at(17), [(id(1, 1), 6)]), at(0));
        assert_eq!(idle.record(at(30), [(id(1, 1), 6)]), at(13));
        idle.reset();
        assert_eq!(idle.record(at(31), [(id(1, 1), 6)]), at(0));
    }

    #[test]
    fn a_live_supervisor_keeps_its_lease() {
        let table = [entry(40, 1, 1, 40), entry(50, 2, 40, 50)];
        assert_eq!(classify(&record(), "now", &table), Verdict::Supervised);
    }

    #[test]
    fn a_reused_supervisor_id_does_not_count() {
        let table = [entry(40, 9, 1, 40), entry(50, 2, 1, 50)];
        assert_eq!(
            classify(&record(), "now", &table),
            Verdict::Orphaned(vec![id(50, 2)])
        );
    }

    #[test]
    fn members_survive_their_leader() {
        let table = [entry(51, 3, 1, 50)];
        assert_eq!(
            classify(&record(), "now", &table),
            Verdict::Orphaned(vec![id(51, 3)])
        );
    }

    #[test]
    fn unknown_processes_in_the_group_are_left_alone() {
        let table = [entry(52, 9, 1, 50), entry(51, 8, 1, 50)];
        assert_eq!(
            classify(&record(), "now", &table),
            Verdict::Unverified { processes: 2 }
        );
    }

    #[test]
    fn nothing_survives_a_reboot() {
        let table = [entry(50, 2, 1, 50)];
        assert_eq!(classify(&record(), "later", &table), Verdict::Gone);
        assert_eq!(classify(&record(), "now", &[]), Verdict::Gone);
    }
}
