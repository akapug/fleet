//! Every written file under `<global>/.state/` passes [`declared_path`] against [`writable_names`];
//! append-only journals (`superfan-outcomes.jsonl`, `superfan-heartbeat.jsonl`) seal with FLCHAIN2
//! under `<ledger>.lock` (`fleetd_infra::fs::chain`). Judge calls go over plain HTTP/1.1 to
//! `http://<superfan.router_host>:<superfan.router_port>/v1/messages` with no redirect following and
//! optional `x-api-key` resolved from `superfan.router_key_ref` (vault) or `superfan.router_key_seat`
//! (seat proxy `config.yaml`).

use crate::notify_cli::asks_help;
use crate::secrets_notify::fleet_settings;
use fleetd_infra::child::capped;
use fleetd_infra::fs::{chain, open_no_follow, read_regular};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub const SENDER: &str = "superfan";

const OUTCOMES: [&str; 3] = ["real", "noise", "dup"];
const DAY_S: f64 = 86_400.0;
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(5);

const USAGE: &str = "usage: fleet superfan run [--dry-run] [--only NAME[,NAME]]\n\
       fleet superfan status | selftest | stats [--json] | outcome <id> real|noise|dup [--note TEXT] | install\n  \
       one cheap watcher per component, anomaly-only; each post is answered with an outcome id";

const SETTING_KEYS: [&str; 26] = [
    "superfan.enabled",
    "superfan.components",
    "superfan.model",
    "superfan.provider",
    "superfan.router_host",
    "superfan.router_port",
    "superfan.router_key_ref",
    "superfan.router_key_seat",
    "superfan.answer_budget",
    "superfan.answer_bytes",
    "superfan.model_timeout_s",
    "superfan.window_s",
    "superfan.ledger_bytes",
    "superfan.fab_output_bytes",
    "superfan.fab_timeout_s",
    "superfan.stuck_queue_s",
    "superfan.noise_cap_per_day",
    "superfan.state_file",
    "superfan.outcomes_file",
    "superfan.heartbeat_file",
    "superfan.overlay_file",
    "land.meter.repo",
    "keeper_lag.repo",
    "land.red_minutes_cap_per_day",
    "forge.fab_cli",
    "chat.alerts_room",
];

#[derive(Clone, Debug)]
struct Settings {
    values: BTreeMap<String, Value>,
}

impl Settings {
    fn load(global: &Path) -> Self {
        let raw = fleet_settings(global, &SETTING_KEYS);
        let mut values = BTreeMap::new();
        for (k, v) in SETTING_KEYS.iter().zip(raw) {
            if let Some(val) = v {
                values.insert((*k).to_string(), val);
            }
        }
        Self { values }
    }

    fn bool(&self, key: &str, def: bool) -> bool {
        self.values.get(key).and_then(Value::as_bool).unwrap_or(def)
    }

    fn str(&self, key: &str, def: &str) -> String {
        self.values
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| def.to_string())
    }

    fn i64(&self, key: &str, def: i64) -> i64 {
        self.values
            .get(key)
            .and_then(|v| if v.is_boolean() { None } else { v.as_i64() })
            .unwrap_or(def)
    }

    fn f64(&self, key: &str, def: f64) -> f64 {
        self.values
            .get(key)
            .and_then(|v| if v.is_boolean() { None } else { v.as_f64() })
            .filter(|v| v.is_finite())
            .unwrap_or(def)
    }

    fn words(&self, key: &str, def: &[&str]) -> Vec<String> {
        match self.values.get(key).and_then(Value::as_array) {
            Some(arr) => arr.iter().filter_map(Value::as_str).map(str::to_string).collect(),
            None => def.iter().map(|s| (*s).to_string()).collect(),
        }
    }
}

#[derive(Clone, Debug)]
struct Entry {
    reader: String,
    baseline: String,
    control_digest: Value,
}

#[derive(Clone, Debug)]
struct Verdict {
    anomaly: bool,
    headline: String,
    evidence: Vec<String>,
}

/// One judge call: its answer's text, else why there is none.
type CallFn<'a> = Box<dyn FnMut(&str, &mut Vec<String>) -> Result<String, String> + 'a>;
type PostFn<'a> = Box<dyn FnMut(&str, &str) -> Result<(), String> + 'a>;
type SpawnFn<'a> = Box<dyn FnMut(&[String], u64, usize) -> Result<(i32, Vec<u8>), String> + 'a>;

/// Runtime seams for one superfan pass (injectable in tests; real host seams in `tick_main`).
struct Ctx<'a> {
    global: &'a Path,
    fab_home: Option<&'a Path>,
    land: &'a LandWatch,
    now: f64,
    notes: Vec<String>,
    call: CallFn<'a>,
    post: PostFn<'a>,
    spawn: SpawnFn<'a>,
}

impl<'a> Ctx<'a> {
    fn note(&mut self, msg: impl Into<String>) {
        self.notes.push(msg.into());
    }
}

fn shipped_registry() -> BTreeMap<String, Entry> {
    let mut reg = BTreeMap::new();
    reg.insert(
        "landfast/trunk".into(),
        Entry {
            reader: "landfast_trunk".into(),
            baseline: "The land meter is authoritative: a project is anomalous when its main's red minutes a day, over the \
                       last 24 h of keeper verdicts, exceed land.red_minutes_cap_per_day. The red minutes decide this \
                       deterministically; the model only words the known anomaly and cannot call it NORMAL. A window no \
                       verdict covers is UNKNOWN, never an all-clear. Land counts and stalled requests are supporting \
                       context, not a second verdict source."
                .into(),
            control_digest: json!({
                "component": "landfast/trunk", "control": true, "window_s": 21600, "read": true, "unknown": [],
                "stalls": {"total": 6, "in_window": 6, "states": ["REVIEW"], "ids": ["control-lr-1", "control-lr-2"]},
                "projects": [{"name": "control-project", "lands": {"count": 0, "newest": []},
                              "trunk": {"state": "RED", "source": "trunk-keeper", "red_minutes": 120,
                                        "red_min_per_day": 120.0, "cap": 60, "overdue": true}}]
            }),
        },
    );
    reg.insert(
        "fab hosts".into(),
        Entry {
            reader: "fab_hosts".into(),
            baseline: "A healthy census has every node UP and accepting, no job queued past superfan.stuck_queue_s, and no \
                       node blocked. Anomalous: a node DOWN, MAINT or blocked, a job waited past the stuck bound, or a node \
                       that admits nothing while work is queued. A census that did not read is UNKNOWN, never calm."
                .into(),
            control_digest: json!({
                "component": "fab hosts", "control": true, "window_s": 21600, "read": true, "unknown": [], "queued": 4,
                "nodes": [{"host": "control-node", "state": "UP", "free_cores": 0, "queued": 4,
                           "worst_wait_s": 14400, "blocked": "no free cores for 4 h"}],
                "stuck": [{"host": "control-node", "waited_s": 14400, "queued": 4}],
                "blocked": [{"host": "control-node", "why": "no free cores for 4 h"}]
            }),
        },
    );
    reg
}

fn entry_error(entry: &Entry) -> Option<String> {
    if !matches!(entry.reader.as_str(), "landfast_trunk" | "fab_hosts") {
        return Some(format!("reader {:?} is none of fab_hosts, landfast_trunk", entry.reader));
    }
    if entry.baseline.trim().is_empty() {
        return Some("a watcher names its written baseline".into());
    }
    if !entry.control_digest.is_object() {
        return Some("a watcher names a planted positive control digest".into());
    }
    None
}

fn load_registry(global: &Path, st: &Settings) -> (BTreeMap<String, Entry>, Vec<String>) {
    let mut entries = shipped_registry();
    let mut problems = Vec::new();
    let overlay = global.join(st.str("superfan.overlay_file", "superfan-overlay.json"));
    match read_regular(&overlay) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(doc) => {
                if let Some(watchers) = doc.get("watchers").and_then(Value::as_object) {
                    for (key, val) in watchers {
                        if val.is_null() {
                            entries.remove(key);
                        } else if let Some(obj) = val.as_object() {
                            let reader = obj.get("reader").and_then(Value::as_str).unwrap_or("").to_string();
                            let baseline = obj.get("baseline").and_then(Value::as_str).unwrap_or("").to_string();
                            let control_digest = obj
                                .get("control")
                                .and_then(|c| c.get("digest"))
                                .cloned()
                                .unwrap_or(Value::Null);
                            entries.insert(key.clone(), Entry { reader, baseline, control_digest });
                        } else {
                            problems.push(format!("overlay entry {key} is not an object"));
                        }
                    }
                }
            }
            Err(e) => problems.push(format!("overlay {} did not read: {e}", overlay.display())),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => problems.push(format!("overlay {} did not read: {e}", overlay.display())),
    }
    for (key, entry) in &entries {
        if let Some(why) = entry_error(entry) {
            problems.push(format!("{key}: {why}"));
        }
    }
    (entries, problems)
}

fn pick_components(entries: &BTreeMap<String, Entry>, st: &Settings) -> (Vec<String>, Vec<String>) {
    let mut out = Vec::new();
    let mut problems = Vec::new();
    for name in st.words("superfan.components", &["landfast/trunk", "fab hosts"]) {
        if entries.contains_key(&name) {
            out.push(name);
        } else {
            problems.push(format!("{name} is not a watcher this registry carries"));
        }
    }
    (out, problems)
}

// ------------------------------------------------------------------ paths & declared writes

fn state_dir(global: &Path) -> PathBuf {
    global.join(".state")
}

fn state_path(global: &Path, st: &Settings) -> PathBuf {
    state_dir(global).join(st.str("superfan.state_file", "superfan-state.json"))
}

fn outcomes_path(global: &Path, st: &Settings) -> PathBuf {
    state_dir(global).join(st.str("superfan.outcomes_file", "superfan-outcomes.jsonl"))
}

fn heartbeat_path(global: &Path, st: &Settings) -> PathBuf {
    state_dir(global).join(st.str("superfan.heartbeat_file", "superfan-heartbeat.jsonl"))
}

fn bare_name(key: &str, val: &str) -> Result<String, String> {
    let base = Path::new(val).file_name().and_then(|s| s.to_str()).unwrap_or("");
    if val != base || val.is_empty() || val == "." || val == ".." || val.contains('/') {
        return Err(format!("{key}={val:?} is not a bare file name: it names a file in the state dir, never a path"));
    }
    Ok(val.to_string())
}

