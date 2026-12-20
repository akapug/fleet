
use fleetd_infra::argv::{self, Arity, FlagSpec, Grammar, NextValue, Positionals, Repeat, Terminator, UnknownOption, ValueForm};
use fleetd_infra::child::bounded;
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub const MARK: &str = "# Written by `fleet box-weight --apply` (fleet/boxweight.py, task/6928).";
/// CLI usage line for `fleetd box-weight`.
pub const USAGE: &str = "usage: fleetd box-weight [--apply] --fleet-settings FILE --unit-dir DIR";
const GIB: u64 = 1_073_741_824;

/// File name of the busy-retry drop-in that makes a unit restart on exit 75 (HUB_CV_BUSY).
const BUSY_RETRY_DROPIN: &str = "40-busy-retry.conf";

/// Marker for the busy-retry drop-in.
const BUSY_RETRY_MARK: &str = "# Written by fleet current.";

const BOXWEIGHT_GRAMMAR: Grammar<'static> = Grammar {
    flags: &[
        FlagSpec { name: "--apply", aliases: &[], arity: Arity::Switch, repeat: Repeat::Last },
        FlagSpec {
            name: "--fleet-settings",
            aliases: &["--settings-file"],
            arity: Arity::Value(ValueForm::Either(NextValue::NonOption)),
            repeat: Repeat::Last,
        },
        FlagSpec {
            name: "--unit-dir",
            aliases: &[],
            arity: Arity::Value(ValueForm::Either(NextValue::NonOption)),
            repeat: Repeat::Last,
        },
    ],
    positionals: Positionals::Reject,
    unknown: UnknownOption::Reject,
    terminator: Terminator::DoubleDash,
};

/// Operational scheduling role of a systemd user unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitRole {
    Front,
    Desktop,
    BackgroundAgent,
    BuilderOrTimer,
}

impl UnitRole {
    /// Classify a systemd unit name into its weighing role.
    pub fn classify(unit: &str) -> Self {
        if unit.starts_with("fleet-fleetd-current") {
            Self::Front
        } else if unit == "app.slice"
            || unit.starts_with("app-gnome-")
            || (unit.starts_with("app-") && unit.ends_with(".scope"))
            || unit.starts_with("graphical-session")
        {
            Self::Desktop
        } else if unit.ends_with(".timer")
            || unit.starts_with("cv-index")
            || unit.starts_with("fab-gate-run-")
            || unit.starts_with("fleet-call-")
            || unit.starts_with("fleet-escape-run-")
        {
            Self::BuilderOrTimer
        } else {
            Self::BackgroundAgent
        }
    }
}

