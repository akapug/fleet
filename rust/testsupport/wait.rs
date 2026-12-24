//! A test waits for the event itself, never for a time it guesses the event needs.
//!
//! `until` looks again until the condition holds and hands back what it saw. Its one deadline, `HANG`, only ends a wait for
//! an event that never comes: it stands far above any honest run on a loaded node and well under the wall a whole test
//! binary has (CARGO_TEST_BINARY_WALL_S, 600 s), so a hang is red under this test's own name. No test passes a shorter one:
//! 7 days of land gates counted 75 flaked tests whose own 2, 5 or 10 s ran out on a busy node.
//!
//! When the product is broken, all the tests of one event hang, and at HANG each they pass that wall: the binary is stopped
//! with most of them never run. So a wait that starts after another test of this binary hung gets `AFTER_HANG` (the binary
//! is red by then). A loop that keeps its own deadline takes it from `deadline()`, a channel its time from `patience()`.
//!
//! A fixture that holds something shut while a test waits holds it longer than that wait (`HOLD`); else a reader that
//! blocks on it is let go before the wait ends, and reads as one that never blocked.
//!
//! What must NOT happen, or happens only once a time has passed, is not a wait: hand the code under test its clock (a
//! `now` argument) and move that, or fence on a later event of the same thread.
//!
//! A suite binary includes this file once and reaches it from its other modules by path (clippy's duplicate_mod). Its tooth
//! lives in rust/crates/fleetd-infra/tests/alone_tooth.rs, for the reason alone.rs gives.
#![allow(dead_code)]

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long a wait may last before it is called a hang.
pub const HANG: Duration = Duration::from_secs(120);

/// How long a wait may last once a test of this binary hung.
const AFTER_HANG: Duration = Duration::from_secs(10);

/// How long a fixture holds what a test's wait must not depend on.
pub const HOLD: Duration = Duration::from_secs(240);

/// Between two looks: long enough to leave the core to the thread that is waited for.
const PAUSE: Duration = Duration::from_millis(2);

/// What a look answers: `bool` (it holds) or `Option` (the thing waited for).
pub trait Look {
    type Seen;
    fn seen(self) -> Option<Self::Seen>;
}
impl Look for bool {
    type Seen = ();
    fn seen(self) -> Option<()> {
        self.then_some(())
    }
}
impl<T> Look for Option<T> {
    type Seen = T;
    fn seen(self) -> Option<T> {
        self
    }
}

/// Whether a wait of this binary hung.
pub(super) struct Hung(AtomicBool);
static HUNG: Hung = Hung::new();

impl Hung {
    pub(super) const fn new() -> Self {
        Self(AtomicBool::new(false))
    }
    /// The time of a wait that starts now.
    pub(super) fn patience(&self, hang: Duration, after: Duration) -> Duration {
        if self.0.load(Ordering::Relaxed) { after.min(hang) } else { hang }
    }
    pub(super) fn within<L: Look>(&self, hang: Duration, after: Duration, mut look: impl FnMut() -> L) -> Option<L::Seen> {
        let (began, limit) = (Instant::now(), self.patience(hang, after));
        loop {
            // Asked before the look: a thread that lost its core past the deadline still looks once more.
            let last = began.elapsed() >= limit;
            if let Some(seen) = look().seen() {
                return Some(seen);
            }
            if last {
                self.0.store(true, Ordering::Relaxed);
                return None;
            }
            std::thread::park_timeout(PAUSE);
        }
    }
}

/// The last wait this test's thread timed itself. libtest gives each test a thread, so its end is the test's.
struct Own(Cell<Option<Instant>>);
impl Drop for Own {
    fn drop(&mut self) {
        if self.0.get().is_some_and(|began| began.elapsed() >= HANG) {
            HUNG.0.store(true, Ordering::Relaxed);
        }
    }
}
thread_local!(static OWN: Own = const { Own(Cell::new(None)) });

/// How long a wait that starts now may last, for a caller that times it itself.
pub fn patience() -> Duration {
    let _ = OWN.try_with(|own| own.0.set(Some(Instant::now())));
    HUNG.patience(HANG, AFTER_HANG)
}

/// When a wait that starts now is called a hang, for a loop of the caller's own.
pub fn deadline() -> Instant {
    Instant::now() + patience()
}

/// Look until `look` sees it; red, naming `what` was waited for, when `HANG` passes first.
#[track_caller]
pub fn until<L: Look>(what: &str, look: impl FnMut() -> L) -> L::Seen {
    match seen(look) {
        Some(seen) => seen,
        None => panic!("hung: {what} (a wait lasts {HANG:?}, or {AFTER_HANG:?} once a test of this binary hung)"),
    }
}

/// As `until`, for a caller whose red says more than a name: `None` is the hang.
pub fn seen<L: Look>(look: impl FnMut() -> L) -> Option<L::Seen> {
    HUNG.within(HANG, AFTER_HANG, look)
}
