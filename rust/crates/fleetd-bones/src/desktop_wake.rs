//! Never blocks `bones-clock` or `bones-look`: each due tick dispatches one bounded worker thread (at most one
//! in flight at a time, cancelled promptly on drop) and returns immediately. Missing or unreachable Orca runtime
//! is recorded honestly as `status: "unmeasured"`, `verdict: "UNKNOWN"` with the exact reason — never faked.

use crate::clock::{safe_duration_secs, Body, Ctx, Mount, Outcome};
use crate::settings::{file_values, value};
use crate::stack_pass::look::{user_manager, Roots};
use crate::Bones;
use fleetd_infra::child;
use fleetd_infra::crypto::{hex_encode, random_bytes};
use fleetd_infra::fs::{read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::json::decode;
use fleetd_infra::peer::effective_uid;
use fleetd_infra::pyjson::dumps_value;
use fleetd_infra::time::{civil_from_days, thread_cpu, UtcTimestamp};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Ledger registration id (`ledger/duty5.jsonl`, clock: `look`, interval: `bones.desktop_wake.every_s`).
pub const TICK: &str = "timer:kernel:tick:desktop-wake";

const RECEIPT_MAX_BYTES: u64 = 4 << 20;
const PROC_READ_MAX: u64 = 64 << 10;
const RUNTIME_META_MAX: u64 = 64 << 10;
const CHILD_OUTPUT_CAP: usize = 64 << 10;
const LOCK_SUFFIX: &str = ".lock";
const CHILD_USAGE: &str =
    "usage: fleetd desktop-wake --here --state-root DIR [--base-dir DIR] [--proc-root DIR] [--sys-root DIR]\n";
static UNIT_SEQ: AtomicU64 = AtomicU64::new(1);
const BUCKETS_MS: [(&str, f64); 5] = [
    ("1.0", 1.0),
    ("5.0", 5.0),
    ("16.7", 16.7),
    ("50.0", 50.0),
    ("100.0", 100.0),
];

const WAKE_P99_BAR_MS: f64 = 2.0;
const WAKE_MAX_BAR_MS: f64 = 16.7;
const APP_PSI_PCT_BAR: f64 = 5.0;
const APP_PSI_WINDOW_PCT_BAR: f64 = 10.0;
pub const SELF_COST_MAX_PCT: f64 = 1.0;
const PSI_WINDOW_S: f64 = 10.0;

const ECHO_P99_BAR_MS: f64 = 50.0;
const ECHO_TAIL_MS: f64 = 100.0;
const ECHO_HARD_MAX_MS: f64 = 250.0;
const ECHO_TAIL_TRIPS_MAX: u64 = 10;
const ECHO_FREEZE_MS: f64 = 500.0;
const ECHO_READY: &str = "fleet-echo ready";
const ECHO_PANE_CMD: &str = "sh -c 'stty -echo 2>/dev/null; printf \"fleet-echo ready\\n\"; while IFS= read -r l; do [ \"$l\" = STOP ] && break; printf \"fleet-echo %s ok\\n\" \"$l\"; done'";

/// Live settings for the desktop-wake probe, reloaded from `settings.json` on every tick.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopWakeSettings {
    pub enabled: bool,
    pub every_s: f64,
    pub sample_s: f64,
    pub period_ms: f64,
    pub echo_samples: usize,
    pub echo_gap_ms: f64,
    pub echo_timeout_s: f64,
    /// Wait for the throwaway pane's program to say ready (the pane's start), apart from the per-key bar.
    pub echo_ready_s: f64,
    pub orca_runtime_file: String,
    /// The folder the throwaway pane is opened in: `bones.desktop_wake.pane_folder`, and while that is empty the one Orca
    /// files fleet's own panes under.
    pub orca_pane_folder: String,
    pub max_runs_kept: usize,
    pub stall_receipt_file: String,
}

impl DesktopWakeSettings {
    pub fn read(values: &Map<String, Value>) -> Result<Self, String> {
        let num = |k: &str| value(values, k).map(|v| v.as_f64().unwrap_or_default());
        let cnt = |k: &str| value(values, k).map(|v| v.as_u64().unwrap_or_default());
        let flag = |k: &str| value(values, k).map(|v| v.as_bool().unwrap_or_default());
        let text = |k: &str| value(values, k).map(|v| v.as_str().unwrap_or_default().to_owned());
        // The default comes from the SPEC, never a literal here: a hardcoded copy silently disagreed with the reader's
        // default and wrote the receipt under a repo-relative path a deploy replaces.
        let stall_receipt_file = match values.get("bones.goal.stall_receipt_file") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => {
                return Err(format!("setting bones.goal.stall_receipt_file: a text (got {other})"));
            }
            None => crate::settings::default_text("bones.goal.stall_receipt_file")
                .ok_or_else(|| "bones.goal.stall_receipt_file has no spec default".to_owned())?,
        };
        Ok(Self {
            enabled: flag("bones.desktop_wake.enabled")?,
            every_s: num("bones.desktop_wake.every_s")?,
            sample_s: num("bones.desktop_wake.sample_s")?,
            period_ms: num("bones.desktop_wake.period_ms")?,
            echo_samples: cnt("bones.desktop_wake.echo_samples")? as usize,
            echo_gap_ms: num("bones.desktop_wake.echo_gap_ms")?,
            echo_timeout_s: num("bones.desktop_wake.echo_timeout_s")?,
            echo_ready_s: num("bones.desktop_wake.echo_ready_s")?,
            orca_runtime_file: text("bones.desktop_wake.orca_runtime_file")?,
            orca_pane_folder: match text("bones.desktop_wake.pane_folder")? {
                own if own.trim().is_empty() => values.get("seats.orca_pane_folder").and_then(Value::as_str).unwrap_or("~/.fleet/orca-panes").to_owned(),
                own => own,
            },
            max_runs_kept: cnt("bones.desktop_wake.max_runs_kept")? as usize,
            stall_receipt_file,
        })
    }

    pub fn load(state_root: &Path) -> Result<Self, String> {
        Self::read(&file_values(state_root))
    }
}

/// Result of one completed probe execution.
#[derive(Clone, Debug)]
pub struct ProbeResult {
    pub run_seq: u64,
    pub receipt_path: PathBuf,
    pub steady_key: String,
    pub echo_key: String,
    pub error: Option<String>,
}

/// Latest completed probe snapshot observed through [`Held`].
#[derive(Clone, Debug, Default)]
pub struct ProbeSnapshot {
    pub completed_seq: u64,
    pub last: Option<ProbeResult>,
}

/// Handle returned by [`mount`] / [`mount_with`] for observing probe completions.
pub type Held = Arc<Mutex<ProbeSnapshot>>;

struct WorkerFlags {
    in_flight: AtomicBool,
    stop: AtomicBool,
}

struct InFlightGuard(Arc<WorkerFlags>);
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.in_flight.store(false, Ordering::Release);
    }
}

fn record_completion(held: &Held, mut res: ProbeResult) {
    let mut guard = held.lock().unwrap_or_else(|e| e.into_inner());
    guard.completed_seq = guard.completed_seq.saturating_add(1);
    res.run_seq = guard.completed_seq;
    guard.last = Some(res);
}

