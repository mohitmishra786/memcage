//! Combines limits from the command line, saved defaults, and the machine.

use std::str::FromStr;
use std::time::Duration;

use memcage_core::{MachineProfile, MemcageError, MemoryBudget, Result};
use memcage_lease::process_group::DEFAULT_GRACE;
use memcage_lease::store::SqliteStore;
use memcage_watchdog::engine::EngineConfig;

use crate::args::{ActionArgs, LimitArgs};

/// Limits and actions for one command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub machine: MachineProfile,
    pub budget: MemoryBudget,
    pub engine: EngineConfig,
    pub grace: Duration,
}

/// Names under which defaults are saved.
mod name {
    pub const MACHINE_MB: &str = "machine_mb";
    pub const HARD_LIMIT_MB: &str = "hard_limit_mb";
    pub const SOFT_LIMIT_MB: &str = "soft_limit_mb";
    pub const IDLE_TTL_SECS: &str = "idle_ttl_secs";
    pub const GRACE_MS: &str = "grace_ms";
    pub const ON_HARD_LIMIT: &str = "on_hard_limit";
    pub const ON_CRITICAL_PRESSURE: &str = "on_critical_pressure";
    pub const CACHE_MAX_BYTES: &str = "cache_max_bytes";
}

/// Reads a saved default.
fn saved<T: FromStr>(store: &SqliteStore, name: &str) -> Result<Option<T>> {
    let Some(text) = store.setting(name)? else {
        return Ok(None);
    };
    text.parse()
        .map(Some)
        .map_err(|_| MemcageError::Storage(format!("saved default {name} is damaged: {text:?}")))
}

/// Size that the shared caches are trimmed to, if one was saved.
pub fn saved_cache_cap(store: &SqliteStore) -> Result<Option<u64>> {
    saved(store, name::CACHE_MAX_BYTES)
}

/// Resolves the limits for a new command. A value from the command line
/// precedes a saved one, which precedes one derived from the machine.
pub fn resolve(
    limits: &LimitArgs,
    actions: &ActionArgs,
    machine: Option<MachineProfile>,
    store: &SqliteStore,
) -> Result<Limits> {
    let machine = match machine {
        Some(machine) => machine,
        None => match saved(store, name::MACHINE_MB)? {
            Some(total_mb) => MachineProfile::from_total_mb(total_mb),
            None => detect_machine()?,
        },
    };
    let default = machine.default_budget();
    let hard = match limits.mem {
        Some(hard) => hard,
        None => saved(store, name::HARD_LIMIT_MB)?.unwrap_or(default.hard_limit_mb),
    };
    let mut budget = MemoryBudget::with_hard_limit(hard, default.idle_ttl_secs);
    if let Some(soft) = limits.soft_mem {
        budget.soft_limit_mb = soft;
    } else if limits.mem.is_none()
        // Belongs to the saved hard limit, not to one from the command line.
        && let Some(soft) = saved(store, name::SOFT_LIMIT_MB)?
    {
        budget.soft_limit_mb = soft;
    }
    if let Some(ttl) = limits.idle_ttl {
        budget.idle_ttl_secs = ttl_secs(ttl);
    } else if let Some(ttl) = saved(store, name::IDLE_TTL_SECS)? {
        budget.idle_ttl_secs = ttl;
    }
    budget.validate(machine)?;

    let mut engine = EngineConfig::default();
    if let Some(action) = actions.on_hard_limit.map_or_else(
        || saved(store, name::ON_HARD_LIMIT),
        |action| Ok(Some(action)),
    )? {
        engine.on_hard_limit = action;
    }
    if let Some(action) = actions.on_critical_pressure.map_or_else(
        || saved(store, name::ON_CRITICAL_PRESSURE),
        |action| Ok(Some(action)),
    )? {
        engine.on_critical_pressure = action;
    }
    let grace = match actions.grace {
        Some(grace) => grace,
        None => saved(store, name::GRACE_MS)?.map_or(DEFAULT_GRACE, Duration::from_millis),
    };
    Ok(Limits {
        machine,
        budget,
        engine,
        grace,
    })
}

/// Applies the limits given on the command line to the budget of a lease.
pub fn change(budget: MemoryBudget, limits: &LimitArgs) -> Result<MemoryBudget> {
    let mut changed = budget;
    if let Some(hard) = limits.mem {
        let ttl = budget.idle_ttl_secs;
        changed = MemoryBudget::with_hard_limit(hard, ttl);
    }
    if let Some(soft) = limits.soft_mem {
        changed.soft_limit_mb = soft;
    }
    if let Some(ttl) = limits.idle_ttl {
        changed.idle_ttl_secs = ttl_secs(ttl);
    }
    if limits.mem.is_none() && limits.soft_mem.is_none() && limits.idle_ttl.is_none() {
        return Err(MemcageError::InvalidOption(
            "--lease needs at least one of --mem, --soft-mem, and --idle-ttl".to_owned(),
        ));
    }
    changed.validate(detect_machine()?)?;
    Ok(changed)
}

