
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use fleetd_infra::json::truthy;

pub const SCHEMA: i64 = 1;
const DAY: f64 = 86400.0;

pub const ST_ON: &str = "on-target";
pub const ST_OFF: &str = "off-target";
pub const ST_UNKNOWN: &str = "unknown";

pub const METRICS_KEY: &str = "scoreboard.metrics";

pub const NO_READING_RC: i32 = 3;

pub const TICK_USAGE: &str = "The score board's clock: one `fab score refresh` pass outside fleetd, published to fleetd's own snapshot.";

pub const USAGE: &str = "usage: fab score [refresh] [--json]\n  refresh samples each declared metric's sources once and publishes the snapshot; the bare verb reads it and\n  samples nothing. Every metric is declared in `scoreboard.metrics` (key -> PROBLEM row, target, better).\n  Under the board: what a landed change costs, each number with its parts and its limit (`scoreboard.cost.*`),\n  read once an hour by the timer.";

const DEFAULT_METRICS: &str = r#"{"main_reds": {"row": "fleet/440", "target": 0, "better": "down"}, "land_to_verdict_minutes": {"row": "fleet/443", "target": 30, "better": "down"}, "open_fleet_rows": {"row": "fleet/446", "target": 60, "better": "down"}, "new_non_owner_rows_24h": {"row": "fleet/446", "target": 2, "better": "down"}, "task_list_seconds": {"row": "fleet/436", "target": 2, "better": "down"}, "lanes_running": {"row": "fleet/449", "target": "live", "better": "up"}, "lands_24h": {"row": "fleet/443", "target": 960, "better": "up"}, "landed_rows_still_open": {"row": "fleet/443", "target": 0, "better": "down"}, "owner_repeats_today": {"row": "fleet/446", "target": 0, "better": "down"}}"#;
/// The published snapshot, under the state root.
const STATE_FILE: &str = "score-readings.json";
/// The readings kept of one metric, and the oldest of them: a week, by count so that a fast clock cannot grow the file.
const HISTORY_KEPT: usize = 60;
const HISTORY_AGE_S: f64 = 7.0 * DAY;
const LOCK_WAIT: Duration = Duration::from_secs(30);
const GIT_TIMEOUT: Duration = Duration::from_secs(30);
/// Maximum stdout bytes accepted from a single `git` read in `src_trunk_git`.
const GIT_OUTPUT_MAX: usize = 8 * 1024 * 1024;

const MEASURES: [(&str, &[&str]); 9] = [
    ("main_reds", &["trunk_ci"]),
    ("land_to_verdict_minutes", &["trunk_ci", "trunk_git"]),
    ("open_fleet_rows", &["task_list"]),
    ("new_non_owner_rows_24h", &["task_list"]),
    ("task_list_seconds", &["task_list"]),
    ("lanes_running", &["capacity_board"]),
    ("lands_24h", &["trunk_git"]),
    ("landed_rows_still_open", &["task_work"]),
    ("owner_repeats_today", &["task_list", "second_time"]),
];

const OPEN_STATUSES: [&str; 2] = ["open", "in_progress"];

/// A row's open status, read the way every reader of both records reads it: `status` when the row carries one, else the
/// ledger's `state` through [`ledger_status`]. A native row carries `state` and no `status` (fleetd-tasks
/// record::status_word), so a row whose only word is a ledger state reads open here too, and `open_fleet_rows` counts it.
fn row_status(row: &Map<String, Value>) -> Option<&str> {
    row.get("status")
        .and_then(Value::as_str)
        .or_else(|| ledger_status(row.get("state")))
}

fn ledger_status(state: Option<&Value>) -> Option<&'static str> {
    match state.and_then(Value::as_str)? {
        "open" | "orphaned" => Some("open"),
        "active" | "late" | "met" => Some("in_progress"),
        "done" => Some("closed"),
        "abandoned" => Some("archived"),
        _ => None,
    }
}

pub type Setting<'a> = &'a dyn Fn(&str) -> Option<Value>;

/// The task rows a refresh reads, by id.
pub type TaskRows = BTreeMap<String, Map<String, Value>>;
/// The fields of a task row the measures read; a caller copies out no others (a row's comments are most of its bytes).
pub const ROW_FIELDS: [&str; 6] = ["project", "status", "state", "ts", "origin", "reask_days"];

#[allow(clippy::type_complexity)]
pub struct Binds<'a> {
    pub state_root: PathBuf,
    pub global_dir: PathBuf,
    /// The fleet's own working copy: the checkout whose main is measured (`land.meter.repo`, else the release's home
    /// repository). The register names the project it serves by its current word, so a metric's project follows a rename
    /// through it instead of a fixed word. None: no checkout is measured, and the task-list metrics read under no project.
    pub own_root: Option<PathBuf>,
    pub read_tasks: Option<&'a dyn Fn() -> Result<TaskRows, String>>,
    /// What the landing engine's log says of main (superfan::MainRead), or why it does not read. None: not bound here.
    pub verdicts: Option<&'a dyn Fn() -> Result<Vec<Value>, String>>,
    pub board_read: Option<&'a dyn Fn(Option<&str>) -> Value>,
    /// The records what a landed change costs is read from ([`crate::work_cost`]). None: this caller reads none of them and
    /// the last reading stands; only the hourly tick binds them.
    pub cost: Option<crate::work_cost::Sources>,
}

#[derive(Clone, Debug)]
pub struct Decl {
    pub key: String,
    pub row: String,
    pub target: Value,
    pub better: String,
    pub project: Option<String>,
    pub repo: Option<String>,
    pub sources: Vec<&'static str>,
}

