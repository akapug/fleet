
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchOutcome {
    Sent,
    Covered(String),
    Pending(String),
    Unknown(String),
    Refused(String),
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
    /// Each seat whose first turn is not typed yet, and since when.
    queued: Mutex<BTreeMap<String, (Arc<str>, Instant)>>,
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

    // A boot tick has only a clock label, not a new launch proof. It may never
    // displace a queued line. A recorded start may replace a different launch.
    fn reserve(self: &Arc<Self>, seat: &str, generation: &str, launch: bool) -> Option<SeatGuard> {
        let mut g = self.queued.lock().unwrap_or_else(|e| e.into_inner());
        if g.get(seat).is_some_and(|(held, _)| !launch || held.as_ref() == generation) { return None; }
        let generation = Arc::<str>::from(generation);
        g.insert(seat.to_owned(), (generation.clone(), Instant::now()));
        Some(SeatGuard { queue: self.clone(), seat: seat.to_owned(), generation })
    }

    /// Whether `seat`'s first turn stands queued, for `within` at most: every other line of fleet's own waits behind it.
    pub fn first_turn_owed(&self, seat: &str, within: Duration) -> bool {
        self.queued.lock().unwrap_or_else(|e| e.into_inner()).get(seat).is_some_and(|(_, since)| since.elapsed() < within)
    }
}

/// RAII reservation guard: releases `seat` from [`WatchQueue`] on every exit path, including
/// callback panics or thread-spawn failure, so a seat can never stay permanently wedged as Pending.
struct SeatGuard {
    queue: Arc<WatchQueue>,
    seat: String,
    generation: Arc<str>,
}

impl SeatGuard {
    fn current(&self) -> bool {
        self.queue.queued.lock().unwrap_or_else(|e| e.into_inner()).get(&self.seat)
            .is_some_and(|(held, _)| Arc::ptr_eq(held, &self.generation))
    }
}

impl Drop for SeatGuard {
    fn drop(&mut self) {
        let mut g = self.queue.queued.lock().unwrap_or_else(|e| e.into_inner());
        if g.get(&self.seat).is_some_and(|(held, _)| Arc::ptr_eq(held, &self.generation)) { g.remove(&self.seat); }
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
    watch(queue, seat, generation, false, boot_line(seat), deadline, poll, still_owed, first_turn_ready, send)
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
    watch(queue, seat, generation, true, line, deadline, poll, still_owed, first_turn_ready, send)
}

#[allow(clippy::too_many_arguments)]
fn watch(
    queue: Arc<WatchQueue>, seat: &str, generation: &str, launch: bool, line: String,
    deadline: Duration, poll: Duration,
    still_owed: impl Fn() -> bool + Send + 'static,
    first_turn_ready: impl Fn() -> bool + Send + 'static,
    send: impl Fn(&str, &str) -> Result<(), String> + Send + 'static,
) -> StartedWatch {
    if generation.trim().is_empty() {
        return StartedWatch::now(WatchOutcome::Refused("a boot observer needs the launch's pane and started_at identity".into()));
    }
    if queue.is_stopping() {
        return StartedWatch::now(WatchOutcome::Refused("the boot observer is stopping".into()));
    }
    if !still_owed() {
        return StartedWatch::now(WatchOutcome::Covered("the launch's first turn is already covered".into()));
    }
    let Some(guard) = queue.reserve(seat, generation, launch) else {
        return StartedWatch::now(WatchOutcome::Pending("a line for this pane is already queued".into()));
    };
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
                let ready = first_turn_ready();
                // A launch can change while the ready check runs. Only the current guard may type.
                if !guard.current() { return WatchOutcome::Pending("a newer start of this agent types its own".into()); }
                if ready {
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

#[cfg(test)]
mod hardening_w2_tests {
    use super::*;

    // danger: refusal: the prior watch consumes a replacement's only opportunity to type.
    #[test]
    fn firstline_replacement_owns_the_queue_even_when_the_handle_is_reused() {
        use std::sync::mpsc::channel;
        let q = WatchQueue::new();
        let (entered, waiting) = channel();
        let (resume, blocked) = channel();
        let bound = Duration::from_secs(5);
        let old = turn_watch(q.clone(), "s", "p:1.1", "old".into(), Duration::ZERO, Duration::ZERO, || true,
            move || { entered.send(()).unwrap(); blocked.recv_timeout(bound).unwrap(); true }, |_, _| panic!("stale send"));
        waiting.recv_timeout(bound).unwrap();
        let (release, pause) = channel();
        let new = turn_watch(q.clone(), "s", "p:1.2", "new".into(), Duration::ZERO, Duration::ZERO, || true,
            move || { pause.recv_timeout(bound).unwrap(); true }, |line, _| { assert_eq!(line, "new"); Ok(()) });
        resume.send(()).unwrap();
        let retired = old.worker.unwrap().join();
        let duplicate = turn_watch(q.clone(), "s", "p:1.2", "new".into(), Duration::ZERO, Duration::ZERO, || true, || true, |_, _| Ok(()));
        let boot = boot_watch(q.clone(), "s", "tick:5", Duration::ZERO, Duration::ZERO, || true, || true, |_, _| Ok(()));
        let _ = release.send(());
        assert!(matches!(boot.immediate, Some(WatchOutcome::Pending(_))));
        assert_eq!(new.worker.expect("replacement watch").join().unwrap(), WatchOutcome::Sent);
        assert!(matches!(retired.unwrap(), WatchOutcome::Pending(_)));
        assert!(matches!(duplicate.immediate, Some(WatchOutcome::Pending(_))));
        assert!(!q.first_turn_owed("s", bound));
    }

    #[test]
    fn a_boot_watch_handles_duration_max_without_panicking_or_leaking_queue() {
        let q = WatchQueue::new();
        let started = boot_watch(
            Arc::clone(&q),
            "s1",
            "pane:1",
            Duration::MAX,
            Duration::from_millis(5),
            || true,
            || true,
            |_, _| Ok(()),
        );
        let outcome = started.worker.expect("boot worker").join().expect("boot worker must not panic");
        assert_eq!(outcome, WatchOutcome::Sent);
        let held = q.reserve("s1", "pane:1", true).expect("s1 reservation must be released");
        assert!(q.first_turn_owed("s1", Duration::from_secs(300)) && q.reserve("s1", "pane:1", true).is_none());
        assert!(!q.first_turn_owed("s1", Duration::ZERO), "a first turn that never goes in holds the other lines for its time only");
        drop(held);
        assert!(!q.first_turn_owed("s1", Duration::from_secs(300)));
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
        assert!(!q.first_turn_owed("s-boot-panic", Duration::MAX));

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
}