/// Expand `{global}`, `{fleet}`, and `~` in a configured path; relative paths resolve beneath `base_dir` else `state_root`.
pub fn resolve_configured_path(raw: &str, state_root: &Path, base_dir: Option<&Path>) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("configured path is empty".into());
    }
    let mut expanded = trimmed.to_owned();
    if expanded.contains("{global}") {
        expanded = expanded.replace("{global}", &state_root.to_string_lossy());
    }
    if expanded.contains("{fleet}") {
        let Some(fleet) = state_root.parent() else {
            return Err(format!("cannot expand {{fleet}} in {trimmed}: state_root has no parent"));
        };
        expanded = expanded.replace("{fleet}", &fleet.to_string_lossy());
    }
    let path = if expanded == "~" || expanded.starts_with("~/") {
        let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
            return Err(format!("cannot expand ~ in {trimmed}: HOME is not set"));
        };
        let rest = expanded.strip_prefix("~/").unwrap_or("");
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(&expanded)
    };
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(base_dir.unwrap_or(state_root).join(path))
    }
}

// -- Procfs / sysfs / PSI readers (O_NOFOLLOW; fail-closed) ----------------------------------------------------------

fn read_text(path: &Path) -> Option<String> {
    match read_no_follow(path, PROC_READ_MAX, false) {
        Ok((bytes, _)) => Some(String::from_utf8_lossy(&bytes).into_owned()),
        Err(_) => None,
    }
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn pct(values: &[f64], q: f64) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut ordered = values.to_vec();
    ordered.sort_by(f64::total_cmp);
    let idx = ((q * (ordered.len() - 1) as f64).round() as usize).min(ordered.len() - 1);
    Some(ordered[idx])
}

#[derive(Clone, Debug)]
struct Placement {
    cgroup: String,
    in_app_slice: bool,
    nice: Option<i64>,
}

impl Placement {
    fn read(proc_root: &Path) -> Self {
        let cgroup = read_text(&proc_root.join("self").join("cgroup"))
            .and_then(|raw| {
                raw.lines()
                    .find_map(|l| l.split_once("::").map(|(_, g)| g.trim().to_owned()))
            })
            .unwrap_or_default();
        let in_app_slice = format!("{cgroup}/").contains("/app.slice/");
        // Field 19 of /proc/self/stat (0-indexed 16 after the closing `)` of comm) is the process nice value.
        let nice = read_text(&proc_root.join("self").join("stat")).and_then(|raw| {
            let close = raw.rfind(')')?;
            raw[close + 1..].split_whitespace().nth(16)?.parse::<i64>().ok()
        });
        Self { cgroup, in_app_slice, nice }
    }

    fn to_json(&self) -> Value {
        json!({
            "cgroup": self.cgroup,
            "in_app_slice": self.in_app_slice,
            "nice": self.nice,
        })
    }
}

fn read_preempt(proc_root: &Path) -> Option<String> {
    let raw = read_text(&proc_root.join("cmdline"))?;
    raw.split_whitespace()
        .find_map(|tok| tok.strip_prefix("preempt="))
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

fn read_clock(sys_root: &Path) -> Value {
    let profile = read_text(&sys_root.join("firmware/acpi/platform_profile")).map(|s| s.trim().to_owned());
    let cap = read_text(&sys_root.join("devices/system/cpu/cpu0/cpufreq/scaling_max_freq"))
        .and_then(|s| s.trim().parse::<u64>().ok());
    let top = read_text(&sys_root.join("devices/system/cpu/cpu0/cpufreq/cpuinfo_max_freq"))
        .and_then(|s| s.trim().parse::<u64>().ok());
    json!({
        "platform_profile": profile,
        "cpu0_max_khz": cap,
        "cpu0_hw_max_khz": top,
    })
}

fn count_online_cpus(sys_root: &Path) -> Option<usize> {
    let raw = read_text(&sys_root.join("devices/system/cpu/online"))?;
    raw.trim().split(',').try_fold(0usize, |acc, part| {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (a, b): (usize, usize) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
        let span = b.checked_sub(a)?.checked_add(1)?;
        acc.checked_add(span)
    })
}

fn read_load_snapshot(roots: &Roots, at: &str) -> Value {
    let loadavg: Vec<f64> = read_text(&roots.proc.join("loadavg"))
        .map(|raw| {
            raw.split_whitespace()
                .take(3)
                .filter_map(|w| w.parse::<f64>().ok())
                .collect()
        })
        .unwrap_or_default();
    json!({
        "at": at,
        "cpus": count_online_cpus(&roots.sys),
        "loadavg": loadavg,
    })
}

#[derive(Clone, Debug)]
struct PsiSnapshot {
    mono: Instant,
    totals: BTreeMap<(&'static str, &'static str), Option<u64>>,
}

fn parse_psi_some_total(raw: &str) -> Option<u64> {
    raw.lines()
        .find(|l| l.starts_with("some "))?
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("total=")?.parse::<u64>().ok())
}

fn read_psi_snapshot(roots: &Roots, manager: Option<&Path>) -> PsiSnapshot {
    let mut totals = BTreeMap::new();
    for res in ["cpu", "memory", "io"] {
        let host = read_text(&roots.proc.join("pressure").join(res))
            .as_deref()
            .and_then(parse_psi_some_total);
        totals.insert(("host", res), host);
        for (group, slice) in [("app", "app.slice"), ("agents", "agents.slice")] {
            let val = manager
                .and_then(|m| read_text(&m.join(slice).join(format!("{res}.pressure"))))
                .as_deref()
                .and_then(parse_psi_some_total);
            totals.insert((group, res), val);
        }
    }
    PsiSnapshot { mono: Instant::now(), totals }
}

fn psi_share(a: &PsiSnapshot, b: &PsiSnapshot, group: &'static str, res: &'static str) -> Option<f64> {
    let before = *a.totals.get(&(group, res))?;
    let after = *b.totals.get(&(group, res))?;
    let (Some(before), Some(after)) = (before, after) else {
        return None;
    };
    let dt = b.mono.saturating_duration_since(a.mono).as_secs_f64();
    if dt <= 0.0 || after < before {
        return None;
    }
    Some(round3(100.0 * (after - before) as f64 / 1e6 / dt))
}

fn psi_shape(reads: &[PsiSnapshot]) -> Value {
    let mut out = Map::new();
    for group in ["app", "agents", "host"] {
        for res in ["cpu", "memory", "io"] {
            let whole = if reads.len() > 1 {
                psi_share(&reads[0], &reads[reads.len() - 1], group, res)
            } else {
                None
            };
            let parts: Vec<f64> = reads
                .windows(2)
                .filter_map(|pair| psi_share(&pair[0], &pair[1], group, res))
                .collect();
            let max_window = parts.iter().copied().reduce(f64::max);
            out.insert(
                format!("{group}_{res}"),
                json!({
                    "pct": whole,
                    "max_window_pct": max_window,
                    "windows": parts.len(),
                }),
            );
        }
    }
    Value::Object(out)
}


fn next_target_ns(mut target: u128, woke: u128, period: u128) -> u128 {
    target = target.saturating_add(period);
    if target <= woke {
        let skip = (woke - target) / period + 1;
        target = target.saturating_add(skip.saturating_mul(period));
    }
    target
}

fn sample_wakes(
    seconds: f64,
    period_ms: f64,
    roots: &Roots,
    manager: Option<&Path>,
    stop: &AtomicBool,
) -> (Vec<f64>, Vec<PsiSnapshot>, f64) {
    let period_ns = ((period_ms * 1e6).round() as u128).max(1_000_000);
    let total_ns = ((seconds * 1e9).round() as u128).max(period_ns);
    let psi_step_ns = (PSI_WINDOW_S * 1e9) as u128;

    let mut reads = vec![read_psi_snapshot(roots, manager)];
    let mut lates = Vec::new();

    let cpu0 = thread_cpu();
    let origin = Instant::now();
    let mut target = period_ns;
    let mut next_psi = psi_step_ns;

    while target <= total_ns && !stop.load(Ordering::Acquire) {
        let now = origin.elapsed().as_nanos();
        if target > now {
            let sleep_ns = (target - now).min(u64::MAX as u128) as u64;
            std::thread::sleep(Duration::from_nanos(sleep_ns));
        }
        let woke = origin.elapsed().as_nanos();
        let late_ms = woke.saturating_sub(target) as f64 / 1e6;
        lates.push(late_ms);
        if woke >= next_psi {
            reads.push(read_psi_snapshot(roots, manager));
            next_psi = next_psi.saturating_add(psi_step_ns);
        }
        target = next_target_ns(target, woke, period_ns);
    }

    let wall_s = origin.elapsed().as_secs_f64();
    let self_cost_pct = match (cpu0, thread_cpu()) {
        (Some(c0), Some(c1)) if wall_s > 0.0 => {
            round3(100.0 * c1.saturating_sub(c0).as_secs_f64() / wall_s)
        }
        _ => 0.0,
    };
    reads.push(read_psi_snapshot(roots, manager));
    (lates, reads, self_cost_pct)
}

