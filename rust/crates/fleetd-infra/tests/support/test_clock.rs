use std::time::{Duration, Instant};

use super::{HELD_TEST_CLOCK, PROCESS_TEST_CLOCK_OFFSET_NS, TEST_CLOCK_OFFSET_NS};

/// A held clock's one moment, on both clocks.
#[derive(Clone, Copy)]
pub(super) struct Held {
    pub(super) at: Instant,
    pub(super) epoch_ns: i128,
}

/// RAII guard over [`hold_test_clock`]; dropping it gives the thread the real clock back.
pub struct HeldTestClockGuard {
    prev: Option<Held>,
}

impl Drop for HeldTestClockGuard {
    fn drop(&mut self) {
        HELD_TEST_CLOCK.with(|c| c.set(self.prev));
    }
}

/// Stop this thread's [`super::unix_now_ns`] and [`super::instant_now`] at now, the epoch on its whole second (epoch
/// seconds are kept as `f64`, and a whole one is exact, so a park up to a due moment lands on it). Only a park ([`super::park_for`]) moves
/// them, by exactly its length, so a test reads how long a wait held its row with no wall clock in the number. For a wait
/// whose writes are all made before it parks: nothing is left for another thread to wake.
pub fn hold_test_clock() -> HeldTestClockGuard {
    let epoch_ns = super::unix_now_ns().expect("the wall clock reads after 1970");
    let held = Held { at: super::instant_now(), epoch_ns: epoch_ns - epoch_ns % 1_000_000_000 };
    HeldTestClockGuard { prev: HELD_TEST_CLOCK.with(|c| c.replace(Some(held))) }
}

/// Stop this thread's [`super::unix_now_ns`] and [`super::instant_now`] at a chosen epoch second, so a test that
/// reads the clock at a fixed instant (a moment between one day's UTC end and its local end, say) does not depend
/// on when it runs. [`super::UtcTimestamp::now`] reads the held `epoch_ns`; the monotonic `at` is left at now, which
/// no epoch-reading caller consults.
pub fn hold_test_clock_at(epoch_s: i64) -> HeldTestClockGuard {
    let epoch_ns = i128::from(epoch_s) * 1_000_000_000;
    let held = Held { at: super::instant_now(), epoch_ns };
    HeldTestClockGuard { prev: HELD_TEST_CLOCK.with(|c| c.replace(Some(held))) }
}

/// Move a held clock on by `d`; false when this thread holds none.
pub(super) fn step_held(d: Duration) -> bool {
    HELD_TEST_CLOCK.with(|c| {
        let Some(held) = c.get() else { return false };
        let ns = i128::try_from(d.as_nanos()).unwrap_or(i128::MAX);
        c.set(Some(Held { at: held.at + d, epoch_ns: held.epoch_ns.saturating_add(ns) }));
        true
    })
}

/// RAII guard shifting [`super::unix_now_ns`] forward on the current thread until dropped.
pub struct TestClockGuard {
    prev: i128,
}

impl Drop for TestClockGuard {
    fn drop(&mut self) {
        TEST_CLOCK_OFFSET_NS.with(|c| c.set(self.prev));
    }
}

/// Shift [`super::unix_now_ns`] forward by `delta` on the current thread until the returned guard drops.
pub fn advance_test_clock(delta: Duration) -> TestClockGuard {
    let shift = i128::try_from(delta.as_nanos()).unwrap_or(i128::MAX);
    let prev = TEST_CLOCK_OFFSET_NS.with(|c| {
        let old = c.get();
        c.set(old.saturating_add(shift));
        old
    });
    TestClockGuard { prev }
}

/// RAII guard shifting [`super::unix_now_ns`] forward process-wide (for multi-threaded `alone!()` tests only).
pub struct ProcessTestClockGuard {
    delta: i64,
}

impl Drop for ProcessTestClockGuard {
    fn drop(&mut self) {
        PROCESS_TEST_CLOCK_OFFSET_NS.fetch_sub(self.delta, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Shift [`super::unix_now_ns`] forward process-wide by `delta` until dropped (use only in `alone!()` tests).
pub fn advance_test_clock_process(delta: Duration) -> ProcessTestClockGuard {
    let shift = i64::try_from(delta.as_nanos()).unwrap_or(i64::MAX / 2);
    PROCESS_TEST_CLOCK_OFFSET_NS.fetch_add(shift, std::sync::atomic::Ordering::Relaxed);
    ProcessTestClockGuard { delta: shift }
}
