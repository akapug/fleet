
use crate::backing::{read_cached_bounded_bytes, PageData, ReadError};
use crate::live::LocalOp;
use crate::render::{clip, esc};
use fleetd_infra::fs::read_no_follow;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

const FILE_CAP: u64 = 8 << 20;
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
const GIT_CAP: usize = 1 << 20;

const JOB_DUE_GRACE_S: f64 = 60.0;
const FOLLOW_ENABLED_KEY: &str = "release.follow.enabled";
const RELEASE_REPO_KEY: &str = "release.follow.repo";
const RELEASE_PROOF_MAX_AGE_KEY: &str = "goal.main.release_proof_max_age_h";
const CONSOLE_PASS_KEY: &str = "bones.goal.console_pass_file";
const CONSOLE_PASS_DEFAULT: &str = "staging/console-pass.json";
const CONSOLE_WALK_WIDTHS_KEY: &str = "bones.goal.console_walk_widths";
const CONSOLE_WALK_WIDTHS_DEFAULT: &[&str] = fleetd_infra::CONSOLE_WALK_WIDTHS;
/// Maximum releases behind live before a console walk counts as stale.
const CONSOLE_WALK_MAX_RELEASES_BEHIND: u64 = 0;
const REBOOT_ACCEPTANCE_REL_PATH: &str = ".state/reboot-acceptance/latest.json";
const REBOOT_ACCEPTANCE_SCHEMA_V: u64 = 1;
const REBOOT_ACCEPTANCE_MAX_AGE_S: f64 = 30.0 * 86400.0;
const REBOOT_ACCEPTANCE_TELL_AGE_S: f64 = 7.0 * 86400.0;
const REBOOT_ACCEPTANCE_FUTURE_SKEW_S: f64 = 300.0;

/// Shipped bar constants (no longer settings; still carry their bar_key labels on `/health` and `/landed`).
const BAR_CONSTS: [(&str, f64); 11] = [
    ("goal.bar.app_psi_max_pct", 5.0),
    ("goal.bar.due_jobs_no_run_max", 0.0),
    ("goal.bar.unmounted_watches_max", 0.0),
    ("goal.main.red_minutes_24h_max", 30.0),
    ("goal.bar.main_cover_min_pct", 90.0),
    ("goal.main.lands_per_day_min", 1.0),
    ("goal.main.release_proof_max_age_h", 26.0),
    ("goal.bar.vm_boot_max_age_h", 6.0),
    ("goal.bar.release_ahead_max", 0.0),
    ("stack.hub.resident_growth_mb_h", 200.0),
    ("stack.land.p50_max_min", 5.0),
];

/// Shipped bar settings still read from host overrides on `/health`, `/landed`, and `/health?tab=release`.
pub(crate) const BAR_DEFAULTS: [(&str, f64); 1] = [
    ("stack.hub.births_per_s_bar", 150.0),
];

/// Host roots for operational readings. Production uses [`Sources::live`]; tests plant isolated roots.
#[derive(Clone, Debug)]
pub struct Sources {
    pub global: PathBuf,
    pub proc_root: PathBuf,
    pub proc_self: PathBuf,
    pub cgroup_root: PathBuf,
    pub home: Option<PathBuf>,
}

impl Sources {
    pub fn live(global: &Path) -> Self {
        let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
        Self {
            global: global.to_path_buf(),
            proc_root: PathBuf::from("/proc"),
            proc_self: PathBuf::from("/proc/self"),
            cgroup_root: PathBuf::from("/sys/fs/cgroup"),
            home: env("HOME"),
        }
    }
}

fn unknown(why: impl Into<String>) -> Value {
    json!({"state": "UNKNOWN", "why": why.into()})
}

fn is_unknown(v: &Value) -> bool {
    v.get("state").and_then(Value::as_str) == Some("UNKNOWN")
}

fn known(v: &Value) -> Option<&Value> {
    (!v.is_null() && !is_unknown(v)).then_some(v)
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn why_of(v: &Value) -> Option<String> {
    v.get("why").and_then(Value::as_str).map(str::to_owned)
}

fn read_uncached_text(path: &Path, cap: u64) -> Result<String, String> {
    read_no_follow(path, cap, false)
        .map(|(b, _)| String::from_utf8_lossy(&b).into_owned())
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn load_settings(src: &Sources) -> Result<Map<String, Value>, String> {
    let path = src.global.join("settings.json");
    match read_cached_bounded_bytes(&path, FILE_CAP as usize) {
        Ok(bytes) => {
            let mut map: Map<String, Value> = serde_json::from_slice(&bytes)
                .map_err(|e| format!("parse error: {}: {e}", path.display()))?;
            fleetd_infra::settings_keyed::merge_shipped(&mut map, fleetd_infra::settings_read::shipped_fleet_json());
            Ok(map)
        }
        Err(ReadError::NotFound) => Ok(Map::new()),
        Err(e) => Err(format!("{} unread: {e}", path.display())),
    }
}

pub(crate) fn bars(settings: Option<&Map<String, Value>>, now: f64) -> Map<String, Value> {
    let mut map: Map<String, Value> = BAR_DEFAULTS
        .iter()
        .map(|&(key, default)| {
            let v = settings
                .and_then(|m| fleetd_infra::settings_until::over(m, key, now))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
                .unwrap_or(default);
            (key.to_owned(), json!(v))
        })
        .collect();
    for &(key, default) in &BAR_CONSTS {
        map.insert(key.to_owned(), json!(default));
    }
    map
}

pub(crate) fn bar(bars: Option<&Value>, key: &str) -> f64 {
    bars.and_then(|b| b.get(key)).and_then(Value::as_f64).unwrap_or_else(|| {
        BAR_DEFAULTS
            .iter()
            .chain(BAR_CONSTS.iter())
            .find(|(k, _)| *k == key)
            .map_or(0.0, |(_, d)| *d)
    })
}

pub(crate) fn keyed(mut reading: Value, key: &str, value: Value) -> Value {
    if let Some(o) = reading.as_object_mut() {
        o.insert("leg".into(), json!(true));
        o.insert("bar_key".into(), json!(key));
        o.insert("bar_value".into(), value);
    }
    reading
}

pub(crate) fn leg(mut reading: Value) -> Value {
    if let Some(o) = reading.as_object_mut() {
        o.insert("leg".into(), json!(true));
    }
    reading
}

fn reading(label: &str, value: Value, ok: Value, basis: &str, why: Option<String>, bar: Option<&str>) -> Value {
    let mut r = json!({"label": label, "value": value, "ok": ok, "basis": basis});
    if let Some(b) = bar {
        r["bar"] = json!(b);
    }
    if r["value"].is_null() {
        r["why"] = json!(why.unwrap_or_else(|| "no reason was given".into()));
    }
    r
}

pub(crate) fn expand_path(raw: &str, src: &Sources) -> PathBuf {
    let g_str = src.global.to_string_lossy();
    let f_str = src.global.parent().unwrap_or(&src.global).to_string_lossy();
    let replaced = raw.replace("{global}", &g_str).replace("{fleet}", &f_str);
    if replaced == "~" {
        src.home.clone().unwrap_or_else(|| PathBuf::from("~"))
    } else if let (Some(rest), Some(h)) = (replaced.strip_prefix("~/"), &src.home) {
        h.join(rest)
    } else {
        PathBuf::from(replaced)
    }
}

/// Resolve the live release SHA from `<proc_self>/exe` (`.../releases/<sha>/bin/fleetd`) if present.
pub(crate) fn live_release_sha(src: &Sources) -> Option<String> {
    let exe = std::fs::read_link(src.proc_self.join("exe")).ok()?;
    let comps: Vec<String> = exe.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    for w in comps.windows(2) {
        if w[0] == "releases" && fleetd_infra::crypto::is_lower_hex_range(&w[1], 7, 40) {
            return Some(w[1].to_ascii_lowercase());
        }
    }
    None
}

fn resolve_repo_path(src: &Sources, settings: Option<&Map<String, Value>>, now: f64) -> Option<PathBuf> {
    let raw = settings
        .and_then(|m| fleetd_infra::settings_until::over(m, RELEASE_REPO_KEY, now))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let p = expand_path(raw, src);
    p.join(".git").exists().then_some(p)
}

fn origin_main(repo: &Path) -> Result<(String, String), String> {
    let gitdir = repo.join(".git");
    let loose = gitdir.join("refs/remotes/origin/main");
    if let Ok(bytes) = read_cached_bounded_bytes(&loose, 4096) {
        let sha = String::from_utf8_lossy(&bytes).trim().to_owned();
        if fleetd_infra::crypto::is_lower_hex(&sha, 40) {
            return Ok((sha, format!("{}", loose.display())));
        }
    }
    let packed = gitdir.join("packed-refs");
    match fleetd_infra::revlist_cache::lookup_packed_ref_status(&gitdir, "refs/remotes/origin/main") {
        fleetd_infra::revlist_cache::PackedRefStatus::Resolved(sha) if fleetd_infra::crypto::is_lower_hex(&sha, 40) => {
            Ok((sha, format!("{} refs/remotes/origin/main", packed.display())))
        }
        _ => Err(format!("origin/main unread under {}", gitdir.display())),
    }
}

fn run_git(repo: &Path, args: &[&str]) -> Result<(Option<i32>, String), String> {
    let mut cmd = Command::new("git");
    cmd.args(["-C"]).arg(repo).args(args).env("GIT_CONFIG_GLOBAL", "/dev/null");
    let out = fleetd_infra::child::capped(&mut cmd, None, GIT_TIMEOUT, GIT_CAP)
        .map_err(|e| format!("git {}: {e}", args.first().copied().unwrap_or("")))?;
    let text = if out.out.is_empty() {
        out.err_text()
    } else {
        out.out_text()
    };
    Ok((out.code(), text))
}

fn query_lines(op: Option<&LocalOp>, words: &[&str]) -> Result<(String, Option<String>), String> {
    let mut lines = query_all_lines(op, words)?.into_iter();
    let first = lines.next().filter(|s| !s.is_empty()).ok_or("empty query answer")?;
    Ok((first, lines.next()))
}

fn query_all_lines(op: Option<&LocalOp>, words: &[&str]) -> Result<Vec<String>, String> {
    let op = op.ok_or("console has no in-process query binding")?;
    let reply = op(fleetd_infra::duty::WORDS_OP, Map::from_iter([("words".into(), json!(words))]))?;
    if reply["rc"].as_i64() != Some(0) {
        return Err(clip(reply["notes"][0].as_str().unwrap_or("query failed or missing exit status"), 200));
    }
    let lines: Vec<String> = reply["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if lines.is_empty() {
        return Err("empty query answer".into());
    }
    Ok(lines)
}

fn parse_stack_item<'a>(lines: &'a [String], layer: &str, target: &str) -> Result<(&'a str, &'a str, Option<&'a str>), String> {
    let mut in_layer = false;
    for line in lines {
        if line.as_bytes().first().is_some_and(u8::is_ascii_digit) {
            in_layer = line.split_whitespace().nth(1) == Some(layer);
            continue;
        }
        if !in_layer || !line.starts_with("    ") {
            continue;
        }
        let body = line.trim_start();
        let Some((state, after_state)) = body.split_once(char::is_whitespace) else { continue };
        let after_state = after_state.trim_start();
        let Some(after_item) = after_state.strip_prefix(target) else { continue };
        if !after_item.is_empty() && !after_item.starts_with(char::is_whitespace) {
            continue;
        }
        let tail = after_item.trim();
        let (text, bar) = match tail.rsplit_once("  (bar ") {
            Some((msg, b)) => match b.strip_suffix(')') {
                Some(inner) => (msg.trim_end(), Some(inner)),
                None => (tail, None),
            },
            None => (tail, None),
        };
        return Ok((state, text, bar));
    }
    Err(format!("fleet q stack {layer} layer had no '{target}' item"))
}

fn stack_reading(stack: &Result<Vec<String>, String>, layer: &str, item: &str, label: &str, default_bar: &str) -> Value {
    let basis = format!("fleet q stack ({layer} layer: {item})");
    let lines = match stack {
        Ok(lines) => lines,
        Err(why) => return reading(label, Value::Null, Value::Null, &basis, Some(clip(why, 240)), Some(default_bar)),
    };
    match parse_stack_item(lines, layer, item) {
        Ok(("ok", text, bar)) => reading(label, Value::from(text), Value::from(true), &basis, None, bar.or(Some(default_bar))),
        Ok(("broken", text, bar)) => reading(label, Value::from(text), Value::from(false), &basis, None, bar.or(Some(default_bar))),
        Ok(("unmeasured", text, bar)) => reading(label, Value::Null, Value::Null, &basis, Some(clip(text, 240)), bar.or(Some(default_bar))),
        Ok((other, text, bar)) => reading(
            label,
            Value::Null,
            Value::Null,
            &basis,
            Some(clip(&format!("unexpected stack state '{other}': {text}"), 240)),
            bar.or(Some(default_bar)),
        ),
        Err(why) => reading(label, Value::Null, Value::Null, &basis, Some(clip(&why, 240)), Some(default_bar)),
    }
}

// ------------------------------------------------------------------ Health readings (moved from Gates 1 & 2)

fn own_cgroup(src: &Sources) -> Result<String, String> {
    let text = read_uncached_text(&src.proc_self.join("cgroup"), 65536)?;
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(|p| p.trim().to_owned())
        .ok_or_else(|| "no unified (0::) line in the process's cgroup file".to_owned())
}

fn user_manager_dir(cgroup: &str) -> Option<String> {
    let parts: Vec<&str> = cgroup.split('/').collect();
    let at = parts.iter().position(|p| p.starts_with("user@") && p.ends_with(".service"))?;
    Some(parts[..=at].join("/"))
}

fn read_hub_psi(src: &Sources) -> Value {
    let app = own_cgroup(src)
        .ok()
        .and_then(|c| user_manager_dir(&c))
        .map(|m| src.cgroup_root.join(m.trim_start_matches('/')).join("app.slice"));
    let mut out = json!({});
    for kind in ["cpu", "memory"] {
        let got = app
            .as_ref()
            .ok_or_else(|| "this process is under no user@ manager cgroup".to_owned())
            .and_then(|a| read_uncached_text(&a.join(format!("{kind}.pressure")), 4096))
            .and_then(|t| {
                let line = t.lines().find(|l| l.starts_with("some ")).ok_or("no 'some' line")?.to_owned();
                let kv: HashMap<&str, f64> = line
                    .split_whitespace()
                    .skip(1)
                    .filter_map(|x| x.split_once('='))
                    .filter_map(|(k, v)| Some((k, v.parse().ok()?)))
                    .collect();
                Ok::<(f64, f64), String>((*kv.get("avg300").ok_or("no avg300")?, *kv.get("avg10").ok_or("no avg10")?))
            });
        match got {
            Ok((a300, a10)) => {
                out[format!("app_{kind}_some_avg300")] = json!(a300);
                out[format!("app_{kind}_some_avg10")] = json!(a10);
            }
            Err(e) => out[format!("app_{kind}_why")] = json!(format!("{kind}.pressure unread: {e}")),
        }
    }
    out["basis"] = json!(format!(
        "{}/{{cpu,memory}}.pressure 'some' avg300 (%)",
        app.map(|a| a.display().to_string()).unwrap_or_else(|| "app.slice".into())
    ));
    out
}

fn job_enabled_setting<'a>(j: &'a Value, name: &str) -> Option<(&'a str, Option<bool>)> {
    if let Some(k) = j.get("enabled_setting").and_then(Value::as_str) {
        let default_on = match k {
            FOLLOW_ENABLED_KEY => Some(true),
            _ => None,
        };
        return Some((k, default_on));
    }
    match name {
        "pass:incidents" => Some(("incidents.enabled", Some(true))),
        "pass:gc" => Some(("gcloop.enabled", Some(true))),
        "pass:tierguard" => Some(("tierguard.enabled", Some(true))),
        "kernel:sub:outbound-watch" | "kernel:remedy:outbound-dm" => Some(("bones.outbound.enabled", Some(true))),
        "kernel:tick:seat-health" | "kernel:sub:seat-health-page" => Some(("bones.seathealth.enabled", Some(true))),
        "kernel:tick:idle-seat" | "kernel:sub:idle-seat-wake" => Some(("bones.idleseat.enabled", Some(true))),
        "kernel:tick:sensors" | "kernel:sub:sensor-disagree" => Some(("sensors.enabled", Some(true))),
        "kernel:sub:unearned" | "kernel:sub:drift-bar" => Some(("heal.enabled", Some(true))),
        "release_follow" => Some((FOLLOW_ENABLED_KEY, Some(true))),
        _ => None,
    }
}