fn over_ms_map(lates: &[f64]) -> Value {
    let mut map = Map::new();
    for (label, threshold) in BUCKETS_MS {
        let count = lates.iter().filter(|&&v| v > threshold).count() as u64;
        map.insert(label.to_owned(), json!(count));
    }
    Value::Object(map)
}

fn wake_shape(lates: &[f64]) -> Value {
    if lates.is_empty() {
        return json!({"wakes": 0});
    }
    let max_ms = lates.iter().copied().fold(0.0f64, f64::max);
    json!({
        "wakes": lates.len() as u64,
        "p50_ms": round3(pct(lates, 0.5).unwrap_or(0.0)),
        "p90_ms": round3(pct(lates, 0.9).unwrap_or(0.0)),
        "p99_ms": round3(pct(lates, 0.99).unwrap_or(0.0)),
        "p999_ms": round3(pct(lates, 0.999).unwrap_or(0.0)),
        "max_ms": round3(max_ms),
        "over_ms": over_ms_map(lates),
    })
}

/// Evaluate a `steady_*` probe run's placement, probe self-cost, wake-latency, and app-slice PSI bars.
/// Exposed so tests can verify bar verdicts deterministically on synthetic samples without grading the build host.
pub fn judge_steady_metrics(
    in_app_slice: bool,
    cgroup: &str,
    nice: Option<i64>,
    self_cost_pct: f64,
    wake: &Value,
    psi: &Value,
) -> (&'static str, Vec<String>) {
    let mut why = Vec::new();
    let mut fail = false;
    if !in_app_slice || nice != Some(0) {
        why.push(format!("probe ran in {cgroup} at nice {nice:?}, not app.slice at 0"));
    }
    if !self_cost_pct.is_finite() || self_cost_pct < 0.0 {
        why.push("probe self_cost_pct unread".into());
    } else if self_cost_pct > SELF_COST_MAX_PCT {
        why.push(format!("probe spent {self_cost_pct:.2}% of a core, over {SELF_COST_MAX_PCT}"));
    }
    let wakes = wake.get("wakes").and_then(Value::as_u64).unwrap_or(0);
    if wakes == 0 {
        why.push("steady: no wakes".into());
    } else {
        if let Some(p99) = wake.get("p99_ms").and_then(Value::as_f64) {
            if p99 > WAKE_P99_BAR_MS {
                fail = true;
                why.push(format!("steady: wake p99 {p99:.2} ms over {WAKE_P99_BAR_MS}"));
            }
        }
        if let Some(max) = wake.get("max_ms").and_then(Value::as_f64) {
            if max > WAKE_MAX_BAR_MS {
                fail = true;
                why.push(format!("steady: wake max {max:.2} ms over {WAKE_MAX_BAR_MS}"));
            }
        }
    }
    for res in ["cpu", "memory"] {
        let key = format!("app_{res}");
        let entry = &psi[&key];
        match entry.get("pct").and_then(Value::as_f64) {
            None => why.push(format!("steady: app {res} PSI unread")),
            Some(pct_val) => {
                if let Some(max_w) = entry.get("max_window_pct").and_then(Value::as_f64) {
                    if max_w > APP_PSI_WINDOW_PCT_BAR {
                        fail = true;
                        why.push(format!(
                            "steady: app {res} PSI window {max_w:.2}% over {APP_PSI_WINDOW_PCT_BAR}"
                        ));
                    }
                }
                if pct_val > APP_PSI_PCT_BAR {
                    fail = true;
                    why.push(format!("steady: app {res} PSI {pct_val:.2}% over {APP_PSI_PCT_BAR}"));
                }
            }
        }
    }
    let verdict = if fail {
        "FAIL"
    } else if why.is_empty() {
        "PASS"
    } else {
        "UNKNOWN"
    };
    (verdict, why)
}

fn judge_steady(place: &Placement, self_cost_pct: f64, wake: &Value, psi: &Value) -> (&'static str, Vec<String>) {
    judge_steady_metrics(place.in_app_slice, &place.cgroup, place.nice, self_cost_pct, wake, psi)
}

fn measure_steady(roots: &Roots, s: &DesktopWakeSettings, now_at: &str, stop: &AtomicBool) -> Value {
    let place = Placement::read(&roots.proc);
    let manager = user_manager(roots);
    let load_start = read_load_snapshot(roots, now_at);
    let (lates, reads, self_cost_pct) = sample_wakes(s.sample_s, s.period_ms, roots, manager.as_deref(), stop);
    let wake = wake_shape(&lates);
    let psi = psi_shape(&reads);
    let (verdict, why) = judge_steady(&place, self_cost_pct, &wake, &psi);
    let end_at = utc_now_string();
    let load_end = read_load_snapshot(roots, &end_at);
    json!({
        "at": now_at,
        "kind": "steady",
        "period_ms": s.period_ms,
        "preempt": read_preempt(&roots.proc),
        "clock": read_clock(&roots.sys),
        "placement": place.to_json(),
        "load_start": load_start,
        "load_end": load_end,
        "self_cost_pct": self_cost_pct,
        "phases": [{
            "phase": "steady",
            "seconds": s.sample_s,
            "wake": wake,
            "psi": psi,
        }],
        "bars": {
            "wake_p99_ms": WAKE_P99_BAR_MS,
            "wake_max_ms": WAKE_MAX_BAR_MS,
            "app_psi_pct": APP_PSI_PCT_BAR,
            "app_psi_window_pct": APP_PSI_WINDOW_PCT_BAR,
            "self_cost_max_pct": SELF_COST_MAX_PCT,
        },
        "verdict": verdict,
        "why": why,
    })
}

// -- Orca runtime RPC client for throwaway keystroke-echo probe ------------------------------------------------------

struct OrcaRuntimeClient {
    writer: UnixStream,
    reader: BufReader<UnixStream>,
    token: String,
    runtime_id: Option<String>,
}

