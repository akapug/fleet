//! The front's systemd watchdog (`fleetd.watchdog_s`): a front that hangs while its process lives is ended and started
//! again by its service manager, as a crash already is (the unit's Restart=on-failure).
//!
//! Gen3's incident watch probed the front from outside and restarted it; gen5 never mounted that watch (fleet incidents
//! status: "did not mount"), and its unit had WatchdogSec unset, so a front that stopped serving but stayed alive held the
//! socket unanswered until a person restarted it. Here the front arms the manager's watchdog itself (sd_notify
//! `WATCHDOG_USEC=`, which the manager takes over the unit's own WatchdogSec) and sends `WATCHDOG=1` from the accept
//! loop's turns (fleetd_infra::accept::Acceptor::on_turn), never from a timer thread: a timer would keep pinging while the
//! loop is wedged. A turn proves serving only while calls are answered, so a turn whose call pool is saturated sends no
//! keepalive until a call runs to its end in the pool (Acceptor::finished; a parked wait's end, a timeout of a chat.wait
//! beside the stuck pool, is not one): gen3's watch restarted a resident that did not answer a hello, and one whose every
//! connection thread is stuck turns its loop on dials it cannot answer. Past the timeout with no keepalive the
//! manager ends the front (WatchdogSignal, then SIGKILL) and restarts it; a busy front turns its loop on every dial it
//! takes and answers calls, so busy is never silent.
//!
//! The front arms the watchdog only once its loop turns, so a release that predates this code never runs under it: a unit
//! file needs no edit, and a rollback to such a release leaves no watchdog it does not answer. A reload disarms it
//! (`WATCHDOG_USEC=0`) before the next front is named the unit's main process (handover.rs), and the next front arms it
//! again from its own loop. A reload that keeps this front arms it again at once with `WATCHDOG_USEC=` alone, no
//! keepalive: the manager starts the timeout from that word (systemd service.c service_override_watchdog_timeout resets
//! the watchdog timestamp), so a loop that wedged during the reload is restarted one timeout later, and only the loop's
//! own turns keep it alive past that. 0 sends `WATCHDOG_USEC=0`: off (the rollback), also over a WatchdogSec a unit
//! file names.

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The longest stride between two keepalives, whatever the timeout: one datagram a second at most per front.
const KEEPALIVE_MAX: Duration = Duration::from_secs(1);

/// Where the front's watchdog words go: the service manager's notify socket (crate::phase::sd_notify) in a front.
pub type Notify = Box<dyn Fn(&str) + Send + Sync>;

/// The watchdog a front runs under, armed and kept alive from its accept loop's turns.
pub struct Watchdog {
    /// The timeout the front arms, in microseconds; 0 is off.
    usec: u64,
    /// How often a turn sends a keepalive: a quarter of the timeout, at most `KEEPALIVE_MAX`.
    every: Duration,
    notify: Notify,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// The manager holds this front's timeout (or its off, for 0) since the last arm.
    armed: bool,
    /// A reload is naming the next front the main process: no word until it is kept (`release`).
    held: bool,
    last: Option<Instant>,
    /// The call pool's progress (Acceptor::finished) at the last keepalive.
    progress: u64,
}

impl Watchdog {
    /// A watchdog of `timeout` (zero: off) whose words go to `notify`.
    pub fn new(timeout: Duration, notify: Notify) -> Watchdog {
        let usec = u64::try_from(timeout.as_micros()).unwrap_or(u64::MAX);
        let every = (timeout / 4).min(KEEPALIVE_MAX);
        Watchdog { usec, every, notify, state: Mutex::new(State::default()) }
    }

