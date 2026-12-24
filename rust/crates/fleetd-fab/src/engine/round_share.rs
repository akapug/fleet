//! The dispatch thread's share of the store lock, and the gauge that says when a caller waits too long for it.
//!
//! Every call and every commit takes the one store lock, and std's mutex is not fair: a thread that lets go and
//! takes it again at once keeps it.

use super::{DispatchWake, JobEngine, Value};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// dispatch.lock_hold_max_ms: how long a placement pass judges waiting jobs before it lets go of the store lock, between
/// two jobs. One job's judgment is never cut, so a hold is at most this and one job more (0: one job).
pub const LOCK_HOLD_MAX: &str = "dispatch.lock_hold_max_ms";
const DEFAULT_LOCK_HOLD_MAX_MS: u64 = 100;
/// dispatch.lock_rest_pct: how long the dispatch thread then stays off the lock, in percent of what it held it; 100: as
/// long, 0: not at all. Calls run in that time, and rings that come in it are one next pass.
pub const LOCK_REST_PCT: &str = "dispatch.lock_rest_pct";
const DEFAULT_LOCK_REST_PCT: u64 = 100;
/// dispatch.lock_wait_alarm_s: a call that waited this long for the store lock is logged and paged through
/// node.reboot_page_argv, once per dispatch.reserve_unplaced_escalate_s; 0: never.
pub const LOCK_WAIT_ALARM: &str = "dispatch.lock_wait_alarm_s";
const DEFAULT_LOCK_WAIT_ALARM_S: u64 = 5;
/// The longest wait is read over this window and the one before it.
const WINDOW: Duration = Duration::from_secs(60);

/// What a dispatch.lock_* setting refuses, as it is loaded (daemon.rs) and as it is set live (server.rs); None: not one of them.
pub(crate) fn validate(key: &str, v: &Value) -> Option<Result<(), String>> {
    matches!(key, LOCK_HOLD_MAX | LOCK_REST_PCT | LOCK_WAIT_ALARM)
        .then(|| v.as_u64().map(|_| ()).ok_or_else(|| format!("policy.{key} must be a whole number >= 0")))
}

#[derive(Default)]
struct Seen { pass_held: Duration, pass_wall: Duration, longest_hold: Duration, window: Option<Instant>, wait: Duration, wait_before: Duration, paged: Option<Instant> }

#[derive(Default)]
pub(super) struct Gauge(Mutex<Seen>);

/// One pass's holds of the lock: what it may hold at once, what it has held, and when it began.
pub(super) struct Holds { max: Duration, began: Instant, since: Instant, held: Duration, longest: Duration }

impl Holds {
    pub(super) fn spent(&self) -> bool { self.since.elapsed() >= self.max }
    /// The lock was let go: how long this hold was.
    pub(super) fn let_go(&mut self) -> Duration {
        let hold = self.since.elapsed();
        self.held += hold;
        self.longest = self.longest.max(hold);
        hold
    }
    pub(super) fn taken(&mut self) { self.since = Instant::now(); }
}

impl JobEngine {
    fn lock_setting(&self, key: &str, default: u64) -> u64 {
        // Read beside the lock, never under it: the pass copies these at its start (`begin_holds`).
        self.lock_settings.lock().ok().and_then(|s| s.get(key).copied()).unwrap_or(default)
    }

    /// The settings as they stand, copied while the lock is held.
    pub(super) fn begin_holds(&self, snap: &super::StoreSnapshot) -> Holds {
        if let Ok(mut kept) = self.lock_settings.lock() {
            *kept = [LOCK_HOLD_MAX, LOCK_REST_PCT, LOCK_WAIT_ALARM].into_iter()
                .filter_map(|k| Some((k, self.live_setting(snap, k)?.as_u64()?))).collect();
        }
        let now = Instant::now();
        Holds { max: Duration::from_millis(self.lock_setting(LOCK_HOLD_MAX, DEFAULT_LOCK_HOLD_MAX_MS)), began: now, since: now, held: Duration::ZERO, longest: Duration::ZERO }
    }

    pub(super) fn end_holds(&self, holds: &Holds) {
        if let Ok(mut seen) = self.lock_gauge.0.lock() {
            (seen.pass_held, seen.pass_wall, seen.longest_hold) = (holds.held, holds.began.elapsed(), holds.longest);
        }
    }

