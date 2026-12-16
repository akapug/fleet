//! Duty 1's `fleet utilization run|show` (gen3 fleetd/utilization.py at a8e73dcfbc, served on cli.run by fleetd/seats/ops.py
//! and by gen3's Rust front's cli_utilization.rs): how well fab uses its cores, per build node, and the routing page when
//! work ran on a secondary node while a build-primary node had room. The fab-utilization timer's argv is the client's
//! `utilization run` (routes.json `timers.utilization`), so it is this pass; staging read it `not_implemented` (rc 2,
//! job_082dbaa5160322d0830f7c04) before this port.
//!
//! A pass is two local reads (`fab capacity --json`, `fab status --json`, through `forge.fab_cli`, bounded in time and
//! bytes), one ring row in `utilization.log_file` (at most `utilization.keep_rows`), the overflow fold in
//! `utilization.state_file`, and the page to `utilization.room` (none when it names none) from `fab-alarm`.

use fleetd_infra::child::capped;
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{read_no_follow, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::pyjson::{dumps_value, float_repr};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SCHEMA: &str = "fleet-utilization/1";
pub(crate) const SENDER: &str = "fab-alarm";
const FAB_CLI_KEY: &str = "forge.fab_cli";
pub const PRIMARY_ROLE: &str = "build-primary";
pub const USAGE: &str = "usage: fleet utilization run [--dry-run] [--json]\n       fleet utilization show [--hours N] [--json]";
const SETTINGS_READ_MAX: u64 = 4 * 1024 * 1024;
const LOG_READ_MAX: u64 = 256 * 1024 * 1024;
const LOCK_WAIT: Duration = Duration::from_secs(10);
const LOCK_POLL: Duration = Duration::from_millis(50);

/// gen3 utilization.DEFAULTS (also the shipped catalog's values): a key the estate's settings do not set reads these.
fn default(key: &str) -> Value {
    match key {
        "utilization.enabled" => json!(true),
        "utilization.log_file" => json!("{global}/.state/utilization.jsonl"),
        "utilization.state_file" => json!("{global}/.state/utilization-alarm.json"),
        "utilization.keep_rows" => json!(2016),
        "utilization.fab_timeout_s" => json!(120),
        "utilization.fab_output_bytes" => json!(4194304),
        "utilization.overflow_min_job_min" => json!(30),
        "utilization.repeat_min" => json!(50),
        "utilization.room" => json!(""),
        FAB_CLI_KEY => json!("fab"),
        _ => Value::Null,
    }
}

/// The estate's settings (`<global>/settings.json`) over the shipped values, as gen3's `Settings(home.setting)`.
pub struct Setting(Map<String, Value>);

impl Setting {
    pub fn load(global: &Path) -> Setting {
        let path = global.join(crate::settings::SETTINGS_FILE);
        let doc = read_no_follow(&path, SETTINGS_READ_MAX, false)
            .ok()
            .and_then(|(bytes, _)| fleetd_infra::json::decode::<Value>(&bytes).ok());
        Setting(match doc {
            Some(Value::Object(m)) => m,
            _ => Map::new(),
        })
    }

    fn get(&self, key: &str) -> Value {
        match self.0.get(key) {
            Some(Value::Null) | None => default(key),
            Some(v) => v.clone(),
        }
    }

    fn num(&self, key: &str) -> f64 {
        self.get(key).as_f64().unwrap_or_else(|| default(key).as_f64().unwrap_or(0.0))
    }

    fn text(&self, key: &str) -> String {
        match self.get(key) {
            Value::String(s) => s,
            Value::Null => String::new(),
            other => py(&other),
        }
    }

    fn truthy(&self, key: &str) -> bool {
        match self.get(key) {
            Value::Bool(b) => b,
            Value::Null => false,
            Value::Number(n) => n.as_f64() != Some(0.0),
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
        }
    }
}

/// gen3 utilization.expand: a shipped path with {global} and {fleet} filled from the global dir, then `~` expanded.
pub fn expand(raw: &str, global: &Path) -> PathBuf {
    let g = global.to_string_lossy();
    let fleet = global.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let text = raw.replace("{global}", &g).replace("{fleet}", &fleet);
    match text.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME").map(|h| PathBuf::from(h).join(rest)).unwrap_or_else(|| PathBuf::from(&text)),
        None if text == "~" => std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(&text)),
        None => PathBuf::from(text),
    }
}

