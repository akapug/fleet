//! Desktop-stall hub readings for `fleet q stack`: `timer-wake p99` and `keystroke echo`.

use super::{fmt_g, LayerState, StackItem, P99_MIN_SAMPLES};
use crate::desktop_wake::expand_home;
use crate::settings::value;
use fleetd_infra::filecache::{hold_newest, touch, FileStamp};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

const STALL_RECEIPT_MAX_BYTES: u64 = 4 << 20;
const STALL_CACHE_CAP: usize = 8;

struct StallCacheEntry {
    path: PathBuf,
    stamp: FileStamp,
    runs: Arc<BTreeMap<String, Value>>,
}

static STALL_CACHE: OnceLock<Mutex<Vec<StallCacheEntry>>> = OnceLock::new();

fn stall_cache() -> &'static Mutex<Vec<StallCacheEntry>> {
    STALL_CACHE.get_or_init(|| {
        Mutex::new(Vec::new())
    })
}

fn evict_stall(path: &Path) {
    if let Ok(mut guard) = stall_cache().lock() {
        guard.retain(|e| e.path != path);
    }
}

/// Catalog settings governing `timer-wake p99` and `keystroke echo` on `fleet q stack`.
#[derive(Clone, Debug, PartialEq)]
pub struct StallSettings {
    pub receipt_file: String,
    pub run_max_age_s: f64,
    pub runs_judged: usize,
    pub timer_wake_p99_ms: f64,
    pub timer_wake_max_ms: f64,
    pub echo_p99_ms: f64,
    /// So many readings running over the p99 bar break the item; one or two are shown.
    pub echo_p99_runs: usize,
    pub echo_tail_ms: f64,
    pub echo_tail_trips_max: u64,
    pub echo_hard_max_ms: f64,
}

/// Number of newest desktop-stall runs judged together (`stack.hub.stall_runs_judged`).
const STALL_RUNS_JUDGED: usize = 4;
/// Single-sample timer-wake hard ceiling in ms (`stack.hub.timer_wake_max_ms`).
const TIMER_WAKE_MAX_MS: f64 = 16.7;
/// Keystroke echo tail threshold in ms (`stack.hub.echo_tail_ms`).
const ECHO_TAIL_MS: f64 = 100.0;
/// Maximum keystroke echo tail trips per run (`stack.hub.echo_tail_trips_max`).
const ECHO_TAIL_TRIPS_MAX: u64 = 10;
/// Single-sample keystroke echo hard ceiling in ms (`stack.hub.echo_hard_max_ms`).
const ECHO_HARD_MAX_MS: f64 = 250.0;

impl StallSettings {
    pub(crate) fn read(values: &Map<String, Value>) -> Result<Self, String> {
        Ok(Self {
            receipt_file: value(values, "bones.goal.stall_receipt_file")?
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            run_max_age_s: 604_800.0,
            runs_judged: STALL_RUNS_JUDGED,
            timer_wake_p99_ms: 2.0,
            timer_wake_max_ms: TIMER_WAKE_MAX_MS,
            echo_p99_ms: 50.0,
            echo_p99_runs: 3,
            echo_tail_ms: ECHO_TAIL_MS,
            echo_tail_trips_max: ECHO_TAIL_TRIPS_MAX,
            echo_hard_max_ms: ECHO_HARD_MAX_MS,
        })
    }
}

/// One look's read of the desktop-stall receipt.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct StallReading {
    pub path: Option<PathBuf>,
    pub runs: Option<Arc<BTreeMap<String, Value>>>,
    pub error: Option<String>,
}

fn resolve_path(
    raw: &str,
    release_root: Option<&Path>,
    global_dir: Option<&Path>,
    state_root: Option<&Path>,
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("bones.goal.stall_receipt_file is empty".into());
    }
    let mut expanded = trimmed.to_owned();
    if expanded.contains("{global}") {
        let Some(g) = global_dir.or(state_root) else {
            return Err(format!("cannot expand {{global}} in {trimmed}: no global dir bound"));
        };
        expanded = expanded.replace("{global}", &g.to_string_lossy());
    }
    if expanded.contains("{fleet}") {
        let Some(f) = global_dir.and_then(Path::parent).or_else(|| state_root.and_then(Path::parent)) else {
            return Err(format!("cannot expand {{fleet}} in {trimmed}: no fleet home bound"));
        };
        expanded = expanded.replace("{fleet}", &f.to_string_lossy());
    }
    let path = expand_home(&expanded, trimmed)?;
    if path.is_absolute() {
        return Ok(path);
    }
    for base in [release_root, state_root, global_dir].into_iter().flatten() {
        let candidate = base.join(&path);
        if candidate.exists() {
            return Ok(candidate);
        }
    }
    Ok(release_root
        .or(state_root)
        .or(global_dir)
        .map_or(path.clone(), |b| b.join(&path)))
}

