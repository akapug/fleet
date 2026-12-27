//! A pane host's quiet time is the clock's now minus the pane's last activity. Reading the process clock
//! there made a test's asserted age depend on how long the host took to answer, so a loaded node moved
//! it out of its window; a host built with a fixed clock reports the exact age.

use std::sync::Arc;
use std::time::Instant;

/// A clock: seconds since the epoch.
pub trait Clock {
    fn now(&self) -> f64;

    /// Interval deadlines must not move with wall-clock corrections.
    fn monotonic(&self) -> Instant { Instant::now() }
}

/// The real clock: `SystemTime` since the epoch, seconds.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> f64 {
        crate::record::now_epoch()
    }
}

/// A clock a host holds and its callers may share.
pub type SharedClock = Arc<dyn Clock + Send + Sync>;

/// The real clock, shared: what every host is built with unless a caller injects another.
pub fn system() -> SharedClock {
    Arc::new(SystemClock)
}