impl OrcaRuntimeClient {
    fn connect(meta_path: &Path, timeout: Duration) -> Result<Self, String> {
        let (bytes, truncated) = read_no_follow(meta_path, RUNTIME_META_MAX, false)
            .map_err(|e| format!("runtime metadata {} unreadable: {}", meta_path.display(), e.kind()))?;
        if truncated {
            return Err(format!("runtime metadata {} exceeds limit", meta_path.display()));
        }
        let meta: Value = decode(&bytes)
            .map_err(|e| format!("runtime metadata {} invalid JSON: {e}", meta_path.display()))?;
        let endpoint = meta
            .get("transports")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter().find_map(|t| {
                    (t.get("kind").and_then(Value::as_str) == Some("unix"))
                        .then(|| t.get("endpoint").and_then(Value::as_str))
                        .flatten()
                })
            })
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "runtime metadata names no unix socket endpoint".to_owned())?;
        let token = meta
            .get("authToken")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "runtime metadata names no authToken".to_owned())?
            .to_owned();
        let parent = Path::new(endpoint).parent().unwrap_or_else(|| Path::new("/"));
        let dir_meta = std::fs::metadata(parent)
            .map_err(|e| format!("runtime socket dir {} unreadable: {}", parent.display(), e.kind()))?;
        if dir_meta.mode() & 0o022 != 0 || dir_meta.uid() != effective_uid() {
            return Err(format!(
                "runtime socket dir {} is not private to this user; token never sent",
                parent.display()
            ));
        }
        let stream = UnixStream::connect(endpoint)
            .map_err(|e| format!("connect {endpoint}: {e}"))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        let reader_stream = stream
            .try_clone()
            .map_err(|e| format!("clone runtime stream: {e}"))?;
        let runtime_id = meta.get("runtimeId").and_then(Value::as_str).map(str::to_owned);
        Ok(Self {
            writer: stream,
            reader: BufReader::new(reader_stream),
            token,
            runtime_id,
        })
    }

    fn call(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let _ = self.writer.set_write_timeout(Some(timeout));
        let _ = self.reader.get_ref().set_read_timeout(Some(timeout));
        let rid = hex_encode(&random_bytes::<8>().unwrap_or([0; 8]));
        let req = json!({
            "id": rid,
            "authToken": self.token,
            "method": method,
            "params": params,
        });
        let wire = format!("{}\n", dumps_value(&req, None, false));
        self.writer
            .write_all(wire.as_bytes())
            .map_err(|e| format!("{method}: write failed: {e}"))?;
        let mut deadline = Instant::now() + timeout;
        loop {
            let mut line = String::new();
            let n = self
                .reader
                .read_line(&mut line)
                .map_err(|e| format!("{method}: read failed: {e}"))?;
            if n == 0 {
                return Err(format!("{method}: runtime closed connection"));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                if Instant::now() >= deadline {
                    return Err(format!("{method}: timeout waiting for reply"));
                }
                continue;
            }
            let frame: Value = decode(trimmed.as_bytes())
                .map_err(|e| format!("{method}: invalid JSON frame: {e}"))?;
            if frame.get("_keepalive").is_some() {
                deadline = Instant::now() + timeout;
                continue;
            }
            if frame.get("id").and_then(Value::as_str) != Some(rid.as_str()) {
                return Err(format!("{method}: reply id mismatch"));
            }
            if let (Some(want), Some(seen)) = (
                self.runtime_id.as_deref(),
                frame
                    .get("_meta")
                    .and_then(|m| m.get("runtimeId"))
                    .and_then(Value::as_str),
            ) {
                if seen != want {
                    return Err(format!("{method}: runtimeId changed mid-request"));
                }
            }
            if frame.get("ok") != Some(&Value::Bool(true)) {
                let msg = frame
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("refused");
                let code = frame
                    .get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                return Err(format!("{method}: {code}: {msg}"));
            }
            return Ok(frame.get("result").cloned().unwrap_or_else(|| json!({})));
        }
    }

    fn read_terminal(&mut self, handle: &str, cursor: Option<u64>, timeout: Duration) -> Result<(Vec<String>, Option<u64>), String> {
        let mut params = Map::new();
        params.insert("terminal".into(), json!(handle));
        if let Some(c) = cursor {
            params.insert("cursor".into(), json!(c));
        }
        let res = self.call("terminal.read", Value::Object(params), timeout)?;
        let term = res.get("terminal").unwrap_or(&Value::Null);
        let tail: Vec<String> = term
            .get("tail")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        // Real Orca returns `nextCursor` as a string while requests take an integer (echo_1122_0958Z).
        let next_cursor = match term.get("nextCursor") {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
            _ => None,
        }
        .or(cursor);
        Ok((tail, next_cursor))
    }

    fn send_terminal(&mut self, handle: &str, text: &str, timeout: Duration) -> Result<(), String> {
        let res = self.call(
            "terminal.send",
            json!({"terminal": handle, "text": text, "enter": false}),
            timeout,
        )?;
        if res.get("send").and_then(|s| s.get("accepted")) != Some(&Value::Bool(true)) {
            return Err("terminal.send: runtime did not accept input".into());
        }
        Ok(())
    }
}

struct EchoOutcome {
    /// Milliseconds from the pane's create to its program's ready line: the pane's start, a reading, never a bar.
    ready_ms: f64,
    rounds: Vec<f64>,
    unanswered: u64,
    silent_tail: u64,
}