fn resolve_job_enabled<'a>(
    j: &'a Value,
    name: &str,
    settings: Option<&Map<String, Value>>,
    now: f64,
) -> (Option<&'a str>, Option<bool>) {
    let known = job_enabled_setting(j, name);
    let enabled = match known {
        Some((key, default_on)) => match settings {
            Some(m) => {
                let catalog = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
                let over = fleetd_infra::settings_until::over(m, key, now).or_else(|| {
                    let was = catalog.keys.get(key)?.get("was")?;
                    let arr = fleetd_store::settings::val::to_serde(was);
                    arr.as_array()?
                        .iter()
                        .filter_map(Value::as_str)
                        .find_map(|old| fleetd_infra::settings_until::over(m, old, now))
                });
                over.and_then(Value::as_bool)
                    .or(default_on)
                    .or_else(|| j.get("enabled").and_then(Value::as_bool))
            }
            None => j.get("enabled").and_then(Value::as_bool).or(default_on),
        },
        None => j.get("enabled").and_then(Value::as_bool),
    };
    (known.map(|(k, _)| k), enabled)
}

fn eval_due_jobs_no_run(jobs: &[Value], settings: Option<&Map<String, Value>>, now: f64, grace_s: f64) -> Vec<String> {
    let mut bad = Vec::new();
    for j in jobs {
        let name = s(j, "job");
        let kind = s(j, "kind");
        if matches!(kind, "kernel-clock" | "kernel-settle") {
            continue;
        }
        let interval_disabled = j.get("interval_disabled").and_then(Value::as_bool).unwrap_or(false);
        let (_, enabled) = resolve_job_enabled(j, name, settings, now);
        if interval_disabled || enabled == Some(false) {
            continue;
        }
        if kind == "systemd-timer" {
            if s(j, "state") == "not-loaded" {
                bad.push(format!("{name} (not-loaded)"));
            }
            continue;
        }
        let mounted = j.get("mounted").and_then(Value::as_bool).unwrap_or(false);
        let runs = j.get("runs").and_then(Value::as_u64).unwrap_or(0);
        if !mounted || runs > 0 {
            continue;
        }
        let due_at = j.get("due_at_s").and_then(Value::as_f64);
        let period_s = j.get("period_s").and_then(Value::as_f64);
        let mounted_at = j.get("mounted_at_s").and_then(Value::as_f64);
        let inputs_n = j.get("inputs_count").and_then(Value::as_u64).unwrap_or(0);
        let has_setting = j.get("setting").and_then(Value::as_str).is_some_and(|st| !st.is_empty());
        let overdue = match due_at {
            Some(d) => now > d + grace_s,
            None => mounted_at.zip(period_s).is_some_and(|(m, p)| p > 0.0 && now > m + p + grace_s),
        };
        let no_trigger_periodic = matches!(kind, "kernel-tick" | "resident-pass" | "kernel-source")
            && inputs_n == 0
            && due_at.is_none()
            && has_setting;
        if overdue {
            bad.push(format!("{name} (due, 0 runs)"));
        } else if no_trigger_periodic {
            bad.push(format!("{name} (no trigger, 0 runs)"));
        }
    }
    bad
}

fn eval_enabled_watches_not_mounted(jobs: &[Value], settings: Option<&Map<String, Value>>, now: f64) -> Vec<String> {
    let mut bad = Vec::new();
    for j in jobs {
        let name = s(j, "job");
        let sched = s(j, "schedule");
        let state = s(j, "state");
        if sched == "dropped" || sched == "served" || state.starts_with("dropped") || state.starts_with("served") {
            continue;
        }
        let (setting_key, enabled) = resolve_job_enabled(j, name, settings, now);
        let Some(key) = setting_key else { continue };
        if enabled != Some(true) {
            continue;
        }
        let mounted = j.get("mounted").and_then(Value::as_bool).unwrap_or(false);
        if !mounted {
            bad.push(format!("{name} ({key}=true, not mounted)"));
            continue;
        }
        let kind = s(j, "kind");
        let runs = j.get("runs").and_then(Value::as_u64).unwrap_or(0);
        let inputs_n = j.get("inputs_count").and_then(Value::as_u64).unwrap_or(0);
        let due_at = j.get("due_at_s").and_then(Value::as_f64);
        if kind == "kernel-tick" && sched == "kernel" && runs <= 1 && inputs_n == 0 && due_at.is_none() {
            bad.push(format!("{name} ({key}=true, hollow mount)"));
        }
    }
    bad
}

fn read_jobs_guard(op: Option<&LocalOp>, settings: Option<&Map<String, Value>>, now: f64) -> Value {
    let raw = match query_lines(op, &["jobs", "list", "--json"]) {
        Ok((line, _)) => line,
        Err(why) => return unknown(format!("fleet jobs list --json unread: {why}")),
    };
    let doc: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => return unknown(format!("fleet jobs list --json malformed: {e}")),
    };
    let Some(jobs) = doc.get("jobs").and_then(Value::as_array) else {
        return unknown("fleet jobs list --json missing jobs array");
    };
    let due_bad = eval_due_jobs_no_run(jobs, settings, now, JOB_DUE_GRACE_S);
    let unm_bad = eval_enabled_watches_not_mounted(jobs, settings, now);
    let summarize = |kind: &str, items: &[String]| -> String {
        if items.is_empty() {
            format!("0 {kind}")
        } else {
            let shown: Vec<&str> = items.iter().take(6).map(String::as_str).collect();
            format!("{} {kind}: {}", items.len(), shown.join(", "))
        }
    };
    json!({
        "due_no_run_n": due_bad.len(),
        "due_no_run_summary": summarize("due with no run", &due_bad),
        "unmounted_watches_n": unm_bad.len(),
        "unmounted_watches_summary": summarize("enabled watch(es) not mounted", &unm_bad),
        "basis": "fleet jobs list --json (in-process) + settings",
    })
}