/// Read the desktop-stall receipt once per stack look (bounded, O_NOFOLLOW; never fails open).
/// Settled regular files (`FileStamp::settled`) are cached in `STALL_CACHE` so unchanged 30 s
/// `stack-hub` looks skip both disk reads and full JSON decoding.
pub(crate) fn sample(
    settings: &StallSettings,
    release_root: Option<&Path>,
    global_dir: Option<&Path>,
    state_root: Option<&Path>,
) -> StallReading {
    sample_at(settings, release_root, global_dir, state_root, None)
}

fn sample_at(
    settings: &StallSettings,
    release_root: Option<&Path>,
    global_dir: Option<&Path>,
    state_root: Option<&Path>,
    now_s: Option<f64>,
) -> StallReading {
    let path = match resolve_path(&settings.receipt_file, release_root, global_dir, state_root) {
        Ok(p) => p,
        Err(e) => return StallReading { path: None, runs: None, error: Some(e) },
    };
    if let Some(stamp) = FileStamp::of_file(&path) {
        let settled = now_s.map_or_else(|| stamp.settled(), |t| stamp.settled_at(t));
        if settled && stamp.len <= STALL_RECEIPT_MAX_BYTES {
            if let Ok(mut guard) = stall_cache().lock() {
                if let Some(pos) = guard.iter().position(|e| e.path == path && e.stamp == stamp) {
                    let runs = Arc::clone(&guard[pos].runs);
                    touch(&mut guard, pos);
                    return StallReading { path: Some(path), runs: Some(runs), error: None };
                }
            }
        }
    }
    let (bytes, truncated, meta) = match fleetd_infra::fs::read_no_follow_meta(&path, STALL_RECEIPT_MAX_BYTES, false) {
        Ok(got) => got,
        Err(e) => {
            evict_stall(&path);
            return StallReading {
                error: Some(format!("no desktop-stall receipt at {}: {}", path.display(), e.kind())),
                path: Some(path),
                runs: None,
            };
        }
    };
    if truncated {
        evict_stall(&path);
        return StallReading {
            error: Some(format!(
                "desktop-stall receipt {} exceeds {} bytes",
                path.display(),
                STALL_RECEIPT_MAX_BYTES
            )),
            path: Some(path),
            runs: None,
        };
    }
    let doc: Value = match fleetd_infra::json::decode(&bytes) {
        Ok(v) => v,
        Err(e) => {
            evict_stall(&path);
            return StallReading {
                error: Some(format!("desktop-stall receipt {} did not parse as JSON: {e}", path.display())),
                path: Some(path),
                runs: None,
            };
        }
    };
    let Some(runs_obj) = doc.get("runs").and_then(Value::as_object) else {
        evict_stall(&path);
        return StallReading {
            error: Some(format!("desktop-stall receipt {} has no runs object", path.display())),
            path: Some(path),
            runs: None,
        };
    };
    let runs: Arc<BTreeMap<String, Value>> = Arc::new(runs_obj.iter().map(|(k, v)| (k.clone(), v.clone())).collect());
    let stamp = FileStamp::from_meta(&meta);
    if meta.file_type().is_file() && FileStamp::of_file(&path) == Some(stamp) {
        if let Ok(mut guard) = stall_cache().lock() {
            hold_newest(
                &mut guard,
                STALL_CACHE_CAP,
                StallCacheEntry { path: path.clone(), stamp, runs: Arc::clone(&runs) },
                |a, b| a.path == b.path,
            );
        }
    }
    StallReading { path: Some(path), runs: Some(runs), error: None }
}

// -- Civil date/time helpers (delegated to fleetd_infra::time; one copy of Gregorian calendar math) -------------------

fn epoch_utc(y: i64, m: i64, d: i64, hh: u32, mi: u32, ss: u32) -> Option<f64> {
    if !(1..=12).contains(&m) || d < 1 || hh >= 24 || mi >= 60 || ss >= 60 {
        return None;
    }
    let days = fleetd_infra::time::days_from_civil(y, m, d);
    if fleetd_infra::time::civil_from_days(days) != (y, m, d) {
        return None;
    }
    let secs = days * 86_400 + i64::from(hh) * 3600 + i64::from(mi) * 60 + i64::from(ss);
    Some(secs as f64)
}