/// Output of one external `systemctl` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunResult {
    pub rc: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Result of running box-weight (dry-run or `--apply`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Outcome {
    pub rc: i32,
    pub lines: Vec<String>,
    pub roles: BTreeMap<String, UnitRole>,
}

#[derive(Debug, Clone)]
struct Config {
    weight: i64,
    units: Vec<String>,
    cpu_quota_pct: i64,
    memory_max_gb: i64,
    cpu_max_s: i64,
    caps: Vec<String>,
    dropin: String,
    reload_timeout_s: u64,
    pane_slices: Vec<String>,
    pane_memory_high_gb: u64,
}

impl Default for Config {
    fn default() -> Self {
        let words = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect();
        Self {
            weight: 40,
            units: words(&[
                "fleet-.service",
                "fleet-fleetd-current.service=1000",
                "cv-index.service=10",
                "fab-gate-run-.scope",
            ]),
            cpu_quota_pct: 400,
            memory_max_gb: 8,
            cpu_max_s: 21_600,
            caps: words(&[
                "cv-index.service=200,8",
                "cv-index-subagents.service=200,8",
                "fleet-fleetd-current.service=1200,16,infinity",
            ]),
            dropin: "10-agent-weight.conf".to_owned(),
            reload_timeout_s: 90,
            pane_slices: words(&["orca_ptys_*.slice=1"]),
            pane_memory_high_gb: 32,
        }
    }
}

impl Config {
    fn load(settings_file: &Path) -> Result<Self, String> {
        let mut flat: Map<String, Value> = match read_regular(settings_file) {
            Ok(bytes) => {
                let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", settings_file.display()))?;
                doc.as_object().cloned().ok_or_else(|| format!("{} is not a settings object", settings_file.display()))?
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Map::new(),
            Err(err) => return Err(format!("{}: {err}", settings_file.display())),
        };
        by_word(&mut flat);
        let d = Self::default();
        Ok(Self {
            weight: read_int(&flat, "box_weight.weight", d.weight, 1, 100)?,
            units: read_words(&flat, "box_weight.units", d.units)?,
            cpu_quota_pct: read_int(&flat, "box_weight.cpu_quota_pct", d.cpu_quota_pct, 25, 9600)?,
            memory_max_gb: read_int(&flat, "box_weight.memory_max_gb", d.memory_max_gb, 1, 1024)?,
            cpu_max_s: read_int(&flat, "box_weight.cpu_max_s", d.cpu_max_s, 0, 2_592_000)?,
            caps: read_words(&flat, "box_weight.caps", d.caps)?,
            dropin: read_dropin_name(&flat, "box_weight.dropin", d.dropin)?,
            reload_timeout_s: read_int(&flat, "box_weight.reload_timeout_s", d.reload_timeout_s as i64, 5, 600)? as u64,
            pane_slices: read_words(&flat, "box_weight.pane_slices", d.pane_slices)?,
            pane_memory_high_gb: read_int(&flat, "box_weight.pane_memory_high_gb", d.pane_memory_high_gb as i64, 0, 1024)? as u64,
        })
    }
}

fn read_int(flat: &Map<String, Value>, key: &str, default: i64, min: i64, max: i64) -> Result<i64, String> {
    let Some(val) = flat.get(key) else { return Ok(default); };
    let Some(n) = val.as_i64().filter(|n| (min..=max).contains(n)) else {
        return Err(format!("{key} is {val}; it must be a whole number from {min} to {max}"));
    };
    Ok(n)
}

fn read_words(flat: &Map<String, Value>, key: &str, default: Vec<String>) -> Result<Vec<String>, String> {
    let Some(val) = flat.get(key) else { return Ok(default); };
    let Some(arr) = val.as_array() else { return Err(format!("{key} is {val}; it must be a list of words")); };
    arr.iter()
        .map(|item| item.as_str().map(str::to_owned).ok_or_else(|| format!("{key} is {val}; it must be a list of words")))
        .collect()
}

fn by_word(values: &mut Map<String, Value>) {
    static CATALOG: std::sync::OnceLock<Option<Map<String, Value>>> = std::sync::OnceLock::new();
    let catalog = CATALOG.get_or_init(|| {
        serde_json::from_str::<Value>(include_str!("../../fleetd-store/src/settings/shipped_fleet.json"))
            .ok()
            .and_then(|v| v.get("keys").and_then(Value::as_object).cloned())
    });
    let Some(catalog) = catalog else { return };
    let words = |v: &Value| v.as_array()?.iter().map(|w| w.as_str().map(str::to_owned)).collect::<Option<Vec<_>>>();
    for (key, over) in values.iter_mut() {
        let Some(entry) = catalog.get(key) else { continue };
        if entry.get("keyed").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(over_words) = words(over) else { continue };
        let Some(base) = entry.get("default").and_then(words) else { continue };
        *over = Value::Array(
            fleetd_infra::settings_keyed::merge_words(&base, &over_words)
                .into_iter()
                .map(Value::String)
                .collect(),
        );
    }
}

fn read_dropin_name(flat: &Map<String, Value>, key: &str, default: String) -> Result<String, String> {
    let Some(val) = flat.get(key) else { return Ok(default); };
    match val.as_str() {
        Some(s) if !s.is_empty() && !s.contains('/') && s.ends_with(".conf") => Ok(s.to_owned()),
        _ => Err(format!("{key} is {val}; it must be a plain .conf file name")),
    }
}

fn unit_section(unit: &str) -> Option<&'static str> {
    if unit.contains('/') { return None; }
    if unit.ends_with(".service") { Some("Service") }
    else if unit.ends_with(".scope") { Some("Scope") }
    else if unit.ends_with(".slice") { Some("Slice") }
    else { None }
}

fn unit_weights(conf: &Config) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    for entry in &conf.units {
        let (name, rest) = entry.split_once('=').unwrap_or((entry.as_str(), ""));
        if unit_section(name).is_none() { continue; }
        let Ok(w) = (if rest.is_empty() { Ok(conf.weight) } else { rest.parse::<i64>() }) else { continue; };
        out.insert(name.to_owned(), w);
    }
    out
}