fn run_echo_trips(
    client: &mut OrcaRuntimeClient,
    handle: &str,
    s: &DesktopWakeSettings,
    stop: &AtomicBool,
    created: Instant,
) -> Result<EchoOutcome, String> {
    let timeout = safe_duration_secs(s.echo_timeout_s).max(Duration::from_millis(50));
    let gap = safe_duration_secs(s.echo_gap_ms / 1000.0);
    let ready_wait = safe_duration_secs(s.echo_ready_s);
    let ready_deadline = created + ready_wait;
    let mut cursor: Option<u64> = None;
    let mut ready = false;
    while Instant::now() < ready_deadline && !stop.load(Ordering::Acquire) {
        let (lines, next) = client.read_terminal(handle, cursor, timeout)?;
        cursor = next;
        if lines.iter().any(|l| l.contains(ECHO_READY)) {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !ready {
        return Err(format!(
            "pane start: the throwaway pane's program never printed ready inside {} s (bones.desktop_wake.echo_ready_s); no key was timed",
            ready_wait.as_secs_f64()
        ));
    }
    let ready_ms = created.elapsed().as_secs_f64() * 1000.0;

    let mut rounds = Vec::with_capacity(s.echo_samples);
    let mut lost: u64 = 0;
    let mut tail: u64 = 0;
    for i in 0..s.echo_samples {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if !gap.is_zero() {
            std::thread::sleep(gap);
        }
        let tag = format!("k{i:04x}");
        let want = format!("fleet-echo {tag} ok");
        let asked = Instant::now();
        client.send_terminal(handle, &format!("{tag}\n"), timeout)?;
        let key_deadline = asked + timeout;
        let mut echoed: Option<f64> = None;
        while echoed.is_none() && Instant::now() < key_deadline && !stop.load(Ordering::Acquire) {
            let (lines, next) = client.read_terminal(handle, cursor, timeout)?;
            cursor = next;
            let elapsed_ms = asked.elapsed().as_secs_f64() * 1000.0;
            if lines.iter().any(|l| l.contains(&want)) {
                echoed = Some(elapsed_ms);
                break;
            }
            let left = key_deadline.saturating_duration_since(Instant::now());
            if !left.is_zero() {
                std::thread::sleep(left.min(Duration::from_millis(2)));
            }
        }
        if let Some(ms) = echoed {
            rounds.push(ms);
            lost = lost.saturating_add(tail);
            tail = 0;
        } else {
            tail = tail.saturating_add(1);
        }
    }
    let _ = client.send_terminal(handle, "STOP\n", timeout);
    Ok(EchoOutcome {
        ready_ms,
        rounds,
        unanswered: lost,
        silent_tail: tail,
    })
}

fn echo_shape(outcome: &EchoOutcome) -> Value {
    let trips = outcome.rounds.len() as u64 + outcome.unanswered + outcome.silent_tail;
    let over = over_ms_map(&outcome.rounds);
    let tail_over_100 = over.get("100.0").and_then(Value::as_u64).unwrap_or(0);
    if outcome.rounds.is_empty() {
        return json!({
            "ready_ms": round3(outcome.ready_ms),
            "wakes": 0,
            "trips": trips,
            "unanswered": outcome.unanswered,
            "silent_tail": outcome.silent_tail,
            "tail_over_100ms": 0,
            "over_ms": over,
        });
    }
    let max_ms = round3(outcome.rounds.iter().copied().fold(0.0f64, f64::max));
    json!({
        "ready_ms": round3(outcome.ready_ms),
        "wakes": outcome.rounds.len() as u64,
        "trips": trips,
        "p50_ms": round3(pct(&outcome.rounds, 0.5).unwrap_or(0.0)),
        "p90_ms": round3(pct(&outcome.rounds, 0.9).unwrap_or(0.0)),
        "p99_ms": round3(pct(&outcome.rounds, 0.99).unwrap_or(0.0)),
        "p999_ms": round3(pct(&outcome.rounds, 0.999).unwrap_or(0.0)),
        "max_ms": max_ms,
        "hard_max_ms": max_ms,
        "tail_over_100ms": tail_over_100,
        "over_ms": over,
        "unanswered": outcome.unanswered,
        "silent_tail": outcome.silent_tail,
    })
}

/// Evaluate an `echo_*` probe run's driver placement and pane-shape bars.
/// Exposed so tests can verify bar verdicts deterministically on synthetic samples without grading the build host.
pub fn judge_echo_metrics(
    in_app_slice: bool,
    cgroup: &str,
    nice: Option<i64>,
    shape: Option<&Value>,
    pane_error: Option<&str>,
    min_trips: u64,
) -> (&'static str, Vec<String>) {
    if !in_app_slice || nice != Some(0) {
        return (
            "UNKNOWN",
            vec![format!(
                "probe placement, not the bar: driver ran in {cgroup} at nice {nice:?}, not app.slice at 0"
            )],
        );
    }
    let Some(shape) = shape else {
        let err = pane_error.unwrap_or("no reason read");
        return ("UNKNOWN", vec![format!("pane: no report from the pane: {err}")]);
    };
    let mut said = Vec::new();
    let mut bad = false;
    let mut fail = false;
    let wakes = shape.get("wakes").and_then(Value::as_u64).unwrap_or(0);
    let trips = shape.get("trips").and_then(Value::as_u64).unwrap_or(0);
    let unanswered = shape.get("unanswered").and_then(Value::as_u64).unwrap_or(0);
    let silent_tail = shape.get("silent_tail").and_then(Value::as_u64).unwrap_or(0);
    let over = shape.get("tail_over_100ms").and_then(Value::as_u64).unwrap_or(0);
    if wakes == 0 {
        return (
            "UNKNOWN",
            vec![format!("pane: the pane host answered none of {trips} asks")],
        );
    }
    if min_trips > 0 && wakes < min_trips {
        bad = true;
        said.push(format!("pane: only {wakes} echoed trips, below min_trips {min_trips}"));
    }
    if silent_tail > 0 {
        bad = true;
        said.push(format!("pane: the pane host went silent for the last {silent_tail} of {trips} asks"));
    }
    if unanswered > 0 {
        fail = true;
        said.push(format!("pane: {unanswered} of {trips} keys had no answer inside timeout"));
    }
    if let Some(p99) = shape.get("p99_ms").and_then(Value::as_f64) {
        // One run over the bar is slow; whether it stands, the runs beside it say (stack_pass/stall.rs). Over the tail it fails.
        if p99 > ECHO_P99_BAR_MS {
            fail |= p99 > ECHO_TAIL_MS;
            said.push(format!("pane: echo p99 {p99:.2} ms over {ECHO_P99_BAR_MS}"));
        }
    }
    if let Some(max) = shape.get("max_ms").and_then(Value::as_f64) {
        if max > ECHO_FREEZE_MS {
            fail = true;
            said.push(format!("pane: functional freeze max {max:.2} ms over {ECHO_FREEZE_MS} ms"));
        } else if max > ECHO_HARD_MAX_MS {
            fail = true;
            said.push(format!("pane: echo max {max:.2} ms over {ECHO_HARD_MAX_MS}"));
        }
        said.push(format!("pane: tail {over} of {trips} trips over {ECHO_TAIL_MS} ms, max {max:.2} ms"));
    }
    if over > ECHO_TAIL_TRIPS_MAX {
        fail = true;
        said.push(format!("pane: {over} trips over {ECHO_TAIL_MS} ms, over {ECHO_TAIL_TRIPS_MAX}"));
    }
    let verdict = if fail {
        "FAIL"
    } else if bad {
        "UNKNOWN"
    } else {
        "PASS"
    };
    (verdict, said)
}

fn judge_echo(driver: &Placement, shape: Option<&Value>, pane_error: Option<&str>, min_trips: u64) -> (&'static str, Vec<String>) {
    judge_echo_metrics(driver.in_app_slice, &driver.cgroup, driver.nice, shape, pane_error, min_trips)
}

const ECHO_SWEEP_MAX: usize = 8;

/// The title of the probe's throwaway tab, as it is opened and as a later run knows it again.
fn echo_title(pid: u32) -> String {
    format!("hub-usable echo probe {pid} (throwaway)")
}

/// Close the throwaway tabs of probes that died before closing their own (fleetd replaced mid-probe): only a tab whose
/// title is exactly [`echo_title`] of a process that is not this one and no longer lives. It asks on a connection of its
/// own, so a list that does not answer leaves no late reply in the probe's.
fn close_dead_probe_tabs(meta_path: &Path, proc_root: &Path, timeout: Duration) {
    let Ok(mut client) = OrcaRuntimeClient::connect(meta_path, timeout) else { return };
    let Ok(listed) = client.call("terminal.list", json!({}), timeout) else { return };
    let Some(rows) = listed.get("terminals").and_then(Value::as_array) else { return };
    let dead = rows.iter().filter_map(|row| {
        let title = row.get("title")?.as_str()?;
        let pid: u32 = title.split(' ').nth(3)?.parse().ok()?;
        let gone = title == echo_title(pid)
            && pid != std::process::id()
            && matches!(proc_root.join(pid.to_string()).try_exists(), Ok(false));
        gone.then(|| row.get("handle")?.as_str()).flatten()
    });
    for handle in dead.take(ECHO_SWEEP_MAX) {
        let _ = client.call("terminal.close", json!({"terminal": handle}), timeout);
    }
}

fn measure_echo(
    roots: &Roots,
    state_root: &Path,
    s: &DesktopWakeSettings,
    now_at: &str,
    stop: &AtomicBool,
) -> Value {
    let driver = Placement::read(&roots.proc);
    let manager = user_manager(roots);
    let load_start = read_load_snapshot(roots, now_at);
    let psi_before = read_psi_snapshot(roots, manager.as_deref());
    let began = Instant::now();
    let min_trips = (s.echo_samples as u64).min(100);

    let probe_res: Result<EchoOutcome, String> = if s.orca_runtime_file.trim().is_empty() {
        Err("bones.desktop_wake.orca_runtime_file is empty".into())
    } else {
        let timeout = safe_duration_secs(s.echo_timeout_s).max(Duration::from_millis(50));
        resolve_configured_path(&s.orca_runtime_file, state_root, None).and_then(|meta_path| {
            close_dead_probe_tabs(&meta_path, &roots.proc, timeout);
            let mut client = OrcaRuntimeClient::connect(&meta_path, timeout)?;
            let created_at = Instant::now();
            let ask = json!({
                "title": echo_title(std::process::id()),
                "command": ECHO_PANE_CMD,
            });
            // With no folder named, Orca's window opens the pane itself in the folder on screen, and the handle it answers can
            // go stale at the first read: no reading, and the pane stays open. With one named, Orca holds the handle before
            // the pane starts, and "background" keeps the pane off the owner's screen.
            let mut named = ask.clone();
            if let Ok(folder) = resolve_configured_path(&s.orca_pane_folder, state_root, None) {
                named["worktree"] = json!(format!("path:{}", folder.display()));
                named["presentation"] = json!("background");
            }
            let created = match client.call("terminal.create", named, timeout) {
                // A box whose Orca does not list the folder yet: as before.
                Err(why) if why.contains("selector_not_found") => client.call("terminal.create", ask, timeout)?,
                other => other?,
            };
            let handle = created
                .get("terminal")
                .and_then(|t| t.get("handle"))
                .or_else(|| created.get("handle"))
                .and_then(Value::as_str)
                .filter(|h| !h.is_empty())
                .ok_or_else(|| "terminal.create returned no handle".to_owned())?
                .to_owned();
            let outcome = run_echo_trips(&mut client, &handle, s, stop, created_at);
            let _ = client.call("terminal.close", json!({"terminal": handle}), timeout);
            outcome
        })
    };

    let elapsed_s = round3(began.elapsed().as_secs_f64());
    let psi_after = read_psi_snapshot(roots, manager.as_deref());
    let psi = psi_shape(&[psi_before, psi_after]);
    let end_at = utc_now_string();
    let load_end = read_load_snapshot(roots, &end_at);

    let (status, phase_doc, verdict, why) = match probe_res {
        Ok(outcome) => {
            let shape = echo_shape(&outcome);
            let (v, w) = judge_echo(&driver, Some(&shape), None, min_trips);
            let phase = json!({
                "phase": "pane",
                "asked": {"nice": 0, "slice": Value::Null},
                "placed_as_asked": true,
                "seconds": elapsed_s,
                "psi": psi,
                "echo": shape,
            });
            ("measured", phase, v, w)
        }
        Err(reason) => {
            let err_msg = format!("no client of the pane host's runtime: {reason}");
            let (v, w) = judge_echo(&driver, None, Some(&err_msg), min_trips);
            let phase = json!({
                "phase": "pane",
                "asked": {"nice": 0, "slice": Value::Null},
                "seconds": elapsed_s,
                "psi": psi,
                "echo": Value::Null,
                "pane_error": err_msg,
            });
            ("unmeasured", phase, v, w)
        }
    };

    json!({
        "at": now_at,
        "kind": "echo",
        "route": "runtime",
        "status": status,
        "driver": driver.to_json(),
        "preempt": read_preempt(&roots.proc),
        "clock": read_clock(&roots.sys),
        "gap_ms": s.echo_gap_ms,
        "load_start": load_start,
        "load_end": load_end,
        "measures": "A typed key's echo through Orca's runtime RPC into a throwaway pane and back from its output buffer.",
        "not_measured": "Keyboard through compositor into window, renderer, paint, and a harness's own redraw.",
        "phases": [phase_doc],
        "bars": {
            "echo_p99_ms": ECHO_P99_BAR_MS,
            "echo_tail_ms": ECHO_TAIL_MS,
            "echo_hard_max_ms": ECHO_HARD_MAX_MS,
            "echo_tail_trips_max": ECHO_TAIL_TRIPS_MAX,
            "echo_freeze_ms": ECHO_FREEZE_MS,
            "echo_min_trips": min_trips,
        },
        "verdict": verdict,
        "why": why,
    })
}

// -- Receipt file atomic writer (locked, preserves existing runs, bounded retention) ---------------------------------

fn utc_now_parts() -> (UtcTimestamp, i64, i64, i64, i64) {
    let ts = UtcTimestamp::now().unwrap_or_else(|| {
        UtcTimestamp::from_unix_parts(0, 0).expect("unix epoch is valid")
    });
    let (secs, _) = ts.unix_parts();
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (_y, m, d) = civil_from_days(days);
    let hh = rem / 3600;
    let mi = (rem % 3600) / 60;
    (ts, m, d, hh, mi)
}

fn utc_now_string() -> String {
    utc_now_parts().0.format_utc_seconds()
}

fn run_key(kind: &str, m: i64, d: i64, hh: i64, mi: i64) -> String {
    format!("{kind}_{m:02}{d:02}_{hh:02}{mi:02}Z")
}

fn prune_kind(runs: &mut Map<String, Value>, prefix: &str, max_kept: usize) {
    let mut matching: Vec<String> = runs
        .keys()
        .filter(|k| k.starts_with(prefix))
        .cloned()
        .collect();
    matching.sort();
    if matching.len() > max_kept {
        for old in &matching[..matching.len() - max_kept] {
            runs.remove(old);
        }
    }
}

// writes: fleet's own
fn write_receipt_atomic(
    path: &Path,
    steady: (&str, Value),
    echo: (&str, Value),
    preempt: Option<String>,
    max_runs_kept: usize,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create_dir_all {}: {e}", parent.display()))?;
    }
    let lock_path = PathBuf::from(format!("{}{LOCK_SUFFIX}", path.display()));
    let _guard = LockGuard::try_exclusive(&lock_path)
        .map_err(|e| format!("lock {}: {e}", lock_path.display()))?;

    let mut doc: Map<String, Value> = match read_no_follow(path, RECEIPT_MAX_BYTES, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut m = Map::new();
            m.insert(
                "doc".into(),
                json!("Live desktop-wake probe receipt written by fleetd-bones desktop_wake timer."),
            );
            if let Some(p) = preempt {
                m.insert("preempt".into(), json!(p));
            }
            m.insert("runs".into(), json!({}));
            m
        }
        Err(e) => return Err(format!("read {}: {e}", path.display())),
        Ok((_, true)) => {
            return Err(format!("read {}: exceeds {RECEIPT_MAX_BYTES} bytes", path.display()));
        }
        Ok((bytes, false)) => match decode::<Value>(&bytes) {
            Ok(Value::Object(map)) => map,
            Ok(_) => return Err(format!("read {}: top-level JSON is not an object", path.display())),
            Err(e) => return Err(format!("read {}: corrupt JSON: {e}", path.display())),
        },
    };

    let runs_val = doc.entry("runs").or_insert_with(|| json!({}));
    let Some(runs) = runs_val.as_object_mut() else {
        return Err(format!("read {}: runs field is not a JSON object", path.display()));
    };
    runs.insert(steady.0.to_owned(), steady.1);
    runs.insert(echo.0.to_owned(), echo.1);
    prune_kind(runs, "steady_", max_runs_kept);
    prune_kind(runs, "echo_", max_runs_kept);

    let body = dumps_value(&Value::Object(doc), Some(1), true) + "\n";
    replace_atomic(path, body.as_bytes(), ReplaceOptions { mode: 0o644 })
        .map_err(|e| format!("replace_atomic {}: {e}", path.display()))?;
    Ok(())
}

