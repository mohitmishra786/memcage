//! Checks that new notifications are optional.

use std::sync::Mutex;
use std::time::Duration;

use memcage_core::{LeaseEnd, LeaseHandle, PressureLevel, WatchdogCallback};

fn lease() -> LeaseHandle {
    LeaseHandle {
        lease_id: "a".to_owned(),
        pgid: 2,
        pid: 2,
    }
}

struct Silent;

impl WatchdogCallback for Silent {
    fn on_pressure(&self, _level: PressureLevel) {}
    fn on_soft_limit(&self, _lease: &LeaseHandle) {}
}

#[test]
fn a_callback_without_the_new_methods_ignores_them() {
    let callback: &dyn WatchdogCallback = &Silent;
    callback.on_idle_warning(&lease(), Duration::from_secs(1));
    callback.on_ended(&lease(), LeaseEnd::Exited);
}

#[derive(Default)]
struct Log(Mutex<Vec<String>>);

impl WatchdogCallback for Log {
    fn on_pressure(&self, _level: PressureLevel) {}
    fn on_soft_limit(&self, _lease: &LeaseHandle) {}

    fn on_idle_warning(&self, lease: &LeaseHandle, remaining: Duration) {
        let line = format!("{} idle {remaining:?}", lease.pgid);
        self.0.lock().unwrap().push(line);
    }

    fn on_ended(&self, lease: &LeaseHandle, end: LeaseEnd) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{} {end:?}", lease.pgid));
    }
}

#[test]
fn a_callback_can_implement_the_new_methods() {
    let log = Log::default();
    let callback: &dyn WatchdogCallback = &log;
    callback.on_idle_warning(&lease(), Duration::from_secs(1));
    callback.on_ended(&lease(), LeaseEnd::HardLimit { footprint_mb: 9 });
    let lines = log.0.lock().unwrap();
    assert_eq!(*lines, ["2 idle 1s", "2 HardLimit { footprint_mb: 9 }"]);
}
