//! Bounded `panewake` boot watch (`thread:fleetd/seats/panewake.py:884`) and nag watch
//! (`thread:fleetd/seats/panewake.py:927`).
//!
//! Both share one per-seat [`WatchQueue`] so at most one bounded observer/typer runs per pane at a
//! time, and neither claims delivery after its deadline or after daemon shutdown.

use std::collections::BTreeSet;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::wake::panewake::{nag_line, wake_line, Row};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchOutcome {
    Sent,
    Covered(String),
    Skipped(String),
    Pending(String),
    Busy(String),
    Unknown(String),
    Refused(String),
}

impl WatchOutcome {
    /// A typed line's outcome: sent, or the host's refusal.
    fn of_send(sent: Result<(), String>) -> Self {
        sent.map_or_else(WatchOutcome::Refused, |()| WatchOutcome::Sent)
    }
}

pub struct StartedWatch {
    pub immediate: Option<WatchOutcome>,
    pub worker: Option<JoinHandle<WatchOutcome>>,
}

impl StartedWatch {
    /// A watch that answered at once and started no worker.
    fn now(outcome: WatchOutcome) -> Self {
        StartedWatch { immediate: Some(outcome), worker: None }
    }
}

#[derive(Default)]
pub struct WatchQueue {
    queued: Mutex<BTreeSet<String>>,
    stopping: AtomicBool,
}

impl WatchQueue {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
    }

    pub fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    fn try_reserve(&self, seat: &str) -> bool {
        let mut g = self.queued.lock().unwrap_or_else(|e| e.into_inner());
        g.insert(seat.to_owned())
    }

    fn release(&self, seat: &str) {
        let mut g = self.queued.lock().unwrap_or_else(|e| e.into_inner());
        g.remove(seat);
    }
}

/// The concise first turn typed into a pane when argv cannot carry it (gen3
/// `fleetd/seats/panewake.py:131` -> `harnesses.vendor_boot_line`).
/// `fleet seat boot-brief` identifies the caller by its key, never `--seat`.
pub fn boot_line(seat: &str) -> String {
    format!("{seat}: run `fleet seat boot-brief --rearm`.")
}

/// Bounded first-turn boot watch (`fleetd/seats/panewake.py:820-891`): [`turn_watch`] typing [`boot_line`].
#[allow(clippy::too_many_arguments)]
pub fn boot_watch<O, R, S>(
    queue: Arc<WatchQueue>,
    seat: &str,
    generation: &str,
    deadline: Duration,
    poll: Duration,
    still_owed: O,
    first_turn_ready: R,
    send: S,
) -> StartedWatch
where
    O: Fn() -> bool + Send + 'static,
    R: Fn() -> bool + Send + 'static,
    S: Fn(&str, &str) -> Result<(), String> + Send + 'static,
{
    turn_watch(queue, seat, generation, boot_line(seat), deadline, poll, still_owed, first_turn_ready, send)
}

/// The bounded first-turn watch itself (gen3 `panewake.py` `boot` over `watch`): on the seat's one pane queue, until
/// `deadline`, looking every `poll`, it types `line` once `first_turn_ready`, and types nothing once `still_owed` says the
/// turn is covered, the daemon stops, or the window passes. A send the typer refuses (a box it cannot prove empty, a
/// person's typing in it, a hold) is tried again at the next look inside the window, never given up at the first
/// refusal (12-12, fleet-rebuild-qwen: one "input box is unknown" refusal 20 s after its relaunch ended a 1800 s watch,
/// and the seat sat Not listening); past the window the last refusal is its outcome. The typer's gates keep a retry
/// from typing twice: a line that landed makes the box non-empty or the turn busy, or arms the waiter. A start whose family's argv carries no first turn
/// (crate::duty's typed turn, a pi seat) types its whole first turn through it; the boot pass types [`boot_line`].
#[allow(clippy::too_many_arguments)]
pub fn turn_watch<O, R, S>(
    queue: Arc<WatchQueue>,
    seat: &str,
    generation: &str,
    line: String,
    deadline: Duration,
    poll: Duration,
    still_owed: O,
    first_turn_ready: R,
    send: S,
) -> StartedWatch
where
    O: Fn() -> bool + Send + 'static,
    R: Fn() -> bool + Send + 'static,
    S: Fn(&str, &str) -> Result<(), String> + Send + 'static,
{
    if generation.trim().is_empty() {
        return StartedWatch::now(WatchOutcome::Refused("a boot observer needs the launch's pane and started_at identity".into()));
    }
    if queue.is_stopping() {
        return StartedWatch::now(WatchOutcome::Refused("the boot observer is stopping".into()));
    }
    if !still_owed() {
        return StartedWatch::now(WatchOutcome::Covered("the launch's first turn is already covered".into()));
    }
    if !queue.try_reserve(seat) {
        return StartedWatch::now(WatchOutcome::Pending("a line for this pane is already queued".into()));
    }
    let seat_owned = seat.to_owned();
    let row_id = format!("boot:{generation}");
    let step = poll.max(Duration::from_millis(5));
    let q_err = Arc::clone(&queue);
    let worker = match thread::Builder::new()
        .name(format!("panewake-boot-{seat_owned}"))
        .spawn(move || {
            let until = Instant::now().checked_add(deadline);
            let mut refused: Option<(String, u32)> = None;
            let outcome = loop {
                if queue.is_stopping() {
                    break WatchOutcome::Unknown(
                        "the boot observer stopped with the daemon; no delivery is claimed".into(),
                    );
                }
                if !still_owed() {
                    break WatchOutcome::Covered("the launch's first turn is already covered".into());
                }
                if first_turn_ready() {
                    match send(&line, &row_id) {
                        Ok(()) => {
                            queue.release(&seat_owned);
                            return WatchOutcome::Sent;
                        }
                        Err(why) => refused = Some((why, refused.map_or(1, |(_, n)| n + 1))),
                    }
                }
                if until.is_some_and(|u| Instant::now() >= u) {
                    break match refused {
                        Some((why, n)) => WatchOutcome::Refused(format!("{why} (refused {n} time(s) inside the bounded window)")),
                        None => WatchOutcome::Unknown("its first turn did not become ready inside the bounded window".into()),
                    };
                }
                thread::sleep(until.map_or(step, |u| step.min(u.saturating_duration_since(Instant::now()))));
            };
            queue.release(&seat_owned);
            outcome
        }) {
        Ok(handle) => Some(handle),
        Err(_) => {
            q_err.release(seat);
            None
        }
    };
    StartedWatch { immediate: None, worker }
}

