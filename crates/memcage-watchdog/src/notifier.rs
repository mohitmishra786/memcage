//! Delivers notices on a separate thread, so that a slow callback can never
//! delay enforcement.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread;
use std::time::Duration;

use memcage_core::{LeaseHandle, Result, WatchdogCallback};

use crate::engine::Notice;

/// Notices that may wait for a slow callback. Further ones are dropped.
const QUEUE_LENGTH: usize = 16;

/// Calls a [`WatchdogCallback`] without waiting for it.
#[derive(Debug)]
pub struct Notifier {
    queue: SyncSender<Notice>,
    finished: Receiver<()>,
}

impl Notifier {
    /// Starts the thread that runs `callback` for notices about `lease`.
    ///
    /// # Errors
    ///
    /// Returns an error when the thread cannot be started.
    pub fn new(lease: LeaseHandle, callback: Arc<dyn WatchdogCallback>) -> Result<Self> {
        let (queue, notices) = sync_channel(QUEUE_LENGTH);
        let (done, finished) = sync_channel(1);
        thread::Builder::new()
            .name("memcage-notify".to_owned())
            .spawn(move || {
                for notice in notices {
                    match notice {
                        Notice::Pressure(level) => callback.on_pressure(level),
                        Notice::SoftLimit => callback.on_soft_limit(&lease),
                        Notice::HardLimit { footprint_mb } => {
                            callback.on_hard_limit(&lease, footprint_mb);
                        }
                    }
                }
                let _ = done.send(());
            })?;
        Ok(Self { queue, finished })
    }

    /// Queues `notice` and returns at once. Returns `false` when it was dropped
    /// because the callback is too far behind.
    pub fn send(&self, notice: Notice) -> bool {
        self.queue.try_send(notice).is_ok()
    }

    /// Waits until every queued notice was delivered, but no longer than
    /// `timeout`. Returns whether all of them were.
    pub fn finish(self, timeout: Duration) -> bool {
        drop(self.queue);
        self.finished.recv_timeout(timeout).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use memcage_core::PressureLevel;
    use std::sync::Mutex;
    use std::time::Instant;

    #[derive(Default)]
    struct Log(Mutex<Vec<String>>);

    impl WatchdogCallback for Log {
        fn on_pressure(&self, level: PressureLevel) {
            self.0.lock().unwrap().push(format!("{level:?}"));
        }

        fn on_soft_limit(&self, lease: &LeaseHandle) {
            self.0.lock().unwrap().push(format!("soft {}", lease.pgid));
        }

        fn on_hard_limit(&self, lease: &LeaseHandle, footprint_mb: u64) {
            let line = format!("hard {} {footprint_mb}", lease.pgid);
            self.0.lock().unwrap().push(line);
        }
    }

    /// Never returns from a notification until the sender is dropped.
    struct Stuck(Mutex<Receiver<()>>);

    impl WatchdogCallback for Stuck {
        fn on_pressure(&self, _level: PressureLevel) {
            let _ = self.0.lock().unwrap().recv();
        }

        fn on_soft_limit(&self, _lease: &LeaseHandle) {}
    }

    fn lease() -> LeaseHandle {
        LeaseHandle {
            lease_id: "a".to_owned(),
            pgid: 7,
            pid: 7,
        }
    }

    #[test]
    fn delivers_in_order() {
        let log = Arc::new(Log::default());
        let notifier = Notifier::new(lease(), log.clone()).unwrap();
        for notice in [
            Notice::Pressure(PressureLevel::Warning),
            Notice::SoftLimit,
            Notice::HardLimit { footprint_mb: 9 },
        ] {
            assert!(notifier.send(notice));
        }
        assert!(notifier.finish(Duration::from_secs(5)));
        assert_eq!(*log.0.lock().unwrap(), ["Warning", "soft 7", "hard 7 9"]);
    }

    #[test]
    fn a_stuck_callback_blocks_nobody() {
        let (_release, blocker) = sync_channel(0);
        let stuck = Arc::new(Stuck(Mutex::new(blocker)));
        let notifier = Notifier::new(lease(), stuck).unwrap();
        let start = Instant::now();
        let notice = Notice::Pressure(PressureLevel::Critical);
        let accepted = (0..100).filter(|_| notifier.send(notice)).count();
        // One may already be with the callback.
        assert!((QUEUE_LENGTH..=QUEUE_LENGTH + 1).contains(&accepted));
        assert!(!notifier.finish(Duration::from_millis(20)));
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
