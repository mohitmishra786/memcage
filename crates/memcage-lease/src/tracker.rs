//! Finds every process that belongs to a lease, including those that left its
//! process group.
//!
//! A process can leave its group with `setsid` or `setpgid`. The tracker keeps
//! following such a process because it remembers its parent. A process that
//! leaves the group *and* loses its parent between two observations is missed;
//! no interface available to an unprivileged macOS process closes that window.

use std::collections::HashMap;

use crate::process::{ProcessId, ProcessInfo};

/// Set of live processes that descend from a lease's leader.
#[derive(Debug, Clone, Default)]
pub struct Tracker {
    pgid: i32,
    known: HashMap<i32, u64>,
}

impl Tracker {
    /// Starts tracking the group `pgid` from processes known to belong to it.
    #[must_use]
    pub fn new(pgid: i32, roots: impl IntoIterator<Item = ProcessId>) -> Self {
        Self {
            pgid,
            known: roots.into_iter().map(|id| (id.pid, id.started)).collect(),
        }
    }

    /// Updates the set from a process table and reports whether it changed.
    ///
    /// The caller must be sure that the group ID was not reused since the last
    /// update: the group's leader is unreaped, or a known member is still in it.
    pub fn observe(&mut self, table: &[ProcessInfo]) -> bool {
        let previous = std::mem::take(&mut self.known);
        let mut children: HashMap<i32, Vec<&ProcessInfo>> = HashMap::new();
        let mut pending = Vec::new();
        for entry in table {
            children.entry(entry.parent).or_default().push(entry);
            let id = entry.id;
            if entry.pgid == self.pgid || previous.get(&id.pid) == Some(&id.started) {
                pending.push(id);
            }
        }
        while let Some(id) = pending.pop() {
            if self.known.insert(id.pid, id.started).is_some() {
                continue;
            }
            // A child cannot be older than its parent, unless the ID of the
            // parent was reused.
            let own = children.get(&id.pid).into_iter().flatten();
            pending.extend(
                own.map(|child| child.id)
                    .filter(|child| child.started >= id.started && child.pid != id.pid),
            );
        }
        self.known != previous
    }

    /// Live processes found by the last update, in ascending order.
    #[must_use]
    pub fn members(&self) -> Vec<ProcessId> {
        let mut members: Vec<_> = self
            .known
            .iter()
            .map(|(&pid, &started)| ProcessId { pid, started })
            .collect();
        members.sort_unstable();
        members
    }

    /// Number of live processes found by the last update.
    #[must_use]
    pub fn len(&self) -> usize {
        self.known.len()
    }

    /// Reports whether the last update found no live process.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.known.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn entry(pid: i32, started: u64, parent: i32, pgid: i32) -> ProcessInfo {
        ProcessInfo {
            id: ProcessId { pid, started },
            parent,
            pgid,
        }
    }

    fn pids(tracker: &Tracker) -> Vec<i32> {
        tracker.members().iter().map(|id| id.pid).collect()
    }

    fn tracker() -> Tracker {
        Tracker::new(
            10,
            [ProcessId {
                pid: 10,
                started: 5,
            }],
        )
    }

    #[test]
    fn follows_descendants_out_of_the_group() {
        let mut tracker = tracker();
        assert!(tracker.observe(&[
            entry(1, 0, 0, 1),
            entry(10, 5, 1, 10),
            entry(11, 6, 10, 10),
            entry(12, 7, 11, 12),
            entry(13, 8, 12, 12),
            entry(99, 6, 1, 99),
        ]));
        assert_eq!(pids(&tracker), [10, 11, 12, 13]);

        // The parent of 12 exits, and 12 is adopted by the init process.
        tracker.observe(&[
            entry(1, 0, 0, 1),
            entry(10, 5, 1, 10),
            entry(12, 7, 1, 12),
            entry(13, 8, 12, 12),
        ]);
        assert_eq!(pids(&tracker), [10, 12, 13]);
    }

    #[test]
    fn a_reused_process_id_is_not_followed() {
        let mut tracker = tracker();
        tracker.observe(&[entry(10, 5, 1, 10), entry(12, 7, 10, 12)]);
        tracker.observe(&[entry(10, 5, 1, 10), entry(12, 9, 1, 12)]);
        assert_eq!(pids(&tracker), [10]);
    }

    #[test]
    fn older_processes_are_not_children() {
        let mut tracker = tracker();
        tracker.observe(&[entry(10, 5, 1, 10), entry(20, 4, 10, 20)]);
        assert_eq!(pids(&tracker), [10]);
    }

    #[test]
    fn reports_changes() {
        let mut tracker = tracker();
        let table = [entry(10, 5, 1, 10)];
        assert!(!tracker.observe(&table));
        assert!(tracker.observe(&[]));
        assert!(tracker.is_empty());
        assert_eq!(tracker.len(), 0);
    }
}