/// Python `str(v or "")`.
fn py_text(v: Option<&Value>) -> String {
    match v {
        Some(v) if !truthy(v) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Number(n)) => match (n.as_i64(), n.as_u64(), n.as_f64()) {
            (Some(i), _, _) => i.to_string(),
            (_, Some(u), _) => u.to_string(),
            (_, _, Some(f)) => fleetd_infra::pyjson::float_repr(f),
            _ => n.to_string(),
        },
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// The text's first `n` characters (Python's `s[:n]`).
fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn metrics_doc(setting: Setting) -> Result<Vec<(String, Value)>, String> {
    let raw = match setting(METRICS_KEY) {
        Some(Value::Object(m)) => return Ok(m.into_iter().collect()),
        Some(Value::String(s)) if !s.trim().is_empty() => s,
        _ => DEFAULT_METRICS.to_string(),
    };
    let doc: Value = serde_json::from_str(&raw).map_err(|e| format!("{METRICS_KEY} is not JSON ({e})"))?;
    let Some(map) = doc.as_object().filter(|m| !m.is_empty()) else {
        return Err(format!("{METRICS_KEY} is not a nonempty object"));
    };
    let mut order: Vec<String> = match fleetd_infra::pyjson::loads(&raw) {
        Some(fleetd_infra::pyjson::PyJson::Object(pairs)) => pairs.into_iter().map(|(k, _)| k).collect(),
        _ => map.keys().cloned().collect(),
    };
    let mut seen = std::collections::BTreeSet::new();
    order.retain(|k| seen.insert(k.clone()));
    Ok(order.into_iter().filter_map(|k| map.get(&k).cloned().map(|v| (k, v))).collect())
}

pub fn metrics(setting: Setting) -> (Vec<Decl>, Vec<String>) {
    let doc = match metrics_doc(setting) {
        Ok(doc) => doc,
        Err(why) => return (Vec::new(), vec![why]),
    };
    let (mut out, mut errors) = (Vec::new(), Vec::new());
    for (key, decl) in doc {
        let sources = MEASURES.iter().find(|(k, _)| *k == key).map(|(_, s)| *s);
        let refuse = match (decl.as_object(), sources) {
            (None, _) => Some("decl is not an object"),
            (_, None) => Some("no measure of that name in the score board"),
            (Some(d), Some(_)) => {
                let better = d.get("better").and_then(Value::as_str);
                let target = d.get("target");
                if py_text(d.get("row")).trim().is_empty() {
                    Some("decl names no problem row")
                } else if !matches!(better, Some("up" | "down")) {
                    Some("better is not up|down")
                } else if !(target == Some(&json!("live")) || target.is_some_and(Value::is_number)) {
                    Some("target is not a number or \"live\"")
                } else {
                    None
                }
            }
        };
        if let Some(why) = refuse {
            errors.push(format!("{key}: {why}"));
            continue;
        }
        let d = decl.as_object().expect("checked above");
        let named = |k: &str| d.get(k).filter(|v| truthy(v)).map(|v| py_text(Some(v)));
        out.push(Decl {
            row: py_text(d.get("row")).trim().to_string(),
            target: d["target"].clone(),
            better: d["better"].as_str().unwrap_or_default().to_string(),
            project: named("project"),
            repo: named("repo"),
            sources: sources.expect("checked above").to_vec(),
            key,
        });
    }
    (out, errors)
}

#[derive(Clone, Debug, Default)]
struct Src {
    unread: Option<String>,
    rows: TaskRows,
    elapsed_s: Option<f64>,
    tip: Option<String>,
    /// (sha, unix time) newest first.
    reflog: Vec<(String, f64)>,
    day_updates: Option<usize>,
    state: Option<&'static str>,
    sha: Option<String>,
    at: Option<f64>,
    failing: f64,
    judged: bool,
    board: Option<Value>,
    /// Why some of the owner's messages count as unread; unlike `unread` it leaves the count its lower bound.
    unread_words: Option<String>,
}

/// The UTC day of `now`; None when no calendar names it.
fn day_of(now: f64) -> Option<String> {
    fleetd_infra::time::UtcTimestamp::from_unix_parts(now.floor() as i64, 0).map(|t| t.format_utc_date())
}

fn unread(why: impl Into<String>) -> Src {
    Src { unread: Some(why.into()), ..Src::default() }
}

/// Read `projects` from `<global_dir>/registry.json` through `shared_target` + `read_regular`.
/// Absent registry returns an empty map; corrupt JSON, missing `projects`, or a non-regular target fails closed.
fn registry_projects(global_dir: &Path) -> Result<Map<String, Value>, String> {
    let reg = global_dir.join("registry.json");
    let target = match fleetd_infra::fs::shared_target(&reg) {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("registry.json unreadable ({e})")),
    };
    let bytes = match fleetd_infra::fs::read_regular(&target) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(format!("registry.json unreadable ({e})")),
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("registry.json unreadable ({e})"))?;
    doc.get("projects")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| "registry.json has no projects object".into())
}

fn project_path(projects: &Map<String, Value>, name: &str) -> Option<String> {
    projects
        .get(name)
        .and_then(|p| p.get("path"))
        .filter(|p| truthy(p))
        .map(|p| py_text(Some(p)))
}

fn project_path_by_basename(projects: &Map<String, Value>, name: &str) -> Option<String> {
    let mut found: Option<String> = None;
    for entry in projects.values() {
        let Some(path) = entry.get("path").filter(|p| truthy(p)).map(|p| py_text(Some(p))) else {
            continue;
        };
        if Path::new(&path).file_name().and_then(|n| n.to_str()) == Some(name) {
            if found.as_deref().is_some_and(|prev| prev != path.as_str()) {
                return None;
            }
            found = Some(path);
        }
    }
    found
}

/// The project of the fleet this board reads: the registered project whose checkout is the fleet's own working copy
/// ([`Binds::own_root`]). The register names it by its current word, so a rename (the names plan) follows without a
/// fixed word here. Resolved by the git identity of that checkout against the register's registered paths and remotes
/// ([`fleetd_infra::routeread::project_record_of_projects`]), the same way `fab task list` scopes a bare id to the
/// caller's project. None when no checkout is bound or none registered matches: the task-list metrics then read under
/// no project, and every row of every project is counted (the wrong place the board used to read).
fn own_project(binds: &Binds) -> Option<String> {
    let here = binds.own_root.as_deref()?;
    let projects = registry_projects(&binds.global_dir).ok()?;
    let doc = Value::Object(projects.into_iter().collect());
    let match_ = fleetd_infra::routeread::project_record_of_projects(here, &doc, true)?;
    Some(match_.project)
}

/// Resolve a declaring metric's `repo`, else the registered path of the first declaring project
/// (exact registry key first, then a unique registered checkout whose path basename matches `project`). With no declaring
/// project, the fleet's own working copy ([`Binds::own_root`]) is the measured checkout, the way `main_verdicts` reads it.
fn project_repo(binds: &Binds, decls: &[&Decl]) -> Result<String, String> {
    if let Some(repo) = decls.iter().find_map(|d| d.repo.clone()) {
        return Ok(repo);
    }
    let projects = registry_projects(&binds.global_dir)?;
    if let Some(project) = decls.iter().find_map(|d| d.project.as_deref()) {
        let path = project_path(&projects, project)
            .or_else(|| project_path_by_basename(&projects, project));
        return path.ok_or_else(|| format!("project {project} names no repo path"));
    }
    if let Some(root) = binds.own_root.as_deref() {
        return Ok(root.to_string_lossy().into_owned());
    }
    Err("no metric declared a repo or a project".into())
}

/// The registered project `name` names: its registry key and path, by the exact key, else the one checkout of that basename.
pub(crate) fn registry_entry(global_dir: &Path, name: &str) -> Result<(String, String), String> {
    let projects = registry_projects(global_dir)?;
    let path = project_path(&projects, name).or_else(|| project_path_by_basename(&projects, name)).ok_or_else(|| format!("project {name} names no repo path"))?;
    let key = if projects.contains_key(name) { Some(name) } else { projects.keys().map(String::as_str).find(|k| project_path(&projects, k).as_deref() == Some(path.as_str())) };
    Ok((key.unwrap_or(name).to_owned(), path))
}

fn task_project(global_dir: &Path, key: &str) -> Result<String, String> {
    let policy = fleetd_seats::team::home_policy(global_dir)?;
    let Some(lead) = fleetd_seats::team::lead(global_dir, key, &policy)? else { return Ok(key.to_owned()) };
    let record = fleetd_seats::record::record_read(&global_dir.join("fleetd-front"), &lead).ok().flatten();
    record.and_then(|r| r.get("project")?.as_str().filter(|p| !p.is_empty()).map(str::to_owned))
        .ok_or_else(|| format!("the project of {lead}, lead of {key}, does not read"))
}

pub(crate) fn git(repo: &str, args: &[&str]) -> Result<String, String> {
    if repo.is_empty() || repo.contains('\0') {
        return Err("invalid repo path".into());
    }
    let mut cmd = std::process::Command::new("git");
    cmd.args(fleetd_infra::child::QUIET_GIT)
        .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"])
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    let ran = fleetd_infra::child::capped(&mut cmd, None, GIT_TIMEOUT, GIT_OUTPUT_MAX + 1)
        .map_err(|e| format!("git did not start: {e}"))?;
    if !ran.finished() {
        return Err(format!("timed out after {}s", GIT_TIMEOUT.as_secs()));
    }
    if ran.out.len() > GIT_OUTPUT_MAX {
        return Err(format!("git stdout exceeded {GIT_OUTPUT_MAX} bytes"));
    }
    if ran.ok() { Ok(ran.out_text()) } else { Err(head(ran.err_text().trim(), 160)) }
}