/// Python's `%s` of a JSON value: None, True, an int's digits, a float's repr, a string as it is.
fn py(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => i.to_string(),
            (_, Some(u)) => u.to_string(),
            _ => float_repr(n.as_f64().unwrap_or(0.0)),
        },
        Value::String(s) => s.clone(),
        other => dumps_value(other, None, false),
    }
}

/// gen3 _num: an int or a float, never a bool.
fn is_num(v: &Value) -> bool {
    v.is_number()
}

fn f(v: f64) -> Value {
    serde_json::Number::from_f64(v).map(Value::Number).unwrap_or(Value::Null)
}

/// Python's round(x, 1).
fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

/// A program as gen3's shutil.which finds it: a path with a slash when it is an executable file, else the first PATH dir
/// that holds one.
fn which(name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let exe = |p: &Path| p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
    if name.contains('/') {
        let p = PathBuf::from(name);
        return exe(&p).then_some(p);
    }
    std::env::var_os("PATH")
        .and_then(|path| std::env::split_paths(&path).map(|d| d.join(name)).find(|p| exe(p)))
}

/// One child read: (rc, stdout). Past the timeout 124 as timeout(1) answers; one that could not start 1 (gen3 _run).
pub type RunChild<'a> = &'a dyn Fn(&[String], Duration) -> (i32, String);

pub fn run_child(argv: &[String], timeout: Duration) -> (i32, String) {
    let Some((prog, rest)) = argv.split_first() else { return (1, String::new()) };
    let mut cmd = Command::new(prog);
    cmd.args(rest);
    // The child `fab` reads the fab home carrying this estate's box client (fleetd_infra::fabhome::client_fab_home).
    if let Some(fab) = fleetd_infra::fabhome::client_fab_home() {
        cmd.env("FAB_HOME", fab);
    }
    match capped(&mut cmd, None, timeout, usize::MAX >> 1) {
        Ok(done) if !done.finished() => (124, String::new()),
        Ok(done) => (done.code().unwrap_or(1), String::from_utf8_lossy(&done.out).into_owned()),
        Err(_) => (1, String::new()),
    }
}

/// gen3 _fab_json: one `fab <verb> --json` read, bounded in time and bytes; a short or broken answer is UNKNOWN.
fn fab_json(setting: &Setting, run: RunChild<'_>, verb: &str, timeout: Duration, cap: usize, which: &dyn Fn(&str) -> Option<PathBuf>) -> (Option<Value>, Option<String>) {
    let name = setting.text(FAB_CLI_KEY);
    let Some(fab) = which(&name) else {
        return (None, Some(format!("no fab program (`{name}` is not on PATH)")));
    };
    let (rc, text) = run(&[fab.to_string_lossy().into_owned(), verb.into(), "--json".into()], timeout);
    if rc != 0 {
        return (None, Some(format!("`fab {verb} --json` exited {rc}")));
    }
    if text.chars().count() > cap {
        return (None, Some(format!("`fab {verb} --json` answered {} bytes, over the {cap}-byte cap", text.chars().count())));
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(doc) => (Some(doc), None),
        Err(e) => (None, Some(format!("`fab {verb} --json` did not read as JSON: {e}"))),
    }
}

fn arr(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

fn get<'a>(v: &'a Value, k: &str) -> &'a Value {
    v.get(k).unwrap_or(&Value::Null)
}

