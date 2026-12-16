//! The hub's hook bar over two windows (Gen3 `fleetd/bones/stack.py` `steady_hook`, `window_hook`, `hook_bar`,
//! gen3 hotfix 1406c6534f55). The bar answers one question - is a seat waiting on the hook front *now* - so it judges
//! the last `stack.hook_recent_window_s` of both fronts' steady calls (`window_hook`), and prints the since-start steady
//! reading (`steady_hook`) beside it as a diagnostic. The since-start ring keeps a bad flip window for up to
//! `hook_tail.keep_minutes`, so on its own it cannot tell "bad now" from "was bad at the flip" (12-03 9:22am PT: 1,460 ms
//! since start while the last 65 s were 441 calls, 0 handed back). With too few calls in the window, or no window group
//! from a front, the since-start reading judges and the window says why it could not.
//!
//! This is the duty 5 judging layer: it consumes a reading whose window groups are already shaped. Building each front's
//! window group (the tail meter, gen3 `fleetd/hooks/tail.py` Meter._window and `tailmeter.rs` FrontTail) is the separate
//! "duty 5 hook tail meter port" the ledger case file still owes.

use super::{both_fronts, fmt_g, HistGroup, HistWindow, LayerState, NativeFronts, P99_MIN_SAMPLES};

/// Gen3 `stack.hook_recent_window_s`: seconds of steady hook calls the bar judges. Whole minutes, at most
/// `hook_tail.keep_minutes` (fleetd/defaults.d/bones.json, hotfix 1406c6534f55).
pub const HOOK_RECENT_WINDOW_S: f64 = 900.0;
/// Gen3 `stack.hook_recent_min_calls`: steady calls the last window must hold, across both fronts, before it judges.
/// Never under 100 - below that a nearest-rank p99 is the window's slowest call.
pub const HOOK_RECENT_MIN_CALLS: u64 = 100;

/// The named bounds the hook bar reads. Each names its gen3 setting (fleetd/defaults.d/bones.json) with gen3's default,
/// so the bar has one source of truth; a state root's flat settings.json overrides them through the duty 5 settings
/// layer when the hub look reads it.
#[derive(Clone, Copy, Debug)]
pub struct HookBarSettings {
    pub recent_window_s: f64,
    pub recent_min_calls: u64,
    pub steady_min_calls: u64,
    pub bar_ms: f64,
}

impl Default for HookBarSettings {
    fn default() -> Self {
        Self {
            recent_window_s: HOOK_RECENT_WINDOW_S,
            recent_min_calls: HOOK_RECENT_MIN_CALLS,
            steady_min_calls: P99_MIN_SAMPLES as u64, // stack.hub.hook_min_calls
            bar_ms: 1000.0,                           // stack.hub.hook_p99_ms
        }
    }
}

/// The Python front's tail summary (gen3 `fleetd/hooks/tail.py` `Meter.summary`), the reading shape the bar consumes.
#[derive(Clone, Debug, Default)]
pub struct PythonTail {
    /// The since-start steady group (over the retained minutes); `both_fronts`' python half.
    pub steady: HistGroup,
    /// The last `stack.hook_recent_window_s` of steady calls; absent when the front keeps no window ring.
    pub window: Option<HistWindow>,
    pub bin_ms: Option<u64>,
    pub error: Option<String>,
    pub steady_unanswered: u64,
    /// The lifetime diagnostic (retains startup forever), printed beside the bar, never a health verdict.
    pub since_start: Option<Lifetime>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Lifetime {
    pub p99_ms: Option<u64>,
    pub p99_censored: bool,
    pub count: u64,
    pub unanswered: u64,
}

/// A hook reading: the Python front's tail plus the native front's reading, either possibly absent.
#[derive(Clone, Copy, Default)]
pub struct HookReading<'a> {
    pub tail: Option<&'a PythonTail>,
    pub native: Option<&'a NativeFronts>,
}