fn src_trunk_git(binds: &Binds, decls: &[&Decl], now: f64) -> Src {
    let repo = match project_repo(binds, decls) {
        Ok(repo) => repo,
        Err(why) => return unread(why),
    };
    let tip = match git(&repo, &["rev-parse", "origin/main"]) {
        Ok(tip) => tip.trim().to_string(),
        Err(why) => return unread(format!("git rev-parse origin/main failed: {why}")),
    };
    let log = match git(&repo, &["log", "-g", "--date=unix", "--format=%H %gD", "refs/remotes/origin/main"]) {
        Ok(log) => log,
        Err(why) => return unread(format!("git reflog origin/main failed: {why}")),
    };
    let mut reflog = Vec::new();
    for line in log.lines() {
        let Some(sha) = line.split_whitespace().next() else { continue };
        let Some(mark) = line.find("@{").map(|at| &line[at + 2..]) else { continue };
        let Some(epoch) = mark.split('}').next().and_then(|e| e.parse::<i64>().ok()) else { continue };
        reflog.push((sha.to_string(), epoch as f64));
    }
    let day = reflog.iter().filter(|(_, at)| now - at <= DAY).count();
    let day_updates = (!reflog.is_empty()).then_some(day);
    Src { tip: Some(tip), reflog, day_updates, ..Src::default() }
}

/// Main's newest verdict, from the landing engine's log. Its `red` is a count or a list.
fn src_trunk_ci(binds: &Binds) -> Src {
    let Some(read) = binds.verdicts else {
        return unread("the landing engine's log is not bound here");
    };
    let verdicts: Vec<Value> = match read() {
        Ok(rows) => rows.into_iter().filter(Value::is_object).collect(),
        Err(why) => return unread(why),
    };
    let at_of = |v: &Value| v.get("at").and_then(Value::as_f64).unwrap_or(0.0);
    // Two answers of one instant: the later row counts what the earlier one did and its own.
    let Some(newest) = verdicts.iter().max_by(|a, b| at_of(a).total_cmp(&at_of(b))) else {
        return unread("no test has answered on main yet");
    };
    let red = newest.get("red").cloned().unwrap_or(Value::Null);
    let failing = match &red {
        Value::Array(a) => a.len() as f64,
        Value::String(s) => s.chars().count() as f64,
        v if !truthy(v) => 0.0,
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        _ => 1.0,
    };
    Src {
        state: Some(if truthy(&red) { "RED" } else { "GREEN" }),
        sha: newest.get("sha").filter(|s| truthy(s)).map(|s| py_text(Some(s))),
        at: newest.get("at").and_then(Value::as_f64),
        failing,
        judged: true,
        ..Src::default()
    }
}

fn src_task_list(binds: &Binds) -> Src {
    let Some(read) = binds.read_tasks else {
        return unread("the task fold is not bound here");
    };
    let started = Instant::now();
    let got = read();
    let elapsed = started.elapsed().as_secs_f64();
    match got {
        Ok(rows) => Src { rows, elapsed_s: Some(elapsed), ..Src::default() },
        Err(why) => Src { unread: Some(why), elapsed_s: Some(elapsed), ..Src::default() },
    }
}

fn read_source(name: &'static str, binds: &Binds, decls: &[Decl], now: f64, sources: &mut BTreeMap<&'static str, Src>, order: &mut Vec<&'static str>) {
    if sources.contains_key(name) {
        return;
    }
    if name == "task_work" {
        read_source("task_list", binds, decls, now, sources, order);
    }
    let mine: Vec<&Decl> = decls.iter().filter(|d| d.sources.contains(&name)).collect();
    let got = match name {
        "task_list" => src_task_list(binds),
        "task_work" => {
            let tl = &sources["task_list"];
            unread(tl.unread.clone().unwrap_or_else(|| "the work-state join is not composed for a board-wide read".into()))
        }
        "trunk_git" => src_trunk_git(binds, &mine, now),
        "trunk_ci" => src_trunk_ci(binds),
        "capacity_board" => match binds.board_read {
            None => unread("the capacity board's lanes fold is not composed for a refresh"),
            Some(read) => {
                let declared = mine.iter().find_map(|d| d.project.as_deref());
                let resolved = own_project(binds);
                let project = declared.or(resolved.as_deref());
                Src { board: Some(read(project)), ..Src::default() }
            }
        },
        "second_time" => Src { unread_words: day_of(now).and_then(|day| fleetd_infra::ownerwords::ReadState::unread(&binds.global_dir, &day, now)), ..Src::default() },
        other => unread(format!("no source named {other}")),
    };
    sources.insert(name, got);
    order.push(name);
}

/// One measure's answer: its value (None is UNKNOWN), its detail, and a target the source names in place of the decl's.
struct Got {
    value: Option<f64>,
    detail: String,
    target: Option<Value>,
}

fn got(value: Option<f64>, detail: impl Into<String>) -> Got {
    Got { value, detail: detail.into(), target: None }
}

fn project_rows<'a>(tl: &'a Src, project: Option<&str>) -> Vec<&'a Map<String, Value>> {
    tl.rows
        .values()
        .filter(|row| {
            let of = py_text(row.get("project")).trim().to_string();
            project.is_none_or(|p| (!of.is_empty()).then_some(of.as_str()) == Some(p))
        })
        .collect()
}

fn measure(decl: &Decl, s: &BTreeMap<&'static str, Src>, binds: &Binds, now: f64) -> Got {
    match decl.key.as_str() {
        "main_reds" => {
            let t = &s["trunk_ci"];
            match (&t.sha, t.state) {
                (Some(sha), Some(state)) if !(state == "RED" && t.failing == 0.0) => {
                    got(Some(t.failing), format!("sha={} state={state}", head(sha, 12)))
                }
                _ => got(None, format!("unjudged: state={} why={}", t.state.unwrap_or("None"), t.unread.as_deref().unwrap_or("None"))),
            }
        }
        "land_to_verdict_minutes" => {
            let (t, g) = (&s["trunk_ci"], &s["trunk_git"]);
            let (Some(sha), Some(at), true) = (&t.sha, t.at, t.judged) else {
                return got(None, "no verdict on main");
            };
            let Some(i) = g.reflog.iter().rposition(|(r, _)| r == sha) else {
                return got(None, format!("judged sha={} is not in the origin/main reflog", head(sha, 12)));
            };
            let took = (at - g.reflog[i].1) / 60.0;
            let waited = if i > 0 { (now - g.reflog[i - 1].1) / 60.0 } else { 0.0 };
            got(Some(took.max(waited)), format!("sha={} verdict_after={:.0}m", head(sha, 12), took))
        }
        "open_fleet_rows" => {
            let tl = &s["task_list"];
            if let Some(why) = &tl.unread {
                return got(None, format!("task ledger unread: {why}"));
            }
            let project = match own_project(binds).map(|key| task_project(&binds.global_dir, &key)).transpose() {
                Ok(project) => project,
                Err(why) => return got(None, why),
            };
            let rows = project_rows(tl, project.as_deref());
            if rows.is_empty() {
                return got(None, "empty list, so not trusted as a zero");
            }
            let open = rows.iter().filter(|r| row_status(r).is_some_and(|st| OPEN_STATUSES.contains(&st))).count();
            got(Some(open as f64), format!("open={open} of {} rows", rows.len()))
        }
        "new_non_owner_rows_24h" => {
            let tl = &s["task_list"];
            if let Some(why) = &tl.unread {
                return got(None, format!("task ledger unread: {why}"));
            }
            let project = match own_project(binds).map(|key| task_project(&binds.global_dir, &key)).transpose() {
                Ok(project) => project,
                Err(why) => return got(None, why),
            };
            let rows = project_rows(tl, project.as_deref());
            if rows.is_empty() {
                return got(None, "empty list");
            }
            let new: Vec<_> = rows.iter().filter(|r| r.get("ts").and_then(Value::as_f64).is_some_and(|ts| now - ts < DAY)).collect();
            let other = new.iter().filter(|r| r.get("origin").and_then(Value::as_str) != Some("owner")).count();
            got(Some(other as f64), format!("of {} filed", new.len()))
        }
        "task_list_seconds" => {
            let tl = &s["task_list"];
            match &tl.unread {
                Some(why) => got(None, format!("task ledger unread: {why}")),
                None => got(tl.elapsed_s, "wall at the in-process read"),
            }
        }
        "lanes_running" => {
            let b = &s["capacity_board"];
            if let Some(why) = &b.unread {
                return got(None, format!("lanes unread: {why}"));
            }
            let project = decl.project.as_deref().map(str::to_owned).or_else(|| own_project(binds));
            let lanes = b.board.as_ref().and_then(|bd| bd.get("projects")).and_then(|p| project.as_deref().and_then(|name| p.get(name)));
            let lanes = lanes.and_then(|g| g.get("lanes"));
            let running = lanes.and_then(|l| l.get("running")).and_then(Value::as_f64);
            let target = lanes.as_ref().and_then(|l| l.get("target")).filter(|t| truthy(t)).cloned();
            // A lanes fold that says it is unread is UNKNOWN, whatever its running count says.
            // A lanes fold that says it is unread is UNKNOWN, whatever its running count says.
            let lanes = lanes.filter(|l| l.is_object() && target.as_ref().is_some_and(truthy) && !l.get("unread").is_some_and(truthy));
            match (lanes, running, target) {
                (Some(_), Some(running), Some(target)) => Got {
                    value: Some(running),
                    detail: format!("target={}", py_text(Some(&target))),
                    target: Some(target),
                },
                _ => got(None, format!("lanes unread: {}", lanes.map(Value::to_string).unwrap_or_else(|| "None".into()))),
            }
        }
        "lands_24h" => {
            let g = &s["trunk_git"];
            match g.day_updates {
                None => got(None, "origin/main reflog has no readable observations"),
                Some(n) => got(Some(n as f64), format!("tip={}", head(g.tip.as_deref().unwrap_or("None"), 12))),
            }
        }
        "landed_rows_still_open" => {
            let tw = &s["task_work"];
            got(None, tw.unread.clone().unwrap_or_else(|| "no composed work-state join".into()))
        }
        "owner_repeats_today" => {
            let tl = &s["task_list"];
            if let Some(why) = &tl.unread {
                return got(None, format!("task ledger unread: {why}"));
            }
            let rows = project_rows(tl, decl.project.as_deref());
            if rows.is_empty() {
                return got(None, "empty list");
            }
            // An unreadable date is UNKNOWN, never "": an empty day key would silently sum nothing and
            // read a confident zero on a broken clock.
            let Some(today) = day_of(now)
            else {
                return got(None, format!("no UTC day for now={now}"));
            };
            let n: u64 = rows
                .iter()
                .filter_map(|r| r.get("reask_days"))
                .filter_map(Value::as_object)
                .filter_map(|days| days.get(today.as_str()))
                .filter_map(Value::as_u64)
                .sum();
            match &s["second_time"].unread_words {
                None => got(Some(n as f64), format!("said before, today (UTC) = {n}")),
                Some(why) if n == 0 => got(None, format!("unread: {why}")),
                Some(why) => got(Some(n as f64), format!("said before, today (UTC) = at least {n}; unread: {why}")),
            }
        }
        other => got(None, format!("no measure named {other}")),
    }
}