/// gen3 reading: (nodes, unknown), one row per node from the two censuses.
pub fn reading(capacity: Option<&Value>, status: Option<&Value>) -> (Vec<Value>, Vec<String>) {
    let (mut nodes, mut unknown) = (Vec::new(), Vec::new());
    let mut cap_nodes: BTreeMap<String, &Value> = BTreeMap::new();
    for n in arr(capacity.and_then(|c| c.get("nodes"))) {
        if n.is_object() {
            cap_nodes.insert(py(get(n, "host")), n);
        }
    }
    let mut inflight: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for executor in arr(status.and_then(|s| s.get("executors"))) {
        for node in arr(executor.get("nodes")) {
            if let Some(name) = node.get("node").filter(|v| v.as_str().is_some_and(|s| !s.is_empty())) {
                inflight.insert(py(name), arr(node.get("inflight")).iter().filter(|j| j.is_object()).collect());
            }
        }
    }
    let hosts: std::collections::BTreeSet<&String> = cap_nodes.keys().chain(inflight.keys()).collect();
    for host in hosts {
        let Some(cap) = cap_nodes.get(host) else {
            unknown.push(format!("{host}: no capacity row"));
            continue;
        };
        let probe = cap.get("probe").filter(|p| p.is_object()).cloned().unwrap_or(json!({}));
        let running = cap.get("running").filter(|p| p.is_object()).cloned().unwrap_or(json!({}));
        let free = cap.get("free").filter(|p| p.is_object()).cloned().unwrap_or(json!({}));
        let claim = get(cap, "claim_cores").clone();
        let cores = get(&running, "cores").clone();
        let util = match (cores.as_f64(), claim.as_f64()) {
            (Some(c), Some(k)) if is_num(&cores) && is_num(&claim) && k != 0.0 => f(round1(100.0 * c / k)),
            _ => Value::Null,
        };
        let gpus: Vec<Value> = arr(probe.get("gpus"))
            .iter()
            .filter(|g| g.is_object())
            .map(|g| json!({"name": get(g, "name"), "util_pct": get(g, "util_pct"), "mem_used_mb": get(g, "mem_used_mb"), "mem_total_mb": get(g, "mem_total_mb")}))
            .collect();
        let jobs: Vec<Value> = inflight
            .get(host)
            .map(|js| {
                js.iter()
                    .map(|j| {
                        let milli = j.get("cpu_millicores").and_then(Value::as_f64).unwrap_or(0.0);
                        json!({"job_id": get(j, "job_id"), "cores": f(milli / 1000.0), "kind": get(j, "kind"), "submitted_by": get(j, "submitted_by")})
                    })
                    .collect()
            })
            .unwrap_or_default();
        let state = get(cap, "state").clone();
        let roles: Vec<Value> = arr(cap.get("roles")).to_vec();
        let row = json!({
            "host": host, "state": state, "roles": roles, "claim_cores": claim, "running_cores": cores,
            "running_jobs": get(&running, "jobs"), "util_pct": util, "free_cores": get(&free, "cores"),
            "load": get(&probe, "load"), "load_per_thread": get(&probe, "load_per_thread"),
            "mem_mb": get(&probe, "mem_mb"), "cpu_pressure_pct": get(&probe, "cpu_pressure_pct"), "gpus": gpus, "jobs": jobs,
        });
        if state.as_str() == Some("LATE") {
            let mut age = get(&probe, "stale_s");
            if !is_num(age) {
                age = get(cap, "stale_s");
            }
            let why = match get(cap, "probe_error") {
                Value::Null => "fabd: node probe pending".to_string(),
                Value::String(s) if s.is_empty() => "fabd: node probe pending".to_string(),
                other => py(other),
            };
            let old = match age.as_f64() {
                Some(a) if is_num(age) => format!("; last observation {}s old", a as i64),
                _ => String::new(),
            };
            unknown.push(format!("{host}: LATE ({why}{old})"));
        } else if state.as_str() != Some("UP") {
            let word = match &state {
                Value::Null => "no state".to_string(),
                Value::String(s) if s.is_empty() => "no state".to_string(),
                other => py(other),
            };
            unknown.push(format!("{host}: {word}"));
        }
        nodes.push(row);
    }
    (nodes, unknown)
}

