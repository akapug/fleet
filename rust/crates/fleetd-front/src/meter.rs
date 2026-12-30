//! ops.stats: every call the front answered, by op, by its answer (answered, or refused with its reason), and its wall time from the request read to the answer written (what the caller waited), as p50/p99/max, and apart from it, as `settle`, the staged work the front settled after the answer was written (`Duty::settled`).

use fleetd_console::{FrontGaugesSnapshot, FrontHealth, UnansweredCall};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Latency buckets: bucket i holds calls of i significant bits of microseconds (under 2^i); the last holds the rest.
const BUCKETS: usize = 32;
/// Default max age (seconds) an in-flight write attempt may stay running before front health alarms hung.
const DEFAULT_ATTEMPT_AGE_MAX_S: f64 = 1800.0;
/// Bounded ring capacity for recent hook and chat page latency samples.
pub(crate) const SAMPLE_RING: usize = 256;

/// One latency distribution: bucket i holds spans of i significant bits of microseconds, with the largest seen.
#[derive(Default)]
struct Clock {
    spans: u64,
    buckets: [u64; BUCKETS],
    max_us: u64,
}

impl Clock {
    fn note(&mut self, took: Duration) {
        let (bucket, us) = bucket_of(took);
        self.spans += 1;
        self.buckets[bucket] += 1;
        self.max_us = self.max_us.max(us);
    }

    fn add(&mut self, other: &Clock) {
        self.spans += other.spans;
        for (i, n) in other.buckets.iter().enumerate() {
            self.buckets[i] += n;
        }
        self.max_us = self.max_us.max(other.max_us);
    }

    /// The upper edge of the bucket holding the `q` quantile, in ms; None for no spans.
    fn quantile_ms(&self, q: f64) -> Option<f64> {
        let rank = ((self.spans as f64) * q).ceil().max(1.0) as u64;
        let mut seen = 0;
        for (i, n) in self.buckets.iter().enumerate() {
            seen += n;
            if seen >= rank {
                return Some(((1u64 << i).min(self.max_us.max(1))) as f64 / 1000.0);
            }
        }
        None
    }

    /// `p50_ms`, `p99_ms` and `max_ms` into `row`; nothing for no spans.
    fn report_into(&self, row: &mut Value) {
        if self.spans > 0 {
            row["p50_ms"] = json!(self.quantile_ms(0.5));
            row["p99_ms"] = json!(self.quantile_ms(0.99));
            row["max_ms"] = json!(self.max_us as f64 / 1000.0);
        }
    }
}

#[derive(Default, serde::Serialize)]
struct IoTotals {
    measured: u64,
    unavailable: u64,
    rchar: u64,
    wchar: u64,
}

impl IoTotals {
    fn add(&mut self, other: &Self) {
        self.measured += other.measured;
        self.unavailable += other.unavailable;
        self.rchar = self.rchar.saturating_add(other.rchar);
        self.wchar = self.wchar.saturating_add(other.wchar);
    }
}

#[derive(Default)]
struct Row {
    body_io: IoTotals,
    conn_io: IoTotals,
    /// The CPU the duty bodies' threads took: what the calls cost, apart from the front's own clocks and passes.
    body_cpu: Duration,
    calls: u64,
    answered: u64,
    /// Calls whose answer never reached the client (it hung up mid-flight): their own counted row,
    /// beside the refusals — a `handler_deadline` is a refusal the client read; an abandoned call read nothing.
    abandoned: u64,
    // Only original answers written whole on the kept client's `hook` route count for the canary.
    hook_answers: u64,
    hook_handbacks: u64,
    refusals: BTreeMap<String, u64>,
    /// Refused calls by the caller the front authenticated, so a refused share can name who made it.
    refused_by: BTreeMap<String, u64>,
    /// Request read to answer written: what the caller waited.
    wall: Clock,
    /// The work a duty staged for an answer and the front settled once it was written (`Duty::settled`): run after
    /// the caller has its answer, so never in `wall`, and shown apart as `settle` so its cost is not hidden.
    settle: Clock,
}

impl Row {
    fn add(&mut self, other: &Row) {
        self.body_io.add(&other.body_io);
        self.conn_io.add(&other.conn_io);
        self.body_cpu += other.body_cpu;
        self.calls += other.calls;
        self.answered += other.answered;
        self.abandoned += other.abandoned;
        self.wall.add(&other.wall);
        self.settle.add(&other.settle);
    }

