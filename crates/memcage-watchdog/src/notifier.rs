//! Delivers notices on a separate thread, so that a slow callback can never
//! delay enforcement.
//!
//! Notices wait in a short queue and are dropped when it is full. The end of the
//! lease has a place of its own, so it is always delivered, and always last.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use memcage_core::{LeaseEnd, LeaseHandle, Result, WatchdogCallback};

use crate::engine::Notice;

/// Notices that may wait for a slow callback. Further ones are dropped.
const QUEUE_LENGTH: usize = 16;

/// Entry of the queue.
#[derive(Debug, Clone, Copy)]
enum Message {
    Notice(Notice),
    /// The lease is idle and ends at this time.
    IdleUntil(Instant),
}

/// Calls a [`WatchdogCallback`] without waiting for it.
///
/// A callback that panics misses only the notification it panicked in.
#[derive(Debug)]
pub struct Notifier {
    queue: SyncSender<Message>,
    /// Delivered once the queue is closed and empty.
    end: Arc<Mutex<Option<LeaseEnd>>>,
    finished: Receiver<()>,
}

impl Notifier {
    /// Starts the thread that runs `callback` for notices about `lease`.
    ///
    /// # Errors
    ///
    /// Returns an error when the thread cannot be started.
    pub fn new(lease: LeaseHandle, callback: Arc<dyn WatchdogCallback>) -> Result<Self> {
        let (queue, messages) = sync_channel(QUEUE_LENGTH);
        let (done, finished) = sync_channel(1);
        let end = Arc::new(Mutex::new(None));
        let last = Arc::clone(&end);
        thread::Builder::new()
            .name("memcage-notify".to_owned())
            .spawn(move || {
                for message in messages {
                    isolate(|| deliver(&*callback, &lease, message));
                }
                // The queue was closed, so nobody changes this any more.
                let end = *last.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(end) = end {
                    isolate(|| callback.on_ended(&lease, end));
                }
                let _ = done.send(());
            })?;
        Ok(Self {
            queue,
            end,
            finished,
        })
    }

    /// Queues `notice` and returns at once. Returns `false` when it was dropped
    /// because the callback is too far behind.
    pub fn send(&self, notice: Notice) -> bool {
        self.queue.try_send(Message::Notice(notice)).is_ok()
    }

    /// Queues the warning that the idle lease ends after `remaining`, like
    /// [`Notifier::send`].
    pub(crate) fn warn_idle(&self, remaining: Duration) -> bool {
        // Without a representable end, there is nothing to warn about.
        Instant::now()
            .checked_add(remaining)
            .is_some_and(|end| self.queue.try_send(Message::IdleUntil(end)).is_ok())
    }

    /// Sets what is reported as the end of the lease as soon as this notifier is
    /// finished or dropped. Replaces an earlier value.
    pub(crate) fn set_end(&self, end: LeaseEnd) {
        *self.end.lock().unwrap_or_else(PoisonError::into_inner) = Some(end);
    }

    /// Waits until every queued notice was delivered, but no longer than
    /// `timeout`. Returns whether all of them were.
    ///
    /// Delivery goes on in the background after the timeout.
    pub fn finish(self, timeout: Duration) -> bool {
        drop(self.queue);
        self.finished.recv_timeout(timeout).is_ok()
    }
}

fn deliver(callback: &dyn WatchdogCallback, lease: &LeaseHandle, message: Message) {
    match message {
        Message::Notice(Notice::Pressure(level)) => callback.on_pressure(level),
        Message::Notice(Notice::SoftLimit) => callback.on_soft_limit(lease),
        Message::Notice(Notice::HardLimit { footprint_mb }) => {
            callback.on_hard_limit(lease, footprint_mb);
        }
        Message::IdleUntil(end) => {
            callback.on_idle_warning(lease, end.saturating_duration_since(Instant::now()));
        }
    }
}

