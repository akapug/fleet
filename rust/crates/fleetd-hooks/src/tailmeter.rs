
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::OnceLock;
use std::time::Instant;

const DEFAULT_KEEP_MINUTES: i64 = 120;
/// `hook_tail.bin_ms` default: the histogram bin width.
const DEFAULT_BIN_MS: i64 = 10;
/// `hook_tail.max_ms` default: the histogram's censored top.
const DEFAULT_MAX_MS: i64 = 60000;
/// `hook_tail.start_window_s` default: calls inside a front's own start window count as `startup`,
/// never steady.
const DEFAULT_START_WINDOW_S: f64 = 420.0;
const DEFAULT_START_BOUND_MS: f64 = 2000.0;
const DEFAULT_STEADY_MINUTES: i64 = 3;
const DEFAULT_HOOK_MIN_CALLS: i64 = 100;
const DEFAULT_HOOK_P99_MS: f64 = 1000.0;
const DEFAULT_WINDOW_S: f64 = 900.0;
/// `stack.andon.lift_s` default: the short window ANDON lifts on, the `recent` group's span.
const DEFAULT_LIFT_S: f64 = 60.0;
const RECENT_KEEP_S: f64 = 300.0;
const RECENT_MAX_CALLS: usize = 65536;

#[derive(Clone, Copy, Debug)]
pub struct TailSettings {
    /// `hook_tail.keep_minutes`: retained steady minutes (floored at 1, as `Meter.__init__`).
    pub keep_minutes: i64,
    /// `hook_tail.bin_ms`: histogram bin width in ms (floored at 1).
    pub bin_ms: i64,
    /// `hook_tail.max_ms`: histogram top in ms (floored at `bin_ms`).
    pub max_ms: i64,
    /// `hook_tail.start_window_s`: a call younger than this engine age counts as `startup`.
    pub start_window_s: f64,
    pub start_bound_ms: f64,
    /// `hook_tail.steady_minutes`: consecutive complete steady minutes (`1..=60`) with at least
    /// `hook_min_calls` and steady p99 at `hook_p99_ms` before `steady_breached` is true.
    pub steady_minutes: i64,
    /// `stack.hub.hook_min_calls`: minimum merged calls per closed steady minute (floored at 100).
    pub hook_min_calls: i64,
    /// `stack.hub.hook_p99_ms`: steady minute p99 lower-bin-edge breach bar in ms.
    pub hook_p99_ms: f64,
    /// `stack.hook_recent_window_s`: the `window` group's span in seconds (clamped to
    /// `[60, keep_minutes * 60]` by [`FrontTail::window`], as `Meter._window`).
    pub recent_window_s: f64,
    /// `stack.andon.lift_s`: the `recent` group's span in seconds (clamped to `1..=RECENT_KEEP_S`).
    pub lift_s: f64,
}

impl Default for TailSettings {
    fn default() -> Self {
        Self {
            keep_minutes: DEFAULT_KEEP_MINUTES,
            bin_ms: DEFAULT_BIN_MS,
            max_ms: DEFAULT_MAX_MS,
            start_window_s: DEFAULT_START_WINDOW_S,
            start_bound_ms: DEFAULT_START_BOUND_MS,
            steady_minutes: DEFAULT_STEADY_MINUTES,
            hook_min_calls: DEFAULT_HOOK_MIN_CALLS,
            hook_p99_ms: DEFAULT_HOOK_P99_MS,
            recent_window_s: DEFAULT_WINDOW_S,
            lift_s: DEFAULT_LIFT_S,
        }
    }
}

impl TailSettings {
    pub fn from_settings(settings: &BTreeMap<String, Value>) -> Self {
        let d = Self::default();
        let int = |key: &str, or: i64| settings.get(key).and_then(Value::as_i64).unwrap_or(or);
        let num = |key: &str, or: f64| settings.get(key).and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(or);
        Self {
            keep_minutes: int("hook_tail.keep_minutes", d.keep_minutes),
            bin_ms: int("hook_tail.bin_ms", d.bin_ms),
            max_ms: int("hook_tail.max_ms", d.max_ms),
            start_window_s: num("hook_tail.start_window_s", d.start_window_s),
            start_bound_ms: num("hook_tail.start_bound_ms", d.start_bound_ms),
            steady_minutes: int("hook_tail.steady_minutes", d.steady_minutes),
            hook_min_calls: int("stack.hub.hook_min_calls", d.hook_min_calls),
            hook_p99_ms: num("stack.hub.hook_p99_ms", d.hook_p99_ms),
            recent_window_s: num("stack.hook_recent_window_s", d.recent_window_s),
            lift_s: num("stack.andon.lift_s", d.lift_s),
        }
    }
}

