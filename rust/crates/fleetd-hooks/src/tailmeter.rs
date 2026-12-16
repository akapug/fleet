//! The per-call answered-call wall ring each front's tail summary reports
//! (`fleetd/hooks/tail.py` `Meter.note`/`Meter.summary`/`Meter._window`, gen3 hotfix 1406c6534f55),
//! in memory only: `FrontTail`.
//!
//! ONE SLICE OF THE METER, NAMED — the same shape gen3's own `tailmeter.rs` takes. Python's `Meter`
//! is a minute-binned histogram ring shared by several readers (`event_summary`'s per-event rows,
//! `summary`/`poll`'s durable `hook-tail.json` minute ring, `note`'s per-call phase/rung record).
//! Gen5 ports only `FrontTail`: the steady/startup/recent/window call groups the hub's hook bar
//! (`fleetd_bones::stack_pass::hook_bar`, duty 5) judges — each front's `window` group holds only the
//! steady minutes of the last `stack.hook_recent_window_s`, so a flip's bad window cannot read as a
//! bad now for up to `hook_tail.keep_minutes` (12-03 9:22am PT: 1,460 ms since start while the last
//! 65 s were 441 calls, 0 handed back). The hook duty notes every call it answers (and each it hands back
//! `not_moved`) on its answer path and serves the summary as `hook.stats` `tail_fronts`
//! (`crate::duty::HooksDuty`); the event ring and the durable minute file stay unported.
//!
//! Gen3 reads the `hook_tail.*`/`stack.*` keys live off the state root on every call
//! (`tailmeter.rs` `EventMeter::get`). This port resolves them once into [`TailSettings`] — the same
//! named-bounds shape `fleetd_bones::stack_pass::hook_bar::HookBarSettings` takes — so the mount
//! that adopts it binds the estate's values and the defaults below stay gen3's `DEFAULTS` verbatim.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::sync::OnceLock;
use std::time::Instant;

/// `hook_tail.keep_minutes` default (fleetd/hooks/tail.py `DEFAULTS`): the retained steady minutes.
const DEFAULT_KEEP_MINUTES: i64 = 120;
/// `hook_tail.bin_ms` default: the histogram bin width.
const DEFAULT_BIN_MS: i64 = 10;
/// `hook_tail.max_ms` default: the histogram's censored top.
const DEFAULT_MAX_MS: i64 = 60000;
/// `hook_tail.start_window_s` default: calls inside a front's own start window count as `startup`,
/// never steady.
const DEFAULT_START_WINDOW_S: f64 = 420.0;
/// `hook_tail.start_bound_ms` default (fleetd/hooks/tail.py `DEFAULTS`): the Startup minute p99
/// upper-bin wall bound of the typed hook.tail startup event, once per process (`Meter.poll` reports
/// it through `start_reported`, tail.py:478).
const DEFAULT_START_BOUND_MS: f64 = 2000.0;
/// `stack.hook_recent_window_s` default (hotfix 1406c6534f55): the steady minutes the hub's hook bar
/// judges, the `window` group's span; the retained minutes since start stay a diagnostic beside it.
const DEFAULT_WINDOW_S: f64 = 900.0;
/// `stack.andon.lift_s` default: the short window ANDON lifts on, the `recent` group's span.
const DEFAULT_LIFT_S: f64 = 60.0;
/// How long the recent call ring keeps a call: the most `stack.andon.lift_s` may ask
/// (fleetd/hooks/tail.py RECENT_KEEP_S).
const RECENT_KEEP_S: f64 = 300.0;
/// The most calls the recent ring holds, whatever the rate (fleetd/hooks/tail.py RECENT_MAX_CALLS).
const RECENT_MAX_CALLS: usize = 65536;

/// The named bounds the tail meter reads, each naming its gen3 setting with gen3's default
/// (fleetd/hooks/tail.py `DEFAULTS`, fleetd/defaults.d/bones.json). The mount resolves the estate's
/// `hook_tail.*`/`stack.*` values into this; `Default` is gen3's shipped defaults verbatim.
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
    /// `hook_tail.start_bound_ms`: the Startup minute p99 upper-bin wall bound; `summary`'s `startup`
    /// group reports whether the startup p99 reaches it (gen3 `Meter.poll` tail.py:478 reports the
    /// startup event once per process when it does).
    pub start_bound_ms: f64,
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
            recent_window_s: DEFAULT_WINDOW_S,
            lift_s: DEFAULT_LIFT_S,
        }
    }
}