fn writable_names(st: &Settings) -> Result<BTreeSet<String>, String> {
    let mut out = BTreeSet::new();
    let sf = bare_name("superfan.state_file", &st.str("superfan.state_file", "superfan-state.json"))?;
    let of = bare_name("superfan.outcomes_file", &st.str("superfan.outcomes_file", "superfan-outcomes.jsonl"))?;
    let hf = bare_name("superfan.heartbeat_file", &st.str("superfan.heartbeat_file", "superfan-heartbeat.jsonl"))?;
    out.insert(sf);
    for ledger in [of, hf] {
        out.insert(format!("{ledger}.chain"));
        out.insert(format!("{ledger}.lock"));
        out.insert(ledger);
    }
    Ok(out)
}

fn declared_path(global: &Path, path: &Path, st: &Settings) -> Result<(), String> {
    let allowed = writable_names(st)?;
    let expected_dir = state_dir(global);
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    if path.parent() != Some(expected_dir.as_path()) || !allowed.contains(name) {
        let names = allowed.into_iter().collect::<Vec<_>>().join(", ");
        return Err(format!("{name:?} is not a file {SENDER} writes (declared: {names})"));
    }
    Ok(())
}

fn append_journal(global: &Path, path: &Path, row: &Value, st: &Settings) -> Result<(), String> {
    declared_path(global, path, st)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut line = fleetd_infra::json::encode(row).map_err(|e| e.to_string())?;
    line.push(b'\n');
    let _guard = chain::lock(path, Instant::now() + LOCK_WAIT, LOCK_POLL).map_err(|e| e.to_string())?;
    chain::append_bytes(path, &mut None, &line).map_err(|e| e.to_string())
}

fn read_journal(path: &Path, since: Option<f64>) -> Result<Vec<Value>, String> {
    let file = match open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let (_seal, bytes) = chain::verify_collect(&file, path, &chain::chain_path(path))?;
    let mut rows = Vec::new();
    for line in String::from_utf8_lossy(&bytes).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(trimmed) else { continue };
        if !row.is_object() {
            continue;
        }
        if let Some(floor) = since {
            let Some(ts) = row.get("ts").and_then(Value::as_f64) else { continue };
            if ts < floor {
                continue;
            }
        }
        rows.push(row);
    }
    Ok(rows)
}

fn tail_rows(path: &Path, limit_bytes: u64) -> Result<Vec<Value>, String> {
    let mut file = match open_no_follow(path, OpenOptions::new().read(true), true) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", path.display()));
    }
    let size = meta.len();
    let mut buf = Vec::new();
    if size > limit_bytes {
        file.seek(SeekFrom::Start(size - limit_bytes)).map_err(|e| format!("{}: {e}", path.display()))?;
        file.take(limit_bytes).read_to_end(&mut buf).map_err(|e| format!("{}: {e}", path.display()))?;
        if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            buf.drain(..=pos);
        } else {
            buf.clear();
        }
    } else {
        file.take(limit_bytes).read_to_end(&mut buf).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    let mut rows = Vec::new();
    for line in String::from_utf8_lossy(&buf).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if val.is_object() {
                rows.push(val);
            }
        }
    }
    Ok(rows)
}

// ------------------------------------------------------------------ land meter

fn red_episodes(verdicts: &[&Value], start: f64, end: f64) -> (f64, f64) {
    let mut vs: Vec<(f64, i64)> = verdicts
        .iter()
        .filter_map(|v| Some((v.get("at")?.as_f64()?, v.get("red")?.as_i64()?)))
        .collect();
    vs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (mut red, mut covered) = (0.0, 0.0);
    for (i, &(at, r)) in vs.iter().enumerate() {
        let nxt = if i + 1 < vs.len() { vs[i + 1].0 } else { end };
        let span = (nxt.min(end) - at.max(start)).max(0.0);
        covered += span;
        if r > 0 {
            red += span;
        }
    }
    (red, covered)
}

// ------------------------------------------------------------------ keeper verdict ledger

fn keeper_verdicts(path: &Path, limit: u64) -> Result<Vec<Value>, String> {
    let mut out: Vec<Value> = tail_rows(path, limit)?
        .into_iter()
        .filter_map(|v| match v {
            Value::Object(r) => Some(r),
            _ => None,
        })
        .filter(|r| r.get("current") == Some(&Value::Bool(true)))
        .filter_map(|r| {
            let at = r
                .get("published_at")
                .and_then(|v| if v.is_boolean() { None } else { v.as_f64() })
                .filter(|at| at.is_finite() && *at > 0.0)?;
            let (red, unread) = ledger_charge(&r);
            Some(json!({
                "at": at,
                "sha": r.get("sha").cloned().unwrap_or(Value::Null),
                "red": red,
                "unread": unread,
            }))
        })
        .collect();
    out.sort_by(|a, b| {
        let ta = a.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        let tb = b.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        ta.total_cmp(&tb)
    });
    Ok(out)
}

fn count_before(why: &str, tail: &str) -> Option<u64> {
    why.match_indices(tail).find_map(|(at, _)| {
        let prefix = &why[..at];
        let start = prefix.trim_end_matches(|c: char| c.is_ascii_digit()).len();
        prefix[start..].parse().ok()
    })
}

fn ledger_charge(row: &Map<String, Value>) -> (u64, u64) {
    let count = |k: &str| row.get(k).and_then(Value::as_u64).unwrap_or(0);
    let (red, unread) = (count("red"), count("unread"));
    let colour = row
        .get("verdict")
        .or_else(|| row.get("colour"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if colour == "RED" && red > 0 {
        return (red, 0);
    }
    if matches!(colour, "GREEN" | "PROVISIONAL") {
        return (0, 0);
    }
    let why = row.get("why").and_then(Value::as_str).unwrap_or("");
    let load = count_before(why, " red(s) confirmed only under load");
    if colour == "UNKNOWN" && (count_before(why, " module(s) unread").is_some() || load.is_some()) {
        let pressed = load.map_or(0, |n| n.min(red));
        if red - pressed > 0 || unread + pressed > 0 {
            return (red - pressed, unread + pressed);
        }
    }
    if colour == "UNKNOWN" && why != "incomplete keeper publication" && red > 0 {
        return (red, 0);
    }
    (0, 1)
}

// ------------------------------------------------------------------ readers

fn gather_landfast_trunk(ctx: &Ctx, st: &Settings) -> Value {
    let window_s = st.f64("superfan.window_s", 21600.0);
    let mut unknown = Vec::<String>::new();
    let mut unknown_projects = Vec::<String>::new();
    let repo = ["land.meter.repo", "keeper_lag.repo"]
        .into_iter()
        .map(|key| st.str(key, ""))
        .find(|named| !named.is_empty())
        .or_else(|| ctx.land.release_home.as_ref().map(|home| home.to_string_lossy().into_owned()))
        .unwrap_or_default();
    if repo.is_empty() {
        unknown.push("no measured checkout: land.meter.repo and keeper_lag.repo are both empty, and no release names its home repository".into());
        return json!({"component": "landfast/trunk", "window_s": window_s, "read": false,
                      "unknown": unknown, "projects": [], "unknown_projects": [], "stalls": null});
    }
    let name = fleetd_infra::routeread::project_identity(Path::new(&repo));
    let since = ctx.now - window_s;
    let base = repo.trim_end_matches('/').rsplit('/').next().unwrap_or("");
    let limit = st.i64("superfan.ledger_bytes", 262_144).max(1) as u64;
    let state = ctx.fab_home.map(|fab| fab.join(base).join(".state"));
    let trunk = match &state {
        None => json!({"state": "UNKNOWN", "why": "no fab home configured: trunk-keeper.verdicts.jsonl cannot be read"}),
        Some(dir) => {
            let ledger = dir.join("trunk-keeper.verdicts.jsonl");
            match keeper_verdicts(&ledger, limit) {
                Err(bad) => json!({"state": "UNKNOWN", "why": format!("the keeper's verdict ledger did not read: {bad}")}),
                Ok(verdicts) if verdicts.is_empty() => {
                    json!({"state": "UNKNOWN", "why": format!("no keeper verdict for {name} in {}", ledger.display())})
                }
                Ok(verdicts) => {
                    let refs: Vec<&Value> = verdicts.iter().collect();
                    let (red_s, covered_s) = red_episodes(&refs, since, ctx.now);
                    let covered_days = covered_s / DAY_S;
                    let cap = st.f64("land.red_minutes_cap_per_day", 60.0);
                    let per_day = if covered_days > 0.0 {
                        Some((red_s / 60.0) / covered_days.max(1.0))
                    } else {
                        None
                    };
                    let overdue = per_day.is_some_and(|p| p > cap);
                    json!({
                        "state": if red_s > 0.0 { "RED" } else { "GREEN" },
                        "source": "trunk-keeper",
                        "red_minutes": red_s / 60.0,
                        "red_min_per_day": per_day,
                        "cap": cap,
                        "covered_h": covered_s / 3600.0,
                        "overdue": overdue
                    })
                }
            }
        }
    };
    if trunk["state"] == "UNKNOWN" {
        unknown_projects.push(name.clone());
        unknown.push(format!("{name}: {}", trunk["why"].as_str().unwrap_or("unknown")));
    }
    let since_the_window = match (ctx.fab_home, &ctx.land.lands) {
        (None, _) => Err("no fab home configured: the land records cannot be read".to_owned()),
        (_, None) => Err("no land record reader is bound to this pass".to_owned()),
        (Some(fab), Some(read)) => read(ctx.global, fab, Path::new(&repo), since),
    };
    // A record that did not read has no count: "unread" and why, never 0 lands.
    let lands = match since_the_window {
        Err(why) => {
            unknown.push(format!("{name}: lands unread: {why}"));
            json!({"unread": why})
        }
        Ok(mut got) => {
            got.retain(|land| land["ts"].as_f64().is_some_and(|at| at <= ctx.now));
            json!({"count": got.len(), "newest": got.iter().take(5).collect::<Vec<_>>()})
        }
    };
    json!({
        "component": "landfast/trunk",
        "window_s": window_s,
        "read": true,
        "unknown": unknown,
        "projects": [{"name": name, "lands": lands, "trunk": trunk}],
        "unknown_projects": unknown_projects,
        "stalls": null
    })
}

fn gather_fab_hosts(ctx: &mut Ctx, st: &Settings) -> Value {
    let window_s = st.f64("superfan.window_s", 21600.0);
    let mut unknown = Vec::<String>::new();
    let cap = st.i64("superfan.fab_output_bytes", 1_048_576).max(1024) as usize;
    let timeout = st.i64("superfan.fab_timeout_s", 120).max(1) as u64;
    let cli = {
        let v = st.str("forge.fab_cli", "");
        if v.is_empty() { "fab".to_string() } else { v }
    };
    let argv = vec![cli.clone(), "capacity".into(), "--json".into()];
    let fail = |unknown: Vec<String>| {
        json!({"component": "fab hosts", "window_s": window_s, "read": false,
               "unknown": unknown, "nodes": [], "queued": 0, "stuck": [], "blocked": []})
    };
    let (rc, bytes) = match (ctx.spawn)(&argv, timeout, cap + 1) {
        Ok(res) => res,
        Err(why) => {
            unknown.push(format!("`{cli} capacity --json` did not run: {}", chars_prefix(why.trim(), 200)));
            return fail(unknown);
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    if rc != 0 {
        unknown.push(format!("`{cli} capacity --json` exited {rc}: {}", chars_prefix(text.trim(), 200)));
        return fail(unknown);
    }
    if bytes.len() > cap {
        unknown.push(format!("the census is {} bytes, over the {cap}-byte cap", bytes.len()));
        return fail(unknown);
    }
    let doc: Value = match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            unknown.push("the census did not read as a JSON object".into());
            return fail(unknown);
        }
        Err(e) => {
            unknown.push(format!("the census did not read as JSON: {e}"));
            return fail(unknown);
        }
    };
    let Some(raw_nodes) = doc.get("nodes").and_then(Value::as_array).filter(|a| !a.is_empty()) else {
        unknown.push("the census carries no nodes list".into());
        return fail(unknown);
    };
    let stuck_after = st.f64("superfan.stuck_queue_s", 3600.0);
    let site_queued: Vec<&Value> = doc
        .get("queued")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|j| j.is_object()).collect())
        .unwrap_or_default();
    let queued_cores: f64 = site_queued.iter().filter_map(|j| j.get("cores").and_then(Value::as_f64)).sum();
    let mut nodes = Vec::new();
    let mut blocked = Vec::new();
    let mut executor_host: BTreeMap<String, Value> = BTreeMap::new();
    for raw in raw_nodes {
        if !raw.is_object() {
            continue;
        }
        let host = raw.get("host").cloned().unwrap_or(Value::Null);
        if let Some(ex) = raw.get("executor").and_then(Value::as_str) {
            executor_host.insert(ex.to_string(), host.clone());
        }
        let free = raw.get("free").and_then(Value::as_object);
        let blk = raw.get("blocked").cloned().unwrap_or(Value::Null);
        let state = raw.get("state").cloned().unwrap_or(Value::Null);
        nodes.push(json!({
            "host": host,
            "state": state,
            "online_cpus": raw.get("online_cpus").cloned().unwrap_or(Value::Null),
            "free_cores": free.and_then(|f| f.get("cores")).cloned().unwrap_or(Value::Null),
            "spare_cores": raw.get("spare_cores").cloned().unwrap_or(Value::Null),
            "queued": 0,
            "worst_wait_s": null,
            "blocked": blk,
        }));
        let blk_truthy = match &blk {
            Value::Null | Value::Bool(false) => false,
            Value::String(s) => !s.is_empty(),
            _ => true,
        };
        if blk_truthy {
            blocked.push(json!({"host": host, "why": blk}));
        }
        if matches!(state.as_str(), Some("MAINT" | "EXCLUDED" | "DOWN" | "UNREACHABLE" | "NO_ANSWER")) {
            blocked.push(json!({"host": host, "why": "not accepting"}));
        }
    }
    let mut stuck = Vec::new();
    for job in &site_queued {
        let waited = job
            .get("waited_s")
            .and_then(Value::as_f64)
            .or_else(|| job.get("queue").and_then(|q| q.get("waited_s")).and_then(Value::as_f64));
        if let Some(w) = waited.filter(|w| *w >= stuck_after) {
            let host = job
                .get("placement")
                .and_then(|p| p.get("executor"))
                .and_then(Value::as_str)
                .and_then(|ex| executor_host.get(ex))
                .cloned()
                .unwrap_or(Value::Null);
            stuck.push(json!({"host": host, "job_id": job.get("job_id").cloned().unwrap_or(Value::Null), "waited_s": w, "queued": 1}));
        }
    }
    json!({
        "component": "fab hosts",
        "window_s": window_s,
        "read": true,
        "unknown": unknown,
        "nodes": nodes,
        "queued": site_queued.len(),
        "queued_cores": queued_cores,
        "stuck": stuck,
        "blocked": blocked
    })
}