    fn report(&self) -> Map<String, Value> {
        let refused = self.calls - self.answered - self.abandoned;
        let mut row = json!({"calls": self.calls, "answered": self.answered, "refused": refused, "body_io": self.body_io, "conn_io": self.conn_io,
            "body_cpu_us": self.body_cpu.as_micros() as u64});
        if self.abandoned > 0 {
            row["abandoned"] = json!(self.abandoned);
        }
        if !self.refusals.is_empty() {
            row["refusals"] = json!(self.refusals);
        }
        if !self.refused_by.is_empty() {
            row["refused_by"] = json!(self.refused_by);
        }
        self.wall.report_into(&mut row);
        if self.settle.spans > 0 {
            let mut settle = json!({"calls": self.settle.spans});
            self.settle.report_into(&mut settle);
            row["settle"] = settle;
        }
        match row {
            Value::Object(map) => map,
            _ => Map::new(),
        }
    }
}

/// Callers an op's refusals are counted for by name; more than the seats a hub runs.
pub(crate) const REFUSED_CALLERS_KEPT: usize = 256;

pub struct Meter {
    started: Instant,
    rows: Mutex<HashMap<String, Row>>,
    hook_samples_ms: Mutex<VecDeque<(Instant, f64)>>,
    unanswered: AtomicU64,
    /// The latest unanswered calls, each named (`Unanswered`), bounded by the sample ring.
    unanswered_at: Mutex<VecDeque<Unanswered>>,
    /// The calls whose caller left before their answer: no fault of the front's, so shown apart and never judged.
    left_at: Mutex<VecDeque<Unanswered>>,
    /// Dials that closed before sending a byte (wire::FrameError::Silent): no request, so no call.
    silent_dials: AtomicU64,
    /// A frame the wire refused (bad length prefix, not one object, pipelined): a refused connection, not a call.
    refused_frames: AtomicU64,
    /// The latest refused frames, each named by its wire phase and reason, bounded by the sample ring.
    refused_at: Mutex<VecDeque<Unanswered>>,
    /// Why the heap census's last line did not reach its file (crate::heap::pass `write_error`), else None.
    census_fault: Mutex<Option<String>>,
    /// Weak handle to the front's live attempts table and settings root for hung-attempt health alarms.
    attempts: Mutex<Option<(std::sync::Weak<crate::calls::Attempts>, std::path::PathBuf)>>,
    /// Hung-attempt age threshold in seconds (stored as f64 bits).
    attempt_age_max_s_bits: AtomicU64,
}

/// One unanswered call: when (monotonic, for the window; wall, for the page), what and why.
struct Unanswered {
    at: Instant,
    unix_ms: u64,
    what: String,
    why: String,
}

fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Default for Meter {
    fn default() -> Meter {
        Meter {
            started: Instant::now(),
            rows: Mutex::new(HashMap::new()),
            hook_samples_ms: Mutex::new(VecDeque::with_capacity(SAMPLE_RING)),
            unanswered: AtomicU64::new(0),
            unanswered_at: Mutex::new(VecDeque::with_capacity(SAMPLE_RING)),
            left_at: Mutex::new(VecDeque::new()),
            silent_dials: AtomicU64::new(0),
            refused_frames: AtomicU64::new(0),
            refused_at: Mutex::new(VecDeque::with_capacity(SAMPLE_RING)),
            census_fault: Mutex::new(None),
            attempts: Mutex::new(None),
            attempt_age_max_s_bits: AtomicU64::new(DEFAULT_ATTEMPT_AGE_MAX_S.to_bits()),
        }
    }
}

/// The latency bucket and microsecond count of one call's wall time.
fn bucket_of(took: Duration) -> (usize, u64) {
    let us = took.as_micros().min(u64::MAX as u128) as u64;
    (((64 - us.leading_zeros()) as usize).min(BUCKETS - 1), us)
}

fn push_ring<T>(ring: &Mutex<VecDeque<T>>, item: T) {
    let mut r = ring.lock().unwrap_or_else(|e| e.into_inner());
    if r.len() >= SAMPLE_RING { r.pop_front(); }
    r.push_back(item);
}