fn unit_caps(conf: &Config) -> BTreeMap<String, (i64, i64)> {
    let mut out = BTreeMap::new();
    for entry in conf.units.iter().chain(conf.caps.iter()) {
        let (name, rest) = entry.split_once('=').unwrap_or((entry.as_str(), ""));
        if unit_section(name).is_none() { continue; }
        if let Some((cpu_s, more)) = rest.split_once(',') {
            let mem_s = more.split_once(',').map_or(more, |(m, _)| m);
            let cpu = if cpu_s.is_empty() { Ok(conf.cpu_quota_pct) } else { cpu_s.parse::<i64>() };
            let mem = if mem_s.is_empty() { Ok(conf.memory_max_gb) } else { mem_s.parse::<i64>() };
            if let (Ok(c), Ok(m)) = (cpu, mem) { out.insert(name.to_owned(), (c, m)); }
        } else {
            out.entry(name.to_owned()).or_insert((conf.cpu_quota_pct, conf.memory_max_gb));
        }
    }
    out
}

fn unit_cpu_limits(conf: &Config) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for entry in &conf.caps {
        let (name, rest) = entry.split_once('=').unwrap_or((entry.as_str(), ""));
        if let Some(word) = rest.split(',').nth(2).map(str::trim) {
            if word == "infinity" || (!word.is_empty() && word.bytes().all(|b| b.is_ascii_digit()) && word.parse::<u64>().is_ok_and(|n| n > 0)) {
                out.insert(name.to_owned(), word.to_owned());
            }
        }
    }
    out
}

fn render_dropin(unit: &str, weight: Option<i64>, cap: Option<(i64, i64)>, cpu_max: Option<&str>) -> String {
    let section = unit_section(unit).unwrap_or("Service");
    let mut out = format!(
        "{MARK}\n\
# CPUWeight against the default 100 of every desktop app; work-conserving, so an idle box\n\
# still gives this unit every core. CPUQuota/MemoryMax are backstops: they bind only a\n\
# runaway (the resource-hog caps census reads them as covered). Change\n\
# box_weight.* and re-apply; rollback: delete this file, then systemctl --user daemon-reload.\n\
[{section}]\n"
    );
    if let Some(w) = weight { out.push_str(&format!("CPUWeight={w}\nIOWeight={w}\n")); }
    if let Some((cpu, mem)) = cap { out.push_str(&format!("CPUQuota={cpu}%\nMemoryMax={mem}G\nMemorySwapMax=0\n")); }
    if section == "Service" {
        if let Some(limit) = cpu_max.filter(|s| !s.is_empty()) { out.push_str(&format!("LimitCPU={limit}\n")); }
    }
    out
}

/// Render the busy-retry drop-in that makes a unit restart on exit 75 (HUB_CV_BUSY) instead of failing.
///
/// Exit 75 from the hub cv wrapper means another cv read held the one-read-at-a-time lock past CV_LOCK_WAIT_S,
/// so the pass never started. That is a retry, not a fault and not a skip. RestartForceExitStatus restarts
/// on 75 whatever Restart= says; between tries the unit reads activating (auto-restart), never failed.
/// 75 must stay OUT of SuccessExitStatus: systemd never restarts a success exit. Any other exit still fails.
fn render_busy_retry_dropin() -> String {
    format!(
        "{BUSY_RETRY_MARK}\n\
# Restart on HUB_CV_BUSY (exit 75) with growing delay, instead of failing or skipping the pass.\n\
# Change via settings and re-apply; rollback: delete this file, then systemctl --user daemon-reload.\n\
[Service]\n\
RestartForceExitStatus=75\n\
RestartSec=5min\n\
RestartSteps=3\n\
RestartMaxDelaySec=1h\n"
    )
}