/// Saves the values given on the command line as defaults. The combination of
/// old and new defaults must be valid. Returns the resulting limits.
pub fn save_defaults(
    limits: &LimitArgs,
    actions: &ActionArgs,
    machine: Option<MachineProfile>,
    cache_max_bytes: Option<u64>,
    store: &mut SqliteStore,
) -> Result<Limits> {
    let resolved = resolve(limits, actions, machine, store)?;
    let mut settings = Vec::new();
    let mut set = |name, value: Option<String>| settings.extend(value.map(|value| (name, value)));
    set(
        name::MACHINE_MB,
        machine.map(|machine| machine.total_mb().to_string()),
    );
    if limits.mem.is_some() || limits.soft_mem.is_some() {
        let budget = resolved.budget;
        set(name::HARD_LIMIT_MB, Some(budget.hard_limit_mb.to_string()));
        set(name::SOFT_LIMIT_MB, Some(budget.soft_limit_mb.to_string()));
    }
    set(
        name::IDLE_TTL_SECS,
        limits.idle_ttl.map(|ttl| ttl_secs(ttl).to_string()),
    );
    set(
        name::GRACE_MS,
        actions.grace.map(|grace| grace.as_millis().to_string()),
    );
    set(
        name::ON_HARD_LIMIT,
        actions.on_hard_limit.map(|action| action.to_string()),
    );
    set(
        name::ON_CRITICAL_PRESSURE,
        actions
            .on_critical_pressure
            .map(|action| action.to_string()),
    );
    set(
        name::CACHE_MAX_BYTES,
        cache_max_bytes.map(|bytes| bytes.to_string()),
    );
    store.save_settings(&settings)?;
    Ok(resolved)
}

/// Rounds up, because zero would disable the TTL.
fn ttl_secs(ttl: Duration) -> u64 {
    ttl.as_secs() + u64::from(ttl.subsec_nanos() > 0)
}

/// Reads the size of the physical memory.
fn detect_machine() -> Result<MachineProfile> {
    let read = |setting| {
        // SAFETY: `sysconf` has no preconditions.
        let value = unsafe { libc::sysconf(setting) };
        u64::try_from(value).ok().filter(|&value| value > 0)
    };
    let pages = read(libc::_SC_PHYS_PAGES);
    let page_size = read(libc::_SC_PAGESIZE);
    pages
        .zip(page_size)
        .map(|(pages, size)| MachineProfile::from_total_mb(pages.saturating_mul(size) >> 20))
        .ok_or_else(|| std::io::Error::other("cannot detect the size of the memory").into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use memcage_core::{CriticalPressureAction, HardLimitAction};

    const MACHINE: Option<MachineProfile> = Some(MachineProfile::Ram16Gb);

    fn store() -> SqliteStore {
        SqliteStore::open_in_memory().unwrap()
    }

    fn mem(hard: u64) -> LimitArgs {
        LimitArgs {
            mem: Some(hard),
            ..LimitArgs::default()
        }
    }

    #[test]
    fn the_machine_decides_without_other_limits() {
        let (limits, actions) = (LimitArgs::default(), ActionArgs::default());
        let resolved = resolve(&limits, &actions, MACHINE, &store()).unwrap();
        assert_eq!(resolved.budget, MachineProfile::Ram16Gb.default_budget());
        assert_eq!(resolved.engine, EngineConfig::default());
        assert_eq!(resolved.grace, DEFAULT_GRACE);
        let detected = resolve(&limits, &actions, None, &store()).unwrap();
        assert!(detected.machine.total_mb() > 256);
    }

    #[test]
    fn the_command_line_precedes_saved_defaults() {
        let mut store = store();
        let actions = ActionArgs {
            grace: Some(Duration::from_millis(250)),
            on_hard_limit: Some(HardLimitAction::Stop),
            on_critical_pressure: Some(CriticalPressureAction::Kill),
        };
        let defaults = LimitArgs {
            soft_mem: Some(1000),
            idle_ttl: Some(Duration::from_millis(1500)),
            ..mem(4000)
        };
        let small = Some(MachineProfile::Ram8Gb);
        save_defaults(&defaults, &actions, small, Some(7), &mut store).unwrap();
        assert_eq!(saved_cache_cap(&store).unwrap(), Some(7));

        let none = (LimitArgs::default(), ActionArgs::default());
        let resolved = resolve(&none.0, &none.1, None, &store).unwrap();
        let budget = MemoryBudget {
            soft_limit_mb: 1000,
            hard_limit_mb: 4000,
            idle_ttl_secs: 2,
        };
        assert_eq!(resolved.machine, MachineProfile::Ram8Gb);
        assert_eq!(resolved.budget, budget);
        assert_eq!(resolved.engine.on_hard_limit, HardLimitAction::Stop);
        assert_eq!(resolved.grace, Duration::from_millis(250));

        let resolved = resolve(&mem(2000), &none.1, None, &store).unwrap();
        assert_eq!(resolved.budget, MemoryBudget::with_hard_limit(2000, 2));
        // Saving one value keeps the others.
        save_defaults(&mem(3000), &none.1, None, None, &mut store).unwrap();
        let resolved = resolve(&none.0, &none.1, None, &store).unwrap();
        assert_eq!(resolved.budget, MemoryBudget::with_hard_limit(3000, 2));
        assert_eq!(saved_cache_cap(&store).unwrap(), Some(7));
    }

    #[test]
    fn invalid_limits_are_neither_used_nor_saved() {
        let mut store = store();
        let actions = ActionArgs::default();
        let small = Some(MachineProfile::Ram8Gb);
        assert!(resolve(&mem(9000), &actions, small, &store).is_err());
        assert!(save_defaults(&mem(9000), &actions, small, None, &mut store).is_err());
        assert_eq!(store.setting(name::HARD_LIMIT_MB).unwrap(), None);
    }

    #[test]
    fn a_lease_keeps_what_was_not_given() {
        let budget = MemoryBudget::with_hard_limit(100, 60);
        let changed = change(budget, &mem(200)).unwrap();
        assert_eq!(changed, MemoryBudget::with_hard_limit(200, 60));
        let ttl = LimitArgs {
            idle_ttl: Some(Duration::ZERO),
            ..LimitArgs::default()
        };
        let changed = change(budget, &ttl).unwrap();
        assert_eq!(changed, MemoryBudget::with_hard_limit(100, 0));
        assert!(change(budget, &LimitArgs::default()).is_err());
    }
}