/// Host saturation and daemon-guard readings owned by `/health` (moved from Gates 1 & 2).
pub(crate) fn read_health_readings(src: &Sources, op: Option<&LocalOp>, now: f64) -> Vec<Value> {
    let settings = load_settings(src).ok();
    let bar_map = Value::Object(bars(settings.as_ref(), now));
    let b = |k: &str| bar(Some(&bar_map), k);
    let mut out = Vec::new();

    let hub = read_hub_psi(src);
    let psi_max = b("goal.bar.app_psi_max_pct");
    for (label, field, why) in [
        ("app.slice cpu PSI some avg300 %", "app_cpu_some_avg300", "app_cpu_why"),
        ("app.slice memory PSI some avg300 %", "app_memory_some_avg300", "app_memory_why"),
    ] {
        let v = hub[field].clone();
        let ok = v.as_f64().map_or(Value::Null, |x| Value::from(x <= psi_max));
        out.push(keyed(
            reading(
                label,
                v,
                ok,
                s(&hub, "basis"),
                hub.get(why).and_then(Value::as_str).map(str::to_owned),
                Some(&format!("at most {psi_max} %")),
            ),
            "goal.bar.app_psi_max_pct",
            json!(psi_max),
        ));
    }

    let stack = query_all_lines(op, &["q", "stack"]);
    let births_bar = b("stack.hub.births_per_s_bar");
    out.push(keyed(
        stack_reading(&stack, "hub", "task births", "task births (fleet q stack)", &format!("< {births_bar}/s")),
        "stack.hub.births_per_s_bar",
        json!(births_bar),
    ));
    let growth_bar = b("stack.hub.resident_growth_mb_h");
    out.push(keyed(
        stack_reading(
            &stack,
            "hub",
            "resident memory growth",
            "resident memory growth (fleet q stack)",
            &format!("< {growth_bar} MB/h"),
        ),
        "stack.hub.resident_growth_mb_h",
        json!(growth_bar),
    ));

    let jg = read_jobs_guard(op, settings.as_ref(), now);
    let due_max = b("goal.bar.due_jobs_no_run_max");
    let unm_max = b("goal.bar.unmounted_watches_max");
    if let Some(j) = known(&jg) {
        let due_n = j["due_no_run_n"].as_u64().unwrap_or(0);
        out.push(keyed(
            reading(
                "due jobs with no run",
                j["due_no_run_summary"].clone(),
                Value::from(due_n as f64 <= due_max),
                s(j, "basis"),
                None,
                Some(&format!("at most {due_max} due jobs with no run")),
            ),
            "goal.bar.due_jobs_no_run_max",
            json!(due_max),
        ));
        let unm_n = j["unmounted_watches_n"].as_u64().unwrap_or(0);
        out.push(keyed(
            reading(
                "enabled watches not mounted",
                j["unmounted_watches_summary"].clone(),
                Value::from(unm_n as f64 <= unm_max),
                s(j, "basis"),
                None,
                Some(&format!("at most {unm_max} enabled watches not mounted")),
            ),
            "goal.bar.unmounted_watches_max",
            json!(unm_max),
        ));
    } else {
        out.push(keyed(
            reading("due jobs with no run", Value::Null, Value::Null, "fleet jobs list --json", why_of(&jg), Some(&format!("at most {due_max}"))),
            "goal.bar.due_jobs_no_run_max",
            json!(due_max),
        ));
        out.push(keyed(
            reading("enabled watches not mounted", Value::Null, Value::Null, "fleet jobs list --json", why_of(&jg), Some(&format!("at most {unm_max}"))),
            "goal.bar.unmounted_watches_max",
            json!(unm_max),
        ));
    }
    out
}

// ------------------------------------------------------------------ Land readings (moved from Gate 5)

/// What `fleet q main --json` says of the one project the Land record speaks of: fleet's own, which the shipped
/// land.next.projects names. The settings file merges its rows into that list by name, in any order, so its first row is any
/// project. Where fleet's own does not answer, the first the file names; where none of those does, the first by name. So
/// the page stays with it whichever main is worst. Null where no landing system stands here.
fn own_main(op: Option<&LocalOp>, settings: Option<&Map<String, Value>>) -> Result<Value, String> {
    const KEY: &str = "land.next.projects";
    let (line, _) = query_lines(op, &["q", "main", "--json"])?;
    let all: Vec<Value> = serde_json::from_str(&line).map_err(|e| format!("invalid main JSON: {e}"))?;
    let shipped = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc().default_of(KEY).map(fleetd_store::settings::val::to_serde);
    let mut order = [shipped.as_ref(), settings.and_then(|m| m.get(KEY))].into_iter().flatten()
        .filter_map(Value::as_array).flatten().filter_map(|row| Some(row.as_str()?.split_once('=')?.0.trim()));
    let mut own = order.find_map(|own| all.iter().find(|m| s(m, "project") == own)).or_else(|| all.iter().min_by_key(|m| s(m, "project"))).cloned().unwrap_or_default();
    // The top of Landed says green or red of whichever project is chosen there, from this same answer.
    if let Some(row) = own.as_object_mut() {
        row.insert(
            "every".into(),
            all.iter()
                .map(|m| json!({"project": m["project"], "state": m["state"], "stale": m["stale"], "read_age_min": m["read_age_min"]}))
                .collect(),
        );
    }
    Ok(own)
}

/// Home's fact for [`main_sentence`].
pub(crate) fn main_fact(global: &std::path::Path, op: Option<&LocalOp>) -> Value {
    own_main(op, load_settings(&Sources::live(global)).ok().as_ref()).unwrap_or_else(|why| json!({"state": "unknown", "why": why}))
}

/// The one sentence /landed and Home both say of a red main: since when and why. Nothing while it is green, or where no
/// landing system stands.
pub(crate) fn main_sentence(main: &Value, now: f64, zone: &fleetd_infra::time::Zone) -> String {
    let age = main["age_note"].as_str().filter(|s| !s.is_empty());
    let words = match (main["state"].as_str(), main["since"].as_f64()) {
        (None | Some("green"), _) if main["stale"] != true => return String::new(),
        (Some("stale_green"), _) | (Some("green"), _) => match age {
            Some(note) => format!("Main was green ({note})."),
            None => "Whether main is red is not known.".to_owned(),
        },
        (Some("red"), Some(since)) => {
            let tests = main["tests"].as_u64().filter(|n| *n > 0).map(|n| if n == 1 { "1 test fails".to_owned() } else { format!("{n} tests fail") });
            let check = (main["check"] == true).then(|| "the check behind main fails".to_owned());
            let detail = [tests, check].into_iter().flatten().collect::<Vec<_>>().join(" and ");
            match age {
                Some(note) => format!("Main was red since {} ({note}): {detail}.", crate::look_feed::stamp(since, now, zone)),
                None => format!("Main is red since {}: {detail}.", crate::look_feed::stamp(since, now, zone)),
            }
        }
        _ => "Whether main is red is not known.".to_owned(),
    };
    format!("<p class=\"lead\">{words}</p>")
}

/// [`main_sentence`] on Home, where only a red that the landing did not cure by itself is news: most are gone within minutes.
pub(crate) fn old_red_sentence(main: &Value, now: f64, zone: &fleetd_infra::time::Zone) -> String {
    let old = main["since"].as_f64().is_some_and(|since| now - since > 3600.0);
    if old { main_sentence(main, now, zone) } else { String::new() }
}

/// " of fleet": whose main a reading is of; nothing where the answer named no project.
fn of_project(r: &Value) -> String { match s(r, "project") { "" => String::new(), name => format!(" of {name}") } }

/// Whether main is red, since when and why, and what the day's red minutes count, said before the readings: the
/// sentence that always stands in sight, and the rest.
/// The way in keeps a change out only for a test that does not already fail on main (fleetd-land enter/returns.rs), and the
/// suites run behind it, so a red main turns nobody away.
pub(crate) fn main_in_words(readings: &[Value], withheld: bool, now: f64, zone: &fleetd_infra::time::Zone) -> (String, String) {
    let row = |key: &str| readings.iter().find(|r| r["bar_key"] == json!(key));
    let main = readings.iter().find_map(|r| r.get("main")).unwrap_or(&Value::Null);
    let mut out = String::new();
    if main["tests"].as_u64().is_some_and(|n| n > 0) {
        let names: String = main["detail"].as_array().into_iter().flatten().filter_map(Value::as_str).map(|t| format!("<li><code>{}</code></li>", esc(t))).collect();
        if !names.is_empty() { let _ = write!(out, "<details><summary>Which tests</summary><ul class=\"lines\">{names}</ul></details>"); }
        else if withheld { let _ = write!(out, "<p class=\"sub\">Which tests: {}.</p>", crate::signed::SIGN_IN); }
        let landed = row("goal.main.lands_per_day_min").and_then(|r| r["value"].as_u64()).map_or_else(String::new, |n| format!(": {n} did in the last 24 hours, all projects together"));
        let _ = write!(out, "<p>The whole test run comes after a change is on main. A test that fails there keeps no other change from landing{landed}. Fleet looks for the change that broke it, and a new version of fleet can wait until few enough fail. Home and Health do not count this among what is wrong.</p>");
    }
    let lanes = &main["lane_jobs"];
    if let (Some(failed), Some(only)) = (lanes["failed"].as_u64(), lanes["only_main"].as_u64()) {
        let _ = write!(out, "<p>Of {failed} test runs of changes not yet on main that failed in the last {} hours, about {only} failed only because of a test that was failing on main ({} in 100; the goal is at most {}).</p>", lanes["hours"], lanes["in_100"], lanes["bar"]);
    } else if lanes["why"].is_string() {
        out.push_str("<p>How many test runs of changes not yet on main failed only because of a test that was failing on main is not known just now.</p>");
    }
    if let Some((red, r)) = row("goal.main.red_minutes_24h_max").and_then(|r| Some((r["value"].as_u64()?, r))) {
        let of = r["of_minutes"].as_u64().map_or_else(String::new, |n| format!(" of the {n} that were watched"));
        let goal = r["bar_value"].as_f64().map_or_else(String::new, |n| format!(" The goal is at most {n} minutes."));
        let _ = write!(out, "<p>In the last 24 hours at least one test{} was failing on main for {red} minutes{of}.{goal}</p>", esc(&of_project(r)));
    }
    (main_sentence(main, now, zone), out)
}

/// A reading's name in words a stranger knows; its own name is the cell's title.
fn plain_label(label: &str) -> Option<&'static str> {
    const PLAIN: [(&str, &str); 19] = [
        ("main now", "Does every test pass on main"),
        ("recovery p50", "How long a failing test on main takes to mend, all projects: half of them, and nine of ten"),
        ("main red minutes", "Minutes of the last 24 hours with a failing test on main"),
        ("ask to main", "From asking to land to being on main, for half of the changes"),
        ("lands on main", "Changes that reached main in the last 24 hours, all projects"),
        ("app.slice cpu PSI", "Time programs waited for a processor, in % of the last 5 minutes"),
        ("app.slice memory PSI", "Time programs waited for memory, in % of the last 5 minutes"),
        ("task births", "Programs started each second"),
        ("resident memory growth", "How fast the memory in use grows"),
        ("due jobs with no run", "Timed jobs that were due and did not run"),
        ("enabled watches not mounted", "Watchers switched on that are not running"),
        ("live release", "How far the running version is from the newest code"),
        ("staging proof", "The running version was tried on a copy first"),
        ("console walk", "A program opened every page of this console and found no fault"),
        ("a drain before", "The work was put away before the last power-off"),
        ("hands-free hub boot", "This computer last started with nobody's help"),
        ("reboot-acceptance", "Everything was checked after a restart"),
        ("the release boots", "The running version starts on an empty computer"),
        ("every live seat", "Every running agent has all of fleet's instructions"),
    ];
    PLAIN.iter().find(|(start, _)| label.starts_with(start)).map(|(_, plain)| *plain)
}

fn red_budget(day: Result<Option<(u32, u32)>, &str>, bar_map: &Value) -> Value {
    let max = bar(Some(bar_map), "goal.main.red_minutes_24h_max");
    let cover_pct = bar(Some(bar_map), "goal.bar.main_cover_min_pct");
    let summary = day;
    let day = day.ok().flatten();
    let ok = day.and_then(|(red, covered)| {
        let within = f64::from(red) <= max;
        (!within || f64::from(covered) * 100.0 >= cover_pct * 1440.0).then_some(within)
    });
    let coverage = day.map_or_else(|| "coverage unread".into(), |(_, covered)| format!("covered {covered} of 1440 min"));
    keyed(
        reading(
            &format!("main red minutes, last 24 h ({coverage})"),
            json!(day.map(|(red, _)| red)),
            json!(ok),
            "fleet q main",
            Some(clip(summary.err().unwrap_or("missing or invalid 24 h coverage"), 200)),
            Some(&format!("<= {max} min a day (red budget); pass needs {cover_pct}% coverage")),
        ),
        "goal.main.red_minutes_24h_max",
        json!(max),
    )
}