fn run_stamp(name: &str, now: f64) -> Option<f64> {
    let core = name.strip_suffix('Z')?;
    if core.len() < 11 {
        return None;
    }
    let split = core.len() - 10;
    let (prefix, tail) = core.split_at(split);
    if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
        return None;
    }
    let b = tail.as_bytes();
    if b[0] != b'_' || b[5] != b'_' {
        return None;
    }
    let mm: i64 = tail[1..3].parse().ok()?;
    let dd: i64 = tail[3..5].parse().ok()?;
    let hh: u32 = tail[6..8].parse().ok()?;
    let mi: u32 = tail[8..10].parse().ok()?;
    let (cur_year, _, _) = fleetd_infra::time::civil_from_days((now / 86_400.0).floor() as i64);
    for year in [cur_year, cur_year - 1] {
        if let Some(ts) = epoch_utc(year, mm, dd, hh, mi, 0) {
            if ts <= now + 86_400.0 {
                return Some(ts);
            }
        }
    }
    None
}

/// Parse `"YYYY-MM-DD HH:MM [PST|PDT|UTC|Z]"` or `"YYYY-MM-DDTHH:MM:SS[Z]"` into epoch seconds.
fn parse_at(raw: &str) -> Option<f64> {
    let s = raw.trim();
    if s.len() < 16 {
        return None;
    }
    let b = s.as_bytes();
    if (b[10] != b' ' && b[10] != b'T') || b[13] != b':' {
        return None;
    }
    let (y, m, d) = fleetd_infra::time::parse_date(&s[0..10])?;
    let hh: u32 = s[11..13].parse().ok()?;
    let mi: u32 = s[14..16].parse().ok()?;
    let (ss, rest) = if s.len() >= 19 && b[16] == b':' {
        (s[17..19].parse::<u32>().ok()?, s[19..].trim())
    } else {
        (0, s[16..].trim())
    };
    let base = epoch_utc(y, m, d, hh, mi, ss)?;
    let offset_s = match rest {
        "" | "Z" | "UTC" | "GMT" => 0.0,
        "PST" => -8.0 * 3600.0,
        "PDT" => -7.0 * 3600.0,
        _ => return None,
    };
    Some(base - offset_s)
}

fn run_when(run: &Value, name: &str, now: f64) -> Option<f64> {
    if let Some(ts) = run_stamp(name, now) {
        return Some(ts);
    }
    let at = run
        .get("at")
        .and_then(Value::as_str)
        .or_else(|| run.get("load_end").and_then(|v| v.get("at")).and_then(Value::as_str))
        .or_else(|| run.get("load_start").and_then(|v| v.get("at")).and_then(Value::as_str))?;
    parse_at(at)
}

fn finite_nonneg(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|x| x.is_finite() && *x >= 0.0)
}

/// Select the newest `runs_judged` fresh runs starting with `kind`, returning `(window, stale_names)`.
fn fresh_window<'a>(
    runs: &'a BTreeMap<String, Value>,
    kind: &str,
    settings: &StallSettings,
    now: f64,
) -> (Vec<(&'a str, &'a Value)>, Vec<&'a str>) {
    let (mut fresh, mut stale) = (Vec::new(), Vec::new());
    for (name, run) in runs {
        if !name.starts_with(kind) {
            continue;
        }
        match run_when(run, name, now) {
            Some(when) if when <= now + 86_400.0 && now - when <= settings.run_max_age_s => {
                fresh.push((name.as_str(), run));
            }
            _ => stale.push(name.as_str()),
        }
    }
    let keep = settings.runs_judged.max(1);
    let start = fresh.len().saturating_sub(keep);
    (fresh.split_off(start), stale)
}

// -- Re-judging raw metrics (never reading stored `verdict`) ----------------------------------------------------------

struct WakeRunEval {
    state: LayerState,
    worst_p99: Option<f64>,
    worst_max: Option<f64>,
    /// Its p99 is over the bar: broken when it stands, or at once when it is over the hard max too.
    slow: bool,
    reasons: Vec<String>,
}

