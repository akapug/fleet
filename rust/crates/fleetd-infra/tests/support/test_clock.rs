use std::time::Duration;

use super::{PROCESS_TEST_CLOCK_OFFSET_NS, TEST_CLOCK_OFFSET_NS};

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
