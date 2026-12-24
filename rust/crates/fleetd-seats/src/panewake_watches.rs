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

/// RAII reservation guard: releases `seat` from [`WatchQueue`] on every exit path, including
/// callback panics or thread-spawn failure, so a seat can never stay permanently wedged as Pending.
struct SeatGuard {
    queue: Arc<WatchQueue>,
    seat: String,
}

impl Drop for SeatGuard {
    fn drop(&mut self) {
        self.queue.release(&self.seat);
    }
}

pub fn boot_line(seat: &str) -> String {
    format!("{seat}: run `fleet seat boot-brief --rearm`.")
}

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
    let guard = SeatGuard { queue, seat: seat.to_owned() };
    let row_id = format!("boot:{generation}");
    let step = poll.max(Duration::from_millis(5));
    let duty = format!("panewake-boot-{seat}");
    let worker = thread::Builder::new()
        .name(duty.clone())
        .spawn(move || fleetd_infra::dutyio::fold(&duty, || {
            let until = Instant::now().checked_add(deadline);
            let mut refused: Option<(String, u32)> = None;
            loop {
                if guard.queue.is_stopping() {
                    return WatchOutcome::Unknown(
                        "the boot observer stopped with the daemon; no delivery is claimed".into(),
                    );
                }
                if !still_owed() {
                    return WatchOutcome::Covered("the launch's first turn is already covered".into());
                }
                if first_turn_ready() {
                    match send(&line, &row_id) {
                        Ok(()) => return WatchOutcome::Sent,
                        Err(why) => refused = Some((why, refused.map_or(1, |(_, n)| n + 1))),
                    }
                }
                if until.is_some_and(|u| Instant::now() >= u) {
                    return match refused {
                        Some((why, n)) => WatchOutcome::Refused(format!("{why} (refused {n} time(s) inside the bounded window)")),
                        None => WatchOutcome::Unknown("its first turn did not become ready inside the bounded window".into()),
                    };
                }
                thread::sleep(until.map_or(step, |u| step.min(u.saturating_duration_since(Instant::now()))));
            }
        }))
        .ok();
    StartedWatch { immediate: None, worker }
}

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
    if queue.is_stopping() {
        return StartedWatch::now(WatchOutcome::Refused("the nag observer is stopping".into()));
    }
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
            let guard = SeatGuard { queue, seat: seat.to_owned() };
            let step = poll.max(Duration::from_millis(5));
            let duty = format!("panewake-nag-{seat}");
            let worker = thread::Builder::new()
                .name(duty.clone())
                .spawn(move || fleetd_infra::dutyio::fold(&duty, || {
                    let until = Instant::now().checked_add(until_idle);
                    loop {
                        if guard.queue.is_stopping() {
                            return WatchOutcome::Unknown(
                                "the nag observer stopped with the daemon; no delivery is claimed".into(),
                            );
                        }
                        if !still_owed() {
                            return WatchOutcome::Skipped("its beacon is live again".into());
                        }
                        if is_idle().is_ok() {
                            if guard.queue.is_stopping() {
                                return WatchOutcome::Unknown(
                                    "the nag observer stopped with the daemon; no delivery is claimed".into(),
                                );
                            }
                            drop(guard);
                            return WatchOutcome::of_send(send(&line, row_id.as_deref()));
                        }
                        if guard.queue.is_stopping() {
                            return WatchOutcome::Unknown(
                                "the nag observer stopped with the daemon; no delivery is claimed".into(),
                            );
                        }
                        if until.is_some_and(|u| Instant::now() >= u) {
                            return WatchOutcome::Busy("its turn did not end inside the window".into());
                        }
                        thread::sleep(until.map_or(step, |u| step.min(u.saturating_duration_since(Instant::now()))));
                    }
                }))
                .ok();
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
            "early",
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

    #[test]
    fn turn_watch_releases_seat_reservation_on_callback_panic() {
        let q = WatchQueue::new();
        let started = boot_watch(
            Arc::clone(&q),
            "s-boot-panic",
            "gen-panic",
            Duration::from_secs(60),
            Duration::from_millis(5),
            || true,
            || panic!("simulated ready probe panic"),
            |_, _| Ok(()),
        );
        assert!(started.worker.expect("boot worker").join().is_err());
        assert!(q.try_reserve("s-boot-panic"), "seat must not stay wedged after callback panic");
        q.release("s-boot-panic");

        let recovered = boot_watch(
            Arc::clone(&q),
            "s-boot-panic",
            "gen-recover",
            Duration::from_secs(60),
            Duration::from_millis(5),
            || true,
            || true,
            |_, _| Ok(()),
        );
        assert_eq!(recovered.worker.expect("recovered worker").join().unwrap(), WatchOutcome::Sent);
    }

    #[test]
    fn nag_watch_releases_seat_reservation_on_callback_panic() {
        let q = WatchQueue::new();
        let first_call = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&first_call);
        let started = nag_watch(
            Arc::clone(&q),
            "s-nag-panic",
            None,
            true,
            "the arm",
            Duration::from_secs(60),
            Duration::from_millis(5),
            move || {
                if flag.swap(false, Ordering::SeqCst) {
                    Err("busy".into())
                } else {
                    panic!("simulated idle probe panic")
                }
            },
            || true,
            |_, _| Ok(()),
        );
        assert!(started.worker.expect("nag worker").join().is_err());
        assert!(q.try_reserve("s-nag-panic"), "nag seat must not stay wedged after callback panic");
        q.release("s-nag-panic");

        let recovered = nag_watch(
            Arc::clone(&q),
            "s-nag-panic",
            None,
            true,
            "the arm",
            Duration::from_secs(60),
            Duration::from_millis(5),
            || Ok(()),
            || true,
            |_, _| Ok(()),
        );
        assert_eq!(recovered.immediate, Some(WatchOutcome::Sent));
        assert!(recovered.worker.is_none());
    }

    #[test]
    fn nag_watch_honors_queue_stop_synchronously_and_in_worker() {
        let q_stopped = WatchQueue::new();
        q_stopped.stop();
        let refused = nag_watch(
            Arc::clone(&q_stopped),
            "s-stopped",
            None,
            true,
            "the arm",
            Duration::from_secs(60),
            Duration::from_millis(5),
            || panic!("stopped queue must not probe idle"),
            || true,
            |_, _| panic!("stopped queue must not send"),
        );
        assert!(matches!(refused.immediate, Some(WatchOutcome::Refused(_))));
        assert!(refused.worker.is_none());

        let q = WatchQueue::new();
        let q_worker = Arc::clone(&q);
        let first_call = Arc::new(AtomicBool::new(true));
        let flag = Arc::clone(&first_call);
        let started = nag_watch(
            Arc::clone(&q),
            "s-stop-mid",
            None,
            true,
            "the arm",
            Duration::from_secs(60),
            Duration::from_millis(5),
            move || {
                if flag.swap(false, Ordering::SeqCst) {
                    Err("busy".into())
                } else {
                    q_worker.stop();
                    Err("busy".into())
                }
            },
            || true,
            |_, _| panic!("stopped worker must not send"),
        );
        let outcome = started.worker.expect("nag worker").join().expect("worker exited cleanly");
        assert!(matches!(outcome, WatchOutcome::Unknown(_)));
        assert!(q.try_reserve("s-stop-mid"), "reservation must be released after stop");
        q.release("s-stop-mid");
    }
}