fn identity(decl: &Decl) -> Value {
    json!({
        "key": decl.key, "row": decl.row, "project": decl.project, "repo": decl.repo, "target": decl.target,
        "better": decl.better, "sources": decl.sources,
    })
}

fn status_of(decl: &Decl, value: Option<f64>, target: &Value) -> &'static str {
    let (Some(value), Some(target)) = (value, target.as_f64()) else { return ST_UNKNOWN };
    let gap = if decl.better == "down" { value - target } else { target - value };
    if gap > 0.0 { ST_OFF } else { ST_ON }
}

fn trim(history: Vec<Value>, now: f64) -> Vec<Value> {
    let tail: Vec<Value> = history.into_iter().filter(|h| h.get("at").and_then(Value::as_f64).is_some_and(|at| now - at <= HISTORY_AGE_S)).collect();
    let from = tail.len().saturating_sub(HISTORY_KEPT);
    tail[from..].to_vec()
}

/// The published snapshot's path.
pub fn state_path(state_root: &Path) -> PathBuf {
    let path = state_root.join(STATE_FILE);
    std::path::absolute(&path).unwrap_or(path)
}

pub fn load_state(path: &Path) -> Result<Value, String> {
    let bytes = match fleetd_infra::fs::read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err("no refresh has published yet (fab score refresh)".into()),
        Err(e) => return Err(format!("{} unreadable ({e})", path.display())),
    };
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("{} unreadable ({e})", path.display()))?;
    if doc.get("schema").and_then(Value::as_i64) != Some(SCHEMA) || !doc.get("metrics").is_some_and(Value::is_object) {
        return Err(format!("{} is not a score snapshot", path.display()));
    }
    Ok(doc)
}

fn write_state(path: &Path, doc: &Value) -> Result<(), String> {
    let dir = path.parent().unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("score state lock unavailable ({}: the state path is a link)", path.display()));
    }
    let mut lock = path.as_os_str().to_owned();
    lock.push(".lock");
    let _held = fleetd_infra::fs::LockGuard::exclusive_until(Path::new(&lock), Instant::now() + LOCK_WAIT, Duration::from_millis(5))
        .map_err(|e| format!("score state lock unavailable ({}: {e})", path.display()))?;
    let bytes = fleetd_infra::pyjson::dumps_value(doc, Some(1), true) + "\n";
    fleetd_infra::fs::replace_atomic(path, bytes.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("{}: {e}", path.display()))
}

pub fn refresh(binds: &Binds, setting: Setting, now: f64) -> Result<(Value, Vec<String>), String> {
    let (decls, errors) = metrics(setting);
    let (mut sources, mut order) = (BTreeMap::new(), Vec::new());
    for decl in &decls {
        for name in &decl.sources {
            read_source(name, binds, &decls, now, &mut sources, &mut order);
        }
    }
    let path = state_path(&binds.state_root);
    let prev = load_state(&path).ok();
    let prev_metrics = prev.as_ref().and_then(|p| p.get("metrics")).and_then(Value::as_object).cloned().unwrap_or_default();
    let (mut metrics, mut transitions) = (Map::new(), Vec::new());
    for decl in &decls {
        let blind = decl.sources.iter().find_map(|s| sources[s].unread.as_ref().map(|why| (s, why)));
        let got = match blind {
            Some((name, why)) => got(None, format!("source {name} unread: {why}")),
            None => measure(decl, &sources, binds, now),
        };
        let value = got.value.filter(|v| v.is_finite());
        let target = got.target.clone().unwrap_or_else(|| decl.target.clone());
        let status = status_of(decl, value, &target);
        let ident = identity(decl);
        let old = prev_metrics.get(&decl.key).filter(|o| o.get("identity") == Some(&ident));
        let mut history: Vec<Value> = old.and_then(|o| o.get("history")).and_then(Value::as_array).cloned().unwrap_or_default();
        history.push(json!({"at": now, "value": value, "status": status, "target": target}));
        let history = trim(history, now);
        let detail = head(&got.detail.split_whitespace().collect::<Vec<_>>().join(" "), 200);
        let reading = json!({
            "value": value, "observed_at": now, "target": target, "status": status,
            "provenance": format!("refresh sources=[{}]", decl.sources.join(",")), "detail": detail,
        });
        if let Some(prior) = old.and_then(|o| o.get("latest")).and_then(|l| l.get("status")).filter(|p| !p.is_null()) {
            if prior != &json!(status) {
                transitions.push(json!({"key": decl.key, "row": decl.row, "from": prior, "to": status, "at": now}));
            }
        }
        metrics.insert(decl.key.clone(), json!({"row": decl.row, "latest": reading, "identity": ident, "history": history}));
    }
    let old = prev.as_ref().map_or(Value::Null, |p| p["costs"].clone());
    let costs = binds.cost.as_ref().and_then(|sources| costs(sources, &binds.global_dir, &old, setting, now)).unwrap_or(old);
    let mut doc = json!({
        "schema": SCHEMA, "refreshed_at": now, "sources_read": order, "metrics": metrics, "transitions": transitions,
    });
    if costs.is_object() {
        doc["costs"] = costs;
    }
    write_state(&path, &doc)?;
    Ok((doc, errors))
}