/// Bounded nag watch that re-types an owed row or beacon nag once the pane goes idle
/// (`fleetd/seats/panewake.py:893-936`).
#[allow(clippy::too_many_arguments)]
pub fn nag_watch<I, O, S>(
    queue: Arc<WatchQueue>,
    seat: &str,
    row: Option<(&Row, Option<&str>, Option<&str>)>,
    registered: bool,
    arm: &str,
    until_idle: Duration,
    poll: Duration,
    is_idle: I,
    still_owed: O,
    send: S,
) -> StartedWatch
where
    I: Fn() -> Result<(), String> + Send + 'static,
    O: Fn() -> bool + Send + 'static,
    S: Fn(&str, Option<&str>) -> Result<(), String> + Send + 'static,
{
    let (line, row_id) = match row {
        Some((r, room, rid)) => match wake_line(seat, Some(r), room, Some(arm), !r.dm) {
            Some(l) => (l, rid.map(str::to_owned)),
            None => (nag_line(seat, true, registered, arm), None),
        },
        None => (nag_line(seat, false, registered, arm), None),
    };
    match is_idle() {
        Ok(()) => {
            if !still_owed() {
                return StartedWatch::now(WatchOutcome::Skipped("its beacon is live again".into()));
            }
            let out = WatchOutcome::of_send(send(&line, row_id.as_deref()));
            StartedWatch::now(out)
        }
        Err(busy_why) => {
            if until_idle.is_zero() {
                return StartedWatch::now(WatchOutcome::Busy(busy_why));
            }
            if !queue.try_reserve(seat) {
                return StartedWatch::now(WatchOutcome::Pending("a line for this pane is already queued".into()));
            }
            let seat_owned = seat.to_owned();
            let step = poll.max(Duration::from_millis(5));
            let q_err = Arc::clone(&queue);
            let worker = match thread::Builder::new()
                .name(format!("panewake-nag-{seat_owned}"))
                .spawn(move || {
                    let until = Instant::now().checked_add(until_idle);
                    let outcome = loop {
                        if !still_owed() {
                            break WatchOutcome::Skipped("its beacon is live again".into());
                        }
                        if is_idle().is_ok() {
                            queue.release(&seat_owned);
                            return WatchOutcome::of_send(send(&line, row_id.as_deref()));
                        }
                        if until.is_some_and(|u| Instant::now() >= u) {
                            break WatchOutcome::Busy("its turn did not end inside the window".into());
                        }
                        thread::sleep(until.map_or(step, |u| step.min(u.saturating_duration_since(Instant::now()))));
                    };
                    queue.release(&seat_owned);
                    outcome
                }) {
                Ok(handle) => Some(handle),
                Err(_) => {
                    q_err.release(seat);
                    None
                }
            };
            StartedWatch { immediate: None, worker }
        }
    }
}

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    #[test]
    fn boot_and_nag_watches_handle_duration_max_without_panicking_or_leaking_queue() {
        let q = WatchQueue::new();
        let started = boot_watch(
            Arc::clone(&q),
            "s1",
            "gen1",
            Duration::MAX,
            Duration::from_millis(5),
            || true,
            || true,
            |_, _| Ok(()),
        );
        let outcome = started.worker.expect("boot worker").join().expect("boot worker must not panic");
        assert_eq!(outcome, WatchOutcome::Sent);
        assert!(q.try_reserve("s1"), "s1 reservation must be released");
        q.release("s1");

        let busy_once = Arc::new(AtomicBool::new(true));
        let busy_flag = Arc::clone(&busy_once);
        let nag = nag_watch(
            Arc::clone(&q),
            "s2",
            None,
            true,
            "the arm",
            Duration::MAX,
            Duration::from_millis(5),
            move || if busy_flag.swap(false, Ordering::SeqCst) { Err("busy".into()) } else { Ok(()) },
            || true,
            |_, _| Ok(()),
        );
        let outcome = nag.worker.expect("nag worker").join().expect("nag worker must not panic");
        assert_eq!(outcome, WatchOutcome::Sent);
        assert!(q.try_reserve("s2"), "s2 reservation must be released");
        q.release("s2");
    }
}