fn judge_wake_run(run: &Value, s: &StallSettings) -> WakeRunEval {
    let mut reasons = Vec::new();
    let mut fail = false;
    let mut slow = false;
    let mut unknown = false;
    let Some(place) = run.get("placement").and_then(Value::as_object) else {
        return WakeRunEval {
            state: LayerState::Unmeasured,
            worst_p99: None,
            worst_max: None,
            slow: false,
            reasons: vec!["missing placement metadata".into()],
        };
    };
    let in_app = place.get("in_app_slice").and_then(Value::as_bool).unwrap_or(false);
    let nice = place.get("nice").and_then(Value::as_i64);
    if !in_app || nice != Some(0) {
        unknown = true;
        reasons.push(format!(
            "probe ran in {} at nice {:?}, not app.slice at 0",
            place.get("cgroup").and_then(Value::as_str).unwrap_or("?"),
            nice
        ));
    }
    match finite_nonneg(run.get("self_cost_pct")) {
        None => {
            unknown = true;
            reasons.push("probe self_cost_pct unread".into());
        }
        Some(cost) if cost > crate::desktop_wake::SELF_COST_MAX_PCT => {
            unknown = true;
            reasons.push(format!(
                "probe spent {cost:.2}% of a core, over {}%",
                fmt_g(crate::desktop_wake::SELF_COST_MAX_PCT)
            ));
        }
        Some(_) => {}
    }
    let Some(phases) = run.get("phases").and_then(Value::as_array).filter(|p| !p.is_empty()) else {
        return WakeRunEval {
            state: LayerState::Unmeasured,
            worst_p99: None,
            worst_max: None,
            slow: false,
            reasons: vec!["no wake phases recorded".into()],
        };
    };
    let (mut worst_p99, mut worst_max) = (None::<f64>, None::<f64>);
    for phase in phases {
        let pname = phase.get("phase").and_then(Value::as_str).unwrap_or("phase");
        let Some(wake) = phase.get("wake").and_then(Value::as_object) else {
            unknown = true;
            reasons.push(format!("{pname}: missing wake metrics"));
            continue;
        };
        let wakes = wake.get("wakes").and_then(Value::as_u64).unwrap_or(0);
        if wakes == 0 {
            unknown = true;
            reasons.push(format!("{pname}: no wakes"));
            continue;
        }
        let (Some(p99), Some(max)) = (finite_nonneg(wake.get("p99_ms")), finite_nonneg(wake.get("max_ms"))) else {
            unknown = true;
            reasons.push(format!("{pname}: p99_ms/max_ms unread"));
            continue;
        };
        worst_p99 = Some(worst_p99.map_or(p99, |w| w.max(p99)));
        worst_max = Some(worst_max.map_or(max, |w| w.max(max)));
        if p99 >= s.timer_wake_p99_ms {
            slow = true;
            reasons.push(format!("{pname}: wake p99 {p99:.2}ms >= {}ms", fmt_g(s.timer_wake_p99_ms)));
        }
        if max >= s.timer_wake_max_ms {
            fail = true;
            reasons.push(format!("{pname}: wake max {max:.2}ms >= {}ms", fmt_g(s.timer_wake_max_ms)));
        }
    }
    let state = if fail {
        LayerState::Broken
    } else if unknown {
        LayerState::Unmeasured
    } else {
        LayerState::Ok
    };
    WakeRunEval { state, worst_p99, worst_max, slow, reasons }
}

fn echo_trips_over(shape: &Map<String, Value>, tail_ms: f64, max_ms: f64) -> u64 {
    if let Some(over_map) = shape.get("over_ms").and_then(Value::as_object) {
        for (k, v) in over_map {
            if let (Ok(bucket), Some(n)) = (k.parse::<f64>(), v.as_u64()) {
                if (bucket - tail_ms).abs() < 1e-6 {
                    return n;
                }
            }
        }
    }
    u64::from(max_ms > tail_ms)
}

struct EchoRunEval {
    state: LayerState,
    worst_p99: Option<f64>,
    worst_max: Option<f64>,
    worst_tail: u64,
    total_unanswered: u64,
    /// Its p99 is over the bar: broken when it stands, or at once when it is over the tail too.
    slow: bool,
    reasons: Vec<String>,
}