/// The resolved meter config `Meter.__init__`/`Meter.cfg` floors produce.
#[derive(Clone, Copy)]
struct MeterCfg {
    keep: u64,
    bin_ms: u64,
    max_ms: u64,
    last_bin: u32,
}

impl MeterCfg {
    /// `Meter.get` + `__init__`'s floors: keep/bin_ms at least 1, max_ms at least bin_ms,
    /// `last_bin = ceil(max_ms / bin_ms) + 1`.
    fn of(s: &TailSettings) -> Self {
        let keep = s.keep_minutes.max(1) as u64;
        let bin_ms = s.bin_ms.max(1) as u64;
        let max_ms = s.max_ms.max(bin_ms as i64) as u64;
        let last_bin = max_ms.div_ceil(bin_ms).saturating_add(1);
        Self {
            keep,
            bin_ms,
            max_ms,
            last_bin: last_bin.min(u32::MAX as u64) as u32,
        }
    }
}

#[derive(Debug, Default, Clone)]
struct EventRow {
    hist: BTreeMap<u32, u64>,
    count: u64,
}

fleetd_infra::heap_size!(EventRow; hist);

/// The calls a seat waited on at THIS front, by what became of them, over the retained minutes, steady state only: `answered` (the whole wall of every call this engine ended, from its arrival on the socket to its answer) and `handed_back` (the wall until this engine answered `not_moved`, which the client then runs again on the Python front).
#[derive(Debug, Default, Clone)]
pub struct FrontTail {
    settings: TailSettings,
    /// minute -> [answered, handed back]
    minutes: BTreeMap<u64, [EventRow; 2]>,
    /// Calls kept out as the engine's start (`hook_tail.start_window_s`): [answered, handed back].
    startup: [u64; 2],
    startup_hist: BTreeMap<u32, u64>,
    /// (at, bin index, handed back) of every call, startup or steady, in the last RECENT_KEEP_S: the
    /// `recent` group a cure is read on. The minute ring answers the long bar and lags a cure by up
    /// to `hook_tail.keep_minutes`. A deque in arrival order, so the pruning on each call pops from
    /// the front, never walks the ring.
    recent: VecDeque<(f64, u32, bool)>,
}

impl FrontTail {
    /// Non-blocking heap census readings for `FrontTail`'s recent-call ring and minute histograms.
    pub(crate) fn census(tail: &std::sync::Mutex<Self>) -> Vec<fleetd_infra::heap::Reading> {
        use fleetd_infra::heap::{bytes_of, peek, take_sampled, Reading};
        let recent = Reading::new(
            "hooks.tail.recent",
            "tailmeter.rs:FrontTail::recent",
            "RECENT_MAX_CALLS (65536) / RECENT_KEEP_S (300 s)",
        )
        .bound(RECENT_MAX_CALLS);
        let minutes = Reading::new(
            "hooks.tail.minutes",
            "tailmeter.rs:FrontTail::minutes",
            "hook_tail.keep_minutes",
        );
        match peek(tail) {
            Ok(t) => {
                let cfg = MeterCfg::of(&t.settings);
                let recent_bytes = (t.recent.capacity() * std::mem::size_of::<(f64, u32, bool)>()) as u64;
                let _ = take_sampled();
                let recent = recent.entries(t.recent.len()).bytes(recent_bytes);
                let minutes = minutes
                    .bound(cfg.keep as usize + 1 + cfg.last_bin as usize + 1)
                    .entries(t.minutes.len() + t.startup_hist.len())
                    .bytes(bytes_of(&t.minutes).saturating_add(bytes_of(&t.startup_hist)));
                vec![recent, minutes]
            }
            Err(why) => vec![recent.skipped(why), minutes.skipped(why)],
        }
    }

    /// A meter on the estate's resolved bounds.
    pub fn with_settings(settings: TailSettings) -> Self {
        Self {
            settings,
            ..Self::default()
        }
    }

    fn lift_s(&self) -> f64 {
        let lift = if self.settings.lift_s.is_finite() {
            self.settings.lift_s
        } else {
            DEFAULT_LIFT_S
        };
        lift.clamp(1.0, RECENT_KEEP_S)
    }

    /// One call's wall: `handed_back` when this engine answered it `not_moved`.
    pub fn note(&mut self, at: f64, age_s: f64, wall_ms: f64, handed_back: bool) {
        let cfg = MeterCfg::of(&self.settings);
        let which = handed_back as usize;
        let index = ((wall_ms.max(0.0) / cfg.bin_ms as f64).ceil() as u64)
            .min(cfg.last_bin as u64) as u32;
        self.recent.push_back((at, index, handed_back));
        self.prune_recent(at);
        if age_s < self.settings.start_window_s {
            self.startup[which] += 1;
            *self.startup_hist.entry(index).or_insert(0) += 1;
            return;
        }
        let minute = (at / 60.0).floor().max(0.0) as u64;
        let row = &mut self.minutes.entry(minute).or_default()[which];
        *row.hist.entry(index).or_insert(0) += 1;
        row.count += 1;
        let floor = minute.saturating_sub(cfg.keep);
        self.minutes.retain(|m, _| *m >= floor);
    }