// ------------------------------------------------------------------ judge & router HTTP

fn judge_base(st: &Settings) -> Option<String> {
    let port = st.i64("superfan.router_port", 0);
    if port <= 0 || port > 65535 {
        return None;
    }
    Some(format!("http://{}:{port}", st.str("superfan.router_host", "127.0.0.1")))
}

const ANSWER_SHAPE: &str = r#"{"anomaly": <true|false>, "headline": "<one short line>", "evidence": ["<what in the digest shows it>", ...]}"#;

fn build_prompt(digest: &Value, baseline: &str) -> String {
    let comp = digest.get("component").and_then(Value::as_str).unwrap_or("");
    let win = digest.get("window_s").map(|v| v.to_string()).unwrap_or_default();
    let djson = serde_json::to_string(digest).unwrap_or_default();
    format!(
        "You watch ONE component of a software build fleet and report only anomalies.\n\
         Component: {comp}\n\
         Baseline (what normal looks like):\n{baseline}\n\
         Digest for the last {win} seconds (JSON):\n{djson}\n\
         Answer with ONE JSON object and nothing else:\n\
         {ANSWER_SHAPE}\n\
         anomaly is true only when the digest departs from the baseline in a way a human should act on. UNKNOWN facts are \
         not anomalies: say false and name them in evidence when nothing could be read. Keep evidence to at most five \
         short items."
    )
}

fn collapse_ws(s: &str, max_chars: usize) -> String {
    let joined = s.split_whitespace().collect::<Vec<_>>().join(" ");
    chars_prefix(&joined, max_chars)
}