    /// Stay off the store lock for the callers' share of `held`, at most one poll (the loop would wait that long anyway);
    /// a stop ends it at once.
    pub(super) fn rest(&self, held: Duration) {
        let pct = u32::try_from(self.lock_setting(LOCK_REST_PCT, DEFAULT_LOCK_REST_PCT)).unwrap_or(u32::MAX);
        self.dispatch_wake.rest((held.saturating_mul(pct) / 100).min(Duration::from_millis(self.config.dispatch_poll_ms)));
    }

    /// A step of the round that takes the lock on its own, then as long off it as the step took, at most one hold: part of
    /// a step may be a node's answer, waited for without the lock.
    pub(super) fn step_then_rest<T>(&self, step: impl FnOnce() -> T) {
        let began = Instant::now();
        let _ = step();
        self.rest(began.elapsed().min(Duration::from_millis(self.lock_setting(LOCK_HOLD_MAX, DEFAULT_LOCK_HOLD_MAX_MS))));
    }

    /// A caller had the store lock after `waited`.
    pub(crate) fn note_lock_wait(&self, waited: Duration) {
        if waited < Duration::from_millis(1) { return; }
        let alarm = self.lock_setting(LOCK_WAIT_ALARM, DEFAULT_LOCK_WAIT_ALARM_S);
        let every = self.config.extra.get("dispatch.reserve_unplaced_escalate_s").and_then(Value::as_u64).unwrap_or(600);
        let (held, wall) = {
            let Ok(mut seen) = self.lock_gauge.0.lock() else { return };
            seen.turn();
            seen.wait = seen.wait.max(waited);
            if alarm == 0 || waited < Duration::from_secs(alarm) || seen.paged.is_some_and(|at| at.elapsed() < Duration::from_secs(every)) { return; }
            seen.paged = Some(Instant::now());
            (seen.pass_held, seen.pass_wall)
        };
        let seat = self.config.extra.get("dispatch.unplaced_escalation_seat").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|s| format!("@{s} ")).unwrap_or_default();
        let text = format!("[ACT] {seat}fabd: a call waited {:.1} s for the store lock ({LOCK_WAIT_ALARM} {alarm}); the last placement pass held it {:.1} s of {:.1} s. {LOCK_HOLD_MAX} and {LOCK_REST_PCT} set the calls' share.",
            waited.as_secs_f64(), held.as_secs_f64(), wall.as_secs_f64());
        eprintln!("fabd: {text}");
        let argv: Vec<String> = self.config.extra.get("node.reboot_page_argv").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
        if argv.is_empty() { return; }
        // Never a provider's minute on a caller's thread.
        let _ = std::thread::Builder::new().name("fabd-lock-page".into()).spawn(move || {
            if let Err(why) = super::unplaced::provider(&argv, &text, Duration::from_secs(60)) { eprintln!("fabd: UNDELIVERED lock wait page ({why})"); }
        });
    }

    /// admin.stats `store_lock`: the last pass and the longest wait of the last one to two minutes, in seconds.
    pub fn store_lock_stats(&self) -> Value {
        let Ok(mut seen) = self.lock_gauge.0.lock() else { return Value::Null };
        seen.turn();
        let wait = seen.wait.max(seen.wait_before);
        let alarm = self.lock_setting(LOCK_WAIT_ALARM, DEFAULT_LOCK_WAIT_ALARM_S);
        serde_json::json!({
            "pass_held_s": seen.pass_held.as_secs_f64(), "pass_s": seen.pass_wall.as_secs_f64(), "longest_hold_s": seen.longest_hold.as_secs_f64(),
            "longest_wait_s": wait.as_secs_f64(), "alarm": alarm > 0 && wait >= Duration::from_secs(alarm),
        })
    }
}

impl Seen {
    fn turn(&mut self) {
        let now = Instant::now();
        let Some(began) = self.window else { self.window = Some(now); return };
        let past = now.duration_since(began);
        if past < WINDOW { return; }
        self.wait_before = if past < WINDOW * 2 { self.wait } else { Duration::ZERO };
        (self.wait, self.window) = (Duration::ZERO, Some(now));
    }
}

impl DispatchWake {
    /// Sleep `time` or until a stop. A ring in it is kept for the next `wait`.
    pub(super) fn rest(&self, time: Duration) {
        if time.is_zero() { return; }
        if let Ok(state) = self.state.lock() { drop(self.cv.wait_timeout_while(state, time, |s| !s.1)); }
    }
}