/// Main and land delivery readings owned by `/landed` (moved from Gate 5). `listed` are the landings the page lists, which
/// call a project by its folder's name; the readings say that same name.
pub(crate) fn read_land_readings(src: &Sources, op: Option<&LocalOp>, now: f64, listed: &[Value]) -> (Vec<Value>, bool) {
    let settings = load_settings(src).ok();
    let bar_map = Value::Object(bars(settings.as_ref(), now));
    let mut out = Vec::new();

    let lands = query_lines(op, &["q", "lands", "--json"]).and_then(|(line, _)| {
        let v: Value = serde_json::from_str(&line).map_err(|e| format!("invalid lands JSON: {e}"))?;
        if v["hours"].as_f64() != Some(24.0) {
            return Err("expected a 24 h lands window".into());
        }
        // It answers 0 landed until its first look after a start, and says so beside the number (fleetd-gates watch/stand.rs).
        match v["unread_why"].as_str() { Some(why) => Err(why.to_owned()), None => Ok(v) }
    });
    let main_q = own_main(op, settings.as_ref());
    let answered = lands.is_ok() && main_q.is_ok();
    let name = main_q.as_ref().map_or("", |m| s(m, "project"));
    let shown = listed.iter().rev().find(|r| s(r, "land_project") == name).map(|r| s(r, "project")).filter(|n| !n.is_empty());
    let project = shown.unwrap_or(name).to_owned();
    // A stale kept reading's red minutes are not graded: the numbers are from before the restart, so
    // treat them as unread and say why (the age), never as a red budget a reader could take as today's.
    let day = match main_q.as_ref() {
        Err(why) => Err(why.as_str()),
        Ok(m) if m["stale"] == true => Err(m["age_note"].as_str().unwrap_or("the reading is from before the last start")),
        Ok(m) => {
            let min = |key: &str| m[key].as_u64().and_then(|n| u32::try_from(n).ok());
            Ok(min("red_min").zip(min("covered_min")))
        }
    };
    let mut red = red_budget(day, &bar_map);
    if let Ok(Some((_, covered))) = day { red["of_minutes"] = json!(covered); }
    let (state, ok) = match main_q.as_ref().map(|m| (m["state"].as_str(), m["stale"] == true)) {
        Ok((Some("green"), false)) => (json!("GREEN"), json!(true)),
        Ok((Some("red"), _)) => (json!("RED"), json!(false)),
        _ => (Value::Null, Value::Null),
    };
    let main_green = ok.clone();
    if !project.is_empty() { red["project"] = json!(project); }
    let why = match &main_q { Ok(m) if m["line"].is_string() => s(m, "line").to_owned(), Ok(_) => "no landing system stands here".into(), Err(why) => why.clone() };
    out.push(leg(reading(
        "main now (fleet q main)",
        state,
        ok,
        "fleet q main",
        Some(clip(&why, 200)),
        Some("green"),
    )));
    if let Some(row) = out.last_mut() { row["main"] = main_q.unwrap_or_else(|why| json!({"state": "unknown", "why": why})); }
    if let Some(row) = out.last_mut().filter(|_| !project.is_empty()) { row["project"] = json!(project); }

    let doc = lands.as_ref().unwrap_or(&Value::Null);
    let rec = &doc["recovery"];
    let minutes = |v: &Value| v.as_f64().filter(|m| m.is_finite() && *m >= 0.0);
    let recovery = minutes(&rec["p50_min"])
        .zip(minutes(&rec["p90_min"]))
        .zip(rec["completed_episodes"].as_u64())
        .filter(|&((p50, p90), n)| rec["status"] == "ok" && n > 0 && p90 >= p50);
    let rec_bars = settings.as_ref().map(|_| (30.0, 120.0));
    let judged_min: u64 = 10;
    let zero_red = rec["status"] == "ok"
        && rec["completed_episodes"] == json!(0)
        && rec["open_episodes"] == json!(0)
        && rec["judged_lands"].as_u64().unwrap_or(0) >= judged_min
        && main_green == json!(true);
    let why = |reason: &Value, fallback: &str| {
        Some(clip(lands.as_ref().err().map(String::as_str).or_else(|| reason.as_str()).unwrap_or(fallback), 240))
    };
    let rec_value = match recovery.map(|((p50, p90), n)| format!("p50 {p50:.1} min, p90 {p90:.1} min over {n} red episode(s)")) {
        Some(v) => Some(v),
        None if zero_red => Some(format!("0 red episodes over {} judged lands", rec["judged_lands"].as_u64().unwrap_or(0))),
        None => None,
    };
    let rec_grade = match recovery.zip(rec_bars).map(|(((p50, p90), _), (a, b))| p50 <= a && p90 <= b) {
        Some(g) => Some(g),
        None if zero_red => Some(true),
        None => None,
    };
    let mut rec_row = leg(reading(
        "recovery p50 / p90, 24 h (fleet q lands)",
        json!(rec_value),
        rec_grade.map_or(Value::Null, Value::from),
        "fleet q lands --json (24 h)",
        why(&rec["why"], if rec["completed_episodes"] == 0 { "no completed red episodes" } else { "recovery percentiles unread" }),
        Some(&rec_bars.map_or_else(|| "bars unread".into(), |(a, b)| format!("p50 <= {a} min, p90 <= {b} min"))),
    ));
    rec_row["bar_key"] = json!(["goal.main.recovery_p50_min_max", "goal.main.recovery_p90_min_max"]);
    rec_row["bar_value"] = json!(rec_bars.map(|(a, b)| [a, b]));
    out.push(rec_row);
    out.push(red);

    let stack = query_all_lines(op, &["q", "stack"]);
    let p50_bar = bar(Some(&bar_map), "stack.land.p50_max_min");
    out.push(keyed(
        stack_reading(&stack, "land", "ask to main, half of 24h", "ask to main, half of 24h (fleet q stack)", &format!("< {p50_bar}m")),
        "stack.land.p50_max_min",
        json!(p50_bar),
    ));

    let lands_min = bar(Some(&bar_map), "goal.main.lands_per_day_min");
    let n24 = doc.get("landed").and_then(Value::as_u64);
    out.push(keyed(
        reading(
            "lands on main, last 24 h",
            n24.map_or(Value::Null, |n| json!(n)),
            n24.map_or(Value::Null, |n| Value::from(n as f64 >= lands_min)),
            "fleet q lands --json (24 h): the landing engine's own log",
            lands.as_ref().err().map(|e| clip(e, 240)),
            Some(&format!("at least {lands_min} a day")),
        ),
        "goal.main.lands_per_day_min",
        json!(lands_min),
    ));
    (out, answered)
}

// ------------------------------------------------------------------ Release readings (moved from Gates 5, 8, 9, 10)

fn read_release_proof(src: &Sources, settings: Option<&Map<String, Value>>, release: Option<&str>, now: f64) -> Value {
    const ROOT_KEY: &str = "release.follow.estate_root";
    let Some(release) = release else { return unknown("the served release is unread") };
    let catalog = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc();
    let default = catalog.default_of(ROOT_KEY);
    let Some(raw) = settings
        .and_then(|m| m.get(ROOT_KEY))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| default.and_then(|v| v.as_str().map(str::to_owned)))
    else {
        return unknown(format!("{ROOT_KEY} is unread"));
    };
    let path = expand_path(&raw, src).join("release-proof.jsonl");
    let body = match read_cached_bounded_bytes(&path, FILE_CAP as usize) {
        Ok(b) => b,
        Err(ReadError::NotFound) => Default::default(),
        Err(e) => return unknown(format!("{} unread: {e}", path.display())),
    };
    let (mut verdict, mut paged) = (None, false);
    for row in String::from_utf8_lossy(&body)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|r| r["release"] == release)
    {
        match row["end"].as_str() {
            Some("paged") => paged = true,
            Some("pass" | "red" | "none") => (verdict, paged) = (Some(row), false),
            _ => {}
        }
    }
    let age_h = verdict.as_ref().and_then(|r| r["at"].as_f64()).map(|at| (now - at).max(0.0) / 3600.0);
    json!({"state": "ok", "release": release, "path": path.display().to_string(), "paged": paged, "age_h": age_h,
        "end": verdict.as_ref().map(|r| r["end"].clone())})
}

fn release_proof_reading(proof: &Value, max_age_h: f64) -> Value {
    let bar = format!("passed in the last {max_age_h} hours, or failed and you were told");
    let basis = "the release follower's release-proof.jsonl rows for the served release";
    let label = "staging proof of the served release";
    if is_unknown(proof) {
        return keyed(reading(label, Value::Null, Value::Null, basis, why_of(proof), Some(&bar)), RELEASE_PROOF_MAX_AGE_KEY, json!(max_age_h));
    }
    let age = proof["age_h"].as_f64();
    let (value, ok) = match (proof["end"].as_str(), age) {
        (Some("pass"), Some(h)) => (format!("green, {h:.1} h old"), h <= max_age_h),
        (Some("red"), _) if proof["paged"] == true => ("red, paged".to_owned(), true),
        (Some("red"), _) => ("red, nobody paged".to_owned(), false),
        (Some(_), _) => ("ended with no verdict".to_owned(), false),
        (None, _) => ("never ran".to_owned(), false),
    };
    keyed(reading(label, Value::from(value), Value::from(ok), basis, None, Some(&bar)), RELEASE_PROOF_MAX_AGE_KEY, json!(max_age_h))
}

fn parse_width_word(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => n.as_u64().map(|x| x.to_string()),
        Value::String(s) => {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_owned())
        }
        _ => None,
    }
}

fn error_count(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::Array(a)) => a.len() as u64,
        Some(Value::Bool(b)) => u64::from(*b),
        Some(Value::Object(m)) => m
            .values()
            .map(|x| match x {
                Value::Number(n) => n.as_u64().unwrap_or(0),
                Value::Array(a) => a.len() as u64,
                Value::Bool(b) => u64::from(*b),
                Value::String(s) if !s.trim().is_empty() => 1,
                _ => 0,
            })
            .sum(),
        _ => 0,
    }
}