fn plan(conf: &Config, unit_dir: &Path) -> (Vec<(PathBuf, String)>, BTreeMap<String, UnitRole>) {
    let (weights, caps, limits) = (unit_weights(conf), unit_caps(conf), unit_cpu_limits(conf));
    let def_lim = (conf.cpu_max_s > 0).then(|| conf.cpu_max_s.to_string());
    let names: BTreeSet<String> = weights.keys().chain(caps.keys()).cloned().collect();
    let mut planned = Vec::with_capacity(names.len());
    let mut roles = BTreeMap::new();
    for unit in names {
        roles.insert(unit.clone(), UnitRole::classify(&unit));
        let lim = limits.get(&unit).or(def_lim.as_ref()).map(String::as_str);
        planned.push((
            unit_dir.join(format!("{unit}.d")).join(&conf.dropin),
            render_dropin(&unit, weights.get(&unit).copied(), caps.get(&unit).copied(), lim),
        ));
        if unit.starts_with("cv-index") {
            planned.push((
                unit_dir.join(format!("{unit}.d")).join(BUSY_RETRY_DROPIN),
                render_busy_retry_dropin(),
            ));
        }
    }
    (planned, roles)
}

fn read_dropin_file(path: &Path) -> Result<Option<String>, String> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("{}: {err}", path.display())),
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(format!("box-weight drop-in is not a real regular file: {}", path.display()));
        }
        Ok(_) => {}
    }
    match read_regular(path) {
        Ok(bytes) => String::from_utf8(bytes).map(Some).map_err(|e| format!("{}: {e}", path.display())),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

struct Drift {
    differ: Vec<(PathBuf, String)>,
    stale: Vec<PathBuf>,
}

fn drift(conf: &Config, unit_dir: &Path, planned: &[(PathBuf, String)]) -> Result<Drift, String> {
    let mut differ = Vec::new();
    let mut wanted = BTreeSet::new();
    for (path, body) in planned {
        wanted.insert(path.clone());
        if read_dropin_file(path)?.as_deref() != Some(body.as_str()) {
            differ.push((path.clone(), body.clone()));
        }
    }
    let mut stale = Vec::new();
    match fs::read_dir(unit_dir) {
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(format!("{}: {err}", unit_dir.display())),
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|e| format!("{}: {e}", unit_dir.display()))?;
                if !entry.file_name().to_string_lossy().ends_with(".d") { continue; }
                let cand = entry.path().join(&conf.dropin);
                if !wanted.contains(&cand) && read_dropin_file(&cand)?.is_some_and(|b| b.starts_with(MARK)) {
                    stale.push(cand);
                }
            }
        }
    }
    stale.sort();
    Ok(Drift { differ, stale })
}

fn apply_dropins<F>(conf: &Config, unit_dir: &Path, planned: &[(PathBuf, String)], run: &mut F) -> (Vec<PathBuf>, Option<String>)
where
    F: FnMut(&[String], u64) -> Result<RunResult, String>,
{
    let Drift { differ, stale } = match drift(conf, unit_dir, planned) {
        Ok(d) => d,
        Err(err) => return (Vec::new(), Some(format!("write failed: {err}"))),
    };
    if differ.is_empty() && stale.is_empty() { return (Vec::new(), None); }
    let mut changed: Vec<PathBuf> = differ.iter().map(|(p, _)| p.clone()).collect();
    changed.extend(stale.iter().cloned());
    for (path, body) in &differ {
        if let Some(parent) = path.parent() {
            if let Err(err) = fs::create_dir_all(parent) { return (changed, Some(format!("write failed: {err}"))); }
        }
        if let Err(err) = replace_atomic(path, body.as_bytes(), ReplaceOptions { mode: 0o644 }) {
            return (changed, Some(format!("write failed: {err}")));
        }
    }
    for path in &stale {
        if let Err(err) = fs::remove_file(path) { return (changed, Some(format!("write failed: {err}"))); }
    }
    let argv = ["systemctl", "--user", "daemon-reload"].map(str::to_owned).to_vec();
    match run(&argv, conf.reload_timeout_s) {
        Err(err) => (changed, Some(format!("daemon-reload failed: {err}"))),
        Ok(res) if res.rc != 0 => {
            let msg = if !res.stderr.trim().is_empty() { res.stderr.trim() } else { res.stdout.trim() };
            (changed, Some(format!("daemon-reload failed: {}", msg.chars().take(200).collect::<String>())))
        }
        Ok(_) => (changed, None),
    }
}