/// Run one full desktop-wake probe cycle (steady timer-wake + keystroke-echo) and atomically write the receipt.
pub fn run_probe_once(
    state_root: &Path,
    roots: &Roots,
    base_dir: Option<&Path>,
    s: &DesktopWakeSettings,
    stop: &AtomicBool,
) -> ProbeResult {
    let (ts, m, d, hh, mi) = utc_now_parts();
    let at = ts.format_utc_seconds();
    let steady_key = run_key("steady", m, d, hh, mi);
    let echo_key = run_key("echo", m, d, hh, mi);

    let receipt_path = match resolve_configured_path(&s.stall_receipt_file, state_root, base_dir) {
        Ok(p) => p,
        Err(e) => {
            return ProbeResult {
                run_seq: 0,
                receipt_path: PathBuf::new(),
                steady_key,
                echo_key,
                error: Some(e),
            };
        }
    };

    let steady_doc = measure_steady(roots, s, &at, stop);
    let echo_doc = measure_echo(roots, state_root, s, &at, stop);
    let preempt = read_preempt(&roots.proc);

    let err = write_receipt_atomic(
        &receipt_path,
        (&steady_key, steady_doc),
        (&echo_key, echo_doc),
        preempt,
        s.max_runs_kept,
    )
    .err();

    ProbeResult {
        run_seq: 0,
        receipt_path,
        steady_key,
        echo_key,
        error: err,
    }
}