    fn prune_recent(&mut self, newest: f64) {
        let floor = newest - RECENT_KEEP_S;
        while self.recent.front().is_some_and(|r| r.0 < floor) {
            self.recent.pop_front();
        }
        while self.recent.len() > RECENT_MAX_CALLS {
            self.recent.pop_front();
        }
    }

    fn window(&self, now: f64, floor: u64, keep: u64) -> (f64, u64) {
        let max_s = (keep.saturating_mul(60) as f64).max(60.0);
        let raw = if self.settings.recent_window_s.is_finite() {
            self.settings.recent_window_s
        } else {
            DEFAULT_WINDOW_S
        };
        let window_s = raw.clamp(60.0, max_s);
        (
            window_s,
            floor.max(((now - window_s) / 60.0).floor().max(0.0) as u64),
        )
    }

    pub fn summary(&self, now: f64) -> Value {
        let cfg = MeterCfg::of(&self.settings);
        let now_minute = (now / 60.0).floor().max(0.0) as u64;
        let floor = now_minute.saturating_sub(cfg.keep);
        let (window_s, first) = self.window(now, floor, cfg.keep);
        let mut groups = [EventRow::default(), EventRow::default()];
        let mut windowed = [EventRow::default(), EventRow::default()];
        for (minute, rows) in &self.minutes {
            if *minute < floor || *minute > now_minute {
                continue;
            }
            for which in 0..2 {
                groups[which].count += rows[which].count;
                for (index, n) in &rows[which].hist {
                    *groups[which].hist.entry(*index).or_insert(0) += n;
                }
                if *minute >= first {
                    windowed[which].count += rows[which].count;
                    for (index, n) in &rows[which].hist {
                        *windowed[which].hist.entry(*index).or_insert(0) += n;
                    }
                }
            }
        }
        let group = |row: &EventRow| {
            let mut hist = Map::new();
            for (index, n) in &row.hist {
                hist.insert(index.to_string(), json!(n));
            }
            json!({"count": row.count, "hist": hist})
        };
        let startup_count = self.startup[0] + self.startup[1];
        let mut startup = Map::new();
        startup.insert("answered".to_string(), json!(self.startup[0]));
        startup.insert("handed_back".to_string(), json!(self.startup[1]));
        let mut startup_hist = Map::new();
        for (index, n) in &self.startup_hist {
            startup_hist.insert(index.to_string(), json!(n));
        }
        startup.insert("hist".to_string(), Value::Object(startup_hist));
        startup.insert("count".to_string(), json!(startup_count));
        let rank = |q: f64| (startup_count as f64 * q).ceil() as u64;
        let pct = |q: f64| -> Option<u64> {
            let rank = rank(q);
            let mut total = 0u64;
            for (index, n) in &self.startup_hist {
                total += *n;
                if total >= rank {
                    return Some(*index as u64 * cfg.bin_ms);
                }
            }
            None
        };
        let p50_ms = pct(0.5);
        let p99_ms = pct(0.99);
        let censored = p99_ms.is_some_and(|v| v > cfg.max_ms);
        let breached = p99_ms.is_some_and(|v| {
            let lower = if censored { cfg.max_ms } else { v.saturating_sub(cfg.bin_ms) };
            (lower as f64) >= self.settings.start_bound_ms
        });
        startup.insert(
            "p50_ms".to_string(),
            match p50_ms {
                Some(v) => json!(v),
                None => Value::Null,
            },
        );
        startup.insert(
            "p99_ms".to_string(),
            match p99_ms {
                Some(v) => json!(v),
                None => Value::Null,
            },
        );
        startup.insert("p99_censored".to_string(), json!(censored));
        startup.insert(
            "statistic".to_string(),
            json!(if startup_count >= 100 { "p99" } else { "sparse maximum" }),
        );
        startup.insert("start_bound_ms".to_string(), json!(self.settings.start_bound_ms));
        startup.insert("breached".to_string(), json!(breached));
        let mut out = Map::new();
        out.insert("bin_ms".to_string(), json!(cfg.bin_ms));
        out.insert("max_ms".to_string(), json!(cfg.max_ms));
        out.insert(
            "start_window_s".to_string(),
            json!(self.settings.start_window_s),
        );
        out.insert(
            "age_s".to_string(),
            json!(started().elapsed().as_secs_f64()),
        );
        out.insert("answered".to_string(), group(&groups[0]));
        out.insert("handed_back".to_string(), group(&groups[1]));
        out.insert("startup".to_string(), Value::Object(startup));
        let lift = self.lift_s();
        let mut recent_groups = [EventRow::default(), EventRow::default()];
        for (at, index, back) in &self.recent {
            if *at > now - lift && *at <= now {
                let row = &mut recent_groups[*back as usize];
                *row.hist.entry(*index).or_insert(0) += 1;
                row.count += 1;
            }
        }
        let mut recent = Map::new();
        recent.insert("window_s".to_string(), json!(lift));
        recent.insert("answered".to_string(), group(&recent_groups[0]));
        recent.insert("handed_back".to_string(), group(&recent_groups[1]));
        out.insert("recent".to_string(), Value::Object(recent));
        let mut window = Map::new();
        window.insert("window_s".to_string(), json!(window_s));
        window.insert("from_s".to_string(), json!((first * 60) as i64));
        window.insert("answered".to_string(), group(&windowed[0]));
        window.insert("handed_back".to_string(), group(&windowed[1]));
        out.insert("window".to_string(), Value::Object(window));
        let steady_minutes = self.settings.steady_minutes.clamp(1, 60) as u64;
        let need_calls = self.settings.hook_min_calls.max(DEFAULT_HOOK_MIN_CALLS) as u64;
        let hook_p99_bar = if self.settings.hook_p99_ms.is_finite() {
            self.settings.hook_p99_ms
        } else {
            DEFAULT_HOOK_P99_MS
        };
        let steady_breached = now_minute >= steady_minutes
            && (now_minute - steady_minutes..now_minute).all(|m| {
                if m < floor {
                    return false;
                }
                let Some(rows) = self.minutes.get(&m) else {
                    return false;
                };
                let count = rows[0].count.saturating_add(rows[1].count);
                if count < need_calls {
                    return false;
                }
                let mut merged: BTreeMap<u32, u64> = BTreeMap::new();
                for row in rows {
                    for (index, n) in &row.hist {
                        *merged.entry(*index).or_insert(0) += *n;
                    }
                }
                let rank = (count as f64 * 0.99).ceil() as u64;
                let mut total = 0u64;
                let mut p99: Option<u64> = None;
                for (index, n) in &merged {
                    total += *n;
                    if total >= rank {
                        p99 = Some(*index as u64 * cfg.bin_ms);
                        break;
                    }
                }
                p99.is_some_and(|v| {
                    let c = v > cfg.max_ms;
                    let lower = if c { cfg.max_ms } else { v.saturating_sub(cfg.bin_ms) };
                    (lower as f64) >= hook_p99_bar
                })
            });
        out.insert("steady_minutes".to_string(), json!(steady_minutes));
        out.insert("steady_breached".to_string(), json!(steady_breached));
        Value::Object(out)
    }
}