/// The unanswered ring's `why` for a `hook_unavailable` refusal: the class, then the refusal's own detail when the
/// answer carried one — "the caller is under another fleet home" says more than the flat class did — clipped so one
/// long detail cannot crowd the ring.
fn hook_unavailable_why(detail: Option<&str>) -> String {
    const DETAIL_MAX: usize = 120;
    let Some(detail) = detail.filter(|d| !d.is_empty()) else {
        return "refused hook_unavailable".to_owned();
    };
    let mut chars = detail.chars();
    let clipped: String = chars.by_ref().take(DETAIL_MAX).collect();
    let tail = if chars.next().is_some() { "…" } else { "" };
    format!("refused hook_unavailable: {clipped}{tail}")
}

#[derive(Clone, Copy)]
pub(crate) enum HookAnswer { Answered, HandedBack }

impl Meter {
    /// Called once on the executing thread before publishing its result. `op` is the routed duty op — or the
    /// `cli.run:<verb>` row a words-routed call's io lands on — `cpu` the thread's whole CPU: a body has a thread
    /// of its own.
    pub(crate) fn record_body(&self, op: String, io: crate::recorder::CallIo, cpu: Option<Duration>) {
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let row = rows.entry(op).or_default();
        row.body_cpu += cpu.unwrap_or_default();
        if io.filled {
            row.body_io.add(&IoTotals { measured: 1, unavailable: 0, rchar: io.rchar, wchar: io.wchar });
        } else {
            row.body_io.unavailable += 1;
        }
    }

    pub(crate) fn record_conn_io(&self, op: &str, io: crate::recorder::CallIo) {
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let row = rows.entry(op.to_string()).or_default();
        if io.filled {
            row.conn_io.add(&IoTotals { measured: 1, unavailable: 0, rchar: io.rchar, wchar: io.wchar });
        } else {
            row.conn_io.unavailable += 1;
        }
    }

    /// One call to a table op, answered (`refusal` None) or refused: `took` from its request read to its answer
    /// written, what the caller waited, and `settled`, the staged work the front settled after that, when there was any.
    /// `refusal_detail` is the answer's own detail; the refusal class stays the `refusals` key, while a
    /// `hook_unavailable` refusal's detail names the unanswered ring's `why`.
    pub(crate) fn record(&self, op: &str, refusal: Option<&str>, refusal_detail: Option<&str>, took: Duration, settled: Option<Duration>, hook_answer: Option<HookAnswer>) {
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let row = match rows.get_mut(op) {
            Some(row) => row,
            None => rows.entry(op.to_string()).or_default(),
        };
        row.calls += 1;
        match hook_answer {
            Some(HookAnswer::Answered) => row.hook_answers += 1,
            Some(HookAnswer::HandedBack) => row.hook_handbacks += 1,
            None => {}
        }
        match refusal {
            None => row.answered += 1,
            Some(reason) => {
                if let Some(count) = row.refusals.get_mut(reason) {
                    *count += 1;
                } else {
                    row.refusals.insert(reason.to_string(), 1);
                }
            }
        }
        row.wall.note(took);
        if let Some(settled) = settled { row.settle.note(settled); }
        drop(rows);
        if matches!(op, "hook" | "hook.policy") { push_ring(&self.hook_samples_ms, (Instant::now(), took.as_secs_f64() * 1000.0)); }
        if refusal == Some("hook_unavailable") {
            let why = hook_unavailable_why(refusal_detail);
            eprintln!("fleetd: unanswered: {op}: {why}");
            self.record_unanswered(op, &why);
        }
    }

    /// Who a refused call of `op` came from (None: no caller was authenticated). Past `REFUSED_CALLERS_KEPT` names an op's
    /// newer callers count together, so callers cannot grow the row without bound.
    pub(crate) fn record_refused_caller(&self, op: &str, caller: Option<&str>) {
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let by = &mut rows.entry(op.to_string()).or_default().refused_by;
        let who = caller.unwrap_or("an unauthenticated caller");
        let who = if by.contains_key(who) || by.len() < REFUSED_CALLERS_KEPT { who } else { "other callers" };
        *by.entry(who.to_string()).or_default() += 1;
    }