/// The costs read again after `old`, or None when `old` still stands ([`crate::work_cost::pass`]).
fn costs(sources: &crate::work_cost::Sources, global_dir: &Path, old: &Value, setting: Setting, now: f64) -> Option<Value> {
    let live = crate::work_cost::Live { sources, global_dir, speeds: &old["speeds"] };
    let dials = crate::work_cost::Dials::of(setting);
    crate::work_cost::pass(old, &dials, now, &mut |from, to| live.facts(&dials, from, to, now))
}

/// `doc`, a snapshot fleetd has just published at the hourly tick's asking, with what a landed change costs read by the tick
/// and published again: fleetd binds no `cost` ([`Binds::cost`]), so without this the last reading would stand for good.
pub fn publish_costs(binds: &Binds, mut doc: Value, setting: Setting, now: f64) -> Result<Value, String> {
    if let Some(read) = binds.cost.as_ref().and_then(|sources| costs(sources, &binds.global_dir, &doc["costs"], setting, now)) {
        doc["costs"] = read;
        write_state(&state_path(&binds.state_root), &doc)?;
    }
    Ok(doc)
}

pub fn blind(doc: &Value) -> bool {
    !doc.get("metrics")
        .and_then(Value::as_object)
        .is_some_and(|m| m.values().any(|slot| slot["latest"]["status"] != json!(ST_UNKNOWN)))
}

fn fmt_g(f: f64) -> String {
    if !f.is_finite() {
        return fleetd_infra::pyjson::float_repr(f);
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0".into() } else { "0".into() };
    }
    if f.abs() < 1_000_000.0 && f.fract() == 0.0 {
        return (f as i64).to_string();
    }
    let exp = format!("{f:.5e}");
    let Some((mant, exp_part)) = exp.split_once('e') else {
        return exp;
    };
    let mant = if mant.contains('.') {
        mant.trim_end_matches('0').trim_end_matches('.')
    } else {
        mant
    };
    let exp_num: i32 = exp_part.parse().unwrap_or(0);
    format!("{mant}e{exp_num:+03}")
}

fn fmt_val(v: &Value) -> String {
    match v {
        Value::Null => "?".into(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                fmt_g(i as f64)
            } else if let Some(u) = n.as_u64() {
                fmt_g(u as f64)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && f.fract() != 0.0 {
                    format!("{f:.1}")
                } else {
                    fmt_g(f)
                }
            } else {
                n.to_string()
            }
        }
        other => py_text(Some(other)),
    }
}

pub fn score_lines(doc: &Value) -> Vec<String> {
    let mut out = vec!["  metric                     value   target   status      detail".to_owned()];
    let Some(metrics) = doc.get("metrics").and_then(Value::as_object) else {
        return out;
    };
    for (key, slot) in metrics {
        let latest = slot.get("latest");
        let val_str = match latest.and_then(|l| l.get("value")).filter(|v| !v.is_null()) {
            Some(v) => fmt_val(v),
            None => "UNKNOWN".to_owned(),
        };
        let tgt_str = match latest.and_then(|l| l.get("target")) {
            Some(Value::String(s)) if s == "live" => "live".to_owned(),
            Some(v) => fmt_val(v),
            None => "?".to_owned(),
        };
        let status = latest
            .and_then(|l| l.get("status"))
            .and_then(Value::as_str)
            .unwrap_or(ST_UNKNOWN);
        let detail = head(
            &latest
                .and_then(|l| l.get("detail"))
                .map(|d| py_text(Some(d)))
                .unwrap_or_default(),
            40,
        );
        out.push(format!("  {key:<26} {val_str:<7} {tgt_str:<8} {status:<11} {detail}"));
    }
    out.extend(crate::work_cost::lines(&doc["costs"]));
    out
}

fn asks_help(args: &[&str]) -> bool {
    args.iter().any(|a| matches!(*a, "-h" | "--help" | "help"))
}

pub fn serve(binds: &Binds, args: &[&str], setting: Setting, now: f64) -> fleetd_infra::duty::CliAnswer {
    use fleetd_infra::duty::CliAnswer;
    if asks_help(args) {
        return CliAnswer::out(0, USAGE.split('\n').map(str::to_owned).collect());
    }
    if let Some(bad) = args.iter().find(|a| !matches!(**a, "refresh" | "--json")) {
        return CliAnswer {
            lines: Vec::new(),
            notes: vec![format!("fab score: unknown word {}", fleetd_infra::text::repr(bad)), USAGE.to_owned()],
            rc: 2,
        };
    }
    let as_json = args.contains(&"--json");
    if args.contains(&"refresh") {
        return match refresh(binds, setting, now) {
            Ok((doc, errors)) => {
                let lines = if as_json {
                    vec![fleetd_infra::pyjson::dumps_value(&doc, Some(1), true)]
                } else {
                    score_lines(&doc)
                };
                CliAnswer {
                    lines,
                    notes: errors,
                    rc: if blind(&doc) { NO_READING_RC } else { 0 },
                }
            }
            Err(why) => CliAnswer::refuse(1, format!("fab score: {why}")),
        };
    }
    let path = state_path(&binds.state_root);
    let doc = match load_state(&path) {
        Ok(doc) => doc,
        Err(why) => return CliAnswer::refuse(1, format!("fab score: {why}")),
    };
    let (_decls, errors) = metrics(setting);
    let lines = if as_json {
        vec![fleetd_infra::pyjson::dumps_value(&doc, Some(1), true)]
    } else {
        score_lines(&doc)
    };
    CliAnswer { lines, notes: errors, rc: 0 }
}

/// Shared reader for the resident's task fold (`fleetd-tasks` union rows).
pub type TasksReader = Arc<dyn Fn() -> Result<TaskRows, String> + Send + Sync>;
/// Shared reader of the verdicts on main.
pub type VerdictsReader = Arc<dyn Fn() -> Result<Vec<Value>, String> + Send + Sync>;
/// Shared reader for fab settings (`scoreboard.*`).
pub type SettingReader = Arc<dyn Fn(&str) -> Option<Value> + Send + Sync>;

pub struct Score {
    global: PathBuf,
    state_root: PathBuf,
    own_root: Option<PathBuf>,
    read_tasks: Option<TasksReader>,
    verdicts: Option<VerdictsReader>,
    setting: Option<SettingReader>,
    shipped_fab: OnceLock<fleetd_store::settings::catalog::Catalog>,
}

impl Score {
    pub fn new(global: &Path, state_root: &Path) -> Self {
        Self {
            global: global.to_path_buf(),
            state_root: state_root.to_path_buf(),
            own_root: None,
            read_tasks: None,
            verdicts: None,
            setting: None,
            shipped_fab: OnceLock::new(),
        }
    }

    pub fn with_tasks(mut self, read_tasks: TasksReader) -> Self {
        self.read_tasks = Some(read_tasks);
        self
    }

    pub fn with_verdicts(mut self, verdicts: VerdictsReader) -> Self {
        self.verdicts = Some(verdicts);
        self
    }

    pub fn with_setting(mut self, setting: SettingReader) -> Self {
        self.setting = Some(setting);
        self
    }

    /// Bind the fleet's own working copy (the checkout whose main is measured): the register names the project it
    /// serves by its current word, so a metric's project follows a rename through it instead of a fixed word.
    pub fn with_own_root(mut self, own_root: Option<PathBuf>) -> Self {
        self.own_root = own_root;
        self
    }
}

fn words_write(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    if words.first().map(String::as_str) != Some("score") {
        return false;
    }
    let tail: Vec<&str> = words[1..].iter().map(String::as_str).collect();
    !asks_help(&tail) && tail.contains(&"refresh")
}