    /// The front's watchdog: its words go to the service manager (`$NOTIFY_SOCKET`; none without one).
    pub fn for_manager(timeout: Duration) -> Watchdog {
        Watchdog::new(timeout, Box::new(crate::phase::sd_notify))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One turn of the accept loop, with its call pool's progress (`Acceptor::finished`) and whether the pool is
    /// `saturated`: arm the timeout at the first turn, then a keepalive each `every` while calls are answered: the pool
    /// has room, or a call ran to its end in it since the last keepalive. Nothing while a reload holds it.
    pub fn turn(&self, progress: u64, saturated: bool) {
        self.turn_at(progress, saturated, Instant::now());
    }

    fn turn_at(&self, progress: u64, saturated: bool, now: Instant) {
        let mut s = self.state();
        if s.held {
            return;
        }
        if !s.armed {
            if self.usec == 0 {
                (self.notify)("WATCHDOG_USEC=0");
            } else {
                (self.notify)(&format!("WATCHDOG_USEC={}\nWATCHDOG=1", self.usec));
            }
            s.armed = true;
            s.last = Some(now);
            s.progress = progress;
            return;
        }
        let answering = !saturated || progress != s.progress;
        if self.usec != 0 && answering && s.last.is_none_or(|at| now.saturating_duration_since(at) >= self.every) {
            (self.notify)("WATCHDOG=1");
            s.last = Some(now);
            s.progress = progress;
        }
    }

    /// A reload is about to name the next front the unit's main process: disarm, and say nothing until `release`.
    pub fn hold(&self) {
        let mut s = self.state();
        s.held = true;
        s.armed = false;
        (self.notify)("WATCHDOG_USEC=0");
    }

    /// The reload kept this front: arm the watchdog again now, if `hold` disarmed it. The arm is `WATCHDOG_USEC=` alone:
    /// this runs on the reload's thread, not the accept loop, so it proves nothing about the loop and sends no keepalive.
    /// The manager's timeout starts from this word, and only the loop's turns keep it alive past it.
    pub fn release(&self) {
        self.release_at(Instant::now());
    }

    fn release_at(&self, now: Instant) {
        let mut s = self.state();
        if !s.held {
            return;
        }
        s.held = false;
        s.armed = true;
        s.last = Some(now);
        if self.usec != 0 {
            (self.notify)(&format!("WATCHDOG_USEC={}", self.usec));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn captured(timeout: Duration) -> (Watchdog, Arc<Mutex<Vec<String>>>) {
        let said = Arc::new(Mutex::new(Vec::new()));
        let into = Arc::clone(&said);
        (Watchdog::new(timeout, Box::new(move |w: &str| into.lock().unwrap().push(w.to_owned()))), said)
    }

    fn take(said: &Mutex<Vec<String>>) -> Vec<String> {
        std::mem::take(&mut *said.lock().unwrap())
    }

    #[test]
    fn the_first_turn_arms_the_timeout_and_later_turns_keep_it_alive_at_its_stride() {
        let (wd, said) = captured(Duration::from_millis(400));
        let t0 = Instant::now();
        assert!(take(&said).is_empty(), "nothing is said before the loop turns");
        wd.turn_at(0, false, t0);
        assert_eq!(take(&said), ["WATCHDOG_USEC=400000\nWATCHDOG=1"]);
        // Turns inside the stride (a quarter of the timeout, 100 ms) send nothing more.
        for ms in 1..=50 {
            wd.turn_at(0, false, t0 + Duration::from_millis(ms));
        }
        assert!(take(&said).is_empty(), "a turn inside the stride sends no keepalive");
        wd.turn_at(0, false, t0 + Duration::from_millis(110));
        assert_eq!(take(&said), ["WATCHDOG=1"]);
    }

    #[test]
    fn a_stopped_loop_sends_nothing_so_the_manager_times_out() {
        let (wd, said) = captured(Duration::from_millis(200));
        let t0 = Instant::now();
        wd.turn_at(0, false, t0);
        take(&said);
        // No turn: whatever time passes, the watchdog says nothing by itself (no timer thread).
        assert!(take(&said).is_empty());
        wd.turn_at(0, false, t0 + Duration::from_millis(300));
        assert_eq!(take(&said), ["WATCHDOG=1"], "the loop's next turn is the next keepalive");
    }

    #[test]
    fn a_saturated_pool_that_answers_nothing_sends_no_keepalive_and_one_that_moves_does() {
        let (wd, said) = captured(Duration::from_millis(200));
        let t0 = Instant::now();
        wd.turn_at(7, false, t0);
        take(&said);
        let t1 = t0 + Duration::from_millis(60);
        // Every place taken and none let go since the last keepalive: the loop turns, but no call is answered.
        for _ in 0..5 {
            wd.turn_at(7, true, t1);
        }
        assert!(take(&said).is_empty(), "a stuck, saturated pool is not serving");
        // A call let its place go: the pool moves, so the turn keeps the watchdog alive.
        wd.turn_at(8, true, t1);
        assert_eq!(take(&said), ["WATCHDOG=1"]);
        let t2 = t1 + Duration::from_millis(60);
        wd.turn_at(8, true, t2);
        assert!(take(&said).is_empty(), "no progress since that keepalive");
        wd.turn_at(8, false, t2);
        assert_eq!(take(&said), ["WATCHDOG=1"], "room in the pool is serving");
    }

    /// gen3 df389563f1: one unanswered read restarts nothing, a run of them does, and an answer starts the run over. The
    /// manager's rule (systemd WatchdogSec) plays here over the words the front sends: it ends the front once the timeout
    /// passes since the newest keepalive. One silent stretch shorter than the timeout ends in a keepalive at the loop's next
    /// turn, so the time counts from zero again; only a silence as long as the timeout itself restarts.
    #[test]
    fn one_missed_keepalive_restarts_nothing_and_the_next_answer_starts_the_timeout_over() {
        let timeout = Duration::from_secs(20);
        let (wd, said) = captured(timeout);
        let mut at = Instant::now();
        wd.turn_at(0, false, at);
        let mut newest = at;
        assert_eq!(take(&said), ["WATCHDOG_USEC=20000000\nWATCHDOG=1"]);
        let restarts = |newest: Instant, at: Instant| at.duration_since(newest) >= timeout;
        for missed in 1..=3 {
            // The loop is held past a keepalive's stride (1 s): the manager hears nothing, and does nothing yet.
            at += wd.every + Duration::from_millis(100);
            assert!(take(&said).is_empty() && !restarts(newest, at), "silence {missed}: one missed keepalive is not a restart");
            wd.turn_at(0, false, at);
            assert_eq!(take(&said), ["WATCHDOG=1"], "silence {missed}: the next turn answers");
            newest = at;
        }
        // Three silences in all, each answered: the run never adds up. Unanswered for the whole timeout, it restarts.
        assert!(!restarts(newest, at));
        assert!(take(&said).is_empty() && restarts(newest, newest + timeout));
    }

    #[test]
    fn the_keepalive_stride_is_at_most_a_second() {
        let (wd, _) = captured(Duration::from_secs(120));
        assert_eq!(wd.every, Duration::from_secs(1));
        assert_eq!(wd.usec, 120_000_000);
    }

    #[test]
    fn a_reload_disarms_and_holds_until_kept_then_release_arms_at_once_with_no_keepalive() {
        let (wd, said) = captured(Duration::from_millis(400));
        let t0 = Instant::now();
        wd.turn_at(0, false, t0);
        take(&said);
        wd.hold();
        assert_eq!(take(&said), ["WATCHDOG_USEC=0"]);
        let t1 = t0 + Duration::from_millis(10);
        for _ in 0..5 {
            wd.turn_at(0, false, t1);
        }
        assert!(take(&said).is_empty(), "a held watchdog says nothing while the next front is named");
        // The reload kept this front, and its loop has wedged meanwhile: no turn comes. The release itself arms the
        // timeout, and says no keepalive, so the manager restarts the wedged front one timeout later.
        wd.release_at(t1);
        assert_eq!(take(&said), ["WATCHDOG_USEC=400000"], "the kept front is armed again at once, with no keepalive");
        let t2 = t1 + Duration::from_millis(150);
        assert!(take(&said).is_empty(), "a wedged loop sends nothing after the arm");
        wd.release_at(t2);
        assert!(take(&said).is_empty(), "a release with no hold says nothing");
        // A loop that does turn keeps it alive at its stride (a quarter of the timeout, 100 ms, has passed).
        wd.turn_at(0, false, t2);
        assert_eq!(take(&said), ["WATCHDOG=1"]);
    }

    #[test]
    fn a_reload_kept_before_the_hold_leaves_the_watchdog_armed_and_quiet() {
        let (wd, said) = captured(Duration::from_secs(2));
        wd.turn(0, false);
        take(&said);
        // Reload::Kept before handover reached its hold (the next front did not start or arm): nothing was disarmed.
        wd.release();
        assert!(take(&said).is_empty());
    }

    #[test]
    fn zero_holds_and_releases_with_the_watchdog_left_off() {
        let (wd, said) = captured(Duration::ZERO);
        wd.turn(0, false);
        take(&said);
        wd.hold();
        wd.release();
        assert_eq!(take(&said), ["WATCHDOG_USEC=0"], "off stays off: only the hold's disarm is said");
        wd.turn(0, false);
        assert!(take(&said).is_empty());
    }

    /// The negative control for a stuck pool beside parked waits: every call-pool thread is blocked, and parked waits
    /// (chat.wait) end beside it one after another. Their ends free no call-pool place, so the loop's turns send no
    /// keepalive, and the manager times the front out; a pool call that does finish keeps it alive again.
    #[test]
    fn a_blocked_call_pool_sends_no_keepalive_while_parked_waits_expire_beside_it() {
        use fleetd_infra::accept::{AcceptLimits, Acceptor};
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("g5wdpool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("wd.sock");
        let limits = AcceptLimits {
            max_connections: 1,
            max_waits: 4,
            conn_stack_bytes: 256 * 1024,
            stop_budget: Duration::from_secs(1),
            stop_drain_fraction: 0.2,
            stop_poll: Duration::from_millis(10),
            thread_name: "wd-test".to_owned(),
        };
        let acc = Acceptor::bind(sock.clone(), limits).unwrap();
        let (wd, said) = captured(Duration::from_millis(200));
        let wd = Arc::new(wd);
        let clock = Arc::new(Mutex::new(Instant::now()));
        let turns = Arc::new(AtomicU64::new(0));
        let (turning, turning_clock, turning_turns) = (Arc::clone(&wd), Arc::clone(&clock), Arc::clone(&turns));
        assert!(acc.on_turn(move |a| {
            let now = *turning_clock.lock().unwrap();
            turning.turn_at(a.finished(), a.saturated(), now);
            turning_turns.fetch_add(1, Ordering::Release);
        }));
        let (parked_tx, parked_rx) = mpsc::channel::<()>();
        let (expire_tx, expire_rx) = mpsc::channel::<()>();
        let expire_rx = Arc::new(Mutex::new(expire_rx));
        let (blocked_tx, blocked_rx) = mpsc::channel::<()>();
        let (unblock_tx, unblock_rx) = mpsc::channel::<()>();
        let unblock_rx = Arc::new(Mutex::new(unblock_rx));
        let serving = Arc::clone(&acc);
        let server = std::thread::spawn(move || {
            serving.serve(move |slot, mut stream| {
                let mut op = [0u8; 1];
                if stream.read_exact(&mut op).is_err() {
                    return;
                }
                if op[0] == b'W' {
                    assert!(slot.park(), "the wait pool has room");
                    let _ = parked_tx.send(());
                    let _ = expire_rx.lock().unwrap().recv();
                } else {
                    let _ = blocked_tx.send(());
                    let _ = unblock_rx.lock().unwrap().recv();
                }
                let _ = stream.write_all(b".");
            })
        });
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let until = Instant::now() + Duration::from_secs(5);
            while !done() {
                assert!(Instant::now() < until, "timed out waiting for {what}");
                std::thread::sleep(Duration::from_millis(2));
            }
        };
        // Three waits park (the pool has room while they do), then one call takes the only pool place and blocks.
        let waits: Vec<UnixStream> = (0..3)
            .map(|_| {
                let mut c = UnixStream::connect(&sock).unwrap();
                c.write_all(b"W").unwrap();
                parked_rx.recv_timeout(Duration::from_secs(5)).expect("the wait parked");
                c
            })
            .collect();
        let mut blocker = UnixStream::connect(&sock).unwrap();
        blocker.write_all(b"B").unwrap();
        blocked_rx.recv_timeout(Duration::from_secs(5)).expect("the pool call blocked");
        wait("the pool to read saturated", &|| acc.saturated());
        assert!(
            take(&said).iter().any(|w| w.starts_with("WATCHDOG_USEC=200000")),
            "the loop armed the watchdog before the pool stuck"
        );
        // The pool is stuck. The parked waits end, each past a keepalive stride (50 ms), while the loop turns.
        let at = acc.finished();
        for i in 0..waits.len() {
            let _ = expire_tx.send(());
            let left = waits.len() - i - 1;
            wait("the parked wait to end", &|| acc.waiting() <= left);
            *clock.lock().unwrap() += Duration::from_millis(60);
            let before = turns.load(Ordering::Acquire);
            wait("the accept loop to turn past the stride", &|| turns.load(Ordering::Acquire) > before);
        }
        wait("the parked waits to end", &|| acc.waiting() == 0);
        *clock.lock().unwrap() += Duration::from_millis(150);
        let before = turns.load(Ordering::Acquire);
        wait("the accept loop to turn after all waits ended", &|| turns.load(Ordering::Acquire) > before);
        let words = take(&said);
        assert!(
            words.is_empty(),
            "a blocked call pool whose parked waits expire is not serving: no keepalive, got {words:?}"
        );
        assert_eq!(acc.finished(), at, "a parked wait's end is no call finished in the pool");
        // Positive control: the pool call finishes, and the loop's next turn keeps the watchdog alive again.
        let _ = unblock_tx.send(());
        let mut got = [0u8; 1];
        blocker.read_exact(&mut got).unwrap();
        *clock.lock().unwrap() += Duration::from_millis(60);
        wait("a keepalive once the pool moved", &|| said.lock().unwrap().iter().any(|w| w == "WATCHDOG=1"));
        acc.stop();
        server.join().unwrap().unwrap();
        drop(waits);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_turns_the_watchdog_off_and_sends_no_keepalive() {
        let (wd, said) = captured(Duration::ZERO);
        let t0 = Instant::now();
        wd.turn_at(0, false, t0);
        assert_eq!(take(&said), ["WATCHDOG_USEC=0"]);
        for ms in 1..=10 {
            wd.turn_at(0, false, t0 + Duration::from_millis(ms));
        }
        assert!(take(&said).is_empty());
    }
}