// -- Transient app.slice placement launcher & child CLI (`fleetd desktop-wake`) -------------------------------------

#[derive(Clone, Debug)]
pub struct PlacedLauncher {
    /// Path or program name of `systemd-run` (default: `"systemd-run"`).
    pub systemd_run: PathBuf,
    /// Binary to invoke for `desktop-wake --here`; `None` is this fleetd's own path.
    pub exe: Option<PathBuf>,
}

impl Default for PlacedLauncher {
    fn default() -> Self {
        Self { systemd_run: PathBuf::from("systemd-run"), exe: None }
    }
}

impl PlacedLauncher {
    /// Build the `systemd-run --user` command placing `<exe> desktop-wake --here ...` in `app.slice` at `Nice=0`.
    pub fn build_command(
        &self,
        state_root: &Path,
        roots: &Roots,
        base_dir: Option<&Path>,
        unit_name: &str,
        runtime_max_s: u64,
    ) -> Result<Command, String> {
        let exe = self
            .exe
            .clone()
            .or_else(|| fleetd_infra::proc::own_exe().ok())
            .ok_or_else(|| {
                "desktop-wake placement: this fleetd's own path does not read".to_owned()
            })?;
        let mut cmd = Command::new(&self.systemd_run);
        cmd.args([
            "--user",
            "--quiet",
            "--collect",
            "--wait",
            "--pipe",
            "--slice=app.slice",
        ]);
        cmd.arg(format!("--unit={unit_name}"));
        cmd.args(["-p", "Nice=0", "-p", &format!("RuntimeMaxSec={runtime_max_s}")]);
        for key in ["HOME", "FLEET_HOME"] {
            if let Some(val) = std::env::var_os(key).filter(|v| !v.is_empty()) {
                let mut kv = OsString::from("--setenv=");
                kv.push(key);
                kv.push("=");
                kv.push(val);
                cmd.arg(kv);
            }
        }
        cmd.arg("--");
        cmd.arg(&exe);
        cmd.args(["desktop-wake", "--here", "--state-root"]);
        cmd.arg(state_root);
        if let Some(base) = base_dir {
            cmd.arg("--base-dir");
            cmd.arg(base);
        }
        let live = Roots::live();
        if roots.proc != live.proc {
            cmd.arg("--proc-root");
            cmd.arg(&roots.proc);
        }
        if roots.sys != live.sys {
            cmd.arg("--sys-root");
            cmd.arg(&roots.sys);
        }
        Ok(cmd)
    }
}

/// How a scheduled desktop-wake tick executes its probe.
#[derive(Clone, Debug)]
pub enum Launcher {
    /// Production mode: spawn a transient user service in `app.slice` at `Nice=0`; fail closed if placement fails.
    Placed(PlacedLauncher),
    /// In-process execution for unit tests with planted `/proc` and `/sys` trees.
    InProcess,
}

fn probe_timeout_s(s: &DesktopWakeSettings) -> u64 {
    let echo_budget = if s.orca_runtime_file.trim().is_empty() {
        0.0
    } else {
        s.echo_ready_s + (s.echo_samples as f64) * (s.echo_gap_ms / 1000.0 + s.echo_timeout_s)
    };
    let total = s.sample_s + echo_budget + 30.0;
    if !total.is_finite() {
        300
    } else {
        total.ceil().clamp(30.0, 3600.0) as u64
    }
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    let skip = count.saturating_sub(max_chars);
    s.chars().skip(skip).collect()
}

fn failed_probe(err: String) -> ProbeResult {
    ProbeResult {
        run_seq: 0,
        receipt_path: PathBuf::new(),
        steady_key: String::new(),
        echo_key: String::new(),
        error: Some(err),
    }
}

fn run_placed_probe(
    launcher: &PlacedLauncher,
    state_root: &Path,
    roots: &Roots,
    base_dir: Option<&Path>,
    s: &DesktopWakeSettings,
) -> ProbeResult {
    let runtime_max_s = probe_timeout_s(s);
    let seq = UNIT_SEQ.fetch_add(1, Ordering::Relaxed);
    let unit_name = format!("desktop-wake-{}-{seq}", std::process::id());
    let mut cmd = match launcher.build_command(state_root, roots, base_dir, &unit_name, runtime_max_s) {
        Ok(c) => c,
        Err(e) => return failed_probe(e),
    };
    let timeout = Duration::from_secs(runtime_max_s.saturating_add(15));
    let bounded = match child::capped(&mut cmd, None, timeout, CHILD_OUTPUT_CAP) {
        Ok(b) => b,
        Err(e) => {
            return failed_probe(format!(
                "desktop-wake app.slice placement failed to spawn {}: {e}",
                launcher.systemd_run.display()
            ));
        }
    };
    let Some(status) = bounded.status else {
        return failed_probe(format!(
            "desktop-wake app.slice probe ({unit_name}) timed out after {}s",
            timeout.as_secs()
        ));
    };
    let out_text = bounded.out_text();
    let err_text = bounded.err_text();
    if !status.success() {
        let detail = if !err_text.trim().is_empty() {
            tail_chars(err_text.trim(), 400)
        } else {
            tail_chars(out_text.trim(), 400)
        };
        return failed_probe(format!(
            "desktop-wake app.slice probe ({unit_name}) exited {status}: {detail}"
        ));
    }
    let Some(last_line) = out_text.lines().rev().find(|l| !l.trim().is_empty()) else {
        return failed_probe(format!(
            "desktop-wake app.slice probe ({unit_name}) answered no JSON"
        ));
    };
    let doc: Value = match decode::<Value>(last_line.as_bytes()) {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            return failed_probe(format!(
                "desktop-wake app.slice probe ({unit_name}) answered non-object JSON"
            ));
        }
        Err(e) => {
            return failed_probe(format!(
                "desktop-wake app.slice probe ({unit_name}) answered invalid JSON: {e}"
            ));
        }
    };
    ProbeResult {
        run_seq: 0,
        receipt_path: doc
            .get("receipt_path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or_default(),
        steady_key: doc
            .get("steady_key")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        echo_key: doc
            .get("echo_key")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        error: doc.get("error").and_then(Value::as_str).map(str::to_owned),
    }
}

struct ChildArgs {
    state_root: PathBuf,
    base_dir: Option<PathBuf>,
    proc_root: Option<PathBuf>,
    sys_root: Option<PathBuf>,
}

enum ChildParse {
    Help,
    Run(ChildArgs),
    Refuse(String),
}

fn parse_child_args(args: &[String]) -> ChildParse {
    if args.iter().any(|a| matches!(a.as_str(), "--help" | "-h")) {
        return ChildParse::Help;
    }
    let mut here = false;
    let mut state_root: Option<PathBuf> = None;
    let mut base_dir: Option<PathBuf> = None;
    let mut proc_root: Option<PathBuf> = None;
    let mut sys_root: Option<PathBuf> = None;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        if word == "--here" {
            here = true;
            continue;
        }
        let (flag, inline) = match word.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (word.as_str(), None),
        };
        let slot = match flag {
            "--state-root" => &mut state_root,
            "--base-dir" => &mut base_dir,
            "--proc-root" => &mut proc_root,
            "--sys-root" => &mut sys_root,
            _ => return ChildParse::Refuse(format!("unknown argument {word:?}")),
        };
        let val = match inline {
            Some(v) if !v.is_empty() => v,
            Some(_) => return ChildParse::Refuse(format!("{flag} wants a value")),
            None => match words.next() {
                Some(v) if !v.is_empty() => v.as_str(),
                _ => return ChildParse::Refuse(format!("{flag} wants a value")),
            },
        };
        if slot.replace(PathBuf::from(val)).is_some() {
            return ChildParse::Refuse(format!("{flag} given twice"));
        }
    }
    if !here {
        return ChildParse::Refuse("--here is required (launch via systemd-run --user --slice=app.slice -p Nice=0)".into());
    }
    let Some(state_root) = state_root else {
        return ChildParse::Refuse("--state-root DIR is required".into());
    };
    ChildParse::Run(ChildArgs { state_root, base_dir, proc_root, sys_root })
}

