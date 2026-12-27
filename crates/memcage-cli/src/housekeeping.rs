//! `memcage ps`, `memcage kill`, and `memcage gc`.

use std::fmt::Write;
use std::time::{SystemTime, UNIX_EPOCH};

use memcage_cache::lru::{self, DEFAULT_CAP_BYTES};
use memcage_cache::mount::CacheRoot;
use memcage_core::{MemcageError, Result};
use memcage_lease::process;
use memcage_lease::process_group::DEFAULT_GRACE;
use memcage_lease::reaper::{Termination, Verdict, classify, sweep_orphans, terminate_record};
use memcage_lease::store::{LeaseRecord, LeaseStore, StateDir};
use memcage_watchdog::footprint;

use crate::args::{GcArgs, KillArgs};
use crate::units::{format_age, format_bytes, format_mb};
use crate::{limits, print};

/// Lists every recorded lease.
pub fn ps() -> Result<u8> {
    let store = StateDir::open(StateDir::default_path()?)?.store()?;
    let boot_id = process::boot_id()?;
    let table = process::snapshot()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());

    let mut rows = vec![
        [
            "LEASE", "STATE", "PGID", "PROCS", "MEMORY", "LIMIT", "AGE", "COMMAND",
        ]
        .map(str::to_owned),
    ];
    for record in store.list()? {
        let state = match classify(&record, &boot_id, &table) {
            Verdict::Supervised => record.state.as_str(),
            Verdict::Orphaned(_) => "orphaned",
            Verdict::Unverified { .. } => "unverified",
            Verdict::Gone => "gone",
        };
        let alive: Vec<_> = record
            .members
            .iter()
            .copied()
            .filter(|member| table.iter().any(|entry| entry.id == *member))
            .collect();
        rows.push([
            record.handle.lease_id,
            state.to_owned(),
            record.handle.pgid.to_string(),
            alive.len().to_string(),
            footprint::of_processes(&alive).map_or_else(|_| "-".to_owned(), format_bytes),
            format_mb(record.budget.hard_limit_mb),
            format_age(now.saturating_sub(record.created_at)),
            record.command,
        ]);
    }
    print(&align(&rows))?;
    Ok(0)
}

/// Pads all columns but the last to the same width.
fn align<const N: usize>(rows: &[[String; N]]) -> String {
    let width = |column: usize| {
        let widths = rows.iter().map(|row| row[column].chars().count());
        widths.max().unwrap_or(0)
    };
    let widths: Vec<_> = (0..N).map(width).collect();
    let mut text = String::new();
    for row in rows {
        for (column, cell) in row.iter().enumerate() {
            if column + 1 == N {
                text.push_str(cell);
            } else {
                let _ = write!(text, "{cell:<width$}  ", width = widths[column]);
            }
        }
        text.push('\n');
    }
    text
}

/// Terminates leases by ID, or all of them.
pub fn kill(args: &KillArgs) -> Result<u8> {
    let state = StateDir::open(StateDir::default_path()?)?;
    let mut store = state.store()?;
    let grace = args.grace.unwrap_or(DEFAULT_GRACE);
    let records: Vec<LeaseRecord> = if args.all {
        store.list()?
    } else {
        // Checked before anything is terminated.
        args.leases
            .iter()
            .map(|id| {
                store
                    .get(id)?
                    .ok_or_else(|| MemcageError::LeaseNotFound(id.clone()))
            })
            .collect::<Result<_>>()?
    };
    let mut code = 0;
    for record in records {
        let id = &record.handle.lease_id;
        match terminate_record(&record, grace)? {
            Termination::Terminated => print(&format!("terminated {id}\n"))?,
            Termination::Gone => {}
            Termination::Unverified { processes } => {
                eprintln!(
                    "memcage: left {id} alone: process group {} has {processes} processes, but \
                     none of them was recorded, so it may belong to another program",
                    record.handle.pgid
                );
                code = 1;
                continue;
            }
        }
        // A supervisor that is still running has already done this.
        store.remove(id)?;
    }
    state.sweep_scratch(&lease_ids(&store)?, false)?;
    Ok(code)
}

/// Cleans up after crashes and trims the shared caches.
pub fn gc(args: &GcArgs) -> Result<u8> {
    let state = StateDir::open(StateDir::default_path()?)?;
    let mut store = state.store()?;
    let leases = sweep_orphans(&mut store, DEFAULT_GRACE, args.dry_run)?;
    let mut keep = lease_ids(&store)?;
    if args.dry_run {
        // These records would be gone by now.
        keep.retain(|id| !leases.reaped.contains(id) && !leases.gone.contains(id));
    }
    let scratch = state.sweep_scratch(&keep, args.dry_run)?;
    let cap = match args.max_bytes {
        Some(cap) => cap,
        None => limits::saved_cache_cap(&store)?.unwrap_or(DEFAULT_CAP_BYTES),
    };
    let root = CacheRoot::open(&CacheRoot::default_path()?)?;
    let caches = lru::sweep(&root, cap, args.dry_run)?;

    let mut text = String::new();
    let verb = |past: &'static str, conditional: &'static str| {
        if args.dry_run { conditional } else { past }
    };
    for id in &leases.reaped {
        let verb = verb("terminated", "would terminate");
        let _ = writeln!(text, "{verb} orphaned lease {id}");
    }
    for id in &leases.unverified {
        let _ = writeln!(
            text,
            "left lease {id} alone: none of the processes in its group was recorded"
        );
    }
    for id in &scratch {
        let verb = verb("deleted", "would delete");
        let _ = writeln!(text, "{verb} scratch directory of lease {id}");
    }
    for entry in &caches.evicted {
        let _ = writeln!(
            text,
            "{} {} ({})",
            verb("evicted", "would evict"),
            entry.path.display(),
            format_bytes(entry.size_bytes)
        );
    }
    let remaining = caches.total_bytes.saturating_sub(caches.freed_bytes());
    let _ = writeln!(
        text,
        "shared caches: {} of {}{}",
        format_bytes(remaining),
        format_bytes(cap),
        if remaining > cap {
            ", the rest is in use"
        } else {
            ""
        }
    );
    print(&text)?;
    Ok(0)
}

fn lease_ids(store: &impl LeaseStore) -> Result<Vec<String>> {
    let records = store.list()?.into_iter();
    Ok(records.map(|record| record.handle.lease_id).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_line_up() {
        let rows = [["A", "BBB", "C"], ["AAA", "é", "a longer cell"]];
        let rows = rows.map(|row| row.map(str::to_owned));
        assert_eq!(align(&rows), "A    BBB  C\nAAA  é    a longer cell\n");
    }
}
