//! Pins the interface that existing dependents compile against.
//!
//! Adding a field, a variant, or a required trait method to one of these types
//! breaks dependents, and must make this file fail to compile.

use std::sync::atomic::{AtomicUsize, Ordering};

use memcage_core::{
    BudgetStatus, LeaseHandle, MachineProfile, MemcageError, MemoryBudget, PressureLevel, Result,
    SandboxSpec, SandboxTier, WatchdogCallback,
};

#[derive(Default)]
struct Counter(AtomicUsize);

impl WatchdogCallback for Counter {
    fn on_pressure(&self, _level: PressureLevel) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }

    fn on_soft_limit(&self, _lease: &LeaseHandle) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn struct_literals_need_no_new_fields() {
    let budget = MemoryBudget {
        soft_limit_mb: 1024,
        hard_limit_mb: 2048,
        idle_ttl_secs: 60,
    };
    let spec = SandboxSpec {
        tier: SandboxTier::NativeSeatbelt,
        command: "true".to_owned(),
        args: Vec::new(),
        workdir: "/".into(),
        read_only_paths: Vec::new(),
        read_write_paths: Vec::new(),
        budget,
    };
    assert_eq!(spec.clone(), spec);
}

#[test]
fn matches_need_no_new_variants() {
    let tier = match SandboxTier::MicroVm {
        SandboxTier::NativeSeatbelt => 0,
        SandboxTier::MicroVm => 1,
    };
    let status = match BudgetStatus::HardLimit {
        BudgetStatus::Within => 0,
        BudgetStatus::SoftLimit => 1,
        BudgetStatus::HardLimit => 2,
    };
    let pressure = match PressureLevel::Critical {
        PressureLevel::Normal => 0,
        PressureLevel::Warning => 1,
        PressureLevel::Critical => 2,
    };
    let machine = match (MachineProfile::Custom { total_mb: 3 }) {
        MachineProfile::Ram8Gb | MachineProfile::Ram16Gb | MachineProfile::Ram32Gb => 0,
        MachineProfile::Custom { total_mb } => total_mb,
    };
    assert_eq!((tier, status, pressure, machine), (1, 2, 2, 3));
}

#[test]
fn callbacks_need_no_new_methods() {
    let lease = LeaseHandle {
        lease_id: "a".to_owned(),
        pgid: 2,
        pid: 2,
    };
    let counter = Counter::default();
    let callback: &dyn WatchdogCallback = &counter;
    callback.on_pressure(PressureLevel::Warning);
    callback.on_soft_limit(&lease);
    callback.on_hard_limit(&lease, 1);
    assert_eq!(counter.0.load(Ordering::Relaxed), 2);
}

#[test]
fn error_variants_keep_their_shape() {
    let failed: Result<()> = Err(MemcageError::NotImplemented("x"));
    assert!(matches!(failed, Err(MemcageError::NotImplemented("x"))));
    let _ = MemcageError::InvalidBudget(String::new());
    let _ = MemcageError::InvalidSpec(String::new());
    let _ = MemcageError::InvalidLeaseTransition(String::new());
    let _ = MemcageError::UnsupportedPlatform;
}