impl fleetd_infra::duty::Duty for Score {
    fn number(&self) -> u8 {
        14
    }
    fn ops(&self) -> &[&'static str] {
        &[]
    }
    fn verbs(&self) -> &[&'static str] {
        &["score"]
    }
    fn writes(&self, op: &str) -> Option<fleetd_infra::duty::Writes> {
        (op == fleetd_infra::duty::WORDS_OP).then_some(words_write as fleetd_infra::duty::Writes)
    }
    fn call(&self, call: &fleetd_infra::duty::Call<'_>) -> Result<Value, fleetd_infra::duty::Refusal> {
        if call.caller.is_none() {
            return Err(fleetd_infra::duty::Refusal::new("authentication_required"));
        }
        let words = call.words();
        if call.op != fleetd_infra::duty::WORDS_OP || words.first().map(String::as_str) != Some("score") {
            return Err(fleetd_infra::duty::Refusal::new("unsupported_operation"));
        }
        let args: Vec<&str> = words[1..].iter().map(String::as_str).collect();
        let now = fleetd_infra::time::UtcTimestamp::now()
            .map(fleetd_infra::time::UtcTimestamp::as_unix_f64)
            .unwrap_or(0.0);
        let tasks_closure = self.read_tasks.as_ref().map(|f| move || f());
        let verdicts_closure = self.verdicts.as_ref().map(|f| move || f());
        let binds = Binds {
            state_root: self.state_root.clone(),
            global_dir: self.global.clone(),
            own_root: self.own_root.clone(),
            read_tasks: tasks_closure.as_ref().map(|f| f as &dyn Fn() -> Result<TaskRows, String>),
            verdicts: verdicts_closure.as_ref().map(|f| f as &dyn Fn() -> Result<Vec<Value>, String>),
            board_read: None,
            cost: None,
        };
        let setting = |key: &str| -> Option<Value> {
            if let Some(reader) = &self.setting {
                reader(key)
            } else {
                self.shipped_fab
                    .get_or_init(fleetd_store::settings::catalog::Catalog::shipped_fab)
                    .default_of(key)
                    .map(fleetd_store::settings::val::to_serde)
            }
        };
        Ok(serve(&binds, &args, &setting, now).to_value())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serve_formats_table_handles_help_errors_and_blind_rc() {
        let dir = std::env::temp_dir().join(format!("fleet-score-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let binds = Binds {
            state_root: dir.clone(),
            global_dir: dir.clone(),
            own_root: None,
            read_tasks: None,
            verdicts: None,
            board_read: None,
            cost: None,
        };
        let no_settings = |_: &str| None;

        let help = serve(&binds, &["--help"], &no_settings, 1_700_000_000.0);
        assert_eq!(help.rc, 0);
        assert_eq!(help.lines[0], "usage: fab score [refresh] [--json]");

        let bad = serve(&binds, &["nope"], &no_settings, 1_700_000_000.0);
        assert_eq!(bad.rc, 2);
        assert_eq!(bad.notes[0], "fab score: unknown word 'nope'");

        let missing = serve(&binds, &[], &no_settings, 1_700_000_000.0);
        assert_eq!(missing.rc, 1);
        assert_eq!(missing.notes[0], "fab score: no refresh has published yet (fab score refresh)");

        let blind_ans = serve(&binds, &["refresh", "--json"], &no_settings, 1_700_000_000.0);
        assert_eq!(blind_ans.rc, NO_READING_RC);

        let table = serve(&binds, &[], &no_settings, 1_700_000_001.0);
        assert_eq!(table.rc, 0);
        assert_eq!(table.lines[0], "  metric                     value   target   status      detail");
        assert_eq!(table.lines.len(), 10);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scratch(label: &str) -> PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fleet-score-{label}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fleet_decl(project: &str) -> Decl {
        Decl {
            key: "lands_24h".into(),
            row: "fleet/443".into(),
            target: json!(960),
            better: "up".into(),
            project: Some(project.into()),
            repo: None,
            sources: vec!["trunk_git"],
        }
    }

    fn binds_at(dir: &Path) -> Binds<'static> {
        Binds {
            state_root: dir.to_path_buf(),
            global_dir: dir.to_path_buf(),
            own_root: None,
            read_tasks: None,
            verdicts: None,
            board_read: None,
            cost: None,
        }
    }

    #[test]
    fn project_repo_resolves_exact_key_then_unique_path_basename() {
        let dir = scratch("project-repo");
        let binds = binds_at(&dir);
        let fleet = fleet_decl("fleet");
        let other = fleet_decl("other");

        // Alias registry key whose path basename is `fleet` resolves when exact `projects.fleet` is absent;
        // an archive entry whose basename differs is never matched.
        let alias_reg = json!({
            "projects": {
                "fleet-trunk": {"path": "/srv/fleet"},
                "fleet-archive": {"path": "/srv/fleet-archive"}
            }
        });
        std::fs::write(dir.join("registry.json"), alias_reg.to_string()).unwrap();
        assert_eq!(project_repo(&binds, &[&fleet]).unwrap(), "/srv/fleet");
        assert_eq!(task_project(&dir, "fleet-trunk").unwrap(), "fleet-trunk", "no team: the registered name");
        std::fs::write(dir.join("registry-authored.json"), json!({"projects": {"fleet-trunk": {"path": "/srv/fleet",
            "team": {"v": 1, "members": [{"seat": "boss", "family": "anthropic", "role": "lead"}]}}}}).to_string()).unwrap();
        assert!(task_project(&dir, "fleet-trunk").is_err(), "a lead with no record is unknown");
        std::fs::create_dir_all(dir.join("fleetd-front/seats")).unwrap();
        std::fs::write(dir.join("fleetd-front/seats/boss.json"), r#"{"project": "team-new-name"}"#).unwrap();
        assert_eq!(task_project(&dir, "fleet-trunk").unwrap(), "team-new-name");
        assert_eq!(
            project_repo(&binds, &[&other]).unwrap_err(),
            "project other names no repo path"
        );

        // Exact `projects.fleet` wins over any basename-matched alias.
        let exact_reg = json!({
            "projects": {
                "fleet": {"path": "/srv/primary/fleet"},
                "fleet-trunk": {"path": "/srv/fleet"}
            }
        });
        std::fs::write(dir.join("registry.json"), exact_reg.to_string()).unwrap();
        assert_eq!(project_repo(&binds, &[&fleet]).unwrap(), "/srv/primary/fleet");

        // Ambiguous basename matches fail closed.
        let ambiguous_reg = json!({
            "projects": {
                "fleet-a": {"path": "/srv/a/fleet"},
                "fleet-b": {"path": "/srv/b/fleet"}
            }
        });
        std::fs::write(dir.join("registry.json"), ambiguous_reg.to_string()).unwrap();
        assert_eq!(
            project_repo(&binds, &[&fleet]).unwrap_err(),
            "project fleet names no repo path"
        );

        // Archive-only registry: never falls back to a mismatched basename.
        let archive_only = json!({
            "projects": {
                "fleet-archive": {"path": "/srv/fleet-archive"}
            }
        });
        std::fs::write(dir.join("registry.json"), archive_only.to_string()).unwrap();
        assert_eq!(
            project_repo(&binds, &[&fleet]).unwrap_err(),
            "project fleet names no repo path"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_projects_fails_closed_on_corrupt_or_symlink_dir() {
        let dir = scratch("regfail");
        let binds = binds_at(&dir);
        let fleet = fleet_decl("fleet");

        // Absent registry keeps the exact missing-repo message.
        assert_eq!(
            project_repo(&binds, &[&fleet]).unwrap_err(),
            "project fleet names no repo path"
        );

        // Corrupt JSON must not collapse to "names no repo path".
        std::fs::write(dir.join("registry.json"), b"{not json").unwrap();
        let corrupt = project_repo(&binds, &[&fleet]).unwrap_err();
        assert!(corrupt.starts_with("registry.json unreadable"), "{corrupt}");

        // Object missing `projects` fails closed.
        std::fs::write(dir.join("registry.json"), json!({"schema": 1}).to_string()).unwrap();
        assert_eq!(
            project_repo(&binds, &[&fleet]).unwrap_err(),
            "registry.json has no projects object"
        );

        // Symlink to directory fails closed via shared_target.
        let subdir = dir.join("subdir");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::remove_file(dir.join("registry.json")).unwrap();
        std::os::unix::fs::symlink(&subdir, dir.join("registry.json")).unwrap();
        let dirlink = project_repo(&binds, &[&fleet]).unwrap_err();
        assert!(dirlink.starts_with("registry.json unreadable"), "{dirlink}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refresh_reads_trunk_git_and_disables_repo_fsmonitor() {
        let dir = scratch("trunk-git");
        let repo = dir.join("fleet");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| -> String {
            let ran = std::process::Command::new("git")
                .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"])
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                ran.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&ran.stderr)
            );
            String::from_utf8_lossy(&ran.stdout).trim().to_string()
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let one = run_git(&["rev-parse", "HEAD"]);
        run_git(&["update-ref", "--create-reflog", "-m", "fetch", "refs/remotes/origin/main", &one]);
        run_git(&["commit", "-q", "--allow-empty", "-m", "two"]);
        let two = run_git(&["rev-parse", "HEAD"]);
        run_git(&["update-ref", "--create-reflog", "-m", "fetch", "refs/remotes/origin/main", &two]);
        let marker = dir.join("fsmonitor-pwned");
        let hostile = format!("touch {}", marker.display());
        run_git(&["config", "core.fsmonitor", &hostile]);
        run_git(&["config", "core.hooksPath", "/tmp/hostile-hooks"]);

        // Verify git() overrides repo-local core.fsmonitor and core.hooksPath.
        let repo_str = repo.to_string_lossy().into_owned();
        assert_eq!(git(&repo_str, &["config", "--get", "core.fsmonitor"]).unwrap().trim(), "false");
        assert_eq!(git(&repo_str, &["config", "--get", "core.hooksPath"]).unwrap().trim(), "/dev/null");
        assert!(!marker.exists(), "hostile core.fsmonitor must not execute");

        // Alias-keyed registry whose path basename is `fleet`: `refresh` reads `lands_24h` live.
        let reg = json!({
            "projects": {
                "fleet-trunk": {"path": repo_str}
            }
        });
        std::fs::write(dir.join("registry.json"), reg.to_string()).unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let mut binds = binds_at(&dir);
        binds.own_root = Some(repo.clone());
        let no_settings = |_: &str| None;
        let (doc, errors) = refresh(&binds, &no_settings, now).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        let lands = &doc["metrics"]["lands_24h"]["latest"];
        assert_eq!(lands["value"].as_f64(), Some(2.0), "{doc}");
        assert_eq!(lands["status"], json!(ST_OFF), "{doc}");
        assert_eq!(lands["detail"], json!(format!("tip={}", &two[..12])), "{doc}");
        assert!(!marker.exists(), "hostile core.fsmonitor must not execute during refresh");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn owner_repeats_today_sums_only_the_current_utc_day_buckets() {
        let now = 1_777_000_000.0;
        let binds = binds_at(&scratch("owner-repeats"));
        let day_of = |at: f64| {
            fleetd_infra::time::UtcTimestamp::from_unix_parts(at.floor() as i64, 0)
                .unwrap()
                .format_utc_date()
        };
        let today = day_of(now);
        let yesterday = day_of(now - DAY);
        let decl = Decl {
            key: "owner_repeats_today".into(),
            row: "fleet/446".into(),
            target: json!(0),
            better: "down".into(),
            project: None,
            repo: None,
            sources: vec!["task_list", "second_time"],
        };
        let bucket_row = |days: &[(&str, u64)]| {
            let mut buckets = Map::new();
            for (day, n) in days {
                buckets.insert((*day).to_owned(), json!(*n));
            }
            let mut row = Map::new();
            row.insert("reask_days".to_owned(), Value::Object(buckets));
            row
        };
        let mut rows: TaskRows = BTreeMap::new();
        rows.insert("task/a".into(), bucket_row(&[(today.as_str(), 2), (yesterday.as_str(), 5)]));
        rows.insert("task/b".into(), bucket_row(&[(yesterday.as_str(), 3)]));
        rows.insert("task/c".into(), Map::from_iter([("title".to_owned(), json!("no buckets"))]));
        rows.insert("task/d".into(), bucket_row(&[(today.as_str(), 0)]));
        // A non-numeric bucket value is ignored, never read as a count.
        if let Some(buckets) = rows.get_mut("task/d").and_then(|r| r.get_mut("reask_days")).and_then(Value::as_object_mut) {
            buckets.insert(today.clone(), json!("junk"));
        }
        // A row carrying a day bucket under another key is not today's: only the exact UTC day counts.
        let mut other = Map::new();
        other.insert("reask_days".to_owned(), json!({"1999-01-01": 7}));
        rows.insert("task/e".into(), other);
        // A `reask_days` that is not an object is skipped, never read as a count.
        rows.insert("task/f".into(), Map::from_iter([("reask_days".to_owned(), json!([1, 2]))]));
        let mut sources = BTreeMap::new();
        sources.insert("task_list", Src { rows, ..Src::default() });
        sources.insert("second_time", Src::default());
        let got = measure(&decl, &sources, &binds, now);
        assert_eq!(got.value, Some(2.0), "{}", got.detail);
        assert!(got.detail.contains("UTC"), "{}", got.detail);

        // The model left some of his messages unread: a count is the least it can be, and a 0 is no reading at all.
        let blind_reader = || Src { unread_words: Some("no route answered".into()), ..Src::default() };
        sources.insert("second_time", blind_reader());
        let got = measure(&decl, &sources, &binds, now);
        assert_eq!(got.value, Some(2.0));
        assert!(got.detail.contains("at least 2") && got.detail.contains("no route answered"), "{}", got.detail);
        let quiet = Map::from_iter([("title".to_owned(), json!("nothing said"))]);
        sources.insert("task_list", Src { rows: BTreeMap::from_iter([("task/a".to_owned(), quiet)]), ..Src::default() });
        let got = measure(&decl, &sources, &binds, now);
        assert_eq!(got.value, None, "unread is never 0: {}", got.detail);
        assert!(got.detail.starts_with("unread: "), "{}", got.detail);
        sources.insert("second_time", Src::default());
        assert_eq!(measure(&decl, &sources, &binds, now).value, Some(0.0), "every message read and none said it: a true 0");

        // A `now` no UTC calendar names (outside years 0001-9999) is UNKNOWN, never summed under an
        // empty day key: with the empty key, a bucket stored under "" would read as a confident count.
        let mut odd = BTreeMap::new();
        let mut weird = Map::new();
        weird.insert("reask_days".to_owned(), json!({"": 4}));
        odd.insert("task_list", Src { rows: BTreeMap::from_iter([("task/g".to_owned(), weird)]), ..Src::default() });
        assert_eq!(measure(&decl, &odd, &binds, 1e18).value, None, "an unreadable day is UNKNOWN");

        // An unread ledger and an empty row set both read UNKNOWN, never a zero.
        let mut blind = BTreeMap::new();
        blind.insert("task_list", unread("ledger torn"));
        assert_eq!(measure(&decl, &blind, &binds, now).value, None);
        let mut empty = BTreeMap::new();
        empty.insert("task_list", Src::default());
        assert_eq!(measure(&decl, &empty, &binds, now).value, None);
    }

    #[test]
    fn open_fleet_rows_counts_a_native_state_row() {
        let now = 1_777_000_000.0;
        let dir = scratch("native-state");
        let binds = binds_at(&dir);
        let decl = Decl {
            key: "open_fleet_rows".into(),
            row: "fleet/446".into(),
            target: json!(60),
            better: "down".into(),
            project: None,
            repo: None,
            sources: vec!["task_list"],
        };
        let mut rows: TaskRows = BTreeMap::new();
        // A native row: `state` open, no `status`.
        rows.insert("task/1".into(), Map::from_iter([("state".to_owned(), json!("open"))]));
        // A native row: `state` active reads in_progress, still open.
        rows.insert("task/2".into(), Map::from_iter([("state".to_owned(), json!("active"))]));
        // A native row: `state` done reads closed, not open.
        rows.insert("task/3".into(), Map::from_iter([("state".to_owned(), json!("done"))]));
        // A routed row: `status` open still counts.
        rows.insert("task/4".into(), Map::from_iter([("status".to_owned(), json!("open"))]));
        let mut sources = BTreeMap::new();
        sources.insert("task_list", Src { rows, ..Src::default() });
        let got = measure(&decl, &sources, &binds, now);
        assert_eq!(got.value, Some(3.0), "{}", got.detail);
        assert_eq!(got.detail, "open=3 of 4 rows", "{}", got.detail);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn own_project_follows_the_register_through_the_fleets_own_checkout() {
        let dir = scratch("own-project");
        let repo = dir.join("fleet-checkout");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let ran = std::process::Command::new("git")
                .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"])
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(ran.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&ran.stderr));
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        // The register names the project by its current word (`trunk`), pointing at the fleet's own checkout.
        let reg = json!({"projects": {"trunk": {"path": repo.to_string_lossy(), "kind": "git"}}});
        std::fs::write(dir.join("registry.json"), reg.to_string()).unwrap();
        let mut binds = binds_at(&dir);
        binds.own_root = Some(repo.clone());
        assert_eq!(own_project(&binds).as_deref(), Some("trunk"));
        // A rename: the register's word changes, the checkout does not; the project follows the word.
        let reg = json!({"projects": {"mainline": {"path": repo.to_string_lossy(), "kind": "git"}}});
        std::fs::write(dir.join("registry.json"), reg.to_string()).unwrap();
        assert_eq!(own_project(&binds).as_deref(), Some("mainline"));
        // No checkout bound: no project, and the metrics read under none.
        binds.own_root = None;
        assert_eq!(own_project(&binds), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lanes_running_reads_the_projects_lanes_the_same_way_the_board_is_read() {
        let dir = scratch("lanes-project");
        let repo = dir.join("fleet-checkout");
        let reg = json!({"projects": {"trunk": {"path": repo.to_string_lossy(), "kind": "git"}}});
        std::fs::write(dir.join("registry.json"), reg.to_string()).unwrap();
        let lanes = json!({"projects": {"trunk": {"lanes": {"running": 4.0, "target": 6}}}});
        let sources = BTreeMap::from_iter([("capacity_board", Src { board: Some(lanes), ..Src::default() })]);
        let decl = |project: Option<&str>| Decl {
            key: "lanes_running".into(),
            row: "fleet/449".into(),
            target: json!("live"),
            better: "up".into(),
            project: project.map(str::to_string),
            repo: None,
            sources: vec!["capacity_board"],
        };
        let now = 1_777_000_000.0;
        let mut binds = binds_at(&dir);
        binds.own_root = Some(repo);
        // No declared project: the register's word names the lanes the board read for.
        let got = measure(&decl(None), &sources, &binds, now);
        assert_eq!((got.value, got.target), (Some(4.0), Some(json!(6))), "{}", got.detail);
        // A declared project names lanes the register does not resolve.
        assert_eq!(measure(&decl(Some("other")), &sources, &binds, now).value, None);
        // A lanes fold saying it is unread is UNKNOWN even with a running count and a target: the old guard stays.
        let unread = json!({"projects": {"trunk": {"lanes": {"running": 4.0, "target": 6, "unread": true}}}});
        let unread_sources = BTreeMap::from_iter([("capacity_board", Src { board: Some(unread), ..Src::default() })]);
        let blind = measure(&decl(None), &unread_sources, &binds, now);
        assert_eq!(blind.value, None, "an unread lanes fold is not a good reading: {}", blind.detail);
        // The same fold without the mark still scores: the guard is the mark, not the shape of the fold.
        assert_eq!(measure(&decl(None), &sources, &binds, now).value, Some(4.0));
        // No checkout bound: no project, no lanes, never a fixed word.
        binds.own_root = None;
        assert_eq!(measure(&decl(None), &sources, &binds, now).value, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// goal/12: `trunk_git` is ONE source per refresh pass however many metrics declare it — `read_source`
    /// answers every declaring decl from the one `Src`, so the pass spends the two git reads (`rev-parse` +
    /// `log -g`) once, never 2 per decl. The shimmed-PATH child (the `elder` git-shim seam) counts the
    /// spawns: two declaring metrics on one repo log exactly those two reads.
    #[test]
    fn refresh_reads_trunk_git_once_however_many_metrics_declare_it() {
        const SHIM_LOG: &str = "SCORE_TRUNK_GIT_SHIM_LOG";
        if std::env::var_os(SHIM_LOG).is_none() {
            let base = scratch("trunk-git-shim");
            let real_git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
                .map(|p| p.join("git"))
                .find_map(|p| p.canonicalize().ok().filter(|p| p.is_file()))
                .unwrap();
            let log_path = base.join("git-argv.log");
            let shim = base.join("git");
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec '{}' \"$@\"\n",
                log_path.display(),
                real_git.display()
            );
            fleetd_infra::fs::replace_unsynced(
                &shim,
                script.as_bytes(),
                fleetd_infra::fs::ReplaceOptions { mode: 0o700 },
            )
            .unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "score::tests::refresh_reads_trunk_git_once_however_many_metrics_declare_it",
                ])
                .env(SHIM_LOG, &log_path)
                .env("PATH", &base)
                .output()
                .unwrap();
            let _ = std::fs::remove_dir_all(&base);
            let stdout = String::from_utf8_lossy(&child.stdout);
            let stderr = String::from_utf8_lossy(&child.stderr);
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{stdout}\n{stderr}"
            );
            return;
        }
        let log_path = PathBuf::from(std::env::var_os(SHIM_LOG).unwrap());
        let dir = scratch("trunk-git-shared");
        let repo = dir.join("fleet");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| -> String {
            let ran = std::process::Command::new("git")
                .args(["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"])
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(
                ran.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&ran.stderr)
            );
            String::from_utf8_lossy(&ran.stdout).trim().to_string()
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let one = run_git(&["rev-parse", "HEAD"]);
        run_git(&["update-ref", "--create-reflog", "-m", "fetch", "refs/remotes/origin/main", &one]);
        run_git(&["commit", "-q", "--allow-empty", "-m", "two"]);
        let two = run_git(&["rev-parse", "HEAD"]);
        run_git(&["update-ref", "--create-reflog", "-m", "fetch", "refs/remotes/origin/main", &two]);

        let mut binds = binds_at(&dir);
        binds.own_root = Some(repo);
        let no_settings = |_: &str| None;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        // The fixture's own git ran through the shim too: count only the refresh's spawns.
        std::fs::write(&log_path, "").unwrap();
        let (doc, errors) = refresh(&binds, &no_settings, now).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        // `lands_24h` and `land_to_verdict_minutes` both declare `trunk_git`; the snapshot names the
        // source once and the one `Src` answers both decls.
        let read: Vec<&str> = doc["sources_read"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(read.iter().filter(|s| **s == "trunk_git").count(), 1, "{doc}");
        assert_eq!(doc["metrics"]["lands_24h"]["latest"]["value"].as_f64(), Some(2.0), "{doc}");
        assert_eq!(
            doc["metrics"]["lands_24h"]["latest"]["detail"],
            json!(format!("tip={}", &two[..12])),
            "{doc}"
        );
        let logged = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 2, "two trunk_git decls share one resolution per pass: {logged}");
        assert!(lines.iter().any(|l| l.contains("rev-parse") && l.contains("origin/main")), "{logged}");
        assert!(
            lines.iter().any(|l| l.contains("log") && l.contains("-g") && l.contains("refs/remotes/origin/main")),
            "{logged}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