fn has_role(node: &Value, role: &str) -> bool {
    arr(node.get("roles")).iter().any(|r| r.as_str() == Some(role))
}

/// gen3 overflow: {job_id: (host, cores, earlier)} for each job on a secondary node while a build-primary node had room.
pub fn overflow(nodes: &[Value]) -> BTreeMap<String, (String, f64, String)> {
    let up = |n: &Value| n.get("state").and_then(Value::as_str) == Some("UP");
    let primaries: Vec<&Value> = nodes
        .iter()
        .filter(|n| has_role(n, PRIMARY_ROLE) && up(n) && is_num(get(n, "free_cores")))
        .collect();
    let mut out = BTreeMap::new();
    for node in nodes {
        if has_role(node, PRIMARY_ROLE) || !up(node) {
            continue;
        }
        for job in arr(node.get("jobs")) {
            let cores = job.get("cores").and_then(Value::as_f64).unwrap_or(0.0);
            for earlier in &primaries {
                if earlier.get("host") == node.get("host") {
                    continue;
                }
                let fc = earlier.get("free_cores").and_then(Value::as_f64).unwrap_or(0.0);
                if fc >= cores {
                    out.insert(py(get(job, "job_id")), (py(get(node, "host")), cores, py(get(earlier, "host"))));
                    break;
                }
            }
        }
    }
    out
}

/// Every log row, oldest first; a line that is not one is skipped (gen3 rows).
pub fn rows(path: &Path) -> Vec<Value> {
    let Ok((bytes, _)) = read_no_follow(path, LOG_READ_MAX, false) else { return Vec::new() };
    String::from_utf8_lossy(&bytes)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|r| r.get("schema").and_then(Value::as_str) == Some(SCHEMA))
        .collect()
}

fn mkdirs(path: &Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
    }
}

/// gen3 append_row: one row appended, the oldest past `keep` dropped, under the log's lock. True when written.
fn append_row(path: &Path, row: &Value, keep: i64) -> bool {
    mkdirs(path);
    let lock = PathBuf::from(format!("{}.lock", path.display()));
    let Ok(_held) = LockGuard::exclusive_until(&lock, Instant::now() + LOCK_WAIT, LOCK_POLL) else { return false };
    let all = rows(path);
    let mut kept: Vec<Value> = if keep > 1 { all[all.len().saturating_sub((keep - 1) as usize)..].to_vec() } else { Vec::new() };
    kept.push(row.clone());
    let body: String = kept.iter().map(|r| dumps_value(r, None, true) + "\n").collect();
    replace_atomic(path, body.as_bytes(), ReplaceOptions { mode: 0o600 }).is_ok()
}