impl TailSettings {
    /// The estate's values from a settings map (the hook host's `fleetd_hooks::chains::ChainConfig::settings`), each
    /// key's gen3 default where the map names none or names a value of the wrong type: `hook_tail.keep_minutes`,
    /// `hook_tail.bin_ms`, `hook_tail.max_ms`, `hook_tail.start_window_s`, `hook_tail.start_bound_ms`,
    /// `stack.hook_recent_window_s` and `stack.andon.lift_s` (gen3 `EventMeter::get` reads the same keys
    /// live off the state root).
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

/// One answered/handed-back row inside one minute: {bin index: calls} plus the count, exactly
/// gen3's `{"hist": {}, "count": 0}` minute row.
#[derive(Debug, Default, Clone)]
struct EventRow {
    hist: BTreeMap<u32, u64>,
    count: u64,
}

/// The calls a seat waited on at THIS front, by what became of them, over the retained minutes,
/// steady state only: `answered` (the whole wall of every call this engine ended, from its arrival
/// on the socket to its answer) and `handed_back` (the wall until this engine answered `not_moved`,
/// which the client then runs again on the Python front). The hub's hook bar
/// (`fleetd/bones/stack.py`) adds the Python front's own walls to the hand-backs, so the bar reads
/// what a seat waits for across both fronts. `hook.stats` `tail_fronts`; the same bins and
/// retention as gen3's event ring (gen3 `tailmeter.rs` `FrontTail`, `fleetd/hooks/tail.py` `Meter`).
#[derive(Debug, Default, Clone)]
pub struct FrontTail {
    settings: TailSettings,
    /// minute -> [answered, handed back]
    minutes: BTreeMap<u64, [EventRow; 2]>,
    /// Calls kept out as the engine's start (`hook_tail.start_window_s`): [answered, handed back].
    startup: [u64; 2],
    /// Bin index -> count of every startup call's wall since the process start (gen3 `Meter.totals`
    /// `"startup"` group): the `startup` group's p99 that `hook_tail.start_bound_ms` bounds.
    startup_hist: BTreeMap<u32, u64>,
    /// (at, bin index, handed back) of every call, startup or steady, in the last RECENT_KEEP_S: the
    /// `recent` group a cure is read on. The minute ring answers the long bar and lags a cure by up
    /// to `hook_tail.keep_minutes`. A deque in arrival order, so the pruning on each call pops from
    /// the front, never walks the ring.
    recent: VecDeque<(f64, u32, bool)>,
}

impl FrontTail {
    /// A meter on the estate's resolved bounds.
    pub fn with_settings(settings: TailSettings) -> Self {
        Self {
            settings,
            ..Self::default()
        }
    }

    /// The span of the `recent` group: `stack.andon.lift_s`, within 1..=RECENT_KEEP_S
    /// (gen3 `FrontTail::lift_s`).
    fn lift_s(&self) -> f64 {
        let lift = if self.settings.lift_s.is_finite() {
            self.settings.lift_s
        } else {
            DEFAULT_LIFT_S
        };
        lift.clamp(1.0, RECENT_KEEP_S)
    }

    /// One call's wall: `handed_back` when this engine answered it `not_moved`. `age_s` is the
    /// engine's age at the call (gen3 `FrontTail::note`).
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

    /// Keep the recent ring to RECENT_KEEP_S before `newest` and RECENT_MAX_CALLS long, oldest
    /// dropped first: pops from the front only, amortized O(1) a call (gen3 `prune_recent`).
    fn prune_recent(&mut self, newest: f64) {
        let floor = newest - RECENT_KEEP_S;
        while self.recent.front().is_some_and(|r| r.0 < floor) {
            self.recent.pop_front();
        }
        while self.recent.len() > RECENT_MAX_CALLS {
            self.recent.pop_front();
        }
    }

    /// (window_s, first minute) of the last `stack.hook_recent_window_s` of steady minutes, no
    /// earlier than `floor` (the steady group's own floor, so both groups count from the native
    /// front's steady start alike) — gen3 `Meter._window`/`FrontTail::window`: whole minutes from
    /// the one holding now - window_s, within 60 s and the retained minutes.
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

    /// {bin_ms, max_ms, start_window_s, age_s, answered: {count, hist}, handed_back: {count, hist},
    /// startup: {answered, handed_back, count, hist, p50_ms, p99_ms, p99_censored, statistic, start_bound_ms,
    /// breached}, recent: {window_s, answered, handed_back}, window:
    /// {window_s, from_s, answered, handed_back}}: the retained steady minutes, each group's
    /// histogram keyed by bin index as `hook-tail.json` keys it, every call (start included) of the
    /// last `stack.andon.lift_s`, and the steady minutes of the last `stack.hook_recent_window_s`
    /// (gen3 `FrontTail::summary`, hotfix 1406c6534f55).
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
        // Gen3 `Meter.summary` reads its `startup` group from the process-cumulative totals
        // (tail.py:419 `self._merge((self.totals["startup"],))`), NOT from one minute, and
        // `_merge` gives that group both p50 and p99 (tail.py:376-378): each the nearest-rank
        // percentile's upper bin edge in ms (`_pct`, tail.py:355), censored past
        // `hook_tail.max_ms`. The separate, PER-MINUTE rule lives on the event path
        // (tail.py:474-478: a closed minute whose startup p99 breaches emits one typed
        // hook.tail startup event per process); gen5's `summary` reports the group and does not
        // emit that event, so `breached` here is the cumulative reading, never a minute's.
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
        Value::Object(out)
    }
}

/// This process's start, the clock `summary`'s `age_s` reads (gen3 `tailmeter::started`).
pub fn started() -> &'static Instant {
    static STARTED: OnceLock<Instant> = OnceLock::new();
    STARTED.get_or_init(Instant::now)
}

/// Epoch seconds now (`time.time()`), the clock `note`/`summary`/`at` all read
/// (gen3 `tailmeter::epoch_now`).
pub fn epoch_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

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