fn inspect_walk_pages(pages: &Value, issues: &mut Vec<String>) {
    let mut bad = Vec::new();
    let mut check_one = |fallback: &str, p: &Map<String, Value>| {
        if p.get("exempt").and_then(Value::as_bool) == Some(true) {
            return;
        }
        let name = p
            .get("page")
            .or_else(|| p.get("path"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback);
        if let Some(st) = p.get("status").and_then(Value::as_u64).filter(|&st| st != 200) {
            bad.push(format!("{name} HTTP {st}"));
        }
        let ce = error_count(p.get("console_errors")) + error_count(p.get("page_errors"));
        if ce > 0 {
            bad.push(format!("{name} {ce} console error(s)"));
        }
    };
    match pages {
        Value::Array(arr) => {
            for p in arr {
                if let Some(obj) = p.as_object() {
                    check_one("?", obj);
                }
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                if let Some(obj) = v.as_object() {
                    check_one(k, obj);
                }
            }
        }
        _ => {}
    }
    if !bad.is_empty() {
        let shown: Vec<String> = bad.iter().take(4).cloned().collect();
        let extra = if bad.len() > 4 { format!(" (+{} more)", bad.len() - 4) } else { String::new() };
        issues.push(format!("page defect(s): {}{extra}", shown.join(", ")));
    }
}

fn releases_behind_in_journal(global: &Path, walked: &str, live: &str) -> Option<u64> {
    let sha_eq = |a: &str, b: &str| {
        let (al, bl) = (a.trim().to_ascii_lowercase(), b.trim().to_ascii_lowercase());
        al.len() >= 7 && bl.len() >= 7 && (al == bl || al.starts_with(&bl) || bl.starts_with(&al))
    };
    if sha_eq(walked, live) {
        return Some(0);
    }
    let fleet_artifacts = global.join("artifacts/fleet");
    let mut cands = vec![fleet_artifacts.join("journal.jsonl")];
    if let Ok(entries) = std::fs::read_dir(&fleet_artifacts) {
        let mut subdirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        subdirs.sort();
        for dir in subdirs {
            let p = dir.join("journal.jsonl");
            if p.is_file() && !cands.contains(&p) {
                cands.push(p);
            }
        }
    }
    for path in cands {
        let Ok(bytes) = read_cached_bounded_bytes(&path, FILE_CAP as usize) else { continue };
        let mut releases: Vec<String> = Vec::new();
        for line in String::from_utf8_lossy(&bytes).lines().map(str::trim).filter(|l| !l.is_empty()) {
            let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else { continue };
            let action = row.get("action").and_then(Value::as_str).unwrap_or("");
            let chan = row.get("channel").and_then(Value::as_str).unwrap_or("production");
            if action != "restart-complete" || (chan != "production" && chan != "prod") {
                continue;
            }
            let Some(sha) = row
                .get("commit")
                .or_else(|| row.get("to_sha"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| s.len() >= 7)
            else {
                continue;
            };
            if !releases.last().is_some_and(|prev| sha_eq(prev, sha)) {
                releases.push(sha.to_owned());
            }
        }
        let live_idx = releases.iter().rposition(|s| sha_eq(s, live));
        let walked_idx = releases.iter().rposition(|s| sha_eq(s, walked));
        if let (Some(li), Some(wi)) = (live_idx, walked_idx) {
            if li >= wi {
                return Some((li - wi) as u64);
            }
        }
    }
    None
}

fn read_console_pass_reading(src: &Sources, repo: Option<&Path>, live_release: Option<&str>, settings: Option<&Map<String, Value>>) -> Value {
    let settings_map = settings.cloned().unwrap_or_default();
    let raw = settings_map
        .get(CONSOLE_PASS_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let widths_required: Vec<String> = CONSOLE_WALK_WIDTHS_DEFAULT.iter().map(|w| (*w).to_owned()).collect();
    let bar = format!(
        "every page opened at each screen width ({}), no serious fault left open, on the version now running",
        widths_required.join(", ")
    );
    let (expanded, source) = match raw {
        Some(val) => (expand_path(val, src), CONSOLE_PASS_KEY.to_owned()),
        None => (PathBuf::from(CONSOLE_PASS_DEFAULT), format!("default {CONSOLE_PASS_DEFAULT}")),
    };
    let path = if expanded.is_absolute() {
        expanded
    } else if let Some(r) = repo {
        r.join(&expanded)
    } else {
        src.global.join(&expanded)
    };
    let bytes = match read_cached_bounded_bytes(&path, FILE_CAP as usize) {
        Ok(b) => b,
        Err(ReadError::NotFound) => {
            return keyed(
                reading(
                    "console walk",
                    Value::Null,
                    Value::Null,
                    &source,
                    Some(format!("console-pass receipt missing at {}", path.display())),
                    Some(&bar),
                ),
                CONSOLE_WALK_WIDTHS_KEY,
                json!(widths_required),
            );
        }
        Err(e) => {
            return keyed(
                reading(
                    "console walk",
                    Value::Null,
                    Value::Null,
                    &source,
                    Some(format!("console-pass receipt unreadable at {}: {e}", path.display())),
                    Some(&bar),
                ),
                CONSOLE_WALK_WIDTHS_KEY,
                json!(widths_required),
            );
        }
    };
    let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&bytes) else {
        return keyed(
            reading("console walk", Value::Null, Value::Null, &source, Some(format!("{} is not valid JSON object", path.display())), Some(&bar)),
            CONSOLE_WALK_WIDTHS_KEY,
            json!(widths_required),
        );
    };
    let (Some(agent), Some(detail)) = (doc.get("agent").and_then(Value::as_object), doc.get("detail").and_then(Value::as_object)) else {
        return keyed(
            reading("console walk", Value::Null, Value::Null, &source, Some("missing agent or detail object".into()), Some(&bar)),
            CONSOLE_WALK_WIDTHS_KEY,
            json!(widths_required),
        );
    };
    let Some(walked) = detail.get("walked").and_then(Value::as_object) else {
        return keyed(
            reading("console walk", Value::Null, Value::Null, &source, Some("missing detail.walked".into()), Some(&bar)),
            CONSOLE_WALK_WIDTHS_KEY,
            json!(widths_required),
        );
    };
    let Some(majors_open) = agent.get("majors_open").and_then(Value::as_u64) else {
        return keyed(
            reading("console walk", Value::Null, Value::Null, &source, Some("missing numeric agent.majors_open".into()), Some(&bar)),
            CONSOLE_WALK_WIDTHS_KEY,
            json!(widths_required),
        );
    };

    let release = walked.get("release").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let date = agent.get("date").and_then(Value::as_str).unwrap_or("?");
    let pages = walked.get("pages").and_then(Value::as_u64).map(|n| n.to_string()).unwrap_or_else(|| "?".into());
    let findings_arr = detail.get("findings").and_then(Value::as_array);
    let findings = agent.get("findings").and_then(Value::as_u64).or_else(|| findings_arr.map(|a| a.len() as u64)).unwrap_or(0);
    let max_behind = CONSOLE_WALK_MAX_RELEASES_BEHIND;
    let matches_live = match (release.as_deref(), live_release) {
        (Some(w), Some(live)) => {
            let (wl, ll) = (w.to_ascii_lowercase(), live.to_ascii_lowercase());
            Some(wl.len() >= 7 && ll.len() >= 7 && (ll.starts_with(&wl) || wl.starts_with(&ll)))
        }
        _ => None,
    };
    let releases_behind = match (release.as_deref(), live_release, matches_live) {
        (_, _, Some(true)) => Some(0),
        (Some(w), Some(live), Some(false)) if max_behind > 0 => releases_behind_in_journal(&src.global, w, live),
        _ => None,
    };
    let stale_vs_live = match (matches_live, releases_behind) {
        (Some(true), _) => Some(false),
        (Some(false), Some(n)) if n <= max_behind => Some(false),
        (Some(false), _) => Some(true),
        (None, _) => None,
    };
    let mut issues = Vec::new();
    if release.is_none() {
        issues.push("walked release missing".into());
    }
    let mut widths_walked = Vec::new();
    if let Some(Value::Object(b)) = walked.get("browser") {
        match b.get("widths") {
            Some(Value::Array(arr)) => {
                for w in arr.iter().filter_map(parse_width_word) {
                    if !widths_walked.contains(&w) {
                        widths_walked.push(w);
                    }
                }
            }
            Some(Value::Object(map)) => {
                for (k, v) in map {
                    let w = k.trim().to_owned();
                    if !w.is_empty() && !widths_walked.contains(&w) {
                        widths_walked.push(w.clone());
                    }
                    if let Some(obj) = v.as_object() {
                        if obj.get("ok").and_then(Value::as_bool) == Some(false) {
                            issues.push(format!("browser width {w} failed"));
                        }
                    }
                }
            }
            _ => {}
        }
        if b.get("ok").and_then(Value::as_bool) == Some(false) {
            issues.push("browser.ok is false".into());
        }
        if let Some(bpages) = b.get("pages") {
            inspect_walk_pages(bpages, &mut issues);
        }
    } else {
        issues.push("browser leg absent".into());
    }
    let missing: Vec<String> = widths_required.iter().filter(|req| !widths_walked.contains(req)).cloned().collect();
    if !missing.is_empty() {
        issues.push(format!("missing required width(s): {}", missing.join(", ")));
    }
    if majors_open > 0 {
        issues.push(format!("majors_open={majors_open}"));
    }
    if let Some(dp) = detail.get("pages") {
        inspect_walk_pages(dp, &mut issues);
    }
    let (verdict, ok) = if !issues.is_empty() {
        ("FAIL", false)
    } else if stale_vs_live == Some(true) {
        ("STALE", false)
    } else {
        ("PASS", true)
    };
    let rel12 = release.as_deref().map(|x| clip(x, 12)).unwrap_or_else(|| "?".into());
    let summary = match verdict {
        "PASS" => format!("PASS: widths [{}], {pages} pages, {findings} findings, {majors_open} majors_open (release {rel12}, {date})", widths_walked.join(", ")),
        "STALE" => format!("STALE: walked {rel12} != live {} (widths [{}], {pages} pages, {date})", clip(live_release.unwrap_or("?"), 12), widths_walked.join(", ")),
        _ => format!("FAIL: {} (release {rel12}, {date})", issues.join("; ")),
    };
    let mut r = reading("console walk", Value::from(summary), Value::from(ok), &path.display().to_string(), None, Some(&bar));
    if !ok {
        r["why"] = json!(if issues.is_empty() { format!("stale release: walked {rel12} != live {}", clip(live_release.unwrap_or("?"), 12)) } else { issues.join("; ") });
    }
    keyed(r, CONSOLE_WALK_WIDTHS_KEY, json!(widths_required))
}

/// Read ENOENT, and nothing else: a path that cannot be read is not an absent one.
fn absent(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// A red reading whose drill has no subject here reads "not set up": neither passed nor failed.
fn not_set_up_when_red(r: &mut Value, why: &str) {
    if r["ok"] == json!(false) {
        r["value"] = json!(format!("not set up: {why}"));
        r["ok"] = Value::Null;
        r["unset"] = json!(true);
        r.as_object_mut().map(|o| o.remove("why"));
    }
}

/// Any drain receipt on file, the latest one or an older one, or a node's drain record.
fn drain_ever_run(global: &Path) -> bool {
    if !absent(&global.join(".state/node-drain")) {
        return true;
    }
    let latest = fleetd_seats::fleetdrain::latest_path(global);
    let Some(dir) = latest.parent() else { return true };
    match std::fs::read_dir(dir) {
        Ok(entries) => entries.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.contains(".json") && !name.ends_with(".lock")
        }),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Some boot-ready receipt on file says that boot came up hands-free: this machine was set up for it.
fn ever_hands_free(global: &Path) -> bool {
    match std::fs::read_dir(global.join(".state/boot-ready")) {
        Ok(entries) => entries.flatten().any(|e| {
            read_cached_bounded_bytes(&e.path(), 65536)
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .is_some_and(|d| d["ok"] == json!(true))
        }),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

fn read_boot_epoch(proc_root: &Path) -> Option<f64> {
    let text = read_uncached_text(&proc_root.join("stat"), 65536).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("btime "))
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|&v| v.is_finite() && v > 0.0)
}

fn read_reboot_acceptance_reading(src: &Sources, now: f64) -> Value {
    const BAR: &str = "a check after a real restart of this computer passed: since it last started, at most 30 days ago, with the start-up setup unchanged";
    let path = src.global.join(REBOOT_ACCEPTANCE_REL_PATH);
    let path_str = path.display().to_string();
    let bytes = match read_cached_bounded_bytes(&path, FILE_CAP as usize) {
        Ok(b) => b,
        Err(ReadError::NotFound) => {
            let mut r = leg(reading("reboot-acceptance", Value::Null, Value::Null, &path_str, Some(format!("reboot-acceptance receipt missing at {path_str}")), Some(BAR)));
            if path.parent().is_some_and(absent) {
                r["value"] = json!("not set up: nothing has checked a restart on this computer yet");
                r["unset"] = json!(true);
            }
            return r;
        }
        Err(e) => {
            return leg(reading("reboot-acceptance", Value::Null, Value::Null, &path_str, Some(format!("reboot-acceptance receipt unreadable: {e}")), Some(BAR)));
        }
    };
    let Ok(Value::Object(doc)) = serde_json::from_slice::<Value>(&bytes) else {
        return leg(reading("reboot-acceptance", Value::Null, Value::Null, &path_str, Some("parse error: not a JSON object".into()), Some(BAR)));
    };
    let (Some(schema_v), Some(receipt_ok), Some(ts_utc), Some(mode), Some(failed_n), Some(checks)) = (
        doc.get("schema_version").and_then(Value::as_u64),
        doc.get("ok").and_then(Value::as_bool),
        doc.get("ts_utc").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()),
        doc.get("mode").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()),
        doc.get("failed").and_then(Value::as_u64),
        doc.get("checks").and_then(Value::as_array),
    ) else {
        return leg(reading("reboot-acceptance", Value::Null, Value::Null, &path_str, Some("parse error: missing required fields".into()), Some(BAR)));
    };
    if schema_v != REBOOT_ACCEPTANCE_SCHEMA_V {
        return leg(reading("reboot-acceptance", Value::Null, Value::Null, &path_str, Some(format!("schema_version {schema_v}, want {REBOOT_ACCEPTANCE_SCHEMA_V}")), Some(BAR)));
    }
    let Some(ts_epoch) = fleetd_infra::time::UtcTimestamp::parse_rfc3339(ts_utc).map(|u| u.as_unix_f64()) else {
        return leg(reading("reboot-acceptance", Value::Null, Value::Null, &path_str, Some("ts_utc is not RFC 3339".into()), Some(BAR)));
    };
    let no_dm = doc.get("no_dm").and_then(Value::as_bool).unwrap_or(false);
    let passed_n = doc.get("passed").and_then(Value::as_u64).unwrap_or(0);
    let elapsed = doc.get("elapsed_s").and_then(Value::as_u64).map(|n| n.to_string()).unwrap_or_else(|| "?".into());
    let rel12 = doc
        .get("booted")
        .and_then(|b| b.get("release"))
        .or_else(|| doc.get("release_sha"))
        .and_then(Value::as_str)
        .map(|x| clip(x, 12))
        .unwrap_or_else(|| "?".into());

    let mut issues = Vec::new();
    if failed_n > 0 {
        issues.push(format!("{failed_n} check(s) failed"));
    } else if !receipt_ok {
        issues.push("receipt ok=false".into());
    } else if checks.is_empty() {
        issues.push("no checks recorded".into());
    }
    if no_dm {
        issues.push(format!("{mode} ran with --no-dm"));
    }

    let boot_epoch = read_boot_epoch(&src.proc_root);
    let proof_age_s = now - boot_epoch.map_or(ts_epoch, |b| b.min(ts_epoch));
    let mut stale = Vec::new();
    if boot_epoch.is_some_and(|b| ts_epoch < b) {
        stale.push("receipt predates current host boot".into());
    }
    if proof_age_s > REBOOT_ACCEPTANCE_MAX_AGE_S {
        stale.push(format!("last proven restart is {:.0} days ago (max 30)", (proof_age_s / 86400.0).floor()));
    } else if ts_epoch > now + REBOOT_ACCEPTANCE_FUTURE_SKEW_S {
        stale.push("receipt ts_utc is in the future".into());
    }
    stale.extend(fleetd_seats::bootproof::unproven(doc.get("booted"), &src.global, &src.proc_root));

    let (verdict, ok) = if !issues.is_empty() {
        ("FAIL", false)
    } else if !stale.is_empty() {
        ("STALE", false)
    } else {
        ("PASS", true)
    };
    let summary = match verdict {
        "PASS" => {
            let note = if proof_age_s >= REBOOT_ACCEPTANCE_TELL_AGE_S {
                format!("; last real reboot {:.0} days ago", (proof_age_s / 86400.0).floor())
            } else {
                String::new()
            };
            format!("PASS: {mode} {passed_n} passed, 0 failed in {elapsed}s (release {rel12}, {ts_utc}{note})")
        }
        "STALE" => format!("STALE: {} ({mode}, {passed_n} passed, {failed_n} failed, release {rel12}, {ts_utc})", stale.join("; ")),
        _ => format!("FAIL: {} ({mode}, release {rel12}, {ts_utc})", issues.join("; ")),
    };
    let mut r = leg(reading("reboot-acceptance", Value::from(summary), Value::from(ok), &path_str, None, Some(BAR)));
    if !ok {
        r["why"] = json!(if !issues.is_empty() { issues.join("; ") } else { stale.join("; ") });
    }
    r
}

fn read_release_vs_main_reading(repo: Option<&Path>, live_release: Option<&str>, max_ahead: f64) -> Value {
    let bar_txt = format!("at most {max_ahead} changes in the running version that the main code does not have");
    let (Some(repo), Some(rel)) = (repo, live_release) else {
        let why = if live_release.is_none() { "served release unread" } else { "release.follow.repo not set or not a git checkout" };
        return keyed(reading("live release vs main", Value::Null, Value::Null, "git rev-list", Some(why.into()), Some(&bar_txt)), "goal.bar.release_ahead_max", json!(max_ahead));
    };
    let Ok((main_sha, basis)) = origin_main(repo) else {
        return keyed(reading("live release vs main", Value::Null, Value::Null, "git rev-list", Some("origin/main unread".into()), Some(&bar_txt)), "goal.bar.release_ahead_max", json!(max_ahead));
    };
    let range = format!("{main_sha}...{rel}");
    match fleetd_infra::revlist_cache::count_left_right(repo, &main_sha, rel, || {
        match run_git(repo, &["rev-list", "--left-right", "--count", &range]) {
            Ok((Some(0), text)) => {
                let mut parts = text.split_whitespace();
                match (
                    parts.next().and_then(|x| x.parse::<u64>().ok()),
                    parts.next().and_then(|x| x.parse::<u64>().ok()),
                ) {
                    (Some(b), Some(a)) => Ok((b, a)),
                    _ => Err("malformed rev-list output".to_owned()),
                }
            }
            Ok((code, text)) => Err(format!("rev-list exited {code:?}: {}", clip(text.trim(), 120))),
            Err(why) => Err(why),
        }
    }) {
        Ok((b, a)) => keyed(
            reading(
                &format!("live release {}: behind / ahead of main", clip(rel, 12)),
                Value::from(format!("{b} / {a}")),
                Value::from(a as f64 <= max_ahead),
                &basis,
                None,
                Some(&bar_txt),
            ),
            "goal.bar.release_ahead_max",
            json!(max_ahead),
        ),
        Err(why) => keyed(
            reading("live release vs main", Value::Null, Value::Null, &basis, Some(why), Some(&bar_txt)),
            "goal.bar.release_ahead_max",
            json!(max_ahead),
        ),
    }
}

/// Release, public-export hygiene, and recovery readings owned by `/health?tab=release`
/// (moved from Gates 5, 8, 9, and 10).
pub(crate) fn read_release_readings(src: &Sources, seats: Option<&PageData>, now: f64) -> Vec<Value> {
    let settings = load_settings(src).ok();
    let bar_map = Value::Object(bars(settings.as_ref(), now));
    let live_rel = live_release_sha(src);
    let repo = resolve_repo_path(src, settings.as_ref(), now);

    let mut out = Vec::new();
    // 1. Live release vs main & staging proof (from Gate 5)
    out.push(read_release_vs_main_reading(
        repo.as_deref(),
        live_rel.as_deref(),
        bar(Some(&bar_map), "goal.bar.release_ahead_max"),
    ));
    let proof = read_release_proof(src, settings.as_ref(), live_rel.as_deref(), now);
    let mut staging = release_proof_reading(&proof, bar(Some(&bar_map), RELEASE_PROOF_MAX_AGE_KEY));
    // A drill that was never set up here is not a failed one: no follower repo named and no proof file written.
    let follows = settings.as_ref().is_none_or(|m| {
        fleetd_infra::settings_until::over(m, RELEASE_REPO_KEY, now).and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())
    });
    if !follows && proof["path"].as_str().is_some_and(|p| absent(Path::new(p))) {
        not_set_up_when_red(&mut staging, "no release follower here (release.follow.repo is empty, no proof was ever written)");
    }
    out.push(staging);

    // 2. Console walk (from Gate 8)
    out.push(read_console_pass_reading(src, repo.as_deref(), live_rel.as_deref(), settings.as_ref()));

    // 3. Whole-hub drain, hands-free boot, reboot-acceptance, VM boot, seat culture (from Gate 10)
    let mut drain = crate::console_board_g10::drain_reading(&src.global, &src.proc_root);
    if !drain_ever_run(&src.global) {
        not_set_up_when_red(&mut drain, "no drain was ever run here");
    }
    out.push(drain);

    let mut boot = crate::console_board_g10::boot_reading(&src.global, &src.proc_root);
    if !ever_hands_free(&src.global) {
        not_set_up_when_red(&mut boot, "no boot of this machine was ever hands-free");
    }
    out.push(boot);

    out.push(read_reboot_acceptance_reading(src, now));

    let vm_max_age_h = bar(Some(&bar_map), crate::console_board_g10::VM_BOOT_MAX_AGE_KEY);
    let under = |earlier: &str, live: &str| {
        let Some(r) = repo.as_deref() else { return Err("release.follow.repo not set".into()) };
        fleetd_infra::revlist_cache::is_ancestor(r, earlier, live, || match run_git(r, &["merge-base", "--is-ancestor", earlier, live])? {
            (Some(0), _) => Ok(true),
            (Some(1), _) => Ok(false),
            (code, said) => Err(format!("merge-base exited {code:?}: {}", clip(said.trim(), 120))),
        })
    };
    out.push(leg(crate::console_board_g10::read_vm_boot(&src.global, live_rel.as_deref(), vm_max_age_h, now, &under)));

    out.push(crate::console_board_g10::culture_reading(seats));

    out
}

