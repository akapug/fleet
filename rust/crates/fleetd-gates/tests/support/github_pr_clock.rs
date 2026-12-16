use super::Lander;
use std::cell::Cell;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

thread_local! {
    /// When true (only set by tests via `Lander::with_fast_github_pr_poll`), `pr_wait` advances a virtual elapsed
    /// clock by `status_poll` per iteration instead of sleeping in real wall time.
    static VIRTUAL_POLL: Cell<bool> = const { Cell::new(false) };
}

static PR_WAIT_WAKE: OnceLock<(Mutex<u64>, Condvar)> = OnceLock::new();

fn pr_wait_wake_cell() -> &'static (Mutex<u64>, Condvar) {
    PR_WAIT_WAKE.get_or_init(|| (Mutex::new(0), Condvar::new()))
}

pub(super) struct PrWaitClock {
    virtual_poll: bool,
    timeout: Duration,
    deadline: Instant,
    virtual_elapsed: Duration,
}

impl PrWaitClock {
    pub(super) fn new(timeout: Duration) -> Self {
        Self {
            virtual_poll: VIRTUAL_POLL.with(Cell::get),
            timeout,
            deadline: Instant::now() + timeout,
            virtual_elapsed: Duration::ZERO,
        }
    }

    pub(super) fn mark_poll(&self) -> u64 {
        if self.virtual_poll {
            return 0;
        }
        let (lock, _) = pr_wait_wake_cell();
        *lock.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn expired(&self) -> bool {
        if self.virtual_poll {
            self.virtual_elapsed >= self.timeout
        } else {
            Instant::now() >= self.deadline
        }
    }

    pub(super) fn wait_step(&mut self, poll: Duration, seen: u64) {
        if self.virtual_poll {
            let left = self.timeout.saturating_sub(self.virtual_elapsed);
            self.virtual_elapsed = self.virtual_elapsed.saturating_add(poll.min(left));
            return;
        }
        let step = poll.min(self.deadline.saturating_duration_since(Instant::now()));
        if step.is_zero() {
            return;
        }
        let (lock, cv) = pr_wait_wake_cell();
        let guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let _ = cv.wait_timeout_while(guard, step, |g| *g == seen);
    }
}

impl Lander {
    /// Run `f` with `github_pr::pr_wait` advancing a virtual poll clock per iteration instead of sleeping in wall time.
    #[doc(hidden)]
    pub fn with_fast_github_pr_poll<R>(f: impl FnOnce() -> R) -> R {
        struct Reset(bool);
        impl Drop for Reset {
            fn drop(&mut self) {
                VIRTUAL_POLL.with(|c| c.set(self.0));
            }
        }
        let _reset = Reset(VIRTUAL_POLL.with(|c| c.replace(true)));
        f()
    }

    /// Wake any thread currently waiting inside `github_pr::pr_wait` so it re-polls immediately.
    #[doc(hidden)]
    pub fn wake_github_pr_wait() {
        let (lock, cv) = pr_wait_wake_cell();
        let mut g = lock.lock().unwrap_or_else(|p| p.into_inner());
        *g = g.wrapping_add(1);
        cv.notify_all();
    }
}

impl crate::land::LandDuty {
    /// Block until `lane` has submitted a waiter ticket on any station of this service, or `timeout` elapses.
    #[doc(hidden)]
    pub fn wait_for_lane_waiting(&self, lane: &str, timeout: Duration) -> bool {
        self.lander.wait_for_lane_waiting(lane, timeout)
    }
}