/// Extract the user manager's cgroup directory (deepest `user@<uid>.service`) from `/proc/<pid>/cgroup`.
pub fn user_manager(cgroup_text: &str, root: &Path) -> Option<PathBuf> {
    for line in cgroup_text.lines() {
        let mut parts = line.splitn(3, ':');
        let (Some("0"), Some(_), Some(rel)) = (parts.next(), parts.next(), parts.next()) else { continue; };
        let elems: Vec<&str> = rel.trim_matches('/').split('/').filter(|e| !e.is_empty()).collect();
        if let Some(idx) = elems.iter().rposition(|e| e.starts_with("user@") && e.ends_with(".service")) {
            let mut out = root.to_path_buf();
            for seg in &elems[..=idx] { out.push(seg); }
            return Some(out);
        }
    }
    None
}

fn own_manager() -> Option<PathBuf> {
    match read_regular(Path::new("/proc/self/cgroup")) {
        Ok(bytes) => String::from_utf8(bytes).ok().and_then(|s| user_manager(&s, Path::new("/sys/fs/cgroup"))),
        Err(_) => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PropVal { Num(u64), Max, Unread, Absent }
#[derive(Clone, Copy, PartialEq, Eq)]
enum Judge { Ok, Off, Unknown }

fn judge_prop(want: Option<u64>, now: PropVal) -> Judge {
    let Some(w) = want else { return Judge::Ok; };
    match now {
        PropVal::Absent => Judge::Ok,
        PropVal::Unread => Judge::Unknown,
        PropVal::Num(v) if v == w => Judge::Ok,
        PropVal::Num(_) | PropVal::Max => Judge::Off,
    }
}

fn line_state(judged: &[(&'static str, Option<u64>, PropVal)]) -> Judge {
    let mut unk = false;
    for &(_, want, now) in judged {
        match judge_prop(want, now) {
            Judge::Off => return Judge::Off,
            Judge::Unknown => unk = true,
            Judge::Ok => {}
        }
    }
    if unk { Judge::Unknown } else { Judge::Ok }
}

fn off_assignments(judged: &[(&'static str, Option<u64>, PropVal)]) -> Vec<String> {
    judged.iter().filter_map(|&(p, w, n)| { let w = w?; (judge_prop(Some(w), n) == Judge::Off).then(|| format!("{p}={w}")) }).collect()
}

fn read_cpu_weight(dir: &Path) -> PropVal {
    match read_regular(&dir.join("cpu.weight")) {
        Ok(b) => String::from_utf8(b).ok().and_then(|s| s.trim().parse::<u64>().ok()).map_or(PropVal::Unread, PropVal::Num),
        Err(_) => PropVal::Unread,
    }
}

fn read_io_weight(dir: &Path) -> PropVal {
    match read_regular(&dir.join("io.weight")) {
        Err(e) if e.kind() == ErrorKind::NotFound => PropVal::Absent,
        Err(_) => PropVal::Unread,
        Ok(b) => String::from_utf8(b)
            .ok()
            .and_then(|t| {
                t.lines().find_map(|l| {
                    let mut it = l.split_whitespace();
                    (it.next() == Some("default")).then(|| it.next()?.parse::<u64>().ok()).flatten().filter(|_| it.next().is_none())
                })
            })
            .map_or(PropVal::Unread, PropVal::Num),
    }
}

fn read_memory_high(dir: &Path) -> PropVal {
    match read_regular(&dir.join("memory.high")) {
        Err(_) => PropVal::Unread,
        Ok(b) => match String::from_utf8(b).ok().as_deref().map(str::trim) {
            Some("max") => PropVal::Max,
            Some(w) => w.parse::<u64>().map_or(PropVal::Unread, PropVal::Num),
            None => PropVal::Unread,
        },
    }
}

fn fnmatch_case(text: &str, pattern: &str) -> bool {
    let (t, p): (Vec<char>, Vec<char>) = (text.chars().collect(), pattern.chars().collect());
    let (mut ti, mut pi, mut star_p, mut star_t) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) { ti += 1; pi += 1; }
        else if pi < p.len() && p[pi] == '*' { star_p = Some(pi); pi += 1; star_t = ti; }
        else if let Some(sp) = star_p { pi = sp + 1; star_t += 1; ti = star_t; }
        else { return false; }
    }
    while pi < p.len() && p[pi] == '*' { pi += 1; }
    pi == p.len()
}

fn pane_slices(conf: &Config, manager: &Path) -> Vec<(String, u64)> {
    if manager.as_os_str().is_empty() { return Vec::new(); }
    let rules: Vec<(&str, u64)> = conf.pane_slices.iter().filter_map(|e| {
        let (pat, rest) = e.split_once('=').unwrap_or((e.as_str(), ""));
        if !pat.ends_with(".slice") || pat.contains('/') { return None; }
        let w = if rest.is_empty() { conf.weight as u64 } else { rest.parse::<u64>().ok()? };
        (1..=10_000).contains(&w).then_some((pat, w))
    }).collect();
    if rules.is_empty() { return Vec::new(); }
    let Ok(rd) = fs::read_dir(manager) else { return Vec::new(); };
    let mut names: Vec<String> = rd.flatten()
        .filter_map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            (n.ends_with(".slice") && e.path().is_dir()).then_some(n)
        })
        .collect();
    names.sort();
    names.into_iter()
        .filter_map(|n| rules.iter().find(|(pat, _)| fnmatch_case(&n, pat)).map(|(_, w)| (n, *w)))
        .collect()
}

fn pane_assignments(weight: u64, want_high: Option<u64>) -> Vec<String> {
    let mut out = vec![format!("CPUWeight={weight}"), format!("IOWeight={weight}")];
    if let Some(h) = want_high { out.push(format!("MemoryHigh={h}")); }
    out
}

fn pane_judged(manager: &Path, name: &str, weight: u64, want_high: Option<u64>) -> [(&'static str, Option<u64>, PropVal); 3] {
    let dir = manager.join(name);
    [("CPUWeight", Some(weight), read_cpu_weight(&dir)), ("IOWeight", Some(weight), read_io_weight(&dir)), ("MemoryHigh", want_high, read_memory_high(&dir))]
}

fn weigh_panes<F>(conf: &Config, manager: &Path, run: &mut F) -> (Vec<String>, Option<String>)
where
    F: FnMut(&[String], u64) -> Result<RunResult, String>,
{
    let want_high = (conf.pane_memory_high_gb > 0).then(|| conf.pane_memory_high_gb * GIB);
    let (mut lines, mut errors) = (Vec::new(), Vec::new());
    for (name, weight) in pane_slices(conf, manager) {
        let judged = pane_judged(manager, &name, weight, want_high);
        let writes = off_assignments(&judged);
        if writes.is_empty() {
            let say = match line_state(&judged) {
                Judge::Ok => format!("says {}", pane_assignments(weight, want_high).join(" ")),
                Judge::Unknown => "line reads unknown, nothing written".to_owned(),
                Judge::Off => "line reads off, nothing written".to_owned(),
            };
            lines.push(format!("box weight: pane slice {name} {say}"));
            continue;
        }
        let mut argv = ["systemctl", "--user", "set-property", "--runtime", &name].map(str::to_owned).to_vec();
        argv.extend(writes.iter().cloned());
        match run(&argv, conf.reload_timeout_s) {
            Err(err) => errors.push(format!("{name}: {err}")),
            Ok(res) if res.rc != 0 => {
                let msg = if !res.stderr.trim().is_empty() { res.stderr.trim() } else { res.stdout.trim() };
                errors.push(format!("{name}: {}", msg.chars().take(200).collect::<String>()));
            }
            Ok(_) => lines.push(format!("box weight: pane slice {name} weighed {}", writes.join(" "))),
        }
    }
    (lines, (!errors.is_empty()).then(|| format!("pane slice weight not set: {}", errors.join("; "))))
}

fn run_systemctl(argv: &[String], timeout_s: u64) -> Result<RunResult, String> {
    let Some((prog, args)) = argv.split_first() else { return Err("empty command".to_owned()); };
    let mut cmd = Command::new(prog);
    cmd.args(args);
    let done = bounded(&mut cmd, None, Duration::from_secs(timeout_s.max(1))).map_err(|e| e.to_string())?;
    let Some(status) = done.status else { return Err(format!("timed out after {timeout_s}s")); };
    Ok(RunResult { rc: status.code().unwrap_or(1), stdout: done.out_text(), stderr: done.err_text() })
}

/// Core entry point with injectable `systemctl` runner and optional user-manager cgroup directory.
pub fn serve_with<F>(apply: bool, settings_file: &Path, unit_dir: &Path, manager: Option<&Path>, run: &mut F) -> Outcome
where
    F: FnMut(&[String], u64) -> Result<RunResult, String>,
{
    let conf = match Config::load(settings_file) {
        Ok(c) => c,
        Err(err) => return Outcome { rc: 1, lines: vec![format!("box weight: {err}")], roles: BTreeMap::new() },
    };
    let mgr_owned;
    let mgr = match manager {
        Some(p) => p,
        None => { mgr_owned = own_manager().unwrap_or_default(); mgr_owned.as_path() }
    };
    let (planned, roles) = plan(&conf, unit_dir);
    if !apply {
        let Drift { differ, stale } = match drift(&conf, unit_dir, &planned) {
            Ok(d) => d,
            Err(err) => return Outcome { rc: 1, lines: vec![format!("box weight: not read: {err}")], roles },
        };
        let differ_set: BTreeSet<&Path> = differ.iter().map(|(p, _)| p.as_path()).collect();
        let mut lines: Vec<String> = planned
            .iter()
            .map(|(p, _)| format!("box weight: {} {}", if differ_set.contains(p.as_path()) { "would write" } else { "says" }, p.display()))
            .collect();
        lines.extend(stale.iter().map(|p| format!("box weight: would remove {}", p.display())));
        let want_high = (conf.pane_memory_high_gb > 0).then(|| conf.pane_memory_high_gb * GIB);
        let mut unmatched = false;
        for (name, weight) in pane_slices(&conf, mgr) {
            let judged = pane_judged(mgr, &name, weight, want_high);
            let (writes, state) = (off_assignments(&judged), line_state(&judged));
            unmatched = unmatched || state != Judge::Ok;
            let say = if !writes.is_empty() { format!("would set {}", writes.join(" ")) }
                else if state == Judge::Ok { format!("says {}", pane_assignments(weight, want_high).join(" ")) }
                else { "line reads unknown, nothing written".to_owned() };
            lines.push(format!("box weight: pane slice {name} {say}"));
        }
        return Outcome { rc: i32::from(!differ.is_empty() || !stale.is_empty() || unmatched), lines, roles };
    }
    let (changed, err) = apply_dropins(&conf, unit_dir, &planned, run);
    let mut lines: Vec<String> = changed.iter().map(|p| format!("box weight: wrote {}", p.display())).collect();
    let (pane_lines, pane_err) = weigh_panes(&conf, mgr, run);
    lines.extend(pane_lines);
    if err.is_some() || pane_err.is_some() {
        lines.extend([err, pane_err].into_iter().flatten().map(|e| format!("box weight: {e}")));
        return Outcome { rc: 1, lines, roles };
    }
    let tail = if !changed.is_empty() { "say their lines; user manager reloaded" } else { "already say their lines" };
    lines.push(format!("box weight: {} drop-in(s) {tail}", planned.len()));
    Outcome { rc: 0, lines, roles }
}

/// Live entry point wired from `DoorCommand::BoxWeight` and `fleetd box-weight`.
pub fn serve_door(apply: bool, settings_file: &Path, unit_dir: &Path) -> Outcome {
    let mut runner = run_systemctl;
    serve_with(apply, settings_file, unit_dir, None, &mut runner)
}

/// Standalone CLI (`fleetd box-weight [--apply] --fleet-settings FILE --unit-dir DIR`).
pub fn cli(args: &[String]) -> i32 {
    let Ok(parsed) = argv::parse(BOXWEIGHT_GRAMMAR, args) else { eprintln!("{USAGE}"); return 2; };
    let apply = parsed.effective("--apply").next().is_some();
    let val = |k| parsed.effective(k).next().and_then(|m| m.value.as_ref()).map(|t| t.text.as_str()).unwrap_or("");
    let (settings, unit_dir) = (val("--fleet-settings"), val("--unit-dir"));
    if settings.is_empty() || unit_dir.is_empty() { eprintln!("{USAGE}"); return 2; }
    let expanded = crate::probes::expand_home(unit_dir);
    let out = serve_door(apply, Path::new(settings), Path::new(&expanded));
    if !out.lines.is_empty() { println!("{}", out.lines.join("\n")); }
    out.rc
}
