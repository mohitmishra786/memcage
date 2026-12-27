//! Turns termination signals into an orderly end of the lease.

use std::io::{self, PipeReader, Read};
use std::os::fd::IntoRawFd;
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;

use memcage_core::Result;
use memcage_watchdog::supervisor::StopHandle;

const SIGNALS: [i32; 4] = [libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGTERM];

/// Write end of the pipe that the handler reports to.
static PIPE: AtomicI32 = AtomicI32::new(-1);

extern "C" fn report(signal: i32) {
    let byte = signal.to_le_bytes()[0];
    // SAFETY: `write` may be called in a signal handler, and `byte` is valid.
    // It can only fail when the pipe is full, so a signal is already pending.
    unsafe { libc::write(PIPE.load(Ordering::Relaxed), (&raw const byte).cast(), 1) };
}

/// Received signals.
#[derive(Debug)]
pub struct Signals(PipeReader);

impl Signals {
    /// Starts to collect termination signals. Signals that the caller of this
    /// program chose to ignore, as `nohup` does, stay ignored.
    pub fn collect() -> Result<Self> {
        let (reader, writer) = io::pipe()?;
        PIPE.store(writer.into_raw_fd(), Ordering::Relaxed);
        for signal in SIGNALS {
            // SAFETY: an all-zero `sigaction` is valid, both pointers are valid,
            // and the handler only calls async-signal-safe functions.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(signal, std::ptr::null(), &raw mut action) != 0 {
                    return Err(io::Error::last_os_error().into());
                }
                if action.sa_sigaction == libc::SIG_IGN {
                    continue;
                }
                action = std::mem::zeroed();
                action.sa_sigaction = report as *const () as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                if libc::sigaction(signal, &raw const action, std::ptr::null_mut()) != 0 {
                    return Err(io::Error::last_os_error().into());
                }
            }
        }
        Ok(Self(reader))
    }

    /// Passes signals on to the supervisor, including any received before.
    pub fn forward(mut self, supervisor: StopHandle) -> Result<()> {
        thread::Builder::new()
            .name("memcage-signals".to_owned())
            .spawn(move || {
                let mut byte = [0];
                while self.0.read_exact(&mut byte).is_ok() {
                    supervisor.stop(i32::from(byte[0]));
                }
            })?;
        Ok(())
    }
}