fn load_state(path: &Path) -> Map<String, Value> {
    read_no_follow(path, SETTINGS_READ_MAX, false)
        .ok()
        .and_then(|(b, _)| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn write_state(path: &Path, doc: &Map<String, Value>) {
    mkdirs(path);
    let body = dumps_value(&Value::Object(doc.clone()), Some(1), true) + "\n";
    let _ = replace_atomic(path, body.as_bytes(), ReplaceOptions { mode: 0o600 });
}

/// gen3 account: this pass's overflowing jobs folded into the state; (job-minutes closed this pass, still-open count).
pub fn account(state: &mut Map<String, Value>, seen: &BTreeMap<String, (String, f64, String)>, now: f64) -> (f64, usize) {
    let mut jobs = state.get("jobs").and_then(Value::as_object).cloned().unwrap_or_default();
    let mut closed = 0.0;
    let gone: Vec<String> = jobs.keys().filter(|k| !seen.contains_key(*k)).cloned().collect();
    for id in gone {
        if let Some(since) = jobs.get(&id).and_then(|e| e.get("since")).and_then(Value::as_f64) {
            if now > since {
                closed += (now - since) / 60.0;
            }
        }
        jobs.remove(&id);
    }
    for (id, (host, cores, earlier)) in seen {
        jobs.entry(id.clone()).or_insert_with(|| json!({"since": f(now), "host": host, "cores": f(*cores), "earlier": earlier}));
    }
    let open = jobs.len();
    state.insert("jobs".into(), Value::Object(jobs));
    (closed, open)
}

fn hhmmz(epoch: f64) -> String {
    let s = epoch as i64;
    let day = s.rem_euclid(86_400);
    format!("{:02}:{:02}Z", day / 3600, (day % 3600) / 60)
}

/// gen3 page_text: what overflowed, where it should have run, and the rule.
fn page_text(nodes: &[Value], job_min: f64, open_jobs: usize, window_s: f64, now: f64) -> String {
    let mut lines = vec![format!(
        "FAB ROUTING (fleet utilization): {:.0} job-min of work ran on a secondary node while a build-primary node had room for it, in the {} h to {}.",
        job_min,
        ((window_s / 3600.0) as i64).max(1),
        hhmmz(now)
    )];
    for node in nodes.iter().filter(|n| has_role(n, PRIMARY_ROLE)) {
        lines.push(format!(
            "- {} (build-primary): {} of {} cores free",
            py(get(node, "host")),
            py(get(node, "free_cores")),
            py(get(node, "claim_cores"))
        ));
    }
    if open_jobs > 0 {
        lines.push(format!("- {open_jobs} job(s) still overflowing now"));
    }
    lines.push("Pin another node by name only to test something on it; otherwise let fab's own pick place the work.".into());
    lines.join("\n")
}

fn pad(s: String, width: usize, left: bool) -> String {
    let n = s.chars().count();
    if n >= width {
        return s;
    }
    let fill = " ".repeat(width - n);
    if left { s + &fill } else { fill + &s }
}

/// The routing page's writer: (text, room) -> whether the room took it.
pub type Poster<'a> = &'a dyn Fn(&str, &str) -> bool;

/// gen3 run: one pass -> (rc, lines, report). Never fails: a read that fails is a line and an UNKNOWN.
pub fn run(setting: &Setting, global: &Path, now: f64, dry_run: bool, child: RunChild<'_>, poster: Option<Poster<'_>>, which_fn: &dyn Fn(&str) -> Option<PathBuf>) -> (i32, Vec<String>, Value) {
    let mut lines = Vec::new();
    let mut report = json!({"schema": SCHEMA, "at": f(now), "nodes": [], "unknown": [], "overflow": {}, "posted": false});
    if !setting.truthy("utilization.enabled") {
        return (0, vec!["utilization: off (utilization.enabled=false): nothing read, recorded or posted".into()], report);
    }
    let timeout = fleetd_infra::time::safe_duration_secs(setting.num("utilization.fab_timeout_s").max(0.0));
    let cap = setting.num("utilization.fab_output_bytes").max(0.0) as usize;
    let (capacity, why_cap) = fab_json(setting, child, "capacity", timeout, cap, which_fn);
    let (status, why_status) = fab_json(setting, child, "status", timeout, cap, which_fn);
    let mut unknown_all: Vec<String> = Vec::new();
    for why in [why_cap, why_status].into_iter().flatten() {
        lines.push(format!("utilization: UNKNOWN: {why}"));
        unknown_all.push(why);
    }
    let (nodes, unknown) = reading(capacity.as_ref(), status.as_ref());
    lines.extend(unknown.iter().map(|u| format!("utilization: UNKNOWN: {u}")));
    unknown_all.extend(unknown);
    report["nodes"] = Value::Array(nodes.clone());
    report["unknown"] = json!(unknown_all);
    if nodes.is_empty() {
        lines.push("utilization: no node read; nothing recorded".into());
        return (1, lines, report);
    }
    let seen = overflow(&nodes);
    report["overflow"] = Value::Object(seen.iter().map(|(k, (h, c, e))| (k.clone(), json!({"host": h, "cores": f(*c), "earlier": e}))).collect());
    let state_path = expand(&setting.text("utilization.state_file"), global);
    let mut state = load_state(&state_path);
    let (closed, open_jobs) = account(&mut state, &seen, now);
    let job_min = state.get("job_min").and_then(Value::as_f64).unwrap_or(0.0) + closed;
    state.insert("job_min".into(), f(job_min));
    report["job_min"] = f(round1(job_min));
    report["open_jobs"] = json!(open_jobs);
    let log_path = expand(&setting.text("utilization.log_file"), global);
    let row = json!({"schema": SCHEMA, "at": f(now), "nodes": nodes, "unknown": report["unknown"], "overflow_jobs": seen.keys().collect::<Vec<_>>(), "job_min": f(round1(job_min))});
    if !dry_run && !append_row(&log_path, &row, setting.num("utilization.keep_rows") as i64) {
        lines.push("utilization: the log's lock could not be had; this pass recorded nothing".into());
    }
    for node in &nodes {
        let gpus: Vec<String> = arr(node.get("gpus")).iter().map(|g| format!("{} {}%", py(get(g, "name")), py(get(g, "util_pct")))).collect();
        let util = match get(node, "util_pct") {
            Value::Null => "-".to_string(),
            v => py(v),
        };
        lines.push(format!(
            "{} {} {}/{} cores {}%  free {} cores  load {}  mem {} MB  gpu {}",
            pad(py(get(node, "host")), 10, true),
            pad(py(get(node, "state")), 6, true),
            pad(py(get(node, "running_cores")), 5, false),
            pad(py(get(node, "claim_cores")), 5, true),
            pad(util, 5, false),
            pad(py(get(node, "free_cores")), 5, false),
            py(get(node, "load")),
            py(get(node, "mem_mb")),
            if gpus.is_empty() { "-".to_string() } else { gpus.join("; ") }
        ));
    }
    let threshold = setting.get("utilization.overflow_min_job_min");
    let room = setting.text("utilization.room").trim().to_string();
    let earlier_at = rows(&log_path).iter().filter_map(|r| r.get("at").and_then(Value::as_f64)).rfind(|at| *at < now);
    let window_s = earlier_at.map_or(now.min(3600.0), |at| now - at);
    let posted_at = state.get("posted").and_then(Value::as_f64);
    let repeat = setting.get("utilization.repeat_min");
    if job_min < threshold.as_f64().unwrap_or(0.0) {
        lines.push(format!("utilization: {job_min:.0} job-min of overflow, under the {} page bar", py(&threshold)));
    } else if posted_at.is_some_and(|p| now - p < repeat.as_f64().unwrap_or(0.0) * 60.0) {
        lines.push(format!("utilization: {job_min:.0} job-min of overflow, held (paged {}, inside {} min)", hhmmz(posted_at.unwrap_or(0.0)), py(&repeat)));
    } else if room.is_empty() {
        lines.push(format!("utilization: {job_min:.0} job-min of overflow, but utilization.room names no room: nothing posted"));
    } else {
        let text = page_text(&nodes, job_min, open_jobs, window_s, now);
        if dry_run {
            lines.push(format!("--- would post to {room} ---\n{text}"));
        } else if poster.is_some_and(|p| p(&text, &room)) {
            state.insert("posted".into(), f(now));
            state.insert("job_min".into(), f(0.0));
            report["posted"] = json!(true);
            lines.push(format!("utilization: paged {room} with {:.0} job-min of overflow", round1(job_min)));
        } else {
            lines.push(format!("utilization: the page to {room} did not post; the count stands for the next pass"));
        }
    }
    if !dry_run {
        write_state(&state_path, &state);
    }
    (0, lines, report)
}

/// gen3 show: the last `hours` of log rows folded per node: mean, peak, samples, and the overflow total.
pub fn show(setting: &Setting, global: &Path, hours: i64, now: f64) -> Value {
    let since = now - (hours as f64) * 3600.0;
    let got: Vec<Value> = rows(&expand(&setting.text("utilization.log_file"), global))
        .into_iter()
        .filter(|r| r.get("at").and_then(Value::as_f64).is_some_and(|a| a >= since))
        .collect();
    let mut per: BTreeMap<String, (i64, f64, f64, Value)> = BTreeMap::new();
    for row in &got {
        for node in arr(row.get("nodes")) {
            let Some(pct) = node.get("util_pct").filter(|v| is_num(v)).and_then(Value::as_f64) else { continue };
            let rec = per.entry(py(get(node, "host"))).or_insert((0, 0.0, 0.0, get(node, "claim_cores").clone()));
            rec.0 += 1;
            rec.1 += pct;
            rec.2 = rec.2.max(pct);
        }
    }
    let nodes: Map<String, Value> = per
        .into_iter()
        .map(|(h, (n, sum, peak, cores))| (h, json!({"samples": n, "peak": f(peak), "cores": cores, "mean_pct": if n > 0 { f(round1(sum / n as f64)) } else { Value::Null }})))
        .collect();
    let job_min = got.last().map_or(0.0, |r| round1(r.get("job_min").and_then(Value::as_f64).unwrap_or(0.0)));
    json!({"rows": got.len(), "hours": hours, "nodes": nodes, "job_min": f(job_min)})
}

fn show_lines(got: &Value, as_json: bool) -> Vec<String> {
    if as_json {
        return vec![dumps_value(got, Some(1), true)];
    }
    let mut lines = vec![format!("utilization: {} row(s) over {} h", py(get(got, "rows")), py(get(got, "hours")))];
    if let Some(nodes) = got.get("nodes").and_then(Value::as_object) {
        for (host, rec) in nodes {
            lines.push(format!(
                "  {} mean {}%  peak {}%  of {} cores  ({} samples)",
                pad(host.clone(), 10, true),
                pad(py(get(rec, "mean_pct")), 5, false),
                pad(py(get(rec, "peak")), 5, false),
                py(get(rec, "cores")),
                py(get(rec, "samples"))
            ));
        }
    }
    lines
}

/// gen3 parse: (verb, json, dry_run, hours), or None when the words are not `fleet utilization`'s argv.
fn parse(args: &[String]) -> Option<(&str, bool, bool, i64)> {
    let verb = args.first().map(String::as_str).filter(|v| matches!(*v, "run" | "show"))?;
    let (mut as_json, mut dry, mut hours) = (false, false, 24i64);
    let mut rest = args[1..].iter();
    while let Some(word) = rest.next() {
        match word.as_str() {
            "--json" => as_json = true,
            "--dry-run" if verb == "run" => dry = true,
            "--hours" if verb == "show" => {
                let n = rest.next().filter(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))?;
                hours = n.parse().ok()?;
            }
            _ => return None,
        }
    }
    Some((verb, as_json, dry, hours))
}

fn now_epoch() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// `fleet utilization <args>` on cli.run (gen3 serve): the front's settings and global dir, `poster` the front's chat writer.
pub fn serve(global: &Path, args: &[String], poster: Option<Poster<'_>>) -> CliAnswer {
    if args.len() == 1 && matches!(args[0].as_str(), "--help" | "-h") {
        return CliAnswer::out(0, USAGE.split('\n').map(str::to_owned).collect());
    }
    let Some((verb, as_json, dry, hours)) = parse(args) else {
        return CliAnswer::refuse(2, USAGE.to_string());
    };
    let setting = Setting::load(global);
    if verb == "show" {
        return CliAnswer::out(0, show_lines(&show(&setting, global, hours, now_epoch()), as_json));
    }
    let (rc, lines, report) = run(&setting, global, now_epoch(), dry, &run_child, poster, &which);
    CliAnswer::out(rc, if as_json { vec![dumps_value(&report, Some(1), true)] } else { lines })
}