    /// One call to a table op whose client hung up before the answer left: counted as `abandoned`, never as answered or refused (the client saw neither).
    pub fn record_abandoned(&self, op: &str, took: Duration, settled: Option<Duration>) {
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let row = match rows.get_mut(op) {
            Some(row) => row,
            None => rows.entry(op.to_string()).or_default(),
        };
        row.calls += 1;
        row.abandoned += 1;
        row.wall.note(took);
        if let Some(settled) = settled { row.settle.note(settled); }
        drop(rows);
        if !crate::routes::is_wait(op) {
            // A command cut by its own timeout, say: the answer was made and nobody was there to read it. A client that
            // waited and got none writes its own NO ANSWER row (hooks-unanswered.jsonl).
            let why = format!("the caller left before its answer, {:.0} ms after its request", took.as_secs_f64() * 1000.0);
            eprintln!("fleetd: caller left: {op}: {why}");
            self.record_left(op, why);
        }
    }

    /// A caller that left before its answer, or after the greeting without asking: named apart, never unanswered.
    pub fn record_left(&self, what: &str, why: String) {
        push_ring(&self.left_at, Unanswered { at: Instant::now(), unix_ms: unix_ms(), what: what.to_owned(), why });
    }

    /// One dial that closed before sending a byte: counted apart, never as an unanswered call.
    pub fn record_silent_dial(&self) { self.silent_dials.fetch_add(1, Ordering::Relaxed); }

    /// Count one refused frame: bytes that were never a call (a length prefix past the bound, a body that is not one
    /// object, a pipelined frame). It has no op and no answer to owe, so it is never an unanswered call. Kept in its
    /// own ring so a burst of refused frames cannot evict real unanswered calls from `unanswered_at`.
    pub fn record_refused_frame(&self, phase: &str, why: &str) {
        self.record_refused_frame_at(Instant::now(), phase, why);
    }

    fn record_refused_frame_at(&self, at: Instant, phase: &str, why: &str) {
        self.refused_frames.fetch_add(1, Ordering::Relaxed);
        push_ring(&self.refused_at, Unanswered { at, unix_ms: unix_ms(), what: phase.to_owned(), why: why.to_owned() });
    }

    /// Count one unanswered call, named: `what` is its op, or the phase a connection ended in before it named one
    /// (dropped mid-frame, its caller gone after the answer was due, or refused unavailable), `why` the reason.
    pub fn record_unanswered(&self, what: &str, why: &str) { self.record_unanswered_at(Instant::now(), what, why); }

    fn record_unanswered_at(&self, at: Instant, what: &str, why: &str) {
        self.unanswered.fetch_add(1, Ordering::Relaxed);
        push_ring(&self.unanswered_at, Unanswered { at, unix_ms: unix_ms(), what: what.to_owned(), why: why.to_owned() });
    }

    pub fn report(&self) -> Value {
        let rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let (mut total, mut ops) = (Row::default(), BTreeMap::new());
        for (op, row) in rows.iter() { total.add(row); ops.insert(op.clone(), Value::Object(row.report())); }
        let hook = rows.get("hook");
        let duty_io: Map<String, Value> = fleetd_infra::dutyio::snapshot()
            .into_iter()
            .map(|(name, runs, rchar, cpu_us, wchar)| (name, json!({"runs": runs, "rchar": rchar, "cpu_us": cpu_us, "wchar": wchar})))
            .collect();
        json!({
            "pid": std::process::id(), "uptime_s": self.started.elapsed().as_secs(),
            // Its own threads' CPU: what its unit burned past it is the commands it ran.
            "cpu_us": fleetd_infra::time::process_cpu().map(|cpu| cpu.as_micros() as u64),
            "totals": total.report(), "ops": ops, "duty_io": duty_io,
            "front_answers": {"answered": hook.map_or(0, |r| r.hook_answers), "handed_back": hook.map_or(0, |r| r.hook_handbacks),
                // Lifetime counts, so the follower's watch can difference two readings into one window's p95.
                "wall_us_bits": hook.map_or([0; BUCKETS], |r| r.wall.buckets)},
        })
    }