#[derive(Clone, Debug)]
pub struct SteadyHook {
    pub state: LayerState,
    pub p99_ms: Option<u64>,
    pub bar_ms: f64,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct WindowHook {
    pub state: LayerState,
    pub p99_ms: Option<u64>,
    pub bar_ms: f64,
    pub count: u64,
    pub window_s: Option<f64>,
    pub need: u64,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct HookBar {
    pub state: LayerState,
    pub p99_ms: Option<u64>,
    pub bar_ms: f64,
    pub window: Option<WindowHook>,
    pub text: String,
}

/// Gen3 `native_warming`: `(age_s, start_window_s, served, handed_back)` while a native front is inside its own start
/// window (a restart's counters began at zero, so no steady number of it exists yet), else None.
fn native_warming(native: &NativeFronts) -> Option<(f64, f64, u64, u64)> {
    let age = native.age_s?;
    let window = native.start_window_s?;
    if age >= window {
        return None;
    }
    Some((age, window, native.startup_answered, native.startup_handed_back))
}

fn hook_number(value: Option<u64>, censored: bool) -> String {
    match value {
        None => "unmeasured".into(),
        Some(v) => format!("{}{v:.0}ms", if censored { ">=" } else { "~" }),
    }
}

/// Gen3 `_span`: "15 min" for a whole number of minutes, else "{n}s".
fn span(seconds: f64) -> String {
    if seconds.rem_euclid(60.0) == 0.0 {
        format!("{} min", fmt_g(seconds / 60.0))
    } else {
        format!("{}s", fmt_g(seconds))
    }
}

/// Gen3 `_judge_hook`: `(state, p99_ms)` of a both-fronts group against `bar`. Unmeasured with too few or censored
/// calls, an error, or an upper bin edge whose bin straddles the bar (an upper edge is not an exact percentile and
/// cannot choose a side).
fn judge_hook(
    group: Option<&super::BothFrontsResult>,
    need: u64,
    bar: f64,
    bin_ms: u64,
    error: Option<&str>,
) -> (LayerState, Option<u64>) {
    let (count, value) = group.map_or((0, None), |g| (g.count, g.p99_ms));
    let censored = group.is_some_and(|g| g.p99_censored);
    let enough = group.is_some() && count >= need && !censored;
    let straddles = value.is_some_and(|v| {
        let lower = v.saturating_sub(bin_ms) as f64;
        lower < bar && bar <= v as f64
    });
    let state = if !enough || error.is_some() || straddles {
        LayerState::Unmeasured
    } else if value.is_some_and(|v| v as f64 >= bar) {
        LayerState::Broken
    } else {
        LayerState::Ok
    };
    (state, value)
}

fn bin_of(native: Option<&NativeFronts>, tail: Option<&PythonTail>) -> u64 {
    native
        .map(|n| n.bin_ms)
        .filter(|&b| b != 0)
        .or_else(|| tail.and_then(|t| t.bin_ms).filter(|&b| b != 0))
        .unwrap_or(0)
}

/// Gen3 `steady_hook`: the bar over the steady walls a seat waits for across both fronts (`both_fronts`) over the
/// retained minutes, against `stack.hub.hook_p99_ms`; None when neither front's tail was read. A restart's start window
/// reads warming with what it last read, never the zeroed native half beside Python's walls. The lifetime total prints
/// beside it as a diagnostic, never a second health verdict (not even UNKNOWN, which would keep a healthy hub unknown).
pub fn steady_hook(settings: &HookBarSettings, r: &HookReading) -> Option<SteadyHook> {
    let (tail, native) = (r.tail, r.native);
    if tail.is_none() && native.is_none() {
        return None;
    }
    let need = settings.steady_min_calls.max(P99_MIN_SAMPLES as u64);
    let bar = settings.bar_ms;
    let res = match native {
        Some(n) => both_fronts(tail.map(|t| &t.steady), tail.and_then(|t| t.bin_ms), n),
        None => Err("native front unread: no reading".to_string()),
    };
    let (group, unread) = match res {
        Ok(g) => (Some(g), String::new()),
        Err(why) => (None, why),
    };
    let count = group.as_ref().map_or(0, |g| g.count);
    let error = tail.and_then(|t| t.error.clone());
    let bin_ms = bin_of(native, tail);
    let (state, value) = judge_hook(group.as_ref(), need, bar, bin_ms, error.as_deref());
    let censored = group.as_ref().is_some_and(|g| g.p99_censored);
    let mut text = if group.is_none() && native.is_some_and(|n| native_warming(n).is_some()) {
        format!("steady-state hook p99 warming: {unread}; no steady reading since the hub started")
    } else {
        let unanswered = tail.map_or(0, |t| t.steady_unanswered);
        let mut t = format!(
            "steady-state hook p99 {} over {count} calls, {unanswered} unanswered",
            hook_number(value, censored)
        );
        match &group {
            Some(g) => t.push_str(&format!(" (both fronts: {})", g.line)),
            None => {
                t.push(';');
                t.push_str(&unread);
            }
        }
        t
    };
    if group.as_ref().is_some_and(|g| count < need || g.p99_censored) {
        text.push_str(&format!(" (needs {need} uncensored calls)"));
    }
    if let Some(e) = &error {
        text.push_str(&format!("; {e}"));
    }
    // rust_sole: no Python front exists, so there is no Python since-start diagnostic to print beside the bar.
    if !native.is_some_and(|n| n.sole) {
        let total = tail.and_then(|t| t.since_start).unwrap_or_default();
        let statistic = if total.count >= P99_MIN_SAMPLES as u64 {
            "p99"
        } else {
            "sparse maximum"
        };
        text.push_str(&format!(
            "; python since start diagnostic {statistic} {} over {} calls, {} unanswered (not a health bar)",
            hook_number(total.p99_ms, total.p99_censored),
            total.count,
            total.unanswered
        ));
    }
    Some(SteadyHook {
        state,
        p99_ms: value,
        bar_ms: bar,
        text,
    })
}

/// Gen3 `window_hook`: the steady calls both fronts answered in the last `stack.hook_recent_window_s` (each front's
/// `window` group), merged by call as the steady bar merges them (`both_fronts`); None when neither front's tail was
/// read. A native front that gives no window group (an older fleetd-rs) says so and judges nothing here, so the
/// since-start reading keeps judging. A window under `stack.hook_recent_min_calls` is UNMEASURED, never a confident
/// number.
pub fn window_hook(settings: &HookBarSettings, r: &HookReading) -> Option<WindowHook> {
    let (tail, native) = (r.tail, r.native);
    if tail.is_none() && native.is_none() {
        return None;
    }
    let need = settings.recent_min_calls.max(P99_MIN_SAMPLES as u64);
    let bar = settings.bar_ms;
    let mut out = WindowHook {
        state: LayerState::Unmeasured,
        p99_ms: None,
        bar_ms: bar,
        count: 0,
        window_s: None,
        need,
        text: String::new(),
    };
    // Substitute each front's window group for its answered/handed-back halves, so both_fronts merges the window. A
    // native front present in the reading must carry a window group; an older fleetd-rs that gives none says so and
    // judges nothing here, so the since-start reading keeps judging (gen3 window_hook: `if isinstance(native, dict) and
    // "answered" in native: window = native.get("window"); if not isinstance(window, dict): return "unread: ..."`).
    let mut native_eff = native.cloned();
    if let Some(n) = native {
        match &n.window {
            Some(w) => {
                out.window_s = Some(w.window_s);
                native_eff = Some(NativeFronts {
                    answered: w.answered.clone(),
                    handed_back: w.handed_back.clone(),
                    ..n.clone()
                });
            }
            None => {
                out.text = "unread: the native front gives no window group (a front older than \
                            stack.hook_recent_window_s)"
                    .into();
                return Some(out);
            }
        }
    }
    let py_window = tail.and_then(|t| t.window.as_ref());
    if out.window_s.is_none() {
        out.window_s = py_window.map(|w| w.window_s);
    }
    let py_group = py_window.map(|w| &w.answered);
    let py_bin = tail.and_then(|t| t.bin_ms);
    let group = match &native_eff {
        Some(n) => both_fronts(py_group, py_bin, n),
        None => Err("native front unread: no reading".to_string()),
    };
    let group = match group {
        Ok(g) => g,
        Err(why) => {
            out.text = format!("unread: {why}");
            return Some(out);
        }
    };
    let bin_ms = bin_of(native_eff.as_ref(), tail);
    let (state, value) = judge_hook(Some(&group), need, bar, bin_ms, None);
    out.state = state;
    out.p99_ms = value;
    out.count = group.count;
    out.text = format!(
        "{} over {} calls in {}s (both fronts: {})",
        hook_number(value, group.p99_censored),
        group.count,
        fmt_g(out.window_s.unwrap_or(0.0)),
        group.line
    );
    if group.count < need || group.p99_censored {
        out.text.push_str(&format!(" (needs {need} uncensored calls)"));
    }
    Some(out)
}

/// Gen3 `hook_bar`: the hub's hook bar. It judges the last `stack.hook_recent_window_s` of both fronts' steady calls
/// (`window_hook`) once that has enough calls, and prints the since-start steady reading (`steady_hook`) beside it as a
/// diagnostic; with too few calls in the window, or no window group from a front, the since-start reading judges and the
/// window says why it could not. None when neither front's tail was read.
pub fn hook_bar(settings: &HookBarSettings, r: &HookReading) -> Option<HookBar> {
    let steady = steady_hook(settings, r)?;
    let window = window_hook(settings, r);
    let label = format!(
        "last {} hook p99 (both fronts)",
        span(window.as_ref().and_then(|w| w.window_s).unwrap_or(settings.recent_window_s))
    );
    let judges_window = window
        .as_ref()
        .is_some_and(|w| matches!(w.state, LayerState::Ok | LayerState::Broken));
    if judges_window {
        let w = window.clone().expect("judges_window implies Some");
        let text = format!(
            "{label} {}; since start, a diagnostic: {}",
            w.text, steady.text
        );
        return Some(HookBar {
            state: w.state,
            p99_ms: w.p99_ms,
            bar_ms: steady.bar_ms,
            window: Some(w),
            text,
        });
    }
    let why = window
        .as_ref()
        .map(|w| w.text.clone())
        .filter(|t| !t.is_empty())
        .unwrap_or_else(|| "unread".into());
    let text = format!(
        "{}; {label} {why}, so the since-start reading judges",
        steady.text
    );
    Some(HookBar {
        state: steady.state,
        p99_ms: steady.p99_ms,
        bar_ms: steady.bar_ms,
        window,
        text,
    })
}

fn parse_hist_group(raw: Option<&serde_json::Value>, bin_ms: u64, max_ms: u64) -> HistGroup {
    let Some(obj) = raw.and_then(serde_json::Value::as_object) else {
        return HistGroup::default();
    };
    let count = obj.get("count").and_then(serde_json::Value::as_u64).unwrap_or(0);
    let mut hist = std::collections::BTreeMap::new();
    if let Some(h) = obj.get("hist").and_then(serde_json::Value::as_object) {
        for (k, v) in h {
            if let (Ok(idx), Some(n)) = (k.parse::<u64>(), v.as_f64().filter(|x| x.is_finite() && *x >= 0.0)) {
                hist.insert(idx, n);
            }
        }
    }
    let p99_ms = (count > 0 && bin_ms > 0)
        .then(|| super::upper_p99(&hist, count, bin_ms))
        .flatten();
    HistGroup { count, hist, p99_ms, p99_censored: p99_ms.is_some_and(|v| v > max_ms) }
}

/// Convert duty 6's `FrontTail::summary` JSON (`hook.stats` `tail_fronts`) into a sole-front [`NativeFronts`]
/// for [`hook_bar`]. A malformed summary returns `NativeFronts` with `error` set so the bar reads unmeasured.
pub fn native_from_tail_summary(summary: &serde_json::Value) -> NativeFronts {
    let Some(obj) = summary.as_object() else {
        return NativeFronts { sole: true, error: Some("tail_fronts summary is not an object".into()), ..NativeFronts::default() };
    };
    let bin_ms = obj.get("bin_ms").and_then(serde_json::Value::as_u64).unwrap_or(0);
    let max_ms = obj.get("max_ms").and_then(serde_json::Value::as_u64).unwrap_or(0);
    if bin_ms == 0 || max_ms == 0 {
        return NativeFronts { sole: true, error: Some("tail_fronts summary missing bin_ms/max_ms".into()), ..NativeFronts::default() };
    }
    let age_s = obj.get("age_s").and_then(serde_json::Value::as_f64).filter(|x| x.is_finite());
    let start_window_s = obj.get("start_window_s").and_then(serde_json::Value::as_f64).filter(|x| x.is_finite());
    let startup = obj.get("startup").and_then(serde_json::Value::as_object);
    let startup_answered = startup.and_then(|s| s.get("answered")).and_then(serde_json::Value::as_u64).unwrap_or(0);
    let startup_handed_back = startup.and_then(|s| s.get("handed_back")).and_then(serde_json::Value::as_u64).unwrap_or(0);
    let answered = parse_hist_group(obj.get("answered"), bin_ms, max_ms);
    let handed_back = parse_hist_group(obj.get("handed_back"), bin_ms, max_ms);
    let window = obj.get("window").and_then(serde_json::Value::as_object).map(|w| HistWindow {
        window_s: w.get("window_s").and_then(serde_json::Value::as_f64).unwrap_or(0.0),
        answered: parse_hist_group(w.get("answered"), bin_ms, max_ms),
        handed_back: parse_hist_group(w.get("handed_back"), bin_ms, max_ms),
    });
    NativeFronts {
        sole: true,
        absent: None,
        error: None,
        bin_ms,
        max_ms,
        age_s,
        start_window_s,
        startup_answered,
        startup_handed_back,
        answered,
        handed_back,
        window,
    }
}