fn judge_echo_run(run: &Value, s: &StallSettings) -> EchoRunEval {
    let mut reasons = Vec::new();
    let mut fail = false;
    let mut slow = false;
    let mut unknown = false;
    if let Some(driver) = run.get("driver").filter(|v| !v.is_null()) {
        let ok = driver.get("in_app_slice").and_then(Value::as_bool).unwrap_or(false)
            && driver.get("nice").and_then(Value::as_i64) == Some(0);
        if !ok {
            return EchoRunEval {
                state: LayerState::Unmeasured,
                worst_p99: None,
                worst_max: None,
                worst_tail: 0,
                total_unanswered: 0,
                slow: false,
                reasons: vec!["probe driver did not run in app.slice at nice 0".into()],
            };
        }
    }
    let Some(phases) = run.get("phases").and_then(Value::as_array).filter(|p| !p.is_empty()) else {
        return EchoRunEval {
            state: LayerState::Unmeasured,
            worst_p99: None,
            worst_max: None,
            worst_tail: 0,
            total_unanswered: 0,
            slow: false,
            reasons: vec!["no echo phases recorded".into()],
        };
    };
    let (mut worst_p99, mut worst_max, mut worst_tail, mut total_unanswered) = (None::<f64>, None::<f64>, 0u64, 0u64);
    for phase in phases {
        let pname = phase.get("phase").and_then(Value::as_str).unwrap_or("phase");
        let Some(echo) = phase.get("echo").and_then(Value::as_object) else {
            unknown = true;
            reasons.push(format!("{pname}: missing echo metrics"));
            continue;
        };
        if phase.get("placed_as_asked").and_then(Value::as_bool) == Some(false) {
            unknown = true;
            reasons.push(format!("{pname}: probe placement mismatch (not judged)"));
            continue;
        }
        let wakes = echo.get("wakes").and_then(Value::as_u64).unwrap_or(0);
        if wakes < P99_MIN_SAMPLES as u64 {
            unknown = true;
            reasons.push(format!("{pname}: only {wakes} echoed trips (needs {P99_MIN_SAMPLES})"));
            continue;
        }
        let silent_tail = echo.get("silent_tail").and_then(Value::as_u64).unwrap_or(0);
        if silent_tail > 0 {
            unknown = true;
            reasons.push(format!("{pname}: pane host went silent for last {silent_tail} asks"));
        }
        let Some(unanswered) = echo.get("unanswered").and_then(Value::as_u64) else {
            unknown = true;
            reasons.push(format!("{pname}: unanswered count unread"));
            continue;
        };
        let (Some(p99), Some(max)) = (finite_nonneg(echo.get("p99_ms")), finite_nonneg(echo.get("max_ms"))) else {
            unknown = true;
            reasons.push(format!("{pname}: echo p99_ms/max_ms unread"));
            continue;
        };
        let over_tail = echo_trips_over(echo, s.echo_tail_ms, max);
        worst_p99 = Some(worst_p99.map_or(p99, |w| w.max(p99)));
        worst_max = Some(worst_max.map_or(max, |w| w.max(max)));
        worst_tail = worst_tail.max(over_tail);
        total_unanswered = total_unanswered.saturating_add(unanswered);
        if unanswered > 0 {
            fail = true;
            reasons.push(format!("{pname}: {unanswered} unanswered keys"));
        }
        let hub_out = phase.get("hub_out").and_then(|h| finite_nonneg(h.get("p99_ms")));
        for (what, p99) in [Some(("echo", p99)), hub_out.map(|p| ("hub_out", p))].into_iter().flatten().filter(|(_, p)| *p >= s.echo_p99_ms) {
            slow = true;
            // Over the tail, one reading is enough.
            fail |= p99 > s.echo_tail_ms;
            reasons.push(format!("{pname}: {what} p99 {p99:.2}ms >= {}ms", fmt_g(s.echo_p99_ms)));
        }
        if over_tail > s.echo_tail_trips_max {
            fail = true;
            reasons.push(format!(
                "{pname}: {over_tail} trips over {}ms > {}",
                fmt_g(s.echo_tail_ms),
                s.echo_tail_trips_max
            ));
        }
        if max > s.echo_hard_max_ms {
            fail = true;
            reasons.push(format!("{pname}: echo max {max:.2}ms > {}ms", fmt_g(s.echo_hard_max_ms)));
        }
    }
    let state = if fail {
        LayerState::Broken
    } else if unknown {
        LayerState::Unmeasured
    } else {
        LayerState::Ok
    };
    EchoRunEval { state, worst_p99, worst_max, worst_tail, total_unanswered, slow, reasons }
}

/// Hub items `timer-wake p99` and `keystroke echo` from the desktop-stall receipt.
pub(crate) fn items(s: &StallSettings, reading: &StallReading, now: f64) -> Vec<StackItem> {
    let wake_bar = format!(
        "p99 < {}ms, max < {}ms, self_cost <= {}%",
        fmt_g(s.timer_wake_p99_ms),
        fmt_g(s.timer_wake_max_ms),
        fmt_g(crate::desktop_wake::SELF_COST_MAX_PCT)
    );
    let echo_bar = format!(
        "p99 < {}ms ({} running over it break it, or one over {}ms), tail(>{}ms) <= {}, max <= {}ms, 0 unanswered",
        fmt_g(s.echo_p99_ms),
        s.echo_p99_runs.clamp(1, s.runs_judged.max(1)),
        fmt_g(s.echo_tail_ms),
        fmt_g(s.echo_tail_ms),
        s.echo_tail_trips_max,
        fmt_g(s.echo_hard_max_ms)
    );
    let Some(runs) = &reading.runs else {
        let why = reading
            .error
            .clone()
            .unwrap_or_else(|| "desktop-stall receipt not read".into());
        return vec![
            StackItem::new("timer-wake p99", LayerState::Unmeasured, why.clone(), wake_bar),
            StackItem::new("keystroke echo", LayerState::Unmeasured, why, echo_bar),
        ];
    };
    vec![wake_item(s, runs, now, wake_bar), echo_item(s, runs, now, echo_bar)]
}