    /// Bind the front's live attempts table and settings root so `FrontHealth::faults` alarms when an attempt
    /// stays running at or past the hung-attempt age threshold (1800 s).
    pub(crate) fn bind_attempts(&self, attempts: std::sync::Weak<crate::calls::Attempts>, global: std::path::PathBuf) {
        self.set_attempt_age_max_s(DEFAULT_ATTEMPT_AGE_MAX_S);
        *self.attempts.lock().unwrap_or_else(|e| e.into_inner()) = Some((attempts, global));
    }

    /// Set the hung-attempt age threshold in seconds.
    pub fn set_attempt_age_max_s(&self, secs: f64) {
        self.attempt_age_max_s_bits.store(secs.to_bits(), Ordering::Relaxed);
    }

    /// The heap census's last write: `Some(why)` when its line did not reach its file, None when it did. The health page
    /// is degraded while a fault stands (FrontHealth::faults), and the journal hears each change once, not every pass.
    pub fn census_fault(&self, why: Option<String>) {
        let mut fault = self.census_fault.lock().unwrap_or_else(|e| e.into_inner());
        if *fault != why {
            match &why {
                Some(why) => eprintln!("fleetd: heap census: write failed: {why}"),
                None => eprintln!("fleetd: heap census: writes again"),
            }
            *fault = why;
        }
    }

    fn snapshot_window_at(&self, now: Instant, window_s: f64) -> FrontGaugesSnapshot {
        let rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let (mut total_calls, mut total_answered, mut total_abandoned, mut hook_calls) = (0u64, 0u64, 0u64, 0u64);
        for (op, row) in rows.iter() {
            total_calls += row.calls; total_answered += row.answered; total_abandoned += row.abandoned;
            if matches!(op.as_str(), "hook" | "hook.policy") { hook_calls += row.calls; }
        }
        drop(rows);
        let cutoff = (window_s > 0.0)
            .then_some(window_s)
            .and_then(|s| Duration::try_from_secs_f64(s).ok());
        let in_win = |at: Instant| cutoff.is_none_or(|c| now.saturating_duration_since(at) <= c);
        let hook_ring = self.hook_samples_ms.lock().unwrap_or_else(|e| e.into_inner());
        let hook_samples_ms: Vec<f64> = hook_ring.iter().filter_map(|&(at, ms)| in_win(at).then_some(ms)).collect();
        // The ring is pushed in time order, so its back is the newest sample, in the window or not.
        let hook_newest_age_s = hook_ring.back().map(|&(at, _)| now.saturating_duration_since(at).as_secs_f64());
        drop(hook_ring);
        let to_call = |u: &Unanswered| UnansweredCall { ts_ms: u.unix_ms, what: u.what.clone(), why: u.why.clone() };
        let read_ring = |m: &Mutex<VecDeque<Unanswered>>| -> Vec<UnansweredCall> {
            m.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|u| in_win(u.at)).map(to_call).collect()
        };
        let unanswered = read_ring(&self.unanswered_at);
        let refused = read_ring(&self.refused_at);
        let left = read_ring(&self.left_at);
        // The running total is the process's own counter; a windowed read judges its rows. A refused frame lives in
        // `refused_at` and never increments `unanswered`, so it can neither degrade health nor evict real alarms.
        let unanswered_calls = if cutoff.is_some() { unanswered.len() as u64 } else { self.unanswered.load(Ordering::Relaxed) };
        FrontGaugesSnapshot {
            pid: std::process::id(), uptime_s: now.saturating_duration_since(self.started).as_secs(),
            total_calls, refused_calls: total_calls.saturating_sub(total_answered + total_abandoned),
            unanswered_calls, hook_calls,
            hook_samples_ms,
            hook_newest_age_s,
            unanswered,
            refused,
            left,
            silent_dials: self.silent_dials.load(Ordering::Relaxed),
            refused_frames: self.refused_frames.load(Ordering::Relaxed),
        }
    }
}