/// Keeps a panic of a callback from ending the thread, which would silence every
/// later notification. The panic hook has already reported it.
fn isolate(call: impl FnOnce()) {
    // The callback is shared, so it has to cope with unfinished calls anyway.
    let _ = catch_unwind(AssertUnwindSafe(call));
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

        fn on_idle_warning(&self, lease: &LeaseHandle, remaining: Duration) {
            assert!(remaining <= Duration::from_secs(9));
            let line = format!("idle {} {}", lease.pgid, remaining.as_secs_f64().ceil());
            self.0.lock().unwrap().push(line);
        }

        fn on_ended(&self, lease: &LeaseHandle, end: LeaseEnd) {
            let line = format!("ended {} {end:?}", lease.pgid);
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

    /// Panics in every notification, after it recorded it.
    struct Faulty(Log);

    impl WatchdogCallback for Faulty {
        fn on_pressure(&self, level: PressureLevel) {
            self.0.on_pressure(level);
            panic!("expected by the test");
        }

        fn on_soft_limit(&self, lease: &LeaseHandle) {
            self.0.on_soft_limit(lease);
            panic!("expected by the test");
        }

        fn on_ended(&self, lease: &LeaseHandle, end: LeaseEnd) {
            self.0.on_ended(lease, end);
            panic!("expected by the test");
        }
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
        assert!(notifier.warn_idle(Duration::from_secs(9)));
        assert!(notifier.finish(Duration::from_secs(5)));
        assert_eq!(
            *log.0.lock().unwrap(),
            ["Warning", "soft 7", "hard 7 9", "idle 7 9"]
        );
    }

    #[test]
    fn the_end_is_delivered_once_and_last() {
        let log = Arc::new(Log::default());
        let notifier = Notifier::new(lease(), log.clone()).unwrap();
        notifier.set_end(LeaseEnd::Failed);
        notifier.set_end(LeaseEnd::IdleTtl);
        assert!(notifier.send(Notice::SoftLimit));
        assert!(notifier.finish(Duration::from_secs(5)));
        assert_eq!(*log.0.lock().unwrap(), ["soft 7", "ended 7 IdleTtl"]);
    }

    #[test]
    fn a_full_queue_does_not_drop_the_end() {
        struct Slow(Mutex<Receiver<()>>, Log, SyncSender<()>);
        impl WatchdogCallback for Slow {
            fn on_pressure(&self, level: PressureLevel) {
                let _ = self.2.try_send(());
                let _ = self.0.lock().unwrap().recv();
                self.1.on_pressure(level);
            }
            fn on_soft_limit(&self, _lease: &LeaseHandle) {}
            fn on_ended(&self, lease: &LeaseHandle, end: LeaseEnd) {
                self.1.on_ended(lease, end);
            }
        }
        let (release, blocker) = sync_channel(0);
        let (entered, busy) = sync_channel(1);
        let slow = Arc::new(Slow(Mutex::new(blocker), Log::default(), entered));
        let notifier = Notifier::new(lease(), slow.clone()).unwrap();
        let notice = Notice::Pressure(PressureLevel::Critical);
        assert!(notifier.send(notice));
        // From here on, nothing leaves the queue.
        busy.recv().unwrap();
        for _ in 0..QUEUE_LENGTH {
            assert!(notifier.send(notice));
        }
        let accepted = QUEUE_LENGTH + 1;
        assert!(!notifier.send(Notice::HardLimit { footprint_mb: 9 }));
        assert!(!notifier.warn_idle(Duration::from_secs(9)));
        notifier.set_end(LeaseEnd::HardLimit { footprint_mb: 9 });
        // Nothing waits for the callback, and the end arrives when it is ready.
        assert!(!notifier.finish(Duration::from_millis(20)));
        assert!(slow.1.0.lock().unwrap().is_empty());
        drop(release);
        let start = Instant::now();
        while slow.1.0.lock().unwrap().len() <= accepted {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(2));
        }
        let lines = slow.1.0.lock().unwrap();
        assert_eq!(lines.len(), accepted + 1);
        assert_eq!(lines[accepted], "ended 7 HardLimit { footprint_mb: 9 }");
    }

    #[test]
    fn a_panic_costs_only_the_notification_it_happened_in() {
        let faulty = Arc::new(Faulty(Log::default()));
        let notifier = Notifier::new(lease(), faulty.clone()).unwrap();
        notifier.set_end(LeaseEnd::CriticalPressure);
        assert!(notifier.send(Notice::Pressure(PressureLevel::Critical)));
        assert!(notifier.send(Notice::SoftLimit));
        assert!(notifier.finish(Duration::from_secs(5)));
        assert_eq!(
            *faulty.0.0.lock().unwrap(),
            ["Critical", "soft 7", "ended 7 CriticalPressure"]
        );
    }

    #[test]
    fn a_dropped_notifier_still_delivers_the_end() {
        let log = Arc::new(Log::default());
        let notifier = Notifier::new(lease(), log.clone()).unwrap();
        notifier.set_end(LeaseEnd::Failed);
        drop(notifier);
        let start = Instant::now();
        while log.0.lock().unwrap().is_empty() {
            assert!(start.elapsed() < Duration::from_secs(5));
            thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(*log.0.lock().unwrap(), ["ended 7 Failed"]);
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