pub fn started() -> &'static Instant {
    static STARTED: OnceLock<Instant> = OnceLock::new();
    STARTED.get_or_init(Instant::now)
}

pub use fleetd_infra::time::now_epoch as epoch_now;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_cfg_clamps_last_bin_to_u32_max() {
        let cfg = MeterCfg::of(&TailSettings {
            bin_ms: 1,
            max_ms: i64::MAX,
            ..TailSettings::default()
        });
        assert_eq!(cfg.last_bin, u32::MAX);
    }

    #[test]
    fn non_finite_settings_and_huge_keep_minutes_do_not_panic_or_produce_nan() {
        let mut tail = FrontTail::with_settings(TailSettings {
            keep_minutes: i64::MAX,
            bin_ms: 1,
            max_ms: i64::MAX,
            start_window_s: 0.0,
            recent_window_s: f64::NAN,
            lift_s: f64::NAN,
            ..TailSettings::default()
        });
        let now = 60.0 * 100_000.0 + 30.0;
        tail.note(now - 30.0, 900.0, 40.0, false);
        let out = tail.summary(now);
        assert_eq!(out["recent"]["window_s"], json!(DEFAULT_LIFT_S));
        assert_eq!(out["window"]["window_s"], json!(DEFAULT_WINDOW_S));
        assert_eq!(out["window"]["answered"]["count"], json!(1));

        let inf_tail = FrontTail::with_settings(TailSettings {
            keep_minutes: i64::MAX,
            recent_window_s: f64::INFINITY,
            lift_s: f64::NEG_INFINITY,
            ..TailSettings::default()
        });
        let inf_out = inf_tail.summary(now);
        assert_eq!(inf_out["recent"]["window_s"], json!(DEFAULT_LIFT_S));
        assert_eq!(inf_out["window"]["window_s"], json!(DEFAULT_WINDOW_S));
    }
}