impl FrontHealth for Meter {
    fn snapshot(&self) -> FrontGaugesSnapshot { self.snapshot_window_at(Instant::now(), 0.0) }
    fn snapshot_window(&self, window_s: f64) -> FrontGaugesSnapshot { self.snapshot_window_at(Instant::now(), window_s) }
    fn faults(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .census_fault
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|why| format!("heap census write failed: {why}"))
            .collect();
        let bound = self.attempts.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((weak, global)) = bound {
            out.extend(fleetd_release::release_follower::unpaged(&fleetd_release::release_follower::estate_root(&global)));
            if let Some(oldest) = weak.upgrade().and_then(|a| a.oldest_running_attempt()) {
                let max_s = f64::from_bits(self.attempt_age_max_s_bits.load(Ordering::Relaxed));
                if oldest.age_s >= max_s {
                    let what = match oldest.verb.as_deref().filter(|v| !v.is_empty()) {
                        Some(v) => format!("{} [{v}]", oldest.op),
                        None => oldest.op,
                    };
                    out.push(format!(
                        "running attempt hung: {what} running {:.1}s >= {max_s:.1}s ({} running)",
                        oldest.age_s, oldest.running
                    ));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duty_io_surfaces_the_bytes_a_duty_fold_writes() {
        let path = std::env::temp_dir().join(format!("meter-duty-w-{}", std::process::id()));
        fleetd_infra::dutyio::fold("meter-duty-wchar-test", || std::fs::write(&path, vec![b'z'; 16384]).unwrap());
        let _ = std::fs::remove_file(&path);
        let row = &Meter::default().report()["duty_io"]["meter-duty-wchar-test"];
        assert_eq!(row["runs"], 1);
        assert!(row["rchar"].is_u64() && row["cpu_us"].is_u64(), "existing keys stay: {row}");
        let wchar = row["wchar"].as_u64().expect("duty_io carries wchar");
        assert!(wchar >= 16384, "wchar {wchar} under the file's 16384");
    }

    #[test]
    fn body_io_distinguishes_missing_from_zero_without_counting_answers() {
        use crate::recorder::CallIo;
        let m = Meter::default();
        let snapshot = Some(CallIo { filled: true, ..Default::default() });
        m.record_body("a".into(), CallIo::delta(None, snapshot), Some(Duration::from_micros(700)));
        m.record_body("b".into(), CallIo::delta(snapshot, None), Some(Duration::from_micros(300)));
        m.record_body("b".into(), CallIo::delta(snapshot, snapshot), None);
        m.record_conn_io("a", CallIo::delta(snapshot, snapshot));
        m.record_conn_io("b", CallIo::delta(None, snapshot));
        let report = m.report();
        assert_eq!(report["ops"]["a"]["body_io"]["measured"], 0);
        assert_eq!(report["ops"]["b"]["body_io"]["measured"], 1);
        assert_eq!(report["ops"]["a"]["conn_io"]["measured"], 1);
        assert_eq!(report["ops"]["b"]["conn_io"]["unavailable"], 1);
        assert_eq!(report["totals"]["calls"], 0);
        assert_eq!((&report["ops"]["a"]["body_cpu_us"], &report["totals"]["body_cpu_us"]), (&json!(700), &json!(1_000)));
        assert_eq!(report["totals"]["body_io"], json!({"measured": 1, "unavailable": 2, "rchar": 0, "wchar": 0}));
        assert_eq!(report["totals"]["conn_io"], json!({"measured": 1, "unavailable": 1, "rchar": 0, "wchar": 0}));
    }

    #[test]
    fn refused_callers_are_counted_by_name_up_to_a_bound() {
        let m = Meter::default();
        for i in 0..REFUSED_CALLERS_KEPT + 5 { m.record_refused_caller("a", Some(&format!("seat-{i}"))); }
        m.record_refused_caller("a", Some("seat-0"));
        let by = m.report()["ops"]["a"]["refused_by"].clone();
        assert_eq!((by["seat-0"].as_u64(), by["other callers"].as_u64()), (Some(2), Some(5)));
        assert_eq!(by.as_object().unwrap().len(), REFUSED_CALLERS_KEPT + 1);
    }

    #[test]
    fn quantiles_come_from_the_buckets() {
        let m = Meter::default();
        for _ in 0..99 {
            m.record("a", None, None, Duration::from_micros(100), None, None);
        }
        m.record("a", Some("x"), None, Duration::from_millis(50), None, None);
        let r = m.report();
        let a = &r["ops"]["a"];
        assert_eq!(
            (
                a["calls"].as_u64(),
                a["answered"].as_u64(),
                a["refused"].as_u64()
            ),
            (Some(100), Some(99), Some(1))
        );
        assert_eq!(a["refusals"]["x"], 1);
        assert!(a["p50_ms"].as_f64().unwrap() <= 0.128, "{a}");
        assert!(a["p99_ms"].as_f64().unwrap() <= 0.128, "{a}");
        assert_eq!(a["max_ms"], 50.0);
        assert_eq!(r["totals"]["calls"], 100);
        assert_eq!(r["front_answers"]["wall_us_bits"], json!(vec![0; BUCKETS]), "no hook answered yet");
        m.record("hook", None, None, Duration::from_micros(100), None, None);
        assert_eq!(m.report()["front_answers"]["wall_us_bits"][7], 1, "100 us has seven significant bits");
    }

    #[test]
    fn snapshot_window_expires_stale_samples_and_unanswered_events() {
        let m = Meter::default();
        let t0 = Instant::now();
        m.hook_samples_ms
            .lock()
            .unwrap()
            .push_back((t0, 420.0));
        m.record_unanswered_at(t0, "work.list", "the caller left before its answer");

        let fresh = m.snapshot_window_at(t0 + Duration::from_secs(60), 1800.0);
        assert_eq!(fresh.hook_samples_ms, vec![420.0]);
        assert_eq!(serde_json::to_value(&fresh).unwrap()["hook_newest_age_s"], json!(60.0));
        assert_eq!(fresh.unanswered_calls, 1);
        assert_eq!(fresh.unanswered[0].what, "work.list");

        // Past the 1800 s rolling window, stale startup samples and old unanswered calls expire.
        let expired = m.snapshot_window_at(t0 + Duration::from_secs(1801), 1800.0);
        assert!(expired.hook_samples_ms.is_empty());
        assert_eq!(serde_json::to_value(&expired).unwrap()["hook_newest_age_s"], json!(1801.0));
        assert_eq!(expired.unanswered_calls, 0);

        // Window 0 keeps every sample and the lifetime unanswered counter.
        let unbounded = m.snapshot_window_at(t0 + Duration::from_secs(1801), 0.0);
        assert_eq!(unbounded.hook_samples_ms, vec![420.0]);
        assert_eq!(unbounded.unanswered_calls, 1);
    }

    #[test]
    fn caller_left_wait_ops_do_not_count_unanswered() {
        let m = Meter::default();
        for op in ["chat.wait", "replica.since"] {
            m.record_abandoned(op, Duration::from_millis(25_000), None);
        }
        let report = m.report();
        for op in ["chat.wait", "replica.since"] {
            assert_eq!(report["ops"][op]["calls"], 1, "{op}: {report}");
            assert_eq!(report["ops"][op]["abandoned"], 1, "{op}: {report}");
            assert_eq!(report["ops"][op]["refused"], 0, "{op}: {report}");
        }
        let snap = m.snapshot_window(600.0);
        assert_eq!(snap.unanswered_calls, 0, "abandoned long-poll waits are not unanswered calls");
        assert!(snap.unanswered.is_empty(), "{:?}", snap.unanswered);
        assert_eq!(m.snapshot().unanswered_calls, 0);

        // A caller that left any other call is named apart; a refused hook still counts unanswered.
        m.record_abandoned("work.list", Duration::from_millis(2500), None);
        m.record("hook", Some("hook_unavailable"), Some("the caller is under another fleet home"), Duration::from_millis(12), None, None);
        let snap = m.snapshot_window(600.0);
        assert_eq!(snap.unanswered_calls, 1);
        let whats = |calls: &[UnansweredCall]| calls.iter().map(|u| u.what.clone()).collect::<Vec<_>>();
        assert_eq!((whats(&snap.unanswered), whats(&snap.left)), (vec!["hook".to_owned()], vec!["work.list".to_owned()]));
    }

    #[test]
    fn a_hook_unavailable_refusal_names_its_detail_in_the_unanswered_ring() {
        let m = Meter::default();
        m.record("hook", Some("hook_unavailable"), Some("the caller is under another fleet home"), Duration::from_millis(12), None, None);
        m.record("hook", Some("hook_unavailable"), None, Duration::from_millis(3), None, None);
        let long = "x".repeat(200);
        m.record("hook", Some("hook_unavailable"), Some(long.as_str()), Duration::from_millis(3), None, None);
        let snap = m.snapshot();
        assert_eq!(snap.unanswered_calls, 3);
        let whys: Vec<&str> = snap.unanswered.iter().map(|u| u.why.as_str()).collect();
        assert_eq!(whys[0], "refused hook_unavailable: the caller is under another fleet home");
        assert_eq!(whys[1], "refused hook_unavailable", "no detail still records the flat class");
        assert!(whys[2].starts_with("refused hook_unavailable: xxx"), "{whys:?}");
        assert!(whys[2].ends_with('…'), "a long detail is clipped: {whys:?}");
        assert!(whys[2].len() < 160, "{whys:?}");
        // The detail names the ring's why only: the refusal class stays one `refusals` key.
        assert_eq!(m.report()["ops"]["hook"]["refusals"]["hook_unavailable"], 3);
    }

    #[test]
    fn refused_frame_flood_does_not_evict_unanswered_calls_or_clear_degraded_health() {
        let m = Meter::default();
        let t0 = Instant::now();
        // One healthy hook latency sample so `/health` is measured and would report "ok" if unanswered_calls vanished.
        m.record("hook", None, None, Duration::from_millis(5), None, None);
        m.record_unanswered_at(t0, "work.list", "the caller left before its answer");
        for i in 0..(SAMPLE_RING + 16) {
            let phase = if i % 2 == 0 { "hello" } else { "request" };
            m.record_refused_frame_at(t0, phase, &format!("invalid_frame_length {i} pid=1 uid=1 listener=fleetd.sock"));
        }

        let snap = m.snapshot_window_at(t0 + Duration::from_secs(60), 1800.0);
        assert_eq!(snap.unanswered_calls, 1, "refused frames must not evict real unanswered calls");
        assert_eq!(snap.unanswered.len(), 1, "{:?}", snap.unanswered);
        assert_eq!(snap.unanswered[0].what, "work.list");
        assert_eq!(snap.refused_frames, (SAMPLE_RING + 16) as u64);
        assert_eq!(snap.refused.len(), SAMPLE_RING);
        assert_eq!(snap.refused[0].what, "hello", "refused frames must preserve wire phase");
        assert_eq!(snap.refused[1].what, "request", "refused frames must preserve wire phase");

        let settings = fleetd_console::settings::ConsoleSettings {
            page_window_s: 1800.0,
            ..Default::default()
        };
        let health = fleetd_console::health::read(Some(&m), &fleetd_console::PageMetrics::new(8), &settings);
        assert_eq!(health.state, "degraded", "health must remain degraded: {:?}", health.facts);
        assert_eq!(health.facts["degraded"], true);
        assert_eq!(health.facts["gauges"]["unanswered_calls"], 1);

        // Rolling window expiry applies to `refused_at` too while keeping the lifetime `refused_frames` counter.
        let expired = m.snapshot_window_at(t0 + Duration::from_secs(1801), 1800.0);
        assert!(expired.refused.is_empty());
        assert_eq!(expired.refused_frames, (SAMPLE_RING + 16) as u64);
        assert_eq!(expired.unanswered_calls, 0);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn snapshot_window_handles_huge_finite_window_without_panic() {
        let m = Meter::default();
        m.record("work.list", None, None, Duration::from_millis(1), None, None);
        let s1 = m.snapshot_window(1e30);
        let s2 = m.snapshot_window(f64::MAX);
        assert_eq!(s1.total_calls, 1);
        assert_eq!(s2.total_calls, 1);
    }

    #[test]
    fn repeated_op_and_refusal_updates_keep_exact_totals() {
        let m = Meter::default();
        for _ in 0..5 {
            m.record("hook", None, None, Duration::from_millis(2), None, Some(HookAnswer::Answered));
        }
        for _ in 0..3 {
            m.record("hook", Some("rate_limited"), None, Duration::from_millis(1), None, None);
        }
        m.record_abandoned("hook", Duration::from_millis(4), None);
        let report = m.report();
        assert_eq!(report["ops"]["hook"]["calls"], 9);
        assert_eq!(report["ops"]["hook"]["answered"], 5);
        assert_eq!(report["ops"]["hook"]["refused"], 3);
        assert_eq!(report["ops"]["hook"]["abandoned"], 1);
        assert_eq!(report["ops"]["hook"]["refusals"]["rate_limited"], 3);
    }
}