// ------------------------------------------------------------------ Shared HTML table renderer

fn goal_with_unit(key: Option<&str>, n: f64) -> String {
    let num = if n.fract() == 0.0 { format!("{n:.0}") } else { format!("{n}") };
    // Each says which side of the number is good: a bare number beside a reading says neither.
    match key {
        Some("goal.bar.app_psi_max_pct") => format!("at most {num}%"),
        Some("goal.bar.main_cover_min_pct") => format!("at least {num}%"),
        Some("goal.main.red_minutes_24h_max") => format!("at most {num} min"),
        Some("stack.land.p50_max_min") => format!("under {num} min"),
        Some("goal.main.lands_per_day_min") => format!("at least {num} a day"),
        Some("goal.main.release_proof_max_age_h" | "goal.bar.vm_boot_max_age_h") => format!("at most {num} h"),
        Some("stack.hub.resident_growth_mb_h") => format!("under {num} MB/h"),
        Some("stack.hub.births_per_s_bar") => format!("under {num} a second"),
        Some("goal.bar.due_jobs_no_run_max" | "goal.bar.unmounted_watches_max" | "goal.bar.release_ahead_max") => format!("at most {num}"),
        _ => num,
    }
}

/// A path, a setting key or the system's own error number: words for whoever repairs it.
fn technical(reason: &str) -> bool {
    reason.contains("(os error") || reason.split_whitespace().map(|w| w.trim_matches(|c: char| "():,;".contains(c))).any(|w| {
        (w.starts_with('/') && w.matches('/').count() > 1) || (w.matches('.').count() > 1 && w.chars().all(|c| c.is_ascii_lowercase() || c == '.' || c == '_'))
    })
}