fn chars_prefix(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn parse_answer(text: &str) -> Option<Verdict> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end <= start {
        return None;
    }
    let got: Value = serde_json::from_str(&text[start..=end]).ok()?;
    let anomaly = got.get("anomaly")?.as_bool()?;
    let headline = got.get("headline").and_then(Value::as_str).unwrap_or("");
    let evidence: Vec<String> = got
        .get("evidence")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .take(5)
                .filter_map(|e| {
                    let s = match e {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    let c = collapse_ws(&s, 200);
                    if c.is_empty() { None } else { Some(c) }
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Verdict { anomaly, headline: collapse_ws(headline, 200), evidence })
}

fn parse_proxy_key(config_yaml: &str) -> Option<String> {
    let mut inside = false;
    for line in config_yaml.lines() {
        let stripped = line.trim();
        if stripped == "api-keys:" {
            inside = true;
        } else if inside && !stripped.is_empty() && !line.starts_with(' ') && !line.starts_with('\t') {
            return None;
        } else if inside {
            if let Some(rest) = stripped.strip_prefix("- ") {
                let key = rest.trim().trim_matches('"').trim_matches('\'');
                if !key.is_empty() {
                    return Some(key.to_string());
                }
            }
        }
    }
    None
}

/// The record of the seat `superfan.router_key_seat` names.
fn key_seat_record(state_root: &Path, seat: &str) -> Result<Map<String, Value>, String> {
    if seat.starts_with('.') || seat.contains(['/', '\\', '\0']) || seat.contains("..") {
        return Err(format!("router key seat {seat:?} is invalid"));
    }
    match read_regular(&state_root.join("seats").join(format!("{seat}.json"))).map(|b| serde_json::from_slice::<Value>(&b)) {
        Ok(Ok(Value::Object(rec))) => Ok(rec),
        _ => Err(format!("router key seat {seat:?} names no seat record")),
    }
}

/// Whose proxy should listen where the judge is called: the seat whose client key the call carries, and the port its own
/// proxy config names (fleetd-seats `proxy::proxy_port`, the reader a seat's start probes with) when that is another one.
fn who_should_listen(state_root: &Path, st: &Settings, port: u16) -> String {
    let seat = st.str("superfan.router_key_seat", "");
    if seat.is_empty() {
        return "superfan.router_key_seat names no seat whose proxy should listen there".into();
    }
    match key_seat_record(state_root, &seat).map(|rec| fleetd_seats::proxy::proxy_port(&rec)) {
        Err(why) => why,
        Ok(Some(other)) if other != i64::from(port) => {
            format!("superfan.router_key_seat names seat {seat}, but its config.yaml names port {other}, not {port}")
        }
        Ok(_) => format!("the proxy of seat {seat} should listen there"),
    }
}

fn resolve_router_key(global: &Path, state_root: &Path, st: &Settings, notes: &mut Vec<String>) -> Option<String> {
    let key_ref = st.str("superfan.router_key_ref", "");
    if !key_ref.is_empty() {
        return match crate::secrets_cli::read_secret(global, state_root, &key_ref) {
            Ok(secret) => Some(secret),
            Err(code) => {
                notes.push(format!("router key ref {key_ref:?} did not read: {code}"));
                None
            }
        };
    }
    let seat = st.str("superfan.router_key_seat", "");
    if seat.is_empty() {
        return None;
    }
    let rec = match key_seat_record(state_root, &seat) {
        Ok(rec) => rec,
        Err(why) => {
            notes.push(why);
            return None;
        }
    };
    let where_dir = rec
        .get("proxy_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| rec.get("directory").and_then(Value::as_str).filter(|s| !s.is_empty()));
    let Some(where_dir) = where_dir.filter(|d| Path::new(d).is_dir()) else {
        notes.push(format!(
            "router key seat {seat:?} names no existing directory ({where_dir:?}): its config.yaml cannot be read"
        ));
        return None;
    };
    let cfg_path = Path::new(where_dir).join("config.yaml");
    let cfg_bytes = match read_regular(&cfg_path) {
        Ok(b) => b,
        Err(_) => {
            notes.push(format!("router key seat {seat:?}: {where_dir}/config.yaml holds no api-keys entry"));
            return None;
        }
    };
    let key = parse_proxy_key(&String::from_utf8_lossy(&cfg_bytes));
    if key.is_none() {
        notes.push(format!("router key seat {seat:?}: {where_dir}/config.yaml holds no api-keys entry"));
    }
    key
}

fn decode_chunked(mut src: &[u8], cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while !src.is_empty() && out.len() < cap {
        let Some(pos) = src.windows(2).position(|w| w == b"\r\n") else { break };
        let size_str = String::from_utf8_lossy(&src[..pos]);
        let hex = size_str.split(';').next().unwrap_or("").trim();
        let Ok(n) = usize::from_str_radix(hex, 16) else { break };
        src = &src[pos + 2..];
        if n == 0 || src.len() < n {
            break;
        }
        let take = n.min(cap - out.len());
        out.extend_from_slice(&src[..take]);
        src = &src[n..];
        if src.starts_with(b"\r\n") {
            src = &src[2..];
        }
    }
    out
}

fn call_router(global: &Path, state_root: &Path, st: &Settings, prompt: &str, notes: &mut Vec<String>) -> Result<String, String> {
    if judge_base(st).is_none() {
        return Err("its endpoint is unconfigured (superfan.router_port=0), so no model call was made".into());
    }
    let host = st.str("superfan.router_host", "127.0.0.1");
    let port = st.i64("superfan.router_port", 0) as u16;
    let provider = st.str("superfan.provider", "openrouter");
    let model = st.str("superfan.model", "or-free");
    let budget = st.i64("superfan.answer_budget", 700).max(1);
    let answer_cap = st.i64("superfan.answer_bytes", 262_144).max(1024) as usize;
    let timeout = Duration::from_secs(st.i64("superfan.model_timeout_s", 60).max(1) as u64);

    let key = resolve_router_key(global, state_root, st, notes);
    if host.is_empty()
        || host.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || key.as_deref().is_some_and(|k| k.contains('\r') || k.contains('\n'))
        || provider.contains('\r')
        || provider.contains('\n')
    {
        return Err("superfan.router_host, its key or superfan.provider holds a character no request may carry (ValueError)".into());
    }
    let at = format!("{host}:{port}");
    let unreached = |e: std::io::Error| format!("{at} was not reached ({e}): {}", who_should_listen(state_root, st, port));
    let body = serde_json::to_vec(&json!({
        "model": model,
        "max_tokens": budget,
        "messages": [{"role": "user", "content": prompt}]
    }))
    .unwrap_or_default();

    let addr = at.to_socket_addrs().and_then(|mut addrs| addrs.next().ok_or_else(|| io::ErrorKind::AddrNotAvailable.into())).map_err(unreached)?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout).map_err(unreached)?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let mut req = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nAnthropic-Version: 2023-06-01\r\nX-Provider: {provider}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(ref k) = key {
        req.push_str("x-api-key: ");
        req.push_str(k);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    if stream.write_all(req.as_bytes()).is_err() || stream.write_all(&body).is_err() || stream.flush().is_err() {
        return Err(format!("{at} closed the request before it was sent (IOError)"));
    }
    let mut raw = Vec::new();
    let max_wire = answer_cap.saturating_add(16 * 1024);
    let _ = stream.take(max_wire as u64).read_to_end(&mut raw);
    let Some(sep) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(format!("{at} gave no HTTP answer within {}s (InvalidHTTP)", timeout.as_secs()));
    };
    let head = String::from_utf8_lossy(&raw[..sep]);
    let status: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    if status != 200 {
        return Err(format!("{at} answered HTTP {status} (HTTPError)"));
    }
    let chunked = head.lines().any(|l| {
        l.split_once(':')
            .is_some_and(|(k, v)| k.trim().eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked"))
    });
    let payload = if chunked {
        decode_chunked(&raw[sep + 4..], answer_cap)
    } else {
        let slice = &raw[sep + 4..];
        slice[..slice.len().min(answer_cap)].to_vec()
    };
    let doc: Value = match serde_json::from_slice(&payload) {
        Ok(v) => v,
        Err(e) => {
            return Err(format!("{at} answered something that is not JSON: {e}"));
        }
    };
    if let Some(blocks) = doc.get("content").and_then(Value::as_array) {
        for block in blocks {
            if block.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    return Ok(t.to_string());
                }
            }
        }
    }
    Err(format!("the answer of {at} carried no text block"))
}

pub fn ask_route(global: &Path, state_root: &Path, route: &str, prompt: &str) -> Result<String, String> {
    let mut st = Settings::load(global);
    let timeout_s = st.i64("superfan.model_timeout_s", 60).max(120) as u64;
    let mut parts = route.splitn(3, ':');
    let kind = parts.next().unwrap_or("");
    match kind {
        "codex" => {
            // The resident's own PATH may not hold the user's bin folder; codex installs there.
            let bin = std::env::var_os("HOME")
                .map(|h| Path::new(&h).join(".local/bin/codex"))
                .filter(|p| p.is_file())
                .unwrap_or_else(|| PathBuf::from("codex"));
            let mut cmd = Command::new(bin);
            cmd.args(["exec", "--disable", "hooks", "--ephemeral", "--skip-git-repo-check", "-s", "read-only"]);
            if let Some(model) = parts.next().filter(|m| !m.is_empty()) {
                cmd.args(["-m", model]);
            }
            cmd.arg("-").current_dir(std::env::temp_dir());
            let got = capped(&mut cmd, Some(prompt.as_bytes()), Duration::from_secs(timeout_s), 256 * 1024)
                .map_err(|e| format!("codex exec did not start: {e}"))?;
            if !got.finished() {
                return Err(format!("codex exec gave no answer within {timeout_s}s"));
            }
            let out = String::from_utf8_lossy(&got.out).trim().to_string();
            if !got.ok() || out.is_empty() {
                let err: String = String::from_utf8_lossy(&got.err).chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
                return Err(format!("codex exec answered {:?} with no text: {}", got.code(), err.trim()));
            }
            Ok(out)
        }
        "seat" | "router" => {
            if kind == "seat" {
                let seat = parts.next().filter(|s| !s.is_empty()).ok_or_else(|| format!("route {route:?} names no seat"))?;
                let rec = key_seat_record(state_root, seat)?;
                let port = fleetd_seats::proxy::proxy_port(&rec).ok_or_else(|| format!("seat {seat} names no proxy port"))?;
                st.values.insert("superfan.router_host".into(), Value::String("127.0.0.1".into()));
                st.values.insert("superfan.router_port".into(), Value::from(port));
                st.values.insert("superfan.router_key_ref".into(), Value::String(String::new()));
                st.values.insert("superfan.router_key_seat".into(), Value::String(seat.to_string()));
            }
            if let Some(model) = parts.next().filter(|m| !m.trim().is_empty()) {
                st.values.insert("superfan.model".into(), Value::String(model.trim().to_string()));
            }
            let mut notes = Vec::new();
            call_router(global, state_root, &st, prompt, &mut notes)
                .map_err(|why| if notes.is_empty() { why } else { format!("{why} ({})", notes.join("; ")) })
        }
        _ => Err(format!("route {route:?} is none of codex, seat, router")),
    }
}

/// The judge's verdict, else the sentence that says why there is none.
fn judge(digest: &Value, baseline: &str, ctx: &mut Ctx) -> Result<Verdict, String> {
    let prompt = build_prompt(digest, baseline);
    let text = (ctx.call)(&prompt, &mut ctx.notes).map_err(|why| format!("the judge did not answer: {why}"))?;
    parse_answer(&text).ok_or_else(|| "the judge answered something that is not the answer shape".into())
}

fn watcher_verdict(entry: &Entry, digest: &Value, ctx: &mut Ctx) -> Result<Verdict, String> {
    if entry.reader == "landfast_trunk" {
        let projects = digest.get("projects").and_then(Value::as_array).cloned().unwrap_or_default();
        let overdue: Vec<&Value> = projects
            .iter()
            .filter(|p| p.get("trunk").and_then(|t| t.get("overdue")).and_then(Value::as_bool) == Some(true))
            .collect();
        if !overdue.is_empty() {
            let evidence: Vec<String> = overdue
                .iter()
                .map(|p| {
                    let t = &p["trunk"];
                    format!(
                        "{}: main red {:.0} min/day over {:.1} h; cap {} min/day",
                        p["name"].as_str().unwrap_or(""),
                        t["red_min_per_day"].as_f64().unwrap_or(0.0),
                        t["covered_h"].as_f64().unwrap_or(0.0),
                        t["cap"]
                    )
                })
                .collect();
            // The keeper's facts decide; the judge only words the headline, so its silence is a note.
            let words = judge(digest, &entry.baseline, ctx).map_err(|why| ctx.note(why)).ok();
            let headline = words
                .filter(|w| w.anomaly && !w.headline.is_empty())
                .map(|w| w.headline)
                .unwrap_or_else(|| "main red exceeds its daily cap".into());
            return Ok(Verdict { anomaly: true, headline, evidence });
        }
        let has_unknown_proj = digest
            .get("unknown_projects")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let bad_state = projects.iter().any(|p| {
            !matches!(p.get("trunk").and_then(|t| t.get("state")).and_then(Value::as_str), Some("RED" | "GREEN"))
        });
        if has_unknown_proj || projects.is_empty() || bad_state {
            return Err("the land meter's judgement is UNKNOWN for at least one project".into());
        }
        return Ok(Verdict { anomaly: false, headline: "main red is under its cap".into(), evidence: Vec::new() });
    }
    judge(digest, &entry.baseline, ctx)
}

// ------------------------------------------------------------------ formatting & outcomes

fn slug(component: &str) -> String {
    let raw: String = component.chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    raw.trim_matches('-').to_string()
}

fn outcome_id(component: &str, at: f64) -> String {
    format!("sf-{}-{}", at as i64, slug(component))
}

fn post_text(component: &str, verdict: &Verdict, oid: &str) -> String {
    let head = if verdict.headline.is_empty() { "anomaly" } else { &verdict.headline };
    let mut lines = vec![format!("[{SENDER}] {component}: {head}")];
    for item in &verdict.evidence {
        lines.push(format!("  - {item}"));
    }
    lines.push(format!("  outcome: fleet superfan outcome {oid} real|noise|dup"));
    lines.join("\n")
}

fn folded_text(rows: &[(String, Verdict, String)]) -> String {
    let mut lines = vec![format!(
        "[{SENDER}] {} anomalies folded into this one row (past superfan.noise_cap_per_day):",
        rows.len()
    )];
    for (component, verdict, oid) in rows {
        let head = if verdict.headline.is_empty() { "anomaly" } else { &verdict.headline };
        lines.push(format!("  - {component}: {head} ({oid})"));
    }
    lines.join("\n")
}

fn epoch_ts(at: f64) -> String {
    UtcTimestamp::from_unix_parts(at as i64, 0)
        .map(UtcTimestamp::format_utc_seconds)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".into())
}

fn read_state(global: &Path, st: &Settings) -> Map<String, Value> {
    match read_regular(&state_path(global, st)) {
        Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
            Ok(Value::Object(m)) => m,
            _ => Map::new(),
        },
        Err(_) => Map::new(),
    }
}

fn write_state(global: &Path, st: &Settings, state: &Map<String, Value>) -> Result<(), String> {
    let path = state_path(global, st);
    declared_path(global, &path, st)?;
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(state.clone())).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    crate::atomic_write(&path, &bytes, false).map_err(|e| e.to_string())
}

fn remember(recs: &mut Map<String, Value>, name: &str, at: f64, status: &str, headline: Option<&str>, why: Option<&str>) {
    let mut rec = recs.get(name).and_then(Value::as_object).cloned().unwrap_or_default();
    rec.insert("status".into(), json!(status));
    rec.insert("at".into(), json!(at));
    if let Some(h) = headline {
        rec.insert("headline".into(), json!(h));
    }
    if let Some(w) = why {
        rec.insert("why".into(), json!(w));
    }
    recs.insert(name.into(), Value::Object(rec));
}