/// `fleetd desktop-wake --here --state-root DIR`: run one desktop-wake probe inside `app.slice` at `Nice=0`.
/// Fails closed (exit 2, writes nothing to receipt) if this process is not placed in `app.slice` at nice 0.
pub fn child_main(args: &[String]) -> i32 {
    let parsed = match parse_child_args(args) {
        ChildParse::Help => {
            print!("{CHILD_USAGE}");
            return 0;
        }
        ChildParse::Refuse(why) => {
            eprint!("fleetd desktop-wake: {why}\n{CHILD_USAGE}");
            return 2;
        }
        ChildParse::Run(a) => a,
    };
    let mut roots = Roots::live();
    if let Some(p) = parsed.proc_root {
        roots.proc = p;
    }
    if let Some(s) = parsed.sys_root {
        roots.sys = s;
    }
    let place = Placement::read(&roots.proc);
    if !place.in_app_slice || place.nice != Some(0) {
        eprintln!(
            "desktop-wake child placement failed: ran in {} at nice {:?}, not app.slice at 0",
            place.cgroup, place.nice
        );
        return 2;
    }
    let s = match DesktopWakeSettings::load(&parsed.state_root) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("fleetd desktop-wake: settings: {e}");
            return 1;
        }
    };
    let stop = AtomicBool::new(false);
    let res = run_probe_once(&parsed.state_root, &roots, parsed.base_dir.as_deref(), &s, &stop);
    let line = json!({
        "receipt_path": res.receipt_path.to_string_lossy(),
        "steady_key": res.steady_key,
        "echo_key": res.echo_key,
        "error": res.error,
    });
    println!("{line}");
    if res.error.is_some() { 1 } else { 0 }
}

// -- Bones clock Tick body and mount ---------------------------------------------------------------------------------

struct Tick {
    state_root: PathBuf,
    roots: Roots,
    base_dir: Option<PathBuf>,
    launcher: Launcher,
    held: Held,
    flags: Arc<WorkerFlags>,
}

impl Drop for Tick {
    fn drop(&mut self) {
        self.flags.stop.store(true, Ordering::Release);
    }
}

impl Body for Tick {
    fn run(&mut self, ctx: &mut Ctx) -> Outcome {
        let s = match DesktopWakeSettings::load(&self.state_root) {
            Ok(s) => s,
            Err(e) => {
                ctx.wake_in(Duration::from_secs(300));
                return Outcome::Failed(format!("desktop_wake settings: {e}"));
            }
        };
        ctx.wake_in(safe_duration_secs(s.every_s));
        if !s.enabled || !crate::panehost::orca_used(&self.state_root) {
            return Outcome::Unchanged;
        }
        if self
            .flags
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Outcome::Unchanged;
        }

        let state_root = self.state_root.clone();
        let roots = self.roots.clone();
        let base_dir = self.base_dir.clone();
        let launcher = self.launcher.clone();
        let held = Arc::clone(&self.held);
        let flags = Arc::clone(&self.flags);
        let spawned = std::thread::Builder::new()
            .name("desktop-wake-probe".into())
            .spawn(move || {
                let _guard = InFlightGuard(Arc::clone(&flags));
                let res = fleetd_infra::dutyio::fold("desktop-wake-probe", || match launcher {
                    Launcher::Placed(ref placed) => {
                        if flags.stop.load(Ordering::Acquire) {
                            failed_probe("desktop-wake cancelled before launch".into())
                        } else {
                            run_placed_probe(placed, &state_root, &roots, base_dir.as_deref(), &s)
                        }
                    }
                    Launcher::InProcess => {
                        run_probe_once(&state_root, &roots, base_dir.as_deref(), &s, &flags.stop)
                    }
                });
                record_completion(&held, res);
            });
        match spawned {
            Ok(_) => Outcome::Changed,
            Err(e) => {
                self.flags.in_flight.store(false, Ordering::Release);
                Outcome::Failed(format!("desktop_wake spawn: {e}"))
            }
        }
    }
}

/// Mount the `desktop-wake` timer on `bones` over the live `/proc` and `/sys` trees, first due at `bones.desktop_wake.every_s`.
/// Launches each probe in a transient user service in `app.slice` at `Nice=0` (`systemd-run --user --slice=app.slice -p Nice=0`)
/// and fails closed if placement fails.
pub fn mount(bones: &Bones, roots: Roots, base_dir: Option<&Path>) -> Result<Held, String> {
    mount_with_launcher(bones, roots, base_dir, Launcher::Placed(PlacedLauncher::default()))
}

/// Mount the `desktop-wake` timer on `bones` with explicit proc/sys roots and optional base directory for relative receipt paths
/// (in-process mode for unit tests with planted `/proc` and `/sys` trees).
pub fn mount_with(bones: &Bones, roots: Roots, base_dir: Option<&Path>) -> Result<Held, String> {
    mount_with_launcher(bones, roots, base_dir, Launcher::InProcess)
}

/// Mount the `desktop-wake` timer on `bones` with an explicit execution launcher (`Placed` or `InProcess`).
pub fn mount_with_launcher(
    bones: &Bones,
    roots: Roots,
    base_dir: Option<&Path>,
    launcher: Launcher,
) -> Result<Held, String> {
    let s = DesktopWakeSettings::load(bones.state_root())?;
    let held: Held = Arc::new(Mutex::new(ProbeSnapshot::default()));
    let flags = Arc::new(WorkerFlags {
        in_flight: AtomicBool::new(false),
        stop: AtomicBool::new(false),
    });
    let body = Tick {
        state_root: bones.state_root().to_path_buf(),
        roots,
        base_dir: base_dir.map(Path::to_path_buf),
        launcher,
        held: Arc::clone(&held),
        flags,
    };
    bones.mount(
        TICK,
        Mount {
            inputs: Vec::new(),
            due_in: Some(safe_duration_secs(s.every_s)),
            at_start: false,
            doc: "live desktop timer-wake and keystroke-echo probe writing bones.goal.stall_receipt_file".into(),
            body: Box::new(body),
        },
    )?;
    Ok(held)
}

#[cfg(test)]
mod default_path_tests {
    use super::*;
    use serde_json::Map;

    /// The WRITER and the READER must agree on the receipt's default, and it must be a state path.
    #[test]
    fn the_probe_writes_where_the_hub_reads_and_never_a_release_relative_path() {
        let writer = DesktopWakeSettings::read(&Map::new()).expect("the named defaults").stall_receipt_file;
        let reader = crate::settings::default_text("bones.goal.stall_receipt_file").expect("the spec's default");
        assert_eq!(writer, reader, "the probe's default is the spec's default, not a second copy");
        assert!(writer.contains("{global}"), "the receipt default is a state path, not repo-relative: {writer}");
        let base = std::path::PathBuf::from("/state");
        let resolved = resolve_configured_path(&writer, &base, None).expect("resolves");
        assert!(resolved.starts_with(&base), "it lands under the state root: {resolved:?}");
    }
}