fn wake_item(s: &StallSettings, runs: &BTreeMap<String, Value>, now: f64, bar: String) -> StackItem {
    let (window, stale) = fresh_window(runs, "steady", s, now);
    if window.is_empty() {
        let newest = stale.last().copied().unwrap_or("none");
        return StackItem::new(
            "timer-wake p99",
            LayerState::Unmeasured,
            format!(
                "no fresh steady run within {}s (newest stale: {newest})",
                fmt_g(s.run_max_age_s)
            ),
            bar,
        );
    }
    let (mut any_broken, mut any_unmeasured, mut pass_n) = (false, false, 0usize);
    let (mut worst_p99, mut worst_max) = (None::<f64>, None::<f64>);
    // The readings running, up to the newest, whose p99 is over the bar; one that measured nothing neither counts
    // nor ends them. Composed with the echo setting: the same number of running readings breaks this item too.
    let (mut slow, stands) = (0usize, s.echo_p99_runs.clamp(1, s.runs_judged.max(1)));
    let mut notes = Vec::new();
    let mut names = Vec::new();
    for (name, run) in &window {
        names.push(*name);
        let ev = judge_wake_run(run, s);
        if let Some(v) = ev.worst_p99 {
            worst_p99 = Some(worst_p99.map_or(v, |w| w.max(v)));
        }
        if let Some(v) = ev.worst_max {
            worst_max = Some(worst_max.map_or(v, |w| w.max(v)));
        }
        if ev.slow { slow += 1; } else if ev.state != LayerState::Unmeasured { slow = 0; }
        match ev.state {
            LayerState::Broken => {
                any_broken = true;
                notes.push(format!("{name}: {}", ev.reasons.join("; ")));
            }
            LayerState::Unmeasured => {
                any_unmeasured = true;
                notes.push(format!("{name}: {}", ev.reasons.join("; ")));
            }
            LayerState::Ok | LayerState::Amber if ev.slow => notes.push(format!("{name}: {}", ev.reasons.join("; "))),
            LayerState::Ok | LayerState::Amber => pass_n += 1,
        }
    }
    let state = if any_broken || slow >= stands {
        LayerState::Broken
    } else if any_unmeasured {
        LayerState::Unmeasured
    } else if slow > 0 {
        notes.push(format!("shown, not broken: slow in the last {slow}, broken at {stands} running"));
        LayerState::Amber
    } else {
        LayerState::Ok
    };
    let head = match (worst_p99, worst_max) {
        (Some(p99), Some(max)) => format!("p99 {p99:.2}ms, max {max:.2}ms"),
        _ => "metrics unread".into(),
    };
    let tail = if notes.is_empty() {
        format!("({}; {pass_n}/{} fresh pass)", names.join(", "), window.len())
    } else {
        format!("({}; {})", names.join(", "), notes.join("; "))
    };
    StackItem::new("timer-wake p99", state, format!("{head} {tail}"), bar)
}