fn post_and_record(
    text: &str,
    component: &str,
    headline: Option<&str>,
    oid: &str,
    folded: bool,
    ctx: &mut Ctx,
    st: &Settings,
) {
    let room = st.str("chat.alerts_room", "alerts");
    if let Err(e) = (ctx.post)(&room, text) {
        ctx.note(format!("post failed for {component}: {e}"));
    }
    let row = json!({
        "kind": "post",
        "id": oid,
        "component": component,
        "folded": folded,
        "headline": headline,
        "ts": ctx.now
    });
    if let Err(e) = append_journal(ctx.global, &outcomes_path(ctx.global, st), &row, st) {
        ctx.note(format!("post not recorded: {e}"));
    }
}

fn emit(anomalies: &[(String, Verdict, String)], ctx: &mut Ctx, st: &Settings, apply: bool) -> Vec<String> {
    if anomalies.is_empty() {
        return vec!["  nothing to post".into()];
    }
    let spent = match read_journal(&outcomes_path(ctx.global, st), Some(ctx.now - DAY_S)) {
        Ok(rows) => rows.iter().filter(|r| r.get("kind").and_then(Value::as_str) == Some("post")).count(),
        Err(_) => {
            ctx.note("the outcome journal did not read: the noise cap is UNKNOWN, so this pass posts nothing");
            return vec!["  POST SUPPRESSED: the noise cap could not be read".into()];
        }
    };
    let cap = st.i64("superfan.noise_cap_per_day", 3).max(0) as usize;
    let room = cap.saturating_sub(spent);
    let split = room.min(anomalies.len());
    let (head, folded) = anomalies.split_at(split);
    let mut lines = Vec::new();
    for (name, verdict, oid) in head {
        lines.push(format!("  POST {name} ({oid})"));
        if apply {
            let text = post_text(name, verdict, oid);
            post_and_record(&text, name, Some(&verdict.headline), oid, false, ctx, st);
        }
    }
    if !folded.is_empty() {
        let ids: Vec<&str> = folded.iter().map(|(_, _, o)| o.as_str()).collect();
        let comps: Vec<&str> = folded.iter().map(|(n, _, _)| n.as_str()).collect();
        lines.push(format!("  POST folded digest of {} ({})", folded.len(), ids.join(", ")));
        if apply {
            let text = folded_text(folded);
            post_and_record(&text, &comps.join("+"), None, &ids.join(","), true, ctx, st);
        }
    }
    lines
}

fn run_controls(
    ctx: &mut Ctx,
    entries: &BTreeMap<String, Entry>,
    chosen: &[String],
    recs: &mut Map<String, Value>,
    stamp: &str,
    st: &Settings,
    apply: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    let day = stamp.get(..10).unwrap_or(stamp);
    for name in chosen {
        let entry = &entries[name];
        match judge(&entry.control_digest, &entry.baseline, ctx) {
            Err(why) => lines.push(format!("{name:<16} CONTROL-UNKNOWN  {why}")),
            Ok(v) if v.anomaly => lines.push(format!("{name:<16} CONTROL-OK")),
            Ok(_) => {
                lines.push(format!("{name:<16} CONTROL-FAILED  the planted anomaly judged normal"));
                let already = recs
                    .get(name)
                    .and_then(|r| r.get("control_red_stamp"))
                    .and_then(Value::as_str)
                    == Some(day);
                if already {
                    lines.push("  RED already posted for this control today".into());
                } else if apply {
                    let text = format!(
                        "[{SENDER}] RED: the positive control for {name} judged NORMAL — this watcher's gate is broken \
                         and its verdicts are worth nothing until it is fixed."
                    );
                    let room = st.str("chat.alerts_room", "alerts");
                    if let Err(e) = (ctx.post)(&room, &text) {
                        ctx.note(format!("control RED post failed: {e}"));
                    }
                    let mut rec = recs.get(name).and_then(Value::as_object).cloned().unwrap_or_default();
                    rec.insert("control_red_stamp".into(), json!(day));
                    recs.insert(name.clone(), Value::Object(rec));
                }
            }
        }
    }
    lines
}

fn run_pass(ctx: &mut Ctx, st: &Settings, apply: bool, only: Option<&[String]>) -> Vec<String> {
    if !st.bool("superfan.enabled", false) {
        return vec![format!("{SENDER}: off (superfan.enabled=false): nothing is gathered, judged or posted")];
    }
    let (entries, mut problems) = load_registry(ctx.global, st);
    let (mut chosen, pick_problems) = pick_components(&entries, st);
    problems.extend(pick_problems);
    if let Some(filter) = only {
        chosen.retain(|c| filter.iter().any(|f| f == c));
    }
    let mut state = read_state(ctx.global, st);
    let mut recs = state.get("watchers").and_then(Value::as_object).cloned().unwrap_or_default();
    let stamp = epoch_ts(ctx.now);
    let mut lines = vec![format!("{SENDER}: pass at {stamp}, {} watcher(s)", chosen.len())];
    for p in problems {
        lines.push(format!("  registry problem: {p}"));
    }
    if judge_base(st).is_none() {
        lines.push(
            "  JUDGE UNCONFIGURED: superfan.router_port is 0, so no judge call can be made and no watcher can \
             decide anything this pass; set superfan.router_host/port/model to a live model endpoint"
                .into(),
        );
    }
    lines.extend(run_controls(ctx, &entries, &chosen, &mut recs, &stamp, st, apply));
    let mut anomalies = Vec::new();
    for name in &chosen {
        let entry = &entries[name];
        let digest = match entry.reader.as_str() {
            "landfast_trunk" => gather_landfast_trunk(ctx, st),
            "fab_hosts" => gather_fab_hosts(ctx, st),
            other => {
                remember(&mut recs, name, ctx.now, "UNKNOWN", None, Some("unknown reader"));
                lines.push(format!("{name:<16} UNKNOWN  unknown reader {other}"));
                continue;
            }
        };
        let mut unknowns: Vec<String> = digest
            .get("unknown")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        if digest.get("read").and_then(Value::as_bool) != Some(true) {
            let why = if unknowns.is_empty() { "the source did not read".into() } else { unknowns.join("; ") };
            remember(&mut recs, name, ctx.now, "UNKNOWN", None, Some(&why));
            lines.push(format!("{name:<16} UNKNOWN  {why}"));
            continue;
        }
        let verdict = match watcher_verdict(entry, &digest, ctx) {
            Ok(verdict) => verdict,
            Err(undecided) => {
                unknowns.push(undecided);
                let why = unknowns.join("; ");
                remember(&mut recs, name, ctx.now, "UNKNOWN", None, Some(&why));
                lines.push(format!("{name:<16} UNKNOWN  {why}"));
                continue;
            }
        };
        if !verdict.anomaly {
            remember(&mut recs, name, ctx.now, "NORMAL", Some(&verdict.headline), None);
            lines.push(format!("{name:<16} NORMAL   {}", verdict.headline));
            if apply {
                let hb = json!({
                    "id": format!("hb-{}-{}", ctx.now as i64, slug(name)),
                    "kind": "heartbeat",
                    "component": name,
                    "status": "NORMAL",
                    "headline": verdict.headline,
                    "ts": ctx.now
                });
                if let Err(e) = append_journal(ctx.global, &heartbeat_path(ctx.global, st), &hb, st) {
                    ctx.note(format!("heartbeat not recorded for {name}: {e}"));
                }
            }
            continue;
        }
        remember(&mut recs, name, ctx.now, "ANOMALY", Some(&verdict.headline), None);
        anomalies.push((name.clone(), verdict, outcome_id(name, ctx.now)));
    }
    lines.extend(emit(&anomalies, ctx, st, apply));
    for n in &ctx.notes {
        lines.push(format!("  {n}"));
    }
    if apply {
        state.insert("watchers".into(), Value::Object(recs));
        state.insert("at".into(), json!(ctx.now));
        if let Err(e) = write_state(ctx.global, st, &state) {
            lines.push(format!("  state not written: {e}"));
        }
    }
    lines
}

fn selftest(ctx: &mut Ctx, st: &Settings) -> (Vec<String>, bool) {
    let (entries, problems) = load_registry(ctx.global, st);
    let mut lines = vec![format!("{SENDER} selftest: {} watcher(s)", entries.len())];
    for p in &problems {
        lines.push(format!("  registry problem: {p}"));
    }
    let mut ok = problems.is_empty();
    for (name, entry) in &entries {
        match judge(&entry.control_digest, &entry.baseline, ctx) {
            Err(why) => {
                lines.push(format!("{name:<16} CONTROL-UNKNOWN  {why}"));
                ok = false;
            }
            Ok(v) if v.anomaly => lines.push(format!("{name:<16} CONTROL-OK  {}", v.headline)),
            Ok(v) => {
                lines.push(format!("{name:<16} CONTROL-FAILED  the planted anomaly judged normal ({})", v.headline));
                ok = false;
            }
        }
    }
    (lines, ok)
}

fn compute_stats(global: &Path, st: &Settings, now: f64) -> Value {
    let rows = match read_journal(&outcomes_path(global, st), None) {
        Ok(r) => r,
        Err(why) => {
            return json!({"now": now, "unreadable": why, "outcomes": 0, "posts": 0, "unanswered": null,
                          "by_component": {}, "per_week": null, "noise_per_day": null});
        }
    };
    let mut by = Map::new();
    let mut posted = BTreeSet::new();
    let (mut posts, mut outcomes, mut per_week, mut noise_per_day) = (0usize, 0usize, 0usize, 0usize);
    for r in &rows {
        let kind = r.get("kind").and_then(Value::as_str).unwrap_or("");
        let ts = r.get("ts").and_then(Value::as_f64);
        if kind == "post" {
            posts += 1;
            if let Some(ids) = r.get("id").and_then(Value::as_str) {
                for id in ids.split(',').filter(|s| !s.is_empty()) {
                    posted.insert(id.to_string());
                }
            }
        } else if kind == "outcome" {
            outcomes += 1;
            let id = r.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let oc = r.get("outcome").and_then(Value::as_str).unwrap_or("");
            by.insert(id, json!({"outcome": oc, "at": ts}));
            if ts.is_some_and(|t| t >= now - 7.0 * DAY_S) && oc == "real" {
                per_week += 1;
            }
            if ts.is_some_and(|t| t >= now - DAY_S) && oc == "noise" {
                noise_per_day += 1;
            }
        }
    }
    let unanswered = posted.iter().filter(|id| !by.contains_key(*id)).count();
    json!({
        "now": now,
        "unreadable": null,
        "outcomes": outcomes,
        "posts": posts,
        "unanswered": unanswered,
        "by_component": Value::Object(by),
        "per_week": per_week,
        "noise_per_day": noise_per_day
    })
}