/// Render a list of operational readings as one phone-friendly HTML table:
/// Reading, Status pill (`PASS`/`not right`/`UNKNOWN`/`OWNER'S CALL`), Value, Goal (with setting key). `withheld` is whether
/// the page took texts off for a reader without a session (crate::signed).
pub(crate) fn draw_readings_table(readings: &[Value], withheld: bool) -> String {
    /// The one word for the last column, on every table of readings.
    const GOAL: &str = "Goal";
    use crate::signed::{said, Column, SIGN_IN};
    if readings.is_empty() {
        return "<p class=\"sub\">No readings bound.</p>".into();
    }
    // A value as it was read; else why there is none, which may itself be withheld; else nothing.
    // "plain" is a person's words for a value that is written for a program; ?format=json keeps the value.
    let value = |r: &Value| match r.get("value") {
        _ if r["plain"].is_string() => r["plain"].as_str().map(str::to_owned),
        Some(Value::String(v)) => Some(v.clone()),
        Some(v) if !v.is_null() => Some(v.to_string()),
        Some(_) => said(withheld, r, &["why"]).map(str::to_owned),
        None => said(withheld, r, &["value"]).map(str::to_owned),
    };
    let values: Vec<Option<String>> = readings.iter().map(value).collect();
    let bar = |r| said(withheld, r, &["bar"]);
    let (value_col, bar_col) = (Column::of("Value", values.iter().map(|v| Some(v.as_deref().unwrap_or("not read")))), Column::of(GOAL, readings.iter().map(bar)));
    let mut rows = String::new();
    for (r, value) in readings.iter().zip(&values) {
        let label = s(r, "label");
        let owners_act = r.get("owner") == Some(&Value::Bool(true));
        let (tone, word) = match r.get("ok").and_then(Value::as_bool) {
            // No value and no reason is no verdict.
            _ if value.is_none() => ("warn", "UNKNOWN"),
            None if r.get("unset") == Some(&Value::Bool(true)) => ("", "NOT SET UP"),
            // A row whose words a visitor cannot read bears no green PASS: the verdict is theirs to sign in for.
            Some(true) if value.as_deref() == Some(SIGN_IN) => ("warn", "UNKNOWN"),
            Some(true) => ("ok", "PASS"),
            Some(false) => ("bad", "not right"),
            None if owners_act => ("", "OWNER'S CALL"),
            None => ("warn", "UNKNOWN"),
        };
        let val = match value.as_deref() {
            None => "not read, and no reason was given".to_owned(),
            Some(v) if v != SIGN_IN && word == "UNKNOWN" && r["value"].is_null() && !v.starts_with("not read") => format!("not read: {v}"),
            Some(v) => v.to_owned(),
        };
        let bar_text = match (r.get("bar_key"), bar(r)) {
            // A goal printed elsewhere on the page is read here too, and a key's name says nothing beside hidden words.
            (k, Some(b)) if b == SIGN_IN => r.get("bar_value").and_then(Value::as_f64).map_or_else(|| SIGN_IN.to_owned(), |n| goal_with_unit(k.and_then(Value::as_str), n)),
            (Some(Value::String(k)), None) => k.clone(),
            (_, b) => b.unwrap_or("none").to_owned(),
        };
        // A setting's name is in the title; a reason that names a file, a key or a system error stands behind its own fold.
        let key = r.get("bar_key").and_then(Value::as_str).map_or_else(String::new, |k| format!(" title=\"{}\"", esc(k)));
        let shown = match ["not read", "not set up"].into_iter().find(|lead| val.starts_with(lead) && technical(&val)) {
            Some(lead) => format!("{lead}<details><summary>why</summary>{}</details>", esc(&clip(&val, 260))),
            None => esc(&clip(&val, 260)),
        };
        let cells = vec![
            plain_label(label).map_or_else(|| format!("<td data-l=\"Reading\"><b>{}</b></td>", esc(label)), |plain| format!("<td data-l=\"Reading\" title=\"{}\"><b>{plain}{}</b></td>", esc(label), esc(&of_project(r)))),
            format!("<td data-l=\"State\"><span class=\"pill {tone}\">{word}</span></td>"),
            format!("<td data-l=\"Value\">{shown}</td>"),
            format!("<td data-l=\"{GOAL}\"{key}>{}</td>", esc(&clip(&bar_text, 180))),
        ];
        let _ = write!(rows, "<tr>{}</tr>", value_col.row(bar_col.row(cells, 3), 2).concat());
    }
    let head = format!("<th>{GOAL}</th>");
    let heads = value_col.row(bar_col.row(vec!["<th>Reading</th>", "<th>State</th>", "<th>Value</th>", head.as_str()], 3), 2).concat();
    format!("{}{}<div class=\"scroll\"><table class=\"readings\"><thead><tr>{heads}</tr></thead><tbody>{rows}</tbody></table></div>", value_col.line(), bar_col.line())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value taken off for a reader without a session says so, and is neither a value nobody read nor a verdict.
    /// danger: false-green: a row nobody read, or one that hides its value, reads as PASS
    #[test]
    fn a_withheld_value_never_reads_as_a_verdict() {
        let rows = json!([{"label": "kept", "value": 3, "ok": true, "bar": "under 5"}, {"label": "hidden", "value": "main is red, says a seat", "ok": false, "bar": "a green main"},
            {"label": "secret", "value": "all is well, says a seat", "ok": true, "bar": "a green main"},
            {"label": "dark", "value": null, "ok": null, "why": "the log did not read", "bar": "a log"}, {"label": "bare", "value": null, "ok": true, "why": null, "bar": null}]);
        let draw = |rows: &Value, signed_in: bool| {
            let mut data = crate::backing::PageData::ready(Vec::new(), Map::from_iter([("release_readings".to_owned(), rows.clone())]));
            if !signed_in { crate::signed::hide(&mut data); }
            draw_readings_table(data.facts["release_readings"].as_array().unwrap(), crate::signed::withheld(&data))
        };
        let row = |html: &str, label: &str| html.split("<tr>").find(|r| r.contains(&format!("<b>{label}</b>"))).unwrap().to_owned();
        let (stranger, owner) = (draw(&rows, false), draw(&rows, true));
        for (label, says) in [("kept", ["PASS", ">3<"]), ("hidden", ["not right", "sign in to read it"]), ("secret", ["UNKNOWN", "sign in to read it"]), ("dark", ["UNKNOWN", "sign in to read it"]), ("bare", ["UNKNOWN", "not read, and no reason was given"])] {
            assert!(says.iter().all(|w| row(&stranger, label).contains(w)), "{label}: {stranger}");
        }
        assert!(row(&owner, "dark").contains("not read: the log did not read") && row(&owner, "bare").contains("UNKNOWN"), "{owner}");
        assert!(!row(&stranger, "hidden").contains("not read") && !owner.contains("sign in"), "{stranger}{owner}");
        // A column with nothing left to show goes, and one line above the table says why.
        let gone = draw(&json!([rows[1].clone()]), false);
        assert!(gone.starts_with("<p class=\"sub\">Value: sign in to read it.</p>") && !gone.contains("<th>Value</th>"), "{gone}");
    }

    #[test]
    fn health_readings_report_psi_and_jobs_against_their_bars() {
        let root = std::env::temp_dir().join(format!("ops-readings-health-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let cg = root.join("cg");
        let app = cg.join("user.slice/user-1000.slice/user@1000.service/app.slice");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(root.join("proc/self")).unwrap();
        std::fs::write(
            root.join("proc/self/cgroup"),
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/fleetd.service\n",
        )
        .unwrap();
        std::fs::write(app.join("cpu.pressure"), "some avg10=1.00 avg60=2.00 avg300=4.50 total=100\n").unwrap();
        std::fs::write(app.join("memory.pressure"), "some avg10=0.00 avg60=0.10 avg300=0.25 total=10\n").unwrap();
        let src = Sources {
            global: root.join("global"),
            proc_root: root.join("proc"),
            proc_self: root.join("proc/self"),
            cgroup_root: cg,
            home: Some(root.clone()),
        };
        let op: LocalOp = std::sync::Arc::new(|_, req| {
            let words = fleetd_infra::duty::words(&req).unwrap_or_default().join(" ");
            if words == "jobs list --json" {
                return Ok(fleetd_infra::duty::CliAnswer::out(
                    0,
                    vec![json!({"jobs": [{"job": "pass:gc", "kind": "resident-pass", "mounted": true, "runs": 3}]}).to_string()],
                )
                .to_value());
            }
            Err("unbound".into())
        });
        let rows = read_health_readings(&src, Some(&op), 1_800_000_000.0);
        let find = |lbl: &str| rows.iter().find(|r| r["label"] == json!(lbl)).unwrap_or_else(|| panic!("missing {lbl} in {rows:?}"));
        assert_eq!(find("app.slice cpu PSI some avg300 %")["ok"], json!(true));
        assert_eq!(find("app.slice memory PSI some avg300 %")["ok"], json!(true));
        assert_eq!(find("due jobs with no run")["ok"], json!(true));
        assert_eq!(find("enabled watches not mounted")["ok"], json!(true));
        let html = draw_readings_table(&rows, false);
        assert!(html.contains("app.slice cpu PSI some avg300 %") && html.contains("PASS") && html.contains("goal.bar.app_psi_max_pct"), "{html}");
        let _ = std::fs::remove_dir_all(&root);
    }

    // danger: false-green: a drill that was set up and failed would read "not set up".
    #[test]
    fn a_drill_never_set_up_is_not_red_and_one_that_was_stays_red() {
        let root = std::env::temp_dir().join(format!("ops-readings-drills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("global");
        let put = |path: PathBuf, text: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        put(root.join("proc/sys/kernel/random/boot_id"), "boot-now\n");
        put(root.join("proc/sys/kernel/hostname"), "box\n");
        put(root.join("proc/stat"), "btime 1797240000\n");
        std::fs::create_dir_all(root.join("proc/self")).unwrap();
        std::os::unix::fs::symlink("/x/releases/abcdef123456/fleetd", root.join("proc/self/exe")).unwrap();
        // What fleetd itself writes at a first start on a box without linger.
        let not_hands_free = r#"{"schema_version":1,"boot_id":"boot-now","btime":1797240000,"ts_utc":"2026-12-14T12:00:00Z","ready_at":1797240010.0,"uptime_s":10.0,"pid":1,"start_ticks":1,"crypttab_absent":true,"linger_enabled":false,"hands_free":false,"ok":false}"#;
        put(global.join(".state/boot-ready/latest.json"), not_hands_free);
        let src = Sources {
            global: global.clone(),
            proc_root: root.join("proc"),
            proc_self: root.join("proc/self"),
            cgroup_root: root.join("cg"),
            home: Some(root.clone()),
        };
        let labels = ["staging proof of the served release", "a drain before the power-down", "hands-free hub boot", "reboot-acceptance"];
        let read = || {
            let rows = read_release_readings(&src, None, 1_797_250_000.0);
            labels.map(|l| rows.iter().find(|r| r["label"] == json!(l)).cloned().unwrap_or_else(|| panic!("missing {l} in {rows:?}")))
        };

        for r in read() {
            assert!(r["ok"].is_null() && r["unset"] == json!(true), "a fresh box: {r}");
        }
        assert!(draw_readings_table(&read(), false).contains("NOT SET UP"));

        // Set up and late or failed: a proof file with no row for this release, an old drain receipt and no latest one,
        // a boot that once was hands-free, a reboot-acceptance directory that lost its receipt.
        put(global.join("artifacts/fleet").join(["ge", "n5"].concat()).join("release-proof.jsonl"), "");
        put(global.join("fleet_drain/seat-1.json"), "{}");
        put(global.join(".state/boot-ready/boot-before.json"), r#"{"ok":true}"#);
        std::fs::create_dir_all(global.join(".state/reboot-acceptance")).unwrap();
        let [staging, drain, boot, reboot] = read();
        for r in [&staging, &drain, &boot] {
            assert_eq!(r["ok"], json!(false), "{r}");
        }
        assert!(reboot["unset"].is_null(), "{reboot}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn land_readings_grade_main_recovery_and_throughput() {
        let root = std::env::temp_dir().join(format!("ops-readings-land-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let global = root.join("global");
        std::fs::create_dir_all(&global).unwrap();
        let src = Sources {
            global,
            proc_root: root.join("proc"),
            proc_self: root.join("proc/self"),
            cgroup_root: root.join("cg"),
            home: Some(root.clone()),
        };
        let op: LocalOp = std::sync::Arc::new(|_, req| {
            let words = fleetd_infra::duty::words(&req).unwrap_or_default().join(" ");
            if words == "q main --json" {
                return Ok(fleetd_infra::duty::CliAnswer::out(
                    0,
                    vec![json!([{"project": "toy", "state": "green", "red_min": 0, "covered_min": 1440}]).to_string()],
                )
                .to_value());
            }
            if words == "q lands --json" {
                return Ok(fleetd_infra::duty::CliAnswer::out(
                    0,
                    vec![json!({
                        "hours": 24, "landed": 3,
                        "recovery": {"status": "ok", "completed_episodes": 0, "open_episodes": 0, "judged_lands": 12}
                    }).to_string()],
                )
                .to_value());
            }
            if words == "q stack" {
                return Ok(fleetd_infra::duty::CliAnswer::out(
                    0,
                    vec!["land: ask to main, half of 24h: 4.5m".into()],
                )
                .to_value());
            }
            Err(format!("unbound {words}"))
        });
        let now = 1_800_000_000.0;
        let rows = read_land_readings(&src, Some(&op), now, &[]).0;
        let find = |lbl: &str| rows.iter().find(|r| r["label"] == json!(lbl)).unwrap_or_else(|| panic!("missing {lbl} in {rows:?}"));
        assert_eq!(find("main now (fleet q main)")["ok"], json!(true));
        assert_eq!(find("main red minutes, last 24 h (covered 1440 of 1440 min)")["ok"], json!(true));
        assert_eq!(find("recovery p50 / p90, 24 h (fleet q lands)")["ok"], json!(true));
        assert_eq!(find("lands on main, last 24 h")["ok"], json!(true));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn land_readings_count_is_the_q_lands_answer() {
        let root = std::env::temp_dir().join(format!("ops-readings-landcount-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src = Sources {
            global: root.join("global"),
            proc_root: root.join("proc"),
            proc_self: root.join("proc/self"),
            cgroup_root: root.join("cg"),
            home: Some(root.clone()),
        };
        std::fs::create_dir_all(&src.global).unwrap();
        let op: LocalOp = std::sync::Arc::new(|_, req| {
            let words = fleetd_infra::duty::words(&req).unwrap_or_default().join(" ");
            match words.as_str() {
                "q main --json" => Ok(fleetd_infra::duty::CliAnswer::out(0, vec!["[]".into()]).to_value()),
                "q lands --json" => Ok(fleetd_infra::duty::CliAnswer::out(
                    0,
                    vec![json!({
                        "hours": 24, "landed": 37,
                        "recovery": {"status": "ok", "completed_episodes": 0, "open_episodes": 0, "judged_lands": 40}
                    }).to_string()],
                )
                .to_value()),
                "q stack" => Ok(fleetd_infra::duty::CliAnswer::out(
                    0,
                    vec!["land: ask to main, half of 24h: 4.5m".into()],
                )
                .to_value()),
                _ => Err(format!("unbound {words}")),
            }
        });
        let rows = read_land_readings(&src, Some(&op), 1_800_000_000.0, &[]).0;
        let find = |lbl: &str| rows.iter().find(|r| r["label"] == json!(lbl)).unwrap_or_else(|| panic!("missing {lbl} in {rows:?}"));
        let count = find("lands on main, last 24 h");
        assert_eq!(count["value"], json!(37), "{count}");
        assert_eq!(count["ok"], json!(true), "{count}");
        assert!(s(count, "basis").contains("fleet q lands"), "{count}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: release: uncached git rev-list on every /health draw stalls the health page and burns CPU/IO
    #[test]
    fn release_vs_main_uses_revlist_cache_on_repeat_draws() {
        let root = std::env::temp_dir().join(format!(
            "ops-readings-revlist-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-C"]).arg(&root)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.com")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.com")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        git(&["init", "-b", "main"]);
        std::fs::write(root.join("a"), "1\n").unwrap();
        git(&["add", "a"]);
        git(&["commit", "-m", "base"]);
        let main_sha = git(&["rev-parse", "HEAD"]);
        std::fs::create_dir_all(root.join(".git/refs/remotes/origin")).unwrap();
        std::fs::write(root.join(".git/refs/remotes/origin/main"), format!("{main_sha}\n")).unwrap();
        std::fs::write(root.join("a"), "2\n").unwrap();
        git(&["add", "a"]);
        git(&["commit", "-m", "ahead"]);
        let rel_sha = git(&["rev-parse", "HEAD"]);

        let first = read_release_vs_main_reading(Some(&root), Some(&rel_sha), 0.0);
        assert_eq!(first["value"], json!("0 / 1"), "{first}");
        assert_eq!(first["ok"], json!(false), "{first}");

        // Delete object store so any uncached git rev-list spawn fails; revlist_cache must serve the immutable count.
        std::fs::remove_dir_all(root.join(".git/objects")).unwrap();
        let second = read_release_vs_main_reading(Some(&root), Some(&rel_sha), 0.0);
        assert_eq!(second["value"], json!("0 / 1"), "second draw must hit revlist_cache without spawning git: {second}");
        assert_eq!(second["ok"], json!(false), "{second}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: reached-people: a read that failed is shown as a counted 0, or another project's main as this one's.
    #[test]
    fn an_unread_count_is_never_zero_and_the_page_stays_with_its_project() {
        let root = std::env::temp_dir().join(format!("fleetd-own-main-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), r#"{"land.next.projects":["mine={}"]}"#).unwrap();
        let src = Sources { global: root.clone(), proc_root: "/nonexistent/p".into(), proc_self: "/nonexistent/s".into(), cgroup_root: "/nonexistent/c".into(), home: None };
        let read = |lands: Value, main: Value| {
            let op: LocalOp = std::sync::Arc::new(move |_, req| {
                let lines = match fleetd_infra::duty::words(&req).unwrap_or_default().join(" ").as_str() {
                    "q main --json" => vec![main.to_string()],
                    "q lands --json" => vec![lands.to_string()],
                    other => return Err(format!("unbound {other}")),
                };
                Ok(fleetd_infra::duty::CliAnswer::out(0, lines).to_value())
            });
            read_land_readings(&src, Some(&op), 1_800_000_000.0, &[json!({"land_project": "mine", "project": "fleet"})]).0
        };
        let words = |rows: &[Value]| <[String; 2]>::from(main_in_words(rows, false, 1_800_000_000.0, &fleetd_infra::time::Zone::utc())).concat();
        let count = |rows: &[Value]| rows.iter().find(|r| r["bar_key"] == "goal.main.lands_per_day_min").cloned().unwrap();
        let main = |project: &str, tests: u64, check: bool, red_min: u64| {
            let state = if tests > 0 || check { "red" } else { "green" };
            json!({"project": project, "state": state, "since": 1_799_999_000.0, "tests": tests, "check": check, "red_min": red_min, "covered_min": 1440})
        };
        let asleep = "the watch over the landing systems has not looked yet";
        let unread_lands = || json!({"hours": 24.0, "unread_why": asleep, "landed": 0, "recovery": {"status": "unread"}, "rows": []});
        let rows = read(unread_lands(), json!([main("another-one", 2, false, 176), main("mine", 0, false, 7)]));
        let unread = count(&rows);
        assert!(unread["value"].is_null() && unread["ok"].is_null() && s(&unread, "why").contains(asleep), "{unread}");
        assert!(!words(&rows).contains("Main is red") && words(&rows).contains("test of fleet was failing on main for 7 minutes"), "{}", words(&rows));
        let whole = || json!({"hours": 24.0, "unread_why": null, "landed": 5, "recovery": {"status": "ok"}, "rows": []});
        let rows = read(whole(), json!([main("mine", 1, false, 10)]));
        assert_eq!(count(&rows)["value"], json!(5));
        assert!(words(&rows).contains("Main is red since <time") && words(&rows).contains("</time>: 1 test fails."), "{}", words(&rows));
        let shipped = fleetd_store::settings::catalog::Catalog::shipped_fleet_arc().default_of("land.next.projects").map(fleetd_store::settings::val::to_serde).unwrap();
        let shipped = shipped[0].as_str().unwrap().split_once('=').unwrap().0;
        std::fs::write(root.join("settings.json"), json!({"land.next.projects": ["another-one={}", format!("{shipped}={{}}")]}).to_string()).unwrap();
        let rows = read(unread_lands(), json!([main("another-one", 2, false, 176), main(shipped, 0, false, 7)]));
        assert!(!words(&rows).contains("Main is red") && words(&rows).contains("for 7 minutes"), "green says nothing: {}", words(&rows));
        let rows = read(whole(), json!([main(shipped, 0, true, 94)]));
        assert!(words(&rows).contains("</time>: the check behind main fails."), "{}", words(&rows));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn ops_readings_load_settings_resolves_words_deltas() {
        let root = std::env::temp_dir().join(format!("ops-readings-delta-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("settings.json"),
            json!({"seat.dont_ask_tools": {"add": ["ExtraTool"], "drop": ["Write"]}}).to_string(),
        ).unwrap();
        let settings = load_settings(&Sources::live(&root)).expect("load_settings");
        let tools: Vec<&str> = settings.get("seat.dont_ask_tools")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        assert!(tools.contains(&"Read") && tools.contains(&"ExtraTool"), "added + default words kept: {tools:?}");
        assert!(!tools.contains(&"Write"), "dropped word omitted: {tools:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stale_kept_main_reading_never_grades_green_now() {
        let root = std::env::temp_dir().join(format!("fleetd-stale-main-17483-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("settings.json"), r#"{"land.next.projects":["mine={}"]}"#).unwrap();
        let src = Sources { global: root.clone(), proc_root: "/nonexistent/p".into(), proc_self: "/nonexistent/s".into(), cgroup_root: "/nonexistent/c".into(), home: None };
        let read = |main: Value| {
            let op: LocalOp = std::sync::Arc::new(move |_, req| {
                let lines = match fleetd_infra::duty::words(&req).unwrap_or_default().join(" ").as_str() {
                    "q main --json" => vec![main.to_string()],
                    "q lands --json" => vec![json!({"hours": 24.0, "unread_why": "the watch over the landing systems has not looked yet", "landed": 0, "recovery": {"status": "unread"}, "rows": []}).to_string()],
                    other => return Err(format!("unbound {other}")),
                };
                Ok(fleetd_infra::duty::CliAnswer::out(0, lines).to_value())
            });
            read_land_readings(&src, Some(&op), 1_800_000_000.0, &[json!({"land_project": "mine", "project": "fleet"})]).0
        };
        let stale_green = json!([{
            "project": "mine", "state": "stale_green", "last_state": "green", "stale": true, "read_age_min": 4,
            "age_note": "read 4 min ago, before the last start",
            "line": "main of mine was green at aaaaaaaaaaaa (read 4 min ago, before the last start)",
            "tests": 0, "check": false, "red_min": 0, "covered_min": 1440
        }]);
        let rows = read(stale_green);
        let main_row = rows.iter().find(|r| r["label"] == json!("main now (fleet q main)")).unwrap();
        assert!(main_row["value"].is_null() && main_row["ok"].is_null(), "stale green must never grade GREEN now: {main_row}");
        assert!(s(main_row, "why").contains("read 4 min ago, before the last start"), "{main_row}");
        let lead = main_sentence(&main_row["main"], 1_800_000_000.0, &fleetd_infra::time::Zone::utc());
        assert!(lead.contains("Main was green (read 4 min ago, before the last start)."), "{lead}");

        let stale_red = json!([{
            "project": "mine", "state": "red", "stale": true, "read_age_min": 4,
            "age_note": "read 4 min ago, before the last start",
            "line": "main of mine is RED since 12-28 00:00 (4 min) (read 4 min ago, before the last start)",
            "since": 1_799_999_000.0, "tests": 1, "check": false, "red_min": 4, "covered_min": 1440
        }]);
        let rows = read(stale_red);
        let main_row = rows.iter().find(|r| r["label"] == json!("main now (fleet q main)")).unwrap();
        assert_eq!(main_row["value"], json!("RED"));
        assert_eq!(main_row["ok"], json!(false));
        let lead = main_sentence(&main_row["main"], 1_800_000_000.0, &fleetd_infra::time::Zone::utc());
        assert!(lead.contains("Main was red since") && lead.contains("read 4 min ago, before the last start"), "{lead}");
        let _ = std::fs::remove_dir_all(&root);
    }
}