fn echo_item(s: &StallSettings, runs: &BTreeMap<String, Value>, now: f64, bar: String) -> StackItem {
    let (window, stale) = fresh_window(runs, "echo", s, now);
    if window.is_empty() {
        let newest = stale.last().copied().unwrap_or("none");
        return StackItem::new(
            "keystroke echo",
            LayerState::Unmeasured,
            format!(
                "no fresh echo run within {}s (newest stale: {newest})",
                fmt_g(s.run_max_age_s)
            ),
            bar,
        );
    }
    let (mut any_broken, mut any_unmeasured, mut pass_n) = (false, false, 0usize);
    let (mut worst_p99, mut worst_max, mut worst_tail, mut total_unanswered) = (None::<f64>, None::<f64>, 0u64, 0u64);
    // The readings running, up to the newest, whose p99 is over the bar; one that measured nothing neither counts nor ends them.
    let (mut slow, stands) = (0usize, s.echo_p99_runs.clamp(1, s.runs_judged.max(1)));
    let mut notes = Vec::new();
    let mut names = Vec::new();
    for (name, run) in &window {
        names.push(*name);
        let ev = judge_echo_run(run, s);
        if let Some(v) = ev.worst_p99 {
            worst_p99 = Some(worst_p99.map_or(v, |w| w.max(v)));
        }
        if let Some(v) = ev.worst_max {
            worst_max = Some(worst_max.map_or(v, |w| w.max(v)));
        }
        worst_tail = worst_tail.max(ev.worst_tail);
        total_unanswered = total_unanswered.saturating_add(ev.total_unanswered);
        if ev.slow { slow += 1; } else if ev.state != LayerState::Unmeasured { slow = 0; }
        match ev.state {
            LayerState::Broken => {
                any_broken = true;
                notes.push(format!("{name}: {}", ev.reasons.join("; ")));
            }
            LayerState::Unmeasured => {
                any_unmeasured = true;
                notes.push(format!("{name}: {}", ev.reasons.join("; ")));
            }
            LayerState::Ok | LayerState::Amber if ev.slow => notes.push(format!("{name}: {}", ev.reasons.join("; "))),
            LayerState::Ok | LayerState::Amber => pass_n += 1,
        }
    }
    let state = if any_broken || slow >= stands {
        LayerState::Broken
    } else if any_unmeasured {
        LayerState::Unmeasured
    } else if slow > 0 {
        notes.push(format!("shown, not broken: slow in the last {slow}, broken at {stands} running"));
        LayerState::Amber
    } else {
        LayerState::Ok
    };
    let head = match (worst_p99, worst_max) {
        (Some(p99), Some(max)) => format!(
            "p99 {p99:.2}ms, max {max:.2}ms, tail(>{}ms) {worst_tail}, {total_unanswered} unanswered",
            fmt_g(s.echo_tail_ms)
        ),
        _ => "metrics unread".into(),
    };
    let tail = if notes.is_empty() {
        format!("({}; {pass_n}/{} fresh pass)", names.join(", "), window.len())
    } else {
        format!("({}; {})", names.join(", "), notes.join("; "))
    };
    StackItem::new("keystroke echo", state, format!("{head} {tail}"), bar)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The receipt's DEFAULT is a state path, not a repo-relative one. A release tree is replaced on every deploy, so a
    /// receipt written under it is lost and the gate reads UNMEASURED forever.
    #[test]
    fn the_receipt_default_resolves_under_the_state_root_not_a_release_tree() {
        let s = StallSettings::read(&Map::new()).expect("the named defaults");
        let state = PathBuf::from("/state");
        let release = PathBuf::from("/release");
        let got = resolve_path(&s.receipt_file, Some(&release), None, Some(&state)).expect("resolves");
        assert!(got.starts_with(&state), "the default receipt lands under the state root: {got:?}");
        assert!(!got.starts_with(&release), "never under a release tree that the next deploy replaces: {got:?}");
    }

    /// A receipt AT the state path is READ and MEASURED: the wake item stops reading Unmeasured. This is the whole
    /// point of the path change — the reader and the writer must agree on a path that survives a deploy.
    #[test]
    fn a_receipt_at_the_state_path_measures_the_wake_leg() {
        let dir = std::env::temp_dir().join(format!("stall-receipt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("staging")).unwrap();
        let receipt = json!({"runs": {"steady_1213_2359Z": {
            "placement": {"in_app_slice": true, "nice": 0, "cgroup": "app.slice"},
            "self_cost_pct": 0.5,
            "phases": [{"phase": "steady", "wake": {"wakes": 60000, "p99_ms": 0.9, "max_ms": 3.1}}]
        }}});
        std::fs::write(dir.join("staging/desktop-stall-1108-full.json"), receipt.to_string()).unwrap();
        let s = StallSettings::read(&Map::new()).expect("the named defaults");
        let reading = sample(&s, None, None, Some(&dir));
        assert!(reading.runs.is_some(), "the receipt at the state path is read: {reading:?}");
        // `now` is the receipt's own moment, so the run is fresh against the default max age.
        let items = items(&s, &reading, run_stamp("steady_1213_2359Z", 1.0e9).expect("a stamped run") + 60.0);
        let wake = items.iter().find(|i| i.item == "timer-wake p99").expect("the wake item");
        assert_ne!(wake.state, LayerState::Unmeasured, "a read receipt measures the leg: {wake:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// danger: reached-people: stack-hub runs stall::sample every 30 s and re-read + JSON-decoded the ~600 KiB receipt uncached (~166 MB/3h)
    #[cfg(target_os = "linux")]
    #[test]
    fn stall_sample_caches_settled_receipt_and_invalidates_edits() {
        let dir = std::env::temp_dir().join(format!("stall-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("staging")).unwrap();
        let path = dir.join("staging/desktop-stall-1108-full.json");
        let pad = "x".repeat(3200);
        let mk_receipt = |p99: f64| {
            let mut runs = Map::new();
            for i in 0..180usize {
                runs.insert(
                    format!("steady_1225_{:02}{:02}Z", i / 60, i % 60),
                    json!({
                        "placement": {"in_app_slice": true, "nice": 0, "cgroup": "app.slice"},
                        "self_cost_pct": 0.5,
                        "pad": pad,
                        "phases": [{"phase": "steady", "wake": {"wakes": 60000, "p99_ms": p99, "max_ms": 3.1}}]
                    }),
                );
            }
            json!({"runs": runs}).to_string()
        };
        std::fs::write(&path, mk_receipt(0.9)).unwrap();
        let future = Some(fleetd_infra::time::now_epoch() + 10.0);
        let s = StallSettings::read(&Map::new()).unwrap();

        let c0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        let cold = sample_at(&s, None, None, Some(&dir), future);
        let cold_b = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(c0);
        assert!(cold.runs.as_ref().is_some_and(|r| r.len() == 180));
        assert!(cold_b >= 500_000, "cold read should read full ~600 KiB receipt, got {cold_b}");

        let w0 = fleetd_infra::proc::thread_read_bytes().unwrap();
        for _ in 0..10 {
            let warm = sample_at(&s, None, None, Some(&dir), future);
            assert_eq!(warm, cold);
        }
        let warm_b = fleetd_infra::proc::thread_read_bytes().unwrap().saturating_sub(w0);
        assert!(warm_b < 32 * 1024, "10 warm stall::sample calls over ~600 KiB receipt read {warm_b} B (expected < 32 KiB)");

        // Edit invalidates immediately (even before settling).
        std::fs::write(&path, mk_receipt(2.5)).unwrap();
        let edited = sample(&s, None, None, Some(&dir));
        assert_eq!(
            edited.runs.as_ref().and_then(|r| r.get("steady_1225_0000Z"))
                .and_then(|v| v["phases"][0]["wake"]["p99_ms"].as_f64()),
            Some(2.5)
        );

        // Corrupt JSON fails closed and evicts cached runs.
        std::fs::write(&path, "{").unwrap();
        assert!(sample_at(&s, None, None, Some(&dir), future).runs.is_none());

        // Symlink fails closed (O_NOFOLLOW) and never serves cached runs.
        let target = dir.join("staging/real.json");
        std::fs::write(&target, mk_receipt(1.1)).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(sample_at(&s, None, None, Some(&dir), future).runs.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One steady run with the placement and self cost the judge accepts, and the wake metrics under test.
    fn steady_run(p99: f64, max_ms: f64) -> Value {
        json!({
            "placement": {"in_app_slice": true, "nice": 0, "cgroup": "app.slice"},
            "self_cost_pct": 0.5,
            "phases": [{"phase": "steady", "wake": {"wakes": 60000, "p99_ms": p99, "max_ms": max_ms}}]
        })
    }

    #[test]
    fn one_wake_p99_over_the_bar_is_shown_and_breaks_only_when_it_stands() {
        let s = StallSettings::read(&Map::new()).expect("the named defaults");
        let now = epoch_utc(2026, 12, 31, 6, 0, 0).expect("a fixed now");
        let stands = s.echo_p99_runs.clamp(1, s.runs_judged.max(1));
        let read = |runs: Vec<(&str, Value)>| -> StackItem {
            let map: BTreeMap<String, Value> = runs.into_iter().map(|(n, v)| (n.to_owned(), v)).collect();
            let items = items(&s, &StallReading { runs: Some(Arc::new(map)), ..Default::default() }, now);
            items.iter().find(|i| i.item == "timer-wake p99").expect("the wake item").clone()
        };

        let red = read(vec![
            ("steady_1231_0550Z", steady_run(0.9, 3.1)),
            ("steady_1231_0551Z", steady_run(0.8, 3.0)),
            ("steady_1231_0552Z", steady_run(2.43, 3.45)),
            ("steady_1231_0553Z", steady_run(0.9, 3.1)),
        ]);
        assert_eq!(red.state, LayerState::Ok, "one run over the bar is not broken: {}", red.reading);
        assert!(
            red.reading.contains("wake p99 2.43ms"),
            "the single reading over the bar is shown in the text: {}",
            red.reading
        );

        // Green: the standing count reached — RUNNING over the bar — breaks at once.
        let standing_names: Vec<String> = (0..stands).map(|i| format!("steady_1231_055{i}Z")).collect();
        let standing: Vec<(&str, Value)> = standing_names
            .iter()
            .map(|n| (n.as_str(), steady_run(2.43, 3.45)))
            .collect();
        let green = read(standing);
        assert_eq!(green.state, LayerState::Broken, "{stands} running over the bar break it: {}", green.reading);

        // Green: one run over the hard max (16.7 ms) breaks at once, whatever the p99 bar.
        let hard = read(vec![("steady_1231_0550Z", steady_run(0.9, 17.0))]);
        assert_eq!(hard.state, LayerState::Broken, "one run over the hard max breaks at once: {}", hard.reading);
    }
}