fn stats_lines(global: &Path, st: &Settings, now: f64) -> Vec<String> {
    let got = compute_stats(global, st, now);
    if let Some(why) = got.get("unreadable").and_then(Value::as_str) {
        return vec![format!("{SENDER} stats: UNKNOWN: {why}")];
    }
    let posts = got["posts"].as_u64().unwrap_or(0);
    let outcomes = got["outcomes"].as_u64().unwrap_or(0);
    if posts > 0 && outcomes == 0 {
        return vec![format!(
            "{SENDER} stats: UNMEASURED: {posts} post(s), 0 answered; the catch rate (bar: 1 real/watcher/wk) cannot \
             be read until a post is answered with `fleet superfan outcome <id> real|noise|dup`"
        )];
    }
    let unanswered = got["unanswered"].as_u64().unwrap_or(0);
    let answered = posts.saturating_sub(unanswered);
    let per_week = got["per_week"].as_u64().unwrap_or(0);
    let noise = got["noise_per_day"].as_u64().unwrap_or(0);
    vec![format!(
        "{SENDER} stats: {posts} post(s), {answered} answered ({unanswered} unanswered), {outcomes} outcome(s); \
         real catches this week {per_week} (bar: 1/watcher/wk); noise today {noise} (bar: <= 3/day)"
    )]
}

fn status_lines(global: &Path, st: &Settings, now: f64) -> Vec<String> {
    let state = read_state(global, st);
    let recs = state.get("watchers").and_then(Value::as_object);
    let reg = shipped_registry();
    let mut shipped = Vec::new();
    let mut stale = Vec::new();
    if let Some(map) = recs {
        for (name, rec) in map {
            if reg.contains_key(name) {
                shipped.push((name.as_str(), rec));
            } else {
                stale.push((name.as_str(), rec));
            }
        }
    }
    let sw = if st.bool("superfan.enabled", false) { "on" } else { "off (superfan.enabled=false)" };
    let mut head = format!("{SENDER}: {sw}, {} watcher(s) recorded", shipped.len());
    if !stale.is_empty() {
        head.push_str(&format!(", {} stale (not a watcher this tree ships)", stale.len()));
    }
    let mut lines = vec![head];
    if let Some(at) = state.get("at").and_then(Value::as_f64) {
        lines.push(format!("  last pass {} ({:.0} min ago)", epoch_ts(at), (now - at) / 60.0));
    }
    for (name, rec) in shipped {
        let status = rec.get("status").and_then(Value::as_str).unwrap_or("");
        let detail = rec
            .get("headline")
            .and_then(Value::as_str)
            .or_else(|| rec.get("why").and_then(Value::as_str))
            .unwrap_or("");
        lines.push(format!("  {name:<16} {status:<8} {detail}"));
    }
    for (name, rec) in stale {
        let status = rec.get("status").and_then(Value::as_str).unwrap_or("");
        let detail = rec
            .get("headline")
            .and_then(Value::as_str)
            .or_else(|| rec.get("why").and_then(Value::as_str))
            .unwrap_or("");
        lines.push(format!("  {name:<16} {:<8} last recorded {status}: {detail}", "STALE"));
    }
    lines
}

fn record_outcome(global: &Path, st: &Settings, oid: &str, word: &str, note: Option<&str>, now: f64) -> Result<bool, String> {
    if !OUTCOMES.contains(&word) {
        return Err(format!("{word:?} is none of {}", OUTCOMES.join(", ")));
    }
    let clean_note = note.map(|n| collapse_ws(n, 500)).filter(|n| !n.is_empty());
    let path = outcomes_path(global, st);
    let rows = read_journal(&path, None).map_err(|w| format!("the outcome journal {} did not read: {w}", path.display()))?;
    if let Some(last) = rows.iter().rev().find(|r| {
        r.get("kind").and_then(Value::as_str) == Some("outcome") && r.get("id").and_then(Value::as_str) == Some(oid)
    }) {
        let same_oc = last.get("outcome").and_then(Value::as_str) == Some(word);
        let same_note = last.get("note").and_then(Value::as_str) == clean_note.as_deref();
        if same_oc && same_note {
            return Ok(false);
        }
    }
    let row = json!({
        "kind": "outcome",
        "id": oid,
        "outcome": word,
        "note": clean_note,
        "by": SENDER,
        "ts": now
    });
    append_journal(global, &path, &row, st)?;
    Ok(true)
}

// ------------------------------------------------------------------ the served verb

pub type Poster = std::sync::Arc<dyn Fn(&Path, &str, &str) -> Result<(), String> + Send + Sync>;

/// `(fleet-global dir, fab home, checkout, since)`: the pushes that reached the checkout's trunk since then, newest first,
/// each `{sha, ts, by}`; Err when a land record does not read.
pub type LandsSince = std::sync::Arc<dyn Fn(&Path, &Path, &Path, f64) -> Result<Vec<Value>, String> + Send + Sync>;

/// What the land watcher reads through the land service's own crate, bound by the front. Unbound, the count says so.
#[derive(Clone, Default)]
pub struct LandWatch {
    /// The running release's home repository: what is measured when no setting names a checkout.
    pub release_home: Option<PathBuf>,
    pub lands: Option<LandsSince>,
}

pub struct Superfan {
    global: PathBuf,
    state_root: PathBuf,
    land: LandWatch,
    post: Option<Poster>,
}

impl Superfan {
    pub fn new(global: &Path, state_root: &Path) -> Self {
        Self { global: global.to_owned(), state_root: state_root.to_owned(), land: LandWatch::default(), post: None }
    }

    /// The poster a `run` pass's anomaly rows go through. Unbound, a pass that would post says so in its notes.
    pub fn with_poster(mut self, post: Poster) -> Self {
        self.post = Some(post);
        self
    }

    pub fn with_land_watch(mut self, land: LandWatch) -> Self {
        self.land = land;
        self
    }
}

fn words_write(request: &Map<String, Value>) -> bool {
    let words = fleetd_infra::duty::words(request).unwrap_or_default();
    match words.split_first() {
        Some((verb, args)) if verb == "superfan" => parse_args(args, false)
            .ok()
            .flatten()
            .is_some_and(|args| match args.verb() {
                "run" => !args.dry_run,
                "outcome" => true,
                _ => false,
            }),
        _ => false,
    }
}

impl fleetd_infra::duty::Duty for Superfan {
    fn number(&self) -> u8 {
        14
    }
    fn ops(&self) -> &[&'static str] {
        &[]
    }
    fn verbs(&self) -> &[&'static str] {
        &["superfan"]
    }
    fn writes(&self, op: &str) -> Option<fleetd_infra::duty::Writes> {
        (op == fleetd_infra::duty::WORDS_OP).then_some(words_write as fleetd_infra::duty::Writes)
    }
    fn call(&self, call: &fleetd_infra::duty::Call<'_>) -> Result<Value, fleetd_infra::duty::Refusal> {
        use fleetd_infra::duty::{CliAnswer, Refusal};
        if call.caller.is_none() {
            return Err(Refusal::new("authentication_required"));
        }
        let words = call.words();
        if call.op != fleetd_infra::duty::WORDS_OP || words.first().map(String::as_str) != Some("superfan") {
            return Err(Refusal::new("unsupported_operation"));
        }
        let parsed = parse_args(&words[1..], false);
        let now = UtcTimestamp::now().map(UtcTimestamp::as_unix_f64).unwrap_or(0.0);
        let post = self.post.clone();
        let (rc, said, notes) = run_parsed(
            parsed,
            Some(self.global.clone()),
            fleetd_infra::fabhome::fab_home(),
            self.land.clone(),
            StateRoot::Explicit(&self.state_root),
            now,
            move |global: &Path, room: &str, text: &str| match &post {
                Some(post) => post(global, room, text),
                None => Err("no machine-row poster is bound to this door".into()),
            },
        );
        let split = |s: String| s.lines().map(str::to_owned).collect::<Vec<_>>();
        Ok(CliAnswer { lines: split(said), notes: split(notes), rc }.to_value())
    }
}

// ------------------------------------------------------------------ shared command grammar

#[derive(Default)]
struct ParsedArgs<'a> {
    global: Option<PathBuf>,
    only: Option<Vec<String>>,
    note: Option<&'a str>,
    dry_run: bool,
    as_json: bool,
    positional: Vec<&'a str>,
}

impl ParsedArgs<'_> {
    fn verb(&self) -> &str {
        self.positional.first().copied().unwrap_or("status")
    }
}

/// `Ok(None)` is help. The timer alone may select its state root.
fn parse_args(args: &[String], timer: bool) -> Result<Option<ParsedArgs<'_>>, String> {
    if args.first().is_some_and(|w| w == "help") || asks_help(args) {
        return Ok(None);
    }
    let mut parsed = ParsedArgs::default();
    let mut words = args.iter().map(String::as_str);
    while let Some(word) = words.next() {
        match word {
            "--state-root" => {
                if !timer {
                    return Err(format!("fleet superfan: --state-root is the timer's flag; the served verb reads this fleet's own tree\n{USAGE}"));
                }
                let value = words.next().ok_or_else(|| format!("superfan: {word} expects a value\n{USAGE}\n"))?;
                parsed.global = Some(PathBuf::from(value));
            }
            "--only" | "--note" => {
                let value = words.next().ok_or_else(|| format!("superfan: {word} expects a value\n{USAGE}\n"))?;
                match word {
                    "--only" => parsed.only = Some(value.split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect()),
                    _ => parsed.note = Some(value),
                }
            }
            "--dry-run" => parsed.dry_run = true,
            "--json" => parsed.as_json = true,
            w if w.starts_with('-') => {
                if let Some(value) = w.strip_prefix("--state-root=") {
                    if !timer {
                        return Err(format!("fleet superfan: --state-root is the timer's flag; the served verb reads this fleet's own tree\n{USAGE}"));
                    }
                    if value.is_empty() {
                        return Err(format!("superfan: --state-root expects a value\n{USAGE}\n"));
                    }
                    parsed.global = Some(PathBuf::from(value));
                } else if let Some(value) = w.strip_prefix("--only=") {
                    parsed.only = Some(value.split(',').filter(|s| !s.is_empty()).map(str::to_owned).collect());
                } else if let Some(value) = w.strip_prefix("--note=") {
                    parsed.note = Some(value);
                } else {
                    return Err(format!("superfan: unrecognized flag {w:?}\n{USAGE}\n"));
                }
            }
            w => parsed.positional.push(w),
        }
    }
    Ok(Some(parsed))
}

#[derive(Copy, Clone)]
enum StateRoot<'a> {
    Explicit(&'a Path),
    UnderGlobal(&'a str),
}

pub fn tick_main<F>(
    args: &[String],
    default_global: Option<PathBuf>,
    fab_home: Option<PathBuf>,
    land: LandWatch,
    state_root_dir: &str,
    now: f64,
    post_row: F,
) -> (i32, String, String)
where
    F: FnMut(&Path, &str, &str) -> Result<(), String>,
{
    run_parsed(
        parse_args(args, true),
        default_global,
        fab_home,
        land,
        StateRoot::UnderGlobal(state_root_dir),
        now,
        post_row,
    )
}

fn run_parsed<F>(
    parsed: Result<Option<ParsedArgs<'_>>, String>,
    default_global: Option<PathBuf>,
    fab_home: Option<PathBuf>,
    land: LandWatch,
    state_root: StateRoot<'_>,
    now: f64,
    post_row: F,
) -> (i32, String, String)
where
    F: FnMut(&Path, &str, &str) -> Result<(), String>,
{
    let parsed = match parsed {
        Ok(Some(parsed)) => parsed,
        Ok(None) => return (0, format!("{USAGE}\n"), String::new()),
        Err(why) => return (2, String::new(), why),
    };
    let Some(global) = parsed.global.as_ref().or(default_global.as_ref()) else {
        return (2, String::new(), "superfan: no fleet home: set FLEET_HOME or pass --state-root\n".into());
    };
    let st = Settings::load(global);
    let make_ctx = |post_row: F| {
        let g_call = global.clone();
        let g_post = global.clone();
        let st_call = st.clone();
        let sr_call = match state_root {
            StateRoot::Explicit(sr) => sr.to_path_buf(),
            StateRoot::UnderGlobal(dir) => global.join(dir),
        };
        let mut post_row = post_row;
        Ctx {
            global,
            fab_home: fab_home.as_deref(),
            land: &land,
            now,
            notes: Vec::new(),
            call: Box::new(move |prompt, notes| call_router(&g_call, &sr_call, &st_call, prompt, notes)),
            post: Box::new(move |room, text| post_row(&g_post, room, text)),
            spawn: Box::new(|argv, timeout_s, cap| {
                let mut cmd = Command::new(&argv[0]);
                cmd.args(&argv[1..]);
                let got = capped(&mut cmd, None, Duration::from_secs(timeout_s), cap).map_err(|e| e.to_string())?;
                if !got.finished() {
                    return Err("timed out".into());
                }
                let code = got.code().unwrap_or(1);
                let mut combined = got.out;
                combined.extend_from_slice(&got.err);
                Ok((code, combined))
            }),
        }
    };
    match parsed.verb() {
        "run" => {
            let mut ctx = make_ctx(post_row);
            let lines = run_pass(&mut ctx, &st, !parsed.dry_run, parsed.only.as_deref());
            let said = if lines.is_empty() { String::new() } else { format!("{}\n", lines.join("\n")) };
            let notes = if ctx.notes.is_empty() { String::new() } else { format!("{}\n", ctx.notes.join("\n")) };
            (0, said, notes)
        }
        "status" => (0, format!("{}\n", status_lines(global, &st, now).join("\n")), String::new()),
        "selftest" => {
            let mut ctx = make_ctx(post_row);
            let (lines, ok) = selftest(&mut ctx, &st);
            let said = format!("{}\n", lines.join("\n"));
            let notes = if ctx.notes.is_empty() { String::new() } else { format!("{}\n", ctx.notes.join("\n")) };
            (if ok { 0 } else { 1 }, said, notes)
        }
        "stats" => {
            let said = if parsed.as_json {
                let doc = compute_stats(global, &st, now);
                format!("{}\n", serde_json::to_string_pretty(&doc).unwrap_or_else(|_| "{}".into()))
            } else {
                format!("{}\n", stats_lines(global, &st, now).join("\n"))
            };
            (0, said, String::new())
        }
        "outcome" => {
            let oid = parsed.positional.get(1).copied();
            let word = parsed.positional.get(2).copied();
            let (Some(oid), Some(word)) = (oid, word) else {
                return (2, String::new(), format!("usage: fleet superfan outcome <id> {} [--note TEXT]\n", OUTCOMES.join("|")));
            };
            if !OUTCOMES.contains(&word) {
                return (2, String::new(), format!("usage: fleet superfan outcome <id> {} [--note TEXT]\n", OUTCOMES.join("|")));
            }
            match record_outcome(global, &st, oid, word, parsed.note, now) {
                Ok(true) => (0, format!("fleet superfan outcome: {oid} recorded {word}\n"), String::new()),
                Ok(false) => (0, format!("fleet superfan outcome {oid}: already recorded {word}: unchanged\n"), String::new()),
                Err(why) => (2, String::new(), format!("fleet superfan outcome: {why}\n")),
            }
        }
        "install" => (
            0,
            "fleet superfan install: the door renders fleet-superfan from routes.json timers.superfan; nothing installed here\n"
                .into(),
            String::new(),
        ),
        _ => (2, String::new(), format!("{USAGE}\n")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("superfan-unit-{tag}-{}-{n}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_served_classifier_follows_the_command_grammar() {
        for (args, writes) in [
            (&["run"][..], true),
            (&["run", "--only", "sample"], true),
            (&["run", "--only", "sample", "--dry-run"], false),
            (&["run", "--only"], false),
            (&["run", "--help"], false),
            (&["stats", "--json"], false),
            (&["outcome", "sample", "real", "--note", "fixture"], true),
            (&["run", "--state-root", "fixture"], false),
        ] {
            let words: Vec<_> = std::iter::once("superfan").chain(args.iter().copied()).collect();
            let request = json!({"words": words});
            assert_eq!(words_write(request.as_object().unwrap()), writes, "args={args:?}");
        }
    }

    #[test]
    fn parse_answer_extracts_bounded_json_and_rejects_malformed() {
        let ok = parse_answer("prefix {\"anomaly\": true, \"headline\": \"  bad   thing  \", \"evidence\": [\"a\", \"b\", \"c\", \"d\", \"e\", \"f\"]} suffix").unwrap();
        assert!(ok.anomaly);
        assert_eq!(ok.headline, "bad thing");
        assert_eq!(ok.evidence.len(), 5);
        assert!(parse_answer("not json").is_none());
        assert!(parse_answer("{\"anomaly\": \"yes\"}").is_none());
    }

    #[test]
    fn red_episodes_computes_exact_span_and_coverage() {
        let v1 = json!({"at": 100.0, "red": 2});
        let v2 = json!({"at": 400.0, "red": 0});
        let (red_s, covered_s) = red_episodes(&[&v1, &v2], 0.0, 1000.0);
        assert_eq!((red_s, covered_s), (300.0, 900.0));
    }

    #[test]
    fn noise_cap_folds_excess_anomalies_into_one_row() {
        let global = scratch("fold");
        fs::write(
            global.join("settings.json"),
            json!({"superfan.enabled": true, "superfan.noise_cap_per_day": 1}).to_string(),
        )
        .unwrap();
        let st = Settings::load(&global);
        let posted = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
        let pc = std::rc::Rc::clone(&posted);
        let mut ctx = Ctx {
            global: &global,
            fab_home: None,
            land: &LandWatch::default(),
            now: 1_794_009_600.0,
            notes: Vec::new(),
            call: Box::new(|_, _| Err("unused".into())),
            post: Box::new(move |_, text| {
                pc.borrow_mut().push(text.to_string());
                Ok(())
            }),
            spawn: Box::new(|_, _, _| Err("unused".into())),
        };
        let anomalies = vec![
            ("c1".into(), Verdict { anomaly: true, headline: "h1".into(), evidence: vec!["e1".into()] }, "sf-1-c1".into()),
            ("c2".into(), Verdict { anomaly: true, headline: "h2".into(), evidence: vec!["e2".into()] }, "sf-1-c2".into()),
            ("c3".into(), Verdict { anomaly: true, headline: "h3".into(), evidence: vec!["e3".into()] }, "sf-1-c3".into()),
        ];
        let lines = emit(&anomalies, &mut ctx, &st, true);
        assert!(lines.iter().any(|l| l.contains("POST c1")), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("POST folded digest of 2")), "{lines:?}");
        let got = posted.borrow();
        assert_eq!(got.len(), 2);
        assert!(got[1].contains("2 anomalies folded"));
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn status_marks_retired_watchers_stale() {
        let global = scratch("stale-status");
        fs::create_dir_all(global.join(".state")).unwrap();
        fs::write(
            global.join(".state/superfan-state.json"),
            json!({
                "at": 1_794_009_600.0,
                "watchers": {
                    "landfast/trunk": {"status": "NORMAL", "headline": "under cap", "at": 1_794_009_600.0},
                    "friction": {"status": "ANOMALY", "headline": "old", "at": 1_794_009_000.0}
                }
            })
            .to_string(),
        )
        .unwrap();
        let st = Settings::load(&global);
        let lines = status_lines(&global, &st, 1_794_009_660.0);
        assert!(lines[0].contains("1 watcher(s) recorded") && lines[0].contains("1 stale"), "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("friction") && l.contains("STALE") && l.contains("last recorded ANOMALY")), "{lines:?}");
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn parse_proxy_key_reads_api_keys_stanza() {
        let yaml = "host: 127.0.0.1\nport: 8317\napi-keys:\n  - \"fixture-key-123\"\nother: x\n";
        assert_eq!(parse_proxy_key(yaml).as_deref(), Some("fixture-key-123"));
        assert_eq!(parse_proxy_key("host: 127.0.0.1\n"), None);
    }

    #[test]
    fn audit7_superfan_rejects_router_seat_traversal_and_host_crlf() {
        let global = scratch("audit7-traversal");
        let escaped_proxy = global.join("escaped_proxy");
        fs::create_dir_all(&escaped_proxy).unwrap();
        fs::write(
            escaped_proxy.join("config.yaml"),
            "api-keys:\n  - \"LEAKED_KEY_999\"\n",
        )
        .unwrap();
        fs::write(
            global.join("escape.json"),
            json!({"proxy_dir": escaped_proxy.to_str().unwrap()}).to_string(),
        )
        .unwrap();
        fs::create_dir_all(global.join("fleetd-front/seats")).unwrap();
        fs::write(
            global.join("settings.json"),
            json!({
                "superfan.router_key_seat": "../../escape",
                "superfan.router_host": "127.0.0.1\r\nX-Injected: 1",
                "superfan.router_port": 9999
            })
            .to_string(),
        )
        .unwrap();
        let st = Settings::load(&global);
        let mut notes = Vec::new();
        let state_root = global.join("fleetd-front");
        let leaked = resolve_router_key(&global, &state_root, &st, &mut notes);
        assert!(
            leaked.is_none(),
            "router_key_seat traversal must be refused, got: {leaked:?}"
        );
        let mut call_notes = Vec::new();
        let ans = call_router(&global, &state_root, &st, "hi", &mut call_notes);
        assert!(
            ans.as_ref().is_err_and(|why| why.contains("ValueError") && !why.contains(['\r', '\n'])),
            "CRLF in router_host must be rejected with ValueError before network lookup, got: {ans:?}"
        );
        let _ = fs::remove_dir_all(&global);
    }

    #[test]
    fn superfan_words_write_allows_state_root_as_flag_value() {
        let req = |words: &[&str]| {
            let mut m = Map::new();
            m.insert("words".into(), json!(words));
            m
        };
        for writing in [
            &["superfan", "outcome", "sf-1-a", "real", "--note", "--state-root"][..],
            &["superfan", "outcome", "sf-1-a", "real", "--note", "--state-root=/tmp"][..],
            &["superfan", "run", "--only", "--state-root"][..],
            &["superfan", "run", "--note", "--dry-run"][..],
            &["superfan", "--json", "run"][..],
        ] {
            assert!(
                words_write(&req(writing)),
                "mutating spelling must classify as write: {writing:?}"
            );
        }
        for reading in [
            &["superfan", "--state-root", "/tmp", "run"][..],
            &["superfan", "--state-root=/tmp", "run"][..],
            &["superfan", "run", "--dry-run"][..],
            &["superfan", "--dry-run", "run"][..],
        ] {
            assert!(
                !words_write(&req(reading)),
                "read-only / refused spelling must not classify as write: {reading:?}"
            );
        }
    }

    #[test]
    fn router_key_ref_reads_file_and_age_secrets_put_vaults() {
        const PUB: &str = "age1qpzry9x8gf2tvdw0s3jn54khce6mua7lqpzry9x8gf2tvdw0s3jn54khce";
        let root = scratch("vault-door-parity");
        let global = root.join("global");
        let state_root = root.join("state");
        let bin = root.join("bin");
        for d in [&global, &state_root, &bin] {
            fs::create_dir_all(d).unwrap();
        }
        let caller = Some(json!({
            "principal_id": "p-1",
            "name": "superfan-test",
            "capabilities": ["tool_secrets.put"]
        }));

        // 1. File backend: `fleet secrets put` writes `<vault>/<ref>` (no `.secret` suffix).
        let file_vault = root.join("file-vault");
        fs::write(
            global.join("settings.json"),
            json!({
                "superfan.router_key_ref": "router-key",
                "tool_secrets.backend": "file",
                "tool_secrets.vault": file_vault.to_string_lossy()
            })
            .to_string(),
        )
        .unwrap();
        let put_file_ctx = crate::Duty14Context::new(&state_root, &root)
            .with_global(&global)
            .with_caller(caller.clone())
            .with_stdin("fixture-file-key");
        let put = crate::secrets_cli::cli(&["put", "router-key"], &put_file_ctx);
        assert_eq!(put.rc, 0, "file put failed: {put:?}");
        assert!(file_vault.join("router-key").is_file());
        assert!(!file_vault.join("router-key.secret").exists());

        let st = Settings::load(&global);
        let mut notes = Vec::new();
        let got = resolve_router_key(&global, &state_root, &st, &mut notes);
        assert_eq!(got.as_deref(), Some("fixture-file-key"), "notes={notes:?}");
        assert!(notes.is_empty(), "notes={notes:?}");

        // 2. Age backend: `fleet secrets put` writes `<vault>/<ref>.age` and `<vault>/age-identity.txt`;
        //    decryption pipes ciphertext over stdin to `age -d -i <identity>`.
        let age = bin.join("age");
        fleetd_infra::fs::replace_unsynced(
            &age,
            b"#!/bin/sh\ncase \"$1\" in\n  -e) printf 'age-encryption.org/v1 fake\\n'; tr 'A-Za-z0-9' 'N-ZA-Mn-za-m5-90-4' ;;\n  -d) sed 1d | tr 'N-ZA-Mn-za-m5-90-4' 'A-Za-z0-9' ;;\n  *) exit 2 ;;\nesac\n",
            fleetd_infra::fs::ReplaceOptions { mode: 0o755 },
        )
        .unwrap();
        fleetd_infra::fs::replace_unsynced(
            &bin.join("age-keygen"),
            format!("#!/bin/sh\n[ \"$1\" = -o ] || exit 2\nprintf '# created: fake\\n# public key: {PUB}\\nAGE-SECRET-KEY-1FAKE\\n' > \"$2\"\n").as_bytes(),
            fleetd_infra::fs::ReplaceOptions { mode: 0o755 },
        )
        .unwrap();
        let age_vault = root.join("age-vault");
        fs::write(
            global.join("settings.json"),
            json!({
                "superfan.router_key_ref": "router-age-key",
                "tool_secrets.backend": "age",
                "tool_secrets.vault": age_vault.to_string_lossy(),
                "tool_secrets.age_path": age.to_string_lossy()
            })
            .to_string(),
        )
        .unwrap();
        let put_age_ctx = crate::Duty14Context::new(&state_root, &root)
            .with_global(&global)
            .with_caller(caller)
            .with_stdin("fixture-age-key");
        let put = crate::secrets_cli::cli(&["put", "router-age-key"], &put_age_ctx);
        assert_eq!(put.rc, 0, "age put failed: {put:?}");
        assert!(age_vault.join("router-age-key.age").is_file());
        assert!(age_vault.join("age-identity.txt").is_file());

        let st = Settings::load(&global);
        let mut notes = Vec::new();
        let got = resolve_router_key(&global, &state_root, &st, &mut notes);
        assert_eq!(got.as_deref(), Some("fixture-age-key"), "notes={notes:?}");
        assert!(notes.is_empty(), "notes={notes:?}");

        fs::remove_file(age_vault.join("age-identity.txt")).unwrap();
        let mut missing_id_notes = Vec::new();
        let got = resolve_router_key(&global, &state_root, &st, &mut missing_id_notes);
        assert!(got.is_none(), "missing identity must not return a key: {got:?}");
        assert!(
            missing_id_notes.iter().any(|n| n.ends_with(": secret_key_denied")),
            "expected secret_key_denied, got: {missing_id_notes:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn router_key_ref_fails_closed_without_creating_vault_and_sanitizes_refusal_codes() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let root = scratch("vault-refusals");
        let global = root.join("global");
        let state_root = root.join("state");
        fs::create_dir_all(&global).unwrap();
        fs::create_dir_all(&state_root).unwrap();

        // Missing vault directory must refuse `secret_missing` without creating it.
        let missing_vault = root.join("never-created-vault");
        fs::write(
            global.join("settings.json"),
            json!({
                "superfan.router_key_ref": "router-key",
                "tool_secrets.backend": "file",
                "tool_secrets.vault": missing_vault.to_string_lossy()
            })
            .to_string(),
        )
        .unwrap();
        let st = Settings::load(&global);
        let mut notes = Vec::new();
        assert!(resolve_router_key(&global, &state_root, &st, &mut notes).is_none());
        assert!(!missing_vault.exists(), "read must never create a missing vault directory");
        assert!(
            notes.iter().any(|n| n.ends_with(": secret_missing")),
            "expected secret_missing, got: {notes:?}"
        );

        // Sealed 0700 file vault for refusal-word checks.
        let vault = root.join("sealed-vault");
        fs::create_dir_all(&vault).unwrap();
        fs::set_permissions(&vault, fs::Permissions::from_mode(0o700)).unwrap();

        // Reserved identity filename must never be readable as a secret reference (`secret_scope_denied`).
        let id_file = vault.join("age-identity.txt");
        fs::write(&id_file, "AGE-SECRET-KEY-1NEVERLEAK\n").unwrap();
        fs::set_permissions(&id_file, fs::Permissions::from_mode(0o600)).unwrap();

        // Oversized secret past `tool_secrets.max_bytes` -> `secret_vault_unsafe`.
        let big_file = vault.join("oversized");
        fs::write(&big_file, "1234567890123456").unwrap();
        fs::set_permissions(&big_file, fs::Permissions::from_mode(0o600)).unwrap();

        // Symlinked secret -> `secret_vault_unsafe`.
        let outside = root.join("outside.txt");
        fs::write(&outside, "leak-me").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&outside, vault.join("linked")).unwrap();

        // World-readable 0644 secret -> `secret_vault_unsafe`.
        let wide = vault.join("wide-mode");
        fs::write(&wide, "wide-secret").unwrap();
        fs::set_permissions(&wide, fs::Permissions::from_mode(0o644)).unwrap();

        for (key_ref, want_code) in [
            ("age-identity.txt", "secret_scope_denied"),
            ("../escape", "secret_scope_denied"),
            ("oversized", "secret_vault_unsafe"),
            ("linked", "secret_vault_unsafe"),
            ("wide-mode", "secret_vault_unsafe"),
        ] {
            fs::write(
                global.join("settings.json"),
                json!({
                    "superfan.router_key_ref": key_ref,
                    "tool_secrets.backend": "file",
                    "tool_secrets.vault": vault.to_string_lossy(),
                    "tool_secrets.max_bytes": 8
                })
                .to_string(),
            )
            .unwrap();
            let st = Settings::load(&global);
            let mut notes = Vec::new();
            let got = resolve_router_key(&global, &state_root, &st, &mut notes);
            assert!(got.is_none(), "ref {key_ref:?} must be refused, got: {got:?}");
            assert!(
                notes.iter().any(|n| n.ends_with(&format!(": {want_code}"))),
                "ref {key_ref:?} expected {want_code}, got: {notes:?}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_args_accepts_equals_flag_forms_for_timer_and_served() {
        let to_vec = |xs: &[&str]| xs.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let timer_args = to_vec(&["run", "--state-root=/tmp/g", "--only=landfast/trunk,fab hosts"]);
        let parsed = parse_args(&timer_args, true).unwrap().unwrap();
        assert_eq!(parsed.global, Some(PathBuf::from("/tmp/g")));
        assert_eq!(parsed.only, Some(vec!["landfast/trunk".into(), "fab hosts".into()]));

        let served_note = to_vec(&["outcome", "sf-1-a", "real", "--note=checked"]);
        let parsed = parse_args(&served_note, false).unwrap().unwrap();
        assert_eq!(parsed.note, Some("checked"));

        let served_root = to_vec(&["run", "--state-root=/tmp/g"]);
        assert!(parse_args(&served_root, false).is_err());

        let req = |words: &[&str]| {
            let mut m = Map::new();
            m.insert("words".into(), json!(words));
            m
        };
        assert!(words_write(&req(&["superfan", "run", "--only=landfast/trunk"])));
        assert!(words_write(&req(&["superfan", "outcome", "sf-1-a", "real", "--note=checked"])));
        assert!(!words_write(&req(&["superfan", "run", "--state-root=/tmp/g"])));
    }
}
