//! The one stop of a fabd node loop (`fabd-power`, `fabd-reboot`): a flag, a condvar and the wait, written once here and used by both.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// The stop: `stop` raises the flag and wakes every waiting loop; `pause` waits `d`, waking at once if the daemon stops.
/// The inner state is shared by `Arc` so each loop thread can hold its own handle (as each owned an `Arc` before).
#[derive(Default, Clone)]
pub struct Stop {
    stopped: Arc<AtomicBool>,
    wake: Arc<(Mutex<bool>, Condvar)>,
}

impl Stop {
    /// Raise the stop flag and wake every loop waiting on `pause`.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        if let Ok(mut stopped) = self.wake.0.lock() {
            *stopped = true;
            self.wake.1.notify_all();
        }
    }

    /// Whether the stop has been raised (`stop` called).
    pub fn stopped(&self) -> bool { self.stopped.load(Ordering::SeqCst) }

    /// Wait `d`, waking at once if the stop is raised: false once it is stopping.
    pub fn pause(&self, d: Duration) -> bool {
        let Ok(guard) = self.wake.0.lock() else { return false };
        let Ok((stopped, _)) = self.wake.1.wait_timeout_while(guard, d, |s| !*s) else { return false };
        !*stopped && !self.stopped()
    }

    /// The wait behind a loop: wait `d`, false once the stop has been raised (the loop returns then).
    pub fn wait(&self, d: Duration) -> bool {
        let Ok(guard) = self.wake.0.lock() else { return false };
        let Ok((stopped, _)) = self.wake.1.wait_timeout_while(guard, d, |s| !*s) else { return false };
        !*stopped
    }
}