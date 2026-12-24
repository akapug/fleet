//! The expert library: `fleet expert` and `fleet session experts`, over ONE registry, `<global>/session-experts.json` (an object keyed by session id).
//!
//! Every read-modify-write holds the sibling `session-experts.json.lock` for `handoff.experts_lock_wait_s`, reads the file
//! strictly ([`read_strict`]: a registry that will not parse is refused, never rewritten as `{}`, which would erase every
//! other expert) and replaces it whole (fleetd_infra::fs::replace_atomic). A busy registry writes nothing.
//!
//! Served: `expert list | for-files | expire | build | rebuild | open | ask | ask --status | ask --dry-run`, and `session
//! experts` bare, `--register`, `--refresh`, `--retire`, `--drift-apply`. A live `ask` runs on a fork of the session
//! ([`crate::expert_fork`]), never on the session itself. Refused by name with nothing written (rc 2): `open --at` (the
//! elder door), `open --apply` on the Claude --bg host, a cross-family `ask`, and `build --session`.

use crate::pytext::{clip, epoch_ts, py_repr, truthy};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{LockGuard, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const FILE: &str = "session-experts.json";
pub const BUSY_RC: i32 = 75;

pub const USAGE: &str = "usage: fleet expert list [--json]\n       fleet expert ask <topic|session> <question...> [--repo PATH] [--family FAMILY] [--cold] [--dry-run] [--json]\n       fleet expert ask --status <ask_id> [--json]\n       fleet expert open <topic> [--repo PATH] [--family FAMILY] [--at SHA] [--apply] [--json]\n       fleet expert build <topic> [--session SID] [--repo PATH] [--files F1,F2] [--rows R1,R2] [--tasks T1,T2] [--seat NAME] [--limit N] [--dry-run] [--json]\n       fleet expert for-files <path...> [--json]\n       fleet expert expire [--topic TOPIC] [--apply] [--json]\n       fleet expert rebuild <topic> [--repo PATH] [--dry-run] [--json]";
pub const SESSION_USAGE: &str = "usage: fleet session experts [--register <sid> --domain D [--note N] [--face G]] [--refresh <sid>] [--retire <sid> [--to <sid2>]] [--drift-apply '<row json>']";
pub const SESSION_WRITES: [&str; 4] = ["--register", "--refresh", "--retire", "--drift-apply"];

/// The registry, one row per session id, in key order.
pub type Table = BTreeMap<String, Value>;

/// Why a registry step did not happen: the lock stayed held, or the registry (or a step) is wrong.
#[derive(Debug)]
pub enum Fault {
    Busy,
    Bad(String),
}

impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Fault::Busy => f.write_str("the experts registry stayed busy"),
            Fault::Bad(why) => f.write_str(why),
        }
    }
}

impl From<String> for Fault {
    fn from(why: String) -> Fault {
        Fault::Bad(why)
    }
}

/// What the idle pass and `expert expire` read: `experts.idle_expire_s`, `handoff.experts_lock_wait_s` and
/// `experts.claude_bg_host`. The resident binds it from its own settings seam; the verbs from [`Knobs`].
#[derive(Debug, Clone, Copy)]
pub struct Expiry {
    pub idle_s: f64,
    pub lock_wait_s: f64,
    pub bg_host: bool,
}

/// Every setting the verbs read, resolved once per call from the settings file and the shipped catalog (duty 2's
/// `fleet_setting`): never a literal of this module's own.
#[derive(Debug, Clone)]
pub struct Knobs {
    pub expiry: Expiry,
    pub diff_rebuild_lines: i64,
    pub cross_family_pack_tokens: i64,
    pub cv_exe: String,
    pub cv_timeout_s: f64,
    pub stale_d: i64,
    pub face_max_chars: usize,
    pub sessions_all: usize,
    pub cv_tmpdir: Option<String>,
    pub(crate) ask_model: String,
    pub(crate) ask_timeout_s: f64,
    /// `experts.ask_warm_ttl_s`: the ceiling on the prompt-cache TTL a session is judged warm against.
    pub(crate) ask_warm_ttl_s: f64,
    /// `seats.claude_exe`: the Claude Code program a fork runs.
    pub(crate) claude_exe: String,
    /// `experts.ask_allowed_tools`: the tools an ask's fork may run; it is refused every other call.
    pub(crate) ask_allowed_tools: Vec<String>,
    /// `experts.ask_stream_keep_kib`: how much of a fork's stream-json tail is kept beside its ask record, in KiB.
    pub(crate) ask_stream_keep_kib: usize,
    /// `door.hook_homes`: the Claude config homes a session id's transcript is looked up under.
    pub(crate) hook_homes: Vec<String>,
}

impl Knobs {
    /// Resolve every key through `get` (the settings file, else the shipped catalog). A key that does not read as its
    /// type is an error naming it, never a default.
    pub fn read(get: &dyn Fn(&str) -> Result<Value, String>) -> Result<Knobs, String> {
        let num = |key: &str| -> Result<f64, String> {
            match get(key)? {
                Value::Number(n) => n.as_f64().filter(|f| f.is_finite()).ok_or_else(|| format!("{key} is not a finite number")),
                Value::String(s) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()).ok_or_else(|| format!("{key} is not a finite number ({s:?})")),
                other => Err(format!("{key} is not a number ({other})")),
            }
        };
        let cv_exe = match get("sessions.cv_exe")? {
            Value::String(s) => s,
            Value::Null => String::new(),
            other => return Err(format!("sessions.cv_exe is not text ({other})")),
        };
        let tmpdir = match get("sessions.cv_tmpdir") {
            Ok(Value::String(s)) if !s.trim().is_empty() => Some(s),
            _ => None,
        };
        let ask_model = match get("experts.ask_model") {
            Ok(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
            Ok(Value::String(_)) | Ok(Value::Null) | Err(_) => "claude-opus-5-5".to_owned(),
            Ok(other) => return Err(format!("experts.ask_model is not text ({other})")),
        };
        let ask_timeout_s = match get("experts.ask_timeout_s") {
            Ok(Value::Null) | Err(_) => 180.0,
            Ok(_) => {
                let t = num("experts.ask_timeout_s")?;
                if t <= 0.0 {
                    return Err(format!("experts.ask_timeout_s must be positive ({t})"));
                }
                t
            }
        };
        let ask_warm_ttl_s = match get("experts.ask_warm_ttl_s") {
            Ok(Value::Null) | Err(_) => 3600.0,
            Ok(_) => {
                let t = num("experts.ask_warm_ttl_s")?;
                if t <= 0.0 {
                    return Err(format!("experts.ask_warm_ttl_s must be positive ({t})"));
                }
                t
            }
        };
        let claude_exe = match get("seats.claude_exe") {
            Ok(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
            Ok(Value::String(_)) | Ok(Value::Null) | Err(_) => "claude".to_owned(),
            Ok(other) => return Err(format!("seats.claude_exe is not text ({other})")),
        };
        let ask_allowed_tools = match get("experts.ask_allowed_tools")? {
            Value::Array(words) => words.iter()
                .map(|w| w.as_str().filter(|t| allowed_tool_word(t)).map(str::to_owned)
                    .ok_or_else(|| format!("experts.ask_allowed_tools holds {w}, no tool name (a name, or a name and its rule in parentheses)")))
                .collect::<Result<Vec<String>, String>>()?,
            other => return Err(format!("experts.ask_allowed_tools is not a list of tool names ({other})")),
        };
        let ask_stream_keep_kib = match get("experts.ask_stream_keep_kib") {
            Ok(Value::Null) | Err(_) => 256,
            Ok(_) => {
                let k = num("experts.ask_stream_keep_kib")?;
                if k < 0.0 || k.fract() != 0.0 {
                    return Err(format!("experts.ask_stream_keep_kib must be a whole number of KiB, 0 or more ({k})"));
                }
                k as usize
            }
        };
        let hook_homes = match get("door.hook_homes") {
            Ok(Value::Array(words)) => words.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
            Ok(Value::String(s)) => s.split(|c: char| c == ',' || c.is_whitespace()).filter(|w| !w.is_empty()).map(str::to_owned).collect(),
            _ => Vec::new(),
        };
        Ok(Knobs {
            expiry: Expiry {
                idle_s: num("experts.idle_expire_s")?.trunc(),
                lock_wait_s: num("handoff.experts_lock_wait_s")?,
                bg_host: truthy(&get("experts.claude_bg_host")?),
            },
            diff_rebuild_lines: num("experts.diff_rebuild_lines")? as i64,
            cross_family_pack_tokens: num("experts.cross_family_pack_tokens")? as i64,
            cv_exe,
            cv_timeout_s: num("sessions.cv_timeout_s")?,
            stale_d: num("sessions.expert_stale_d")? as i64,
            face_max_chars: num("face.max_chars")?.max(1.0) as usize,
            sessions_all: num("console.sessions_all")?.max(1.0) as usize,
            cv_tmpdir: tmpdir,
            ask_model,
            ask_timeout_s,
            ask_warm_ttl_s,
            claude_exe,
            ask_allowed_tools,
            ask_stream_keep_kib,
            hook_homes,
        })
    }
}

impl Knobs {
    /// The cv program, or the one line why no session can be packed or looked up: nothing is started without it.
    fn cv(&self) -> Result<String, String> {
        match crate::sessions::cv_here(&self.cv_exe) {
            Ok(read) => read,
            Err(_) => Err(format!("{}, so no expert session is packed or looked up; nothing ran", crate::sessions::NO_CV_HERE)),
        }
    }
}

/// A word `experts.ask_allowed_tools` may hold: a tool name (letters, digits, `_`), alone or with a rule in parentheses.
fn allowed_tool_word(word: &str) -> bool {
    let (name, rule) = word.split_once('(').map_or((word, None), |(n, r)| (n, Some(r)));
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') && rule.is_none_or(|r| r.ends_with(')'))
}

// ---------------------------------------------------------------------------------------------------------------------
// The registry: path, lock, strict read, whole-file write
// ---------------------------------------------------------------------------------------------------------------------

pub fn registry_path(global: &Path) -> PathBuf {
    global.join(FILE)
}

const MAX_DURATION_S: f64 = 86_400.0 * 365.0;

fn safe_duration_secs(secs: f64, min_s: f64) -> Duration {
    if secs.is_nan() || secs <= min_s {
        fleetd_infra::time::safe_duration_secs(min_s)
    } else {
        fleetd_infra::time::safe_duration_secs(secs.min(MAX_DURATION_S))
    }
}

fn lock(global: &Path, wait_s: f64) -> Result<LockGuard, Fault> {
    let path = global.join(format!("{FILE}.lock"));
    let deadline = Instant::now().checked_add(safe_duration_secs(wait_s, 0.0)).unwrap_or_else(Instant::now);
    LockGuard::exclusive_until(&path, deadline, Duration::from_millis(50))
        .map_err(|_| Fault::Busy)
}

pub fn read_strict(bytes: &[u8]) -> Result<Table, String> {
    let Value::Object(map) = fleetd_infra::json::decode::<Value>(bytes).map_err(|e| e.to_string())? else {
        return Err("invalid expert registry shape".into());
    };
    for (sid, row) in &map {
        let Some(obj) = row.as_object() else {
            return Err("invalid expert registry shape".into());
        };
        if sid.is_empty() {
            return Err("invalid expert registry shape".into());
        }
        if obj.get("domain").and_then(Value::as_str).is_none_or(str::is_empty) {
            return Err("invalid expert domain".into());
        }
        for field in ["handoff", "harness", "seat", "last_refreshed"] {
            if obj.get(field).is_some_and(|v| !v.is_null() && !v.is_string()) {
                return Err(format!("invalid expert {field}"));
            }
        }
        // `row.get("subdomains") or []`: a falsy value reads as the empty list; a truthy one must be all strings.
        if let Some(subs) = obj.get("subdomains").filter(|v| truthy(v)) {
            if !subs.as_array().is_some_and(|a| a.iter().all(Value::is_string)) {
                return Err("invalid expert subdomains".into());
            }
        }
        if obj.get("face").is_some_and(|v| !v.is_null() && !v.is_string()) {
            return Err("invalid expert face".into());
        }
        if let Some(sources) = obj.get("source_faces").filter(|v| !v.is_null()) {
            if !sources.as_object().is_some_and(|o| o.values().all(Value::is_string)) {
                return Err("invalid expert source_faces".into());
            }
        }
    }
    Ok(map.into_iter().collect())
}

/// The registry as it stands: empty when the file is absent, Err when it does not read strictly.
pub fn read(global: &Path) -> Result<Table, String> {
    let path = registry_path(global);
    match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => read_strict(&bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Table::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

// writes: fleet's own
fn write(global: &Path, table: &Table) -> Result<(), String> {
    let path = registry_path(global);
    let doc = serde_json::to_string_pretty(table).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(&path, doc.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", path.display()))
}

/// One read-modify-write under the lock: `edit` answers its result and whether it changed the table; a changed table is
/// written whole, an unchanged one is not touched.
fn with_table<T>(global: &Path, wait_s: f64, edit: impl FnOnce(&mut Table) -> Result<(T, bool), Fault>) -> Result<T, Fault> {
    let _guard = lock(global, wait_s)?;
    let mut table = read(global)?;
    let (out, changed) = edit(&mut table)?;
    if changed {
        write(global, &table)?;
    }
    Ok(out)
}


/// `row.get(key)` when truthy.
fn got<'a>(row: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    row.get(key).filter(|v| truthy(v))
}

/// `row.get(key)` as text when truthy.
fn text<'a>(row: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    got(row, key).and_then(Value::as_str)
}

/// `row.get("topic") or row.get("domain")`.
fn topic_of(row: &Map<String, Value>) -> String {
    text(row, "topic").or_else(|| text(row, "domain")).unwrap_or("").to_owned()
}

/// `row.get("last_used") or row.get("last_refreshed")`.
fn used_of(row: &Map<String, Value>) -> Option<&Value> {
    got(row, "last_used").or_else(|| row.get("last_refreshed"))
}

fn used_text(row: &Map<String, Value>) -> String {
    used_of(row).and_then(Value::as_str).unwrap_or("").to_owned()
}

fn state_of(row: &Map<String, Value>) -> String {
    text(row, "state").unwrap_or("archived").to_owned()
}

fn files_of(row: &Map<String, Value>) -> Vec<String> {
    row.get("files").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect()
}

fn opt(v: Option<&Value>) -> Value {
    v.cloned().unwrap_or(Value::Null)
}

pub fn norm_topic(topic: &str) -> String {
    topic.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn size_class_of(tokens: f64) -> &'static str {
    if tokens <= 0.0 {
        "unknown"
    } else if tokens < 80_000.0 {
        "small"
    } else if tokens < 250_000.0 {
        "medium"
    } else {
        "large"
    }
}

pub fn parse_iso(stamp: Option<&Value>) -> Option<f64> {
    stamp?.as_str().and_then(UtcTimestamp::parse_iso_utc).map(UtcTimestamp::as_unix_f64)
}

pub fn active(table: &Table) -> Vec<(&String, &Map<String, Value>)> {
    table.iter().filter_map(|(sid, row)| row.as_object().map(|r| (sid, r))).filter(|(_, r)| got(r, "retired").is_none()).collect()
}

/// A built-in expert topic seed registered in code so any model family starts from one shared seed
/// even before an estate builds a local session for it (cross-family `bounded-pack` in [`decide_strategy`]).
#[derive(Debug, Clone, Copy)]
pub struct BuiltinTopic {
    pub topic: &'static str,
    pub seed_sid: &'static str,
    pub files: &'static [&'static str],
    pub note: &'static str,
}

/// Canonical built-in expert topics.
pub const BUILTIN_TOPICS: &[BuiltinTopic] = &[
    BuiltinTopic {
        topic: "orchestrator",
        seed_sid: "seed-orchestrator",
        files: &[
            "rust/crates/fleetd-store/src/settings/products_write/lead_handoff.rs",
            "rust/crates/fleetd-store/src/settings/timed.rs",
            "rust/crates/fleetd-bones/src/stack_pass/wake.rs",
            "rust/crates/fleetd-housekeeping/src/settings_lapse.rs",
            "rust/crates/fleetd-seats/src/experts.rs",
        ],
        note: "Orchestrator rotation and lead hand-off seed: shared starting point for any model family taking the lead role.",
    },
];

/// Look up a built-in expert topic by normalized topic name.
pub fn builtin_topic(topic: &str) -> Option<&'static BuiltinTopic> {
    let want = norm_topic(topic);
    BUILTIN_TOPICS.iter().find(|b| norm_topic(b.topic) == want)
}

/// Synthesize a registry-shaped expert row for a built-in topic seed.
pub fn builtin_row(seed: &BuiltinTopic) -> (String, Map<String, Value>) {
    let mut row = Map::new();
    row.insert("domain".into(), json!(seed.topic));
    row.insert("topic".into(), json!(seed.topic));
    row.insert("harness".into(), json!(DEFAULT_HARNESS));
    row.insert("state".into(), json!("archived"));
    row.insert("files".into(), json!(seed.files));
    row.insert("note".into(), json!(seed.note));
    row.insert("builtin".into(), json!(true));
    row.insert("seed_rows".into(), json!([]));
    row.insert("seed_tasks".into(), json!([]));
    (seed.seed_sid.to_owned(), row)
}

/// Find an active expert in `table`, falling back to [`BUILTIN_TOPICS`] when no session is built yet.
pub fn find_expert_or_builtin(table: &Table, topic: &str) -> Option<(String, Map<String, Value>, bool)> {
    if let Some((sid, row)) = find_expert(table, topic) {
        return Some((sid, row, false));
    }
    builtin_topic(topic).map(|seed| {
        let (sid, row) = builtin_row(seed);
        (sid, row, true)
    })
}

pub fn find_expert(table: &Table, topic: &str) -> Option<(String, Map<String, Value>)> {
    let want = norm_topic(topic);
    if want.is_empty() {
        return None;
    }
    let mut hits: Vec<(&String, &Map<String, Value>)> = active(table)
        .into_iter()
        .filter(|(_, r)| norm_topic(&topic_of(r)) == want || norm_topic(text(r, "domain").unwrap_or("")) == want)
        .collect();
    let key = |r: &Map<String, Value>| (r.get("state").and_then(Value::as_str) == Some("warm"), used_text(r));
    hits.sort_by_key(|(_, r)| std::cmp::Reverse(key(r)));
    hits.first().map(|(sid, row)| ((*sid).clone(), (*row).clone()))
}

/// Python `str(p).lstrip("./")`: every leading dot and slash.
fn lstrip_dot_slash(p: &str) -> &str {
    p.trim_start_matches(['.', '/'])
}

/// One `match_files` hit: score, sid, row, the paths it matched.
pub type FileMatch = (i64, String, Map<String, Value>, Vec<String>);

pub fn match_files(table: &Table, paths: &[String]) -> Vec<FileMatch> {
    let want: Vec<&str> = paths.iter().filter(|p| !p.trim().is_empty()).map(|p| lstrip_dot_slash(p)).collect();
    if want.is_empty() {
        return Vec::new();
    }
    let mut ranked = Vec::new();
    for (sid, row) in active(table) {
        let owned: Vec<String> = files_of(row).iter().filter(|f| !f.trim().is_empty()).map(|f| lstrip_dot_slash(f).to_owned()).collect();
        if owned.is_empty() {
            continue;
        }
        let (mut matched, mut score) = (Vec::new(), 0i64);
        for p in &want {
            for o in &owned {
                let o = o.trim_end_matches('/');
                let under = *p == o || p.starts_with(&format!("{o}/"));
                if under || p.contains(o) {
                    matched.push((*p).to_owned());
                    score += if under { 2 } else { 1 };
                    break;
                }
            }
        }
        if score > 0 {
            ranked.push((score, sid.clone(), row.clone(), matched));
        }
    }
    ranked.sort_by_key(|m| std::cmp::Reverse((m.0, used_text(&m.2))));
    ranked
}

// ---------------------------------------------------------------------------------------------------------------------
// git, cv and claude, each bounded
// ---------------------------------------------------------------------------------------------------------------------

const GIT_TIMEOUT: Duration = Duration::from_secs(15);
const CLAUDE_TIMEOUT: Duration = Duration::from_secs(15);

fn git(repo: &str, args: &[&str]) -> Option<fleetd_infra::child::Bounded> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(args)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    let got = fleetd_infra::child::bounded(&mut cmd, Some(b""), GIT_TIMEOUT).ok()?;
    got.finished().then_some(got)
}

pub fn commit_stamp(repo: &str) -> Option<String> {
    if repo.is_empty() || !Path::new(repo).is_dir() {
        return None;
    }
    let done = git(repo, &["rev-parse", "HEAD"]).filter(|d| d.ok())?;
    let sha = done.out_text().trim().to_owned();
    (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
}

pub fn diff_since_commit(repo: &str, since: &str, files: &[String], max_chars: usize) -> Value {
    let head = commit_stamp(repo);
    let fail = |head: &Option<String>| json!({"ok": false, "head": head, "lines": 0, "stat": "", "patch": ""});
    let valid_since = !since.is_empty() && !since.starts_with('-') && !since.bytes().any(|b| b == 0 || b.is_ascii_control());
    let Some(tip) = head.clone().filter(|_| valid_since) else { return fail(&head) };
    if tip == since {
        return json!({"ok": true, "head": tip, "lines": 0, "stat": "", "patch": ""});
    }
    let range = format!("{since}..{tip}");
    let mut spec: Vec<&str> = Vec::new();
    if !files.is_empty() {
        spec.push("--");
        spec.extend(files.iter().filter(|f| !f.is_empty()).map(String::as_str));
    }
    let run = |mode: &str| {
        let mut args = vec!["diff", mode, range.as_str()];
        args.extend(spec.iter().copied());
        git(repo, &args).filter(|d| d.ok())
    };
    let (Some(stat), Some(num)) = (run("--stat"), run("--numstat")) else { return fail(&head) };
    let lines: i64 = num.out_text().lines()
        .map(|row| row.split('\t').take(2).filter_map(|p| p.parse::<i64>().ok()).sum::<i64>())
        .sum();
    let patch = if lines > 0 { run("--unified=2").map(|d| clip(&d.out_text(), max_chars)).unwrap_or_default() } else { String::new() };
    json!({"ok": true, "head": tip, "lines": lines, "stat": stat.out_text().trim(), "patch": patch})
}

pub fn decide_strategy(k: &Knobs, row: &Map<String, Value>, repo: Option<&str>, family: Option<&str>, now: f64) -> Value {
    let harness = text(row, "harness").unwrap_or("claude").to_lowercase();
    let req = family.unwrap_or("").trim().to_lowercase();
    let row_repo = text(row, "repo");
    if row.get("builtin") == Some(&json!(true)) {
        let target_fam = if req.is_empty() { harness.as_str() } else { req.as_str() };
        return json!({
            "mode": "bounded-pack",
            "reason": format!("built-in seed ({target_fam}): bounded cv pack starts any family from one seed"),
            "diff": null,
            "head": commit_stamp(repo.or(row_repo).unwrap_or(""))
        });
    }
    if !req.is_empty() && ![harness.as_str(), "claude-native", "claude-proxy"].contains(&req.as_str()) && !(req == "claude" && harness.starts_with("claude")) {
        return json!({"mode": "bounded-pack", "reason": format!("cross-family ({harness} -> {req}): bounded cv pack avoids whole-session port"),
            "diff": null, "head": commit_stamp(repo.or(row_repo).unwrap_or(""))});
    }
    let last = parse_iso(used_of(row));
    let warm = row.get("state").and_then(Value::as_str) == Some("warm") && last.is_some_and(|t| now - t < k.expiry.idle_s);
    let target = repo.or(row_repo);
    let (Some(target), Some(built)) = (target, text(row, "built_at_commit")) else {
        let reason = if warm { "warm cache hit" } else { "no built_at_commit stamp; resuming archived session" };
        return json!({"mode": if warm { "resume-warm" } else { "resume" }, "reason": reason, "diff": null, "head": target.and_then(commit_stamp)});
    };
    let diff = diff_since_commit(target, built, &files_of(row), 16_000);
    let short = clip(built, 12);
    if diff["ok"] != json!(true) {
        return json!({"mode": "unknown-diff", "reason": format!("UNKNOWN diff since {short} (git diff failed); not claiming unchanged"),
            "head": diff["head"].clone(), "diff": diff});
    }
    let lines = diff["lines"].as_i64().unwrap_or(0);
    let (mode, reason) = if lines == 0 {
        (if warm { "resume-warm" } else { "resume" }, format!("at built_at_commit {short}"))
    } else if lines <= k.diff_rebuild_lines {
        ("resume-with-diff", format!("{lines} diff lines since {short} <= {} threshold", k.diff_rebuild_lines))
    } else {
        ("rebuild", format!("{lines} diff lines since {short} > {} threshold; recipe rebuild cheaper than large diff", k.diff_rebuild_lines))
    };
    json!({"mode": mode, "reason": reason, "head": diff["head"].clone(), "diff": diff})
}

pub fn session_out_dir(global: &Path) -> PathBuf {
    let claude_home = global.parent().unwrap_or(global).join("fleet-demopb-claude-home");
    if claude_home.is_dir() { claude_home.join("projects") } else { global.join("experts-sessions") }
}

pub fn claude_config_dir_for(global: &Path, transcript: Option<&str>) -> Option<String> {
    if let Some(t) = transcript {
        let p = Path::new(t);
        let parts: Vec<_> = p.components().collect();
        if parts.len() >= 4 && parts[parts.len() - 3].as_os_str() == "projects" {
            if let Some(cfg) = p.parent().and_then(Path::parent).and_then(Path::parent) {
                return Some(cfg.display().to_string());
            }
        }
    }
    let candidate = global.parent().unwrap_or(global).join("fleet-demopb-claude-home");
    candidate.is_dir().then(|| candidate.display().to_string())
}

/// The registry's default harness word, stamped when a build names no target seat and the row carries none. Every
/// reader of the registry assumes this word when `harness` is absent ([`is_claude_harness`], [`decide_strategy`],
/// fleetd-console estate_readers `read_experts`), so it is the default's default and never a claim about a seat.
pub const DEFAULT_HARNESS: &str = "claude";

/// A Claude seat (`claude-native`, `claude-proxy`) packs through cv's own `claude` vocabulary: fleet's transport words
/// are not cv harness names (cv 0.20.0 answers `unknown target harness: claude-native`). A vendor family packs under
/// the cv harness its fold port names (`FoldPort.cv` — devin and cursor today, the same seam `foldresume::fold_port`
/// gates fold on). Every other target, and every family whose port names no cv harness, refuses by name with nothing
/// written: a row stamped with a harness the seat does not run is worse than no row.
///
/// `None` for `seat` reads the row's own stamp, else [`DEFAULT_HARNESS`] — the row was built before a target was
/// named, and its stamp is the best claim available.
pub fn resolve_pack_harness(state_root: Option<&Path>, seat: Option<&str>, row: &Map<String, Value>) -> Result<String, String> {
    let Some(seat) = seat.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(text(row, "harness").unwrap_or(DEFAULT_HARNESS).to_lowercase());
    };
    let Some(state_root) = state_root else {
        return Err(format!("seat {seat}: no state root is mounted, so its record cannot be read and the harness it packs under is unknown; nothing ran"));
    };
    let record = crate::record::record_read(state_root, seat).map_err(|e| format!("seat {seat}: {e}"))?;
    let Some(record) = record else {
        return Err(format!("seat {seat} has no record at {}; the harness it packs under is unknown; nothing ran", crate::record::record_path(state_root, seat).display()));
    };
    let harness = text(&record, "harness").unwrap_or_default().trim().to_lowercase();
    if harness == crate::recipe::CLAUDE_NATIVE || harness == crate::recipe::CLAUDE_PROXY {
        return Ok(DEFAULT_HARNESS.to_owned());
    }
    if !harness.is_empty() && harness != crate::recipe::VENDOR_CLI {
        return Err(format!("seat {seat} runs {harness}, a harness fleet cannot pack an expert through; nothing ran"));
    }
    let family = crate::recipe::program_row(&record).map(|row| row.name).unwrap_or("");
    match crate::foldresume::fold_port(&record).and_then(|port| port.cv) {
        Some(cv) => Ok(cv.to_owned()),
        None if family.is_empty() => Err(format!("seat {seat} ({harness}) matches no family in the recipe, so no harness packs an expert from it; nothing ran")),
        None => Err(format!("seat {seat} ({family}) names no cv port, so no harness packs an expert from it; nothing ran")),
    }
}

pub fn build_topic_session(k: &Knobs, topic: &str, repo: Option<&str>, out_dir: &Path, limit: i64, harness: &str) -> Result<(String, Option<String>, i64), String> {
    let cv = k.cv()?;
    std::fs::create_dir_all(out_dir).map_err(|e| format!("cv pack --format session failed: {}: {e}", out_dir.display()))?;
    let mut cmd = Command::new(cv);
    cmd.args(["pack", "--format", "session", "--harness", harness, "--limit"])
        .arg(limit.max(1).to_string())
        .arg("--out").arg(out_dir)
        .args(["--json", "--", topic])
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    if let Some(dir) = repo.map(Path::new).filter(|p| p.is_dir()).and_then(|p| std::fs::canonicalize(p).ok()) {
        cmd.current_dir(dir);
    }
    if let Some(tmp) = k.cv_tmpdir.as_deref().filter(|d| Path::new(d).is_dir()) {
        cmd.env("TMPDIR", tmp);
    }
    let done = fleetd_infra::child::bounded(&mut cmd, Some(b""), safe_duration_secs(k.cv_timeout_s, 0.1))
        .map_err(|e| format!("cv pack --format session failed: {e}"))?;
    if !done.finished() {
        return Err("cv pack --format session failed: timed out (sessions.cv_timeout_s)".into());
    }
    if !done.ok() {
        let said = if done.err.is_empty() { done.out_text() } else { done.err_text() };
        return Err(format!("cv pack --format session failed: {}", clip(said.trim(), 240)));
    }
    let doc: Value = fleetd_infra::json::decode(&done.out).map_err(|e| format!("cv pack --format session returned non-JSON: {e}"))?;
    let pick = |keys: &[&str]| keys.iter().find_map(|key| doc.get(*key).filter(|v| truthy(v)).cloned());
    let as_text = |v: Value| v.as_str().map_or_else(|| v.to_string(), str::to_owned);
    let transcript = pick(&["path", "output_path", "file"]).map(as_text);
    let sid = pick(&["session_id", "sid", "id"]).map(as_text)
        .or_else(|| transcript.as_deref().and_then(|t| Path::new(t).file_stem()).map(|s| s.to_string_lossy().into_owned()))
        .ok_or("cv pack --format session output named no session_id or path")?;
    let mut tokens = pick(&["tokens", "approx_tokens"]).and_then(|v| v.as_f64()).unwrap_or(0.0) as i64;
    if tokens == 0 {
        tokens = transcript.as_deref().and_then(|t| std::fs::metadata(t).ok()).map_or(0, |m| (m.len() / 4) as i64);
    }
    Ok((sid, transcript, tokens))
}

/// `claude ARGS`, pinned to the config home when bound.
fn claude(config_home: Option<&str>, args: &[&str], what: &str) -> Result<fleetd_infra::child::Bounded, String> {
    let mut cmd = crate::expert_fork::claude_command("claude");
    cmd.args(args);
    if let Some(dir) = config_home {
        crate::sessions_catalog::pin_claude_home(&mut cmd, dir);
    }
    let done = fleetd_infra::child::bounded(&mut cmd, Some(b""), CLAUDE_TIMEOUT).map_err(|e| format!("{what} failed ({e})"))?;
    if !done.finished() {
        return Err(format!("{what} failed (timed out)"));
    }
    Ok(done)
}

fn said(done: &fleetd_infra::child::Bounded) -> String {
    let text = if done.err.is_empty() { done.out_text() } else { done.err_text() };
    clip(text.trim(), 300)
}

fn claude_bg_find(needle: &str, config_home: Option<&str>) -> Result<Option<Value>, String> {
    let done = claude(config_home, &["agents", "--json", "--all"], "claude agents")?;
    if !done.ok() {
        return Err(format!("claude agents failed: {}", said(&done)));
    }
    let doc: Value = fleetd_infra::json::decode(&done.out).map_err(|e| format!("claude agents returned non-JSON: {e}"))?;
    let agents = doc.as_array().cloned().ok_or("claude agents returned unexpected payload type")?;
    let needle = needle.trim();
    if needle.is_empty() {
        return Ok(None);
    }
    let (mut bg, mut any) = (Vec::new(), Vec::new());
    for row in agents {
        let Some(obj) = row.as_object() else { continue };
        let rid = obj.get("id").and_then(Value::as_str).unwrap_or("");
        let rsid = obj.get("sessionId").and_then(Value::as_str).unwrap_or("");
        let hit = rid == needle || rsid == needle || (needle.len() >= 8 && rsid.starts_with(needle)) || (rid.len() >= 8 && needle.starts_with(rid));
        if hit {
            if obj.get("kind").and_then(Value::as_str) == Some("background") { bg.push(row) } else { any.push(row) }
        }
    }
    Ok(bg.into_iter().next().or_else(|| any.into_iter().next()))
}

fn valid_bg_id(bg_id: &str) -> bool {
    !bg_id.is_empty() && !bg_id.starts_with('-') && !bg_id.bytes().any(|b| b <= 0x20 || b == 0x7f)
}

pub fn claude_bg_verb(verb: &str, bg_id: &str, config_home: Option<&str>) -> Result<(), String> {
    if !valid_bg_id(bg_id) {
        return Err(format!("invalid background id: {bg_id}"));
    }
    let done = claude(config_home, &[verb, bg_id], &format!("claude {verb}"))?;
    if done.ok() {
        return Ok(());
    }
    let text = said(&done);
    let what = if verb == "stop" { "background stop unconfirmed" } else { "background removal unconfirmed" };
    Err(if text.is_empty() { what.to_owned() } else { text })
}

fn py_str(v: &Value) -> String {
    crate::pytext::py_str(Some(v))
}

fn claude_bg_close(global: &Path, sid: &str, row: &Map<String, Value>) -> Result<(), String> {
    let config_home = got(row, "config_home").map(py_str).or_else(|| claude_config_dir_for(global, text(row, "transcript")));
    let mut bg_id = got(row, "bg_agent_id").map(py_str);
    if bg_id.is_none() {
        if let Some(found) = claude_bg_find(sid, config_home.as_deref())?.and_then(|v| v.as_object().cloned()) {
            bg_id = Some(got(&found, "id").map(py_str).ok_or("background job has no confirmed id")?);
        }
    }
    let Some(bg_id) = bg_id else { return Ok(()) };
    claude_bg_verb("stop", &bg_id, config_home.as_deref())?;
    claude_bg_verb("rm", &bg_id, config_home.as_deref())
}

fn is_claude_harness(row: &Map<String, Value>) -> bool {
    got(row, "harness").map_or_else(|| "claude".to_owned(), py_str).trim().to_lowercase().starts_with("claude")
}

// ---------------------------------------------------------------------------------------------------------------------
// The library's writes
// ---------------------------------------------------------------------------------------------------------------------

pub fn expire_idle(global: &Path, e: Expiry, apply: bool, topic: Option<&str>, now: f64) -> Result<Vec<Value>, Fault> {
    let want = topic.map(norm_topic);
    with_table(global, e.lock_wait_s, |table| {
        let (mut expired, mut changed) = (Vec::new(), false);
        for (sid, row_v) in table.iter_mut() {
            let Some(row) = row_v.as_object_mut() else { continue };
            if got(row, "retired").is_some() || row.get("state").and_then(Value::as_str) != Some("warm") {
                continue;
            }
            let last = parse_iso(used_of(row));
            match &want {
                Some(want) if *want != norm_topic(&topic_of(row)) && *want != norm_topic(text(row, "domain").unwrap_or("")) => continue,
                Some(_) => {}
                None if last.is_none_or(|t| now - t < e.idle_s) => continue,
                None => {}
            }
            let mut entry = json!({"sid": sid, "topic": topic_of(row), "idle_s": last.map_or(0, |t| (now - t) as i64),
                "built_at_commit": opt(row.get("built_at_commit")), "archived": apply});
            if apply {
                if e.bg_host && is_claude_harness(row) {
                    if let Err(why) = claude_bg_close(global, sid, row) {
                        entry["archived"] = json!(false);
                        entry["cleanup_error"] = json!(why);
                        expired.push(entry);
                        continue;
                    }
                }
                if got(row, "built_at_commit").is_none() {
                    if let Some(sha) = text(row, "repo").and_then(commit_stamp) {
                        row.insert("built_at_commit".into(), json!(sha));
                        entry["built_at_commit"] = json!(sha);
                    }
                }
                row.insert("state".into(), json!("archived"));
                row.insert("archived_at".into(), json!(epoch_ts(now)));
                row.remove("bg_agent_id");
                changed = true;
            }
            expired.push(entry);
        }
        Ok((expired, changed))
    })
}

const MAX_SEED_CHARS: usize = 16_000;

pub struct SeedRow {
    pub value: Value,
    pub text: String,
}

pub struct SeedTask {
    pub value: Value,
    pub text: String,
}

fn bounded_seed(text: String) -> String {
    if text.chars().count() > MAX_SEED_CHARS {
        let cut: String = text.chars().take(MAX_SEED_CHARS).collect();
        format!("{cut}\n... [seed truncated to {MAX_SEED_CHARS} chars]")
    } else {
        text
    }
}

fn seed_texts(rows: &[SeedRow], tasks: &[SeedTask]) -> (Vec<Value>, Vec<Value>) {
    let row = |r: &SeedRow| json!({"id": r.value.get("id"), "room": r.value.get("room"), "from": r.value.get("from"),
        "ts": r.value.get("ts"), "text": bounded_seed(r.text.clone())});
    let task = |t: &SeedTask| json!({"id": t.value.get("id"), "title": t.value.get("title"), "text": bounded_seed(t.text.clone())});
    (rows.iter().map(row).collect(), tasks.iter().map(task).collect())
}

pub type SeedRowReader = Arc<dyn Fn(&[String]) -> Vec<Result<SeedRow, String>> + Send + Sync>;
pub type SeedTaskReader = Arc<dyn Fn(&[String]) -> Vec<Result<SeedTask, String>> + Send + Sync>;

#[derive(Debug, Clone, Default)]
pub struct Recipe {
    pub repo: Option<String>,
    pub files: Vec<String>,
    pub tokens: i64,
    pub transcript: Option<String>,
    pub seat: Option<String>,
    pub config_home: Option<String>,
    pub session_cwd: Option<String>,
    /// The cv `--harness` name this expert was packed under, resolved from its target seat
    /// ([`resolve_pack_harness`]). `None` stamps the Claude transport the registry's readers default to.
    pub harness: Option<String>,
    pub seed_rows: Vec<Value>,
    pub seed_tasks: Vec<Value>,
    /// The session `--session` folded its topic fold from, read-only; the new expert is never that sid itself.
    pub source_session: Option<String>,
}

fn ids_of(seeds: &[Value]) -> Vec<String> {
    seeds.iter().filter_map(|v| v.get("id").and_then(Value::as_str)).map(str::to_owned).collect()
}

/// The seeds a row already carries (`seed_rows` / `seed_tasks`), for a rebuild to re-register: the ids alone, as the
/// row stamps them. `[]` when the row carries none.
fn seed_json_of(row: &Map<String, Value>, key: &str) -> Vec<Value> {
    row.get(key).and_then(Value::as_array).map(|a| a.to_vec()).unwrap_or_default()
}

fn normalize_task_id(token: &str) -> Option<String> {
    let tok = token.trim();
    if tok.is_empty() {
        return None;
    }
    let rest = match tok.strip_prefix('#') {
        Some(rest) => rest.trim(),
        None => match tok.strip_prefix("task/") {
            Some(rest) => rest.trim(),
            None => tok,
        },
    };
    task_token_ok(rest).then(|| format!("task/{rest}"))
}

fn task_token_ok(tok: &str) -> bool {
    let mut chars = tok.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    let mut tail = 0;
    for c in chars {
        if !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
            return false;
        }
        tail += 1;
    }
    tail <= 63
}

fn sources_digest(sid: &str, topic: &str, files: &[String], seed_rows: &[String], seed_tasks: &[String], source: Option<&str>) -> String {
    use fleetd_infra::pyjson::PyJson;
    let mut sorted = files.to_vec();
    sorted.sort();
    let ids = |v: &[String]| PyJson::Array(v.iter().map(|s| PyJson::str(s)).collect());
    let doc = PyJson::obj([
        ("files", PyJson::Array(sorted.iter().map(|f| PyJson::str(f)).collect())),
        ("seed_rows", ids(seed_rows)),
        ("seed_tasks", ids(seed_tasks)),
        ("sid", PyJson::str(sid)),
        ("source_session", source.map_or(PyJson::Null, PyJson::str)),
        ("topic", PyJson::str(topic)),
    ]);
    clip(&fleetd_infra::crypto::sha256_hex(fleetd_infra::pyjson::dumps(&doc).as_bytes()), 16)
}

pub fn register(global: &Path, wait_s: f64, sid: &str, topic: &str, recipe: &Recipe, state: &str, now: f64) -> Result<Map<String, Value>, Fault> {
    let stamp = epoch_ts(now);
    let sha = recipe.repo.as_deref().and_then(commit_stamp);
    let files: Vec<String> = recipe.files.iter().map(|f| f.trim().to_owned()).filter(|f| !f.is_empty()).collect();
    let stamped_rows = &recipe.seed_rows;
    let stamped_tasks = &recipe.seed_tasks;
    let digest = sources_digest(sid, topic, &files, &ids_of(stamped_rows), &ids_of(stamped_tasks), recipe.source_session.as_deref());
    let cfg = recipe.config_home.clone().or_else(|| claude_config_dir_for(global, recipe.transcript.as_deref()));
    let scwd = recipe.session_cwd.clone().or_else(|| {
        recipe.repo.as_deref().map(|r| std::fs::canonicalize(r).map_or_else(|_| r.to_owned(), |p| p.display().to_string()))
    });
    let harness = recipe.harness.clone().filter(|h| !h.is_empty()).unwrap_or_else(|| DEFAULT_HARNESS.to_owned());
    with_table(global, wait_s, |table| {
        let mut row = table.get(sid).and_then(Value::as_object).cloned().unwrap_or_default();
        let tokens = if recipe.tokens != 0 { recipe.tokens } else { row.get("tokens").and_then(Value::as_i64).unwrap_or(0) };
        let kept_files = if files.is_empty() { got(&row, "files").cloned().unwrap_or(json!([])) } else { json!(files) };
        for (key, value) in [
            ("domain", json!(topic)),
            ("topic", json!(topic)),
            ("harness", json!(harness)),
            ("last_refreshed", json!(stamp)),
            ("last_used", json!(stamp)),
            ("state", json!(state)),
            ("files", kept_files),
            ("tokens", json!(tokens)),
            ("size_class", json!(size_class_of(tokens as f64))),
            ("sources_digest", json!(digest)),
        ] {
            row.insert(key.into(), value);
        }
        for (key, value) in [
            ("built_at_commit", sha.clone()),
            ("repo", recipe.repo.clone()),
            ("transcript", recipe.transcript.clone()),
            ("config_home", cfg.clone()),
            ("session_cwd", scwd.clone()),
            ("seat", recipe.seat.clone()),
        ] {
            if let Some(v) = value.filter(|v| !v.is_empty()) {
                row.insert(key.into(), json!(v));
            }
        }
        let source_session = recipe.source_session.as_deref().map(|s| json!(s)).unwrap_or(Value::Null);
        for (key, value) in [("seed_rows", json!(stamped_rows)), ("seed_tasks", json!(stamped_tasks)), ("source_session", source_session)] {
            row.insert(key.into(), value);
        }
        row.entry("registered").or_insert_with(|| json!(stamp));
        row.entry("subdomains").or_insert_with(|| json!([]));
        table.insert(sid.to_owned(), Value::Object(row.clone()));
        Ok((row, true))
    })
}

pub fn retire(global: &Path, wait_s: f64, sid: &str, to: Option<&str>, now: f64) -> Result<(), Fault> {
    with_table(global, wait_s, |table| {
        let Some(row) = table.get_mut(sid).and_then(Value::as_object_mut) else { return Ok(((), false)) };
        row.insert("retired".into(), json!(epoch_ts(now)));
        if let Some(to) = to {
            row.insert("superseded_by".into(), json!(to));
        }
        Ok(((), true))
    })
}

pub fn touch_used(global: &Path, wait_s: f64, sid: &str, state: &str, now: f64) -> Result<(), Fault> {
    with_table(global, wait_s, |table| {
        let Some(row) = table.get_mut(sid).and_then(Value::as_object_mut) else { return Ok(((), false)) };
        row.insert("last_used".into(), json!(epoch_ts(now)));
        row.insert("state".into(), json!(state));
        Ok(((), true))
    })
}

pub fn rebuild_expert(global: &Path, k: &Knobs, sid: &str, row: &Map<String, Value>, repo: Option<&str>, now: f64, harness: &str) -> Result<(String, Map<String, Value>), Fault> {
    let topic = topic_of(row);
    let session_cwd = repo.or_else(|| text(row, "session_cwd")).or_else(|| text(row, "repo")).map(str::to_owned);
    let config_home = text(row, "config_home").map(str::to_owned).or_else(|| claude_config_dir_for(global, text(row, "transcript")));
    let (new_sid, transcript, tokens) = build_topic_session(k, &topic, session_cwd.as_deref(), &session_out_dir(global), 8, harness)?;
    let new_cfg = claude_config_dir_for(global, transcript.as_deref()).or(config_home);
    let recipe = Recipe {
        repo: text(row, "repo").map(str::to_owned).or_else(|| session_cwd.clone()),
        files: files_of(row),
        tokens,
        transcript,
        seat: text(row, "seat").map(str::to_owned),
        config_home: new_cfg,
        session_cwd,
        // A rebuild packs under the harness the row already claims: the row is the record of what this expert runs.
        harness: text(row, "harness").map(str::to_owned),
        seed_rows: seed_json_of(row, "seed_rows"),
        seed_tasks: seed_json_of(row, "seed_tasks"),
        source_session: text(row, "source_session").map(str::to_owned),
    };
    let new_row = register(global, k.expiry.lock_wait_s, &new_sid, &topic, &recipe, "archived", now)?;
    if new_sid != sid {
        retire(global, k.expiry.lock_wait_s, sid, Some(&new_sid), now)?;
    }
    Ok((new_sid, new_row))
}

// ---------------------------------------------------------------------------------------------------------------------
// `fleet expert`
// ---------------------------------------------------------------------------------------------------------------------

/// What one call hands the verbs: the fleet global dir, its settings (or why they did not read), the caller's cwd and now.
pub struct Ctx<'a> {
    pub global: &'a Path,
    pub knobs: Result<Knobs, String>,
    pub cwd: Option<String>,
    pub now: f64,
    /// The state root the seat records live under (`<state_root>/seats/<seat>.json`). `None` names no target seat's
    /// record, so a build resolves the harness from the row's own stamp or the default.
    pub state_root: Option<&'a Path>,
    pub seed_rows: Option<&'a SeedRowReader>,
    /// `expert build --tasks`: the task reader, bound by the front, same rule.
    pub seed_tasks: Option<&'a SeedTaskReader>,
    /// The live Claude processes holding a session and the config home each runs in, read from the process census (each
    /// one's own `CLAUDE_CONFIG_DIR`, else its HOME's `.claude`). Every config home may share one `projects/` folder, so
    /// where a transcript lies does not by itself say whose login the session uses. Unbound, no census was read.
    pub session_home: Option<Box<SessionHomeReader<'a>>>,
}

/// [`Ctx::session_home`]: a session id to every live process holding it, in census order (empty when none does), or why
/// the census did not read whole.
pub type SessionHomeReader<'a> = dyn Fn(&str) -> Result<Vec<Holder>, String> + 'a;

/// One live process holding a session: its pid, the config home it runs in or why that home is unproven, and its argv
/// (`/proc/<pid>/cmdline`) or why that did not read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: i32,
    pub home: Result<String, String>,
    pub argv: Result<Vec<String>, String>,
}

/// Every live Claude process whose own hook filed session `sid`, in census order, each with its config home (its
/// `CLAUDE_CONFIG_DIR`, else its HOME's `.claude`) or why that home is unproven, and its argv as `argv` reads it; Err when
/// the census did not read whole, since a process it missed may hold the session.
pub fn live_holders(census: &crate::census::Census, sid: &str, argv: &dyn Fn(i32) -> Result<Vec<String>, String>) -> Result<Vec<Holder>, String> {
    if !census.complete() {
        let unread: Vec<String> = census.unreadable().iter().map(|(source, why)| format!("{source:?}: {why}")).collect();
        return Err(format!("{} source(s) unread [{}], {} skip(s), {} pid(s) unclassified", unread.len(), unread.join("; "), census.skipped.len(), census.unclassified.len()));
    }
    Ok(census.rows.iter()
        .filter(|r| r.cli == "claude" && r.session.as_deref() == Some(sid))
        .map(|r| Holder {
            pid: r.pid,
            argv: argv(r.pid),
            home: match (r.attribution, r.home.as_deref().filter(|h| !h.is_empty())) {
                // The census files a session two processes hold under the oldest alone; the others' homes are unseen.
                (_, Some(_)) if r.session_shared => Err("another live process holds this session too, and the census names only the oldest".to_owned()),
                ("env" | "default", Some(home)) => Ok(home.to_owned()),
                (how, _) => Err(format!("its config home is unattributed ({how})")),
            },
        })
        .collect())
}

/// A process's argv from `<proc_root>/<pid>/cmdline` (the census's own reader), or why it did not read.
pub fn proc_argv(proc_root: &Path, pid: i32) -> Result<Vec<String>, String> {
    use crate::census::ProcFs;
    let raw = crate::census::RealProc { root: proc_root.to_path_buf() }.file(pid, "cmdline").map_err(|e| format!("its cmdline did not read ({e})"))?;
    Ok(raw.split(|b| *b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect())
}

struct Args {
    words: Vec<String>,
    vals: BTreeMap<String, String>,
    flags: BTreeSet<String>,
    multi: BTreeMap<String, Vec<String>>,
}

impl Args {
    fn flag(&self, f: &str) -> bool {
        self.flags.contains(f)
    }
    fn val(&self, f: &str) -> Option<&str> {
        self.vals.get(f).map(String::as_str)
    }
}

const HELP: [&str; 2] = ["--help", "-h"];

fn parse(args: &[String], valued: &[&str], flags: &[&str], multi: &[&str]) -> Option<Args> {
    let mut out = Args { words: Vec::new(), vals: BTreeMap::new(), flags: BTreeSet::new(), multi: BTreeMap::new() };
    let mut i = 0;
    while i < args.len() {
        let w = args[i].as_str();
        if HELP.contains(&w) {
            return None;
        }
        if multi.contains(&w) {
            out.multi.entry(w.to_owned()).or_default().push(args.get(i + 1)?.clone());
            i += 2;
        } else if valued.contains(&w) {
            if i + 1 >= args.len() || out.vals.contains_key(w) {
                return None;
            }
            out.vals.insert(w.to_owned(), args[i + 1].clone());
            i += 2;
        } else if flags.contains(&w) {
            out.flags.insert(w.to_owned());
            i += 1;
        } else if w.starts_with("--") {
            return None;
        } else {
            out.words.push(w.to_owned());
            i += 1;
        }
    }
    Some(out)
}

fn csv(values: Option<&Vec<String>>) -> Vec<String> {
    values.into_iter().flatten().flat_map(|raw| raw.split(',')).map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned).collect()
}

fn json_answer(value: &Value) -> CliAnswer {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| "null".into());
    CliAnswer::out(0, text.lines().map(str::to_owned).collect())
}

fn refused(rc: i32, note: impl Into<String>) -> CliAnswer {
    CliAnswer::refuse(rc, note.into())
}

fn sid12(sid: &str) -> String {
    clip(sid, 12)
}

fn sha12(v: Option<&Value>) -> String {
    v.and_then(Value::as_str).filter(|s| !s.is_empty()).map_or_else(|| "-".to_owned(), |s| clip(s, 12))
}

fn s_of(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_owned()
}

pub fn serve(ctx: &Ctx<'_>, args: &[String]) -> CliAnswer {
    if args.is_empty() || args.iter().take_while(|w| w.as_str() != "--").any(|w| HELP.contains(&w.as_str())) {
        return CliAnswer::out(0, USAGE.lines().map(str::to_owned).collect());
    }
    let k = match &ctx.knobs {
        Ok(k) => k,
        Err(why) => return refused(1, format!("fleet expert: its settings did not read: {why}")),
    };
    let rest = &args[1..];
    match args[0].as_str() {
        "list" => list(ctx, rest),
        "for-files" => for_files(ctx, rest),
        "expire" => expire(ctx, k, rest),
        "rebuild" => rebuild(ctx, k, rest),
        "build" => build(ctx, k, rest),
        sub @ ("ask" | "open") => ask_open(ctx, k, sub, rest),
        _ => refused(2, USAGE),
    }
}

fn list(ctx: &Ctx<'_>, rest: &[String]) -> CliAnswer {
    let Some(a) = parse(rest, &[], &["--json"], &[]).filter(|a| a.words.is_empty()) else {
        return refused(2, "usage: fleet expert list [--json]");
    };
    let table = match read(ctx.global) {
        Ok(t) => t,
        Err(why) => return refused(1, format!("fleet expert list: {why}")),
    };
    let mut rows = active(&table);
    rows.sort_by_key(|(_, r)| topic_of(r));
    let items: Vec<Value> = rows.iter().map(|(sid, r)| {
        let tokens = got(r, "tokens").cloned().unwrap_or(json!(0));
        json!({
            "topic": got(r, "topic").or_else(|| r.get("domain")).cloned().unwrap_or(Value::Null),
            "sid": sid,
            "state": state_of(r),
            "built_at_commit": opt(r.get("built_at_commit")),
            "last_used": opt(used_of(r)),
            "size_class": got(r, "size_class").cloned().unwrap_or_else(|| json!(size_class_of(tokens.as_f64().unwrap_or(0.0)))),
            "tokens": tokens,
            "files": got(r, "files").cloned().unwrap_or(json!([])),
            "seat": opt(r.get("seat")),
        })
    }).collect();
    if a.flag("--json") {
        let builtins: Vec<Value> = BUILTIN_TOPICS
            .iter()
            .map(|b| json!({"topic": b.topic, "sid": b.seed_sid, "files": b.files, "note": b.note}))
            .collect();
        return json_answer(&json!({"experts": items, "builtin_topics": builtins}));
    }
    if items.is_empty() {
        return CliAnswer::out(0, vec!["fleet expert list: 0 experts registered".into()]);
    }
    let mut lines = vec![format!("fleet expert list ({}):", items.len())];
    for it in &items {
        let used = it["last_used"].as_str().map_or_else(|| "?".to_owned(), |u| clip(u, 19));
        lines.push(format!("  {:<18} {:<10} {:<8} {:<12} {:<19} {} ({} files)",
            clip(it["topic"].as_str().unwrap_or("?"), 18), clip(&s_of(it, "sid"), 10), s_of(it, "state"), sha12(Some(&it["built_at_commit"])),
            used, s_of(it, "size_class"), it["files"].as_array().map_or(0, Vec::len)));
    }
    CliAnswer::out(0, lines)
}

fn for_files(ctx: &Ctx<'_>, rest: &[String]) -> CliAnswer {
    let Some(a) = parse(rest, &[], &["--json"], &[]).filter(|a| !a.words.is_empty()) else {
        return refused(2, "usage: fleet expert for-files <path...> [--json]");
    };
    let table = match read(ctx.global) {
        Ok(t) => t,
        Err(why) => return refused(1, format!("fleet expert for-files: {why}")),
    };
    let out: Vec<Value> = match_files(&table, &a.words).into_iter().map(|(score, sid, row, matched)| json!({
        "topic": topic_of(&row), "sid": sid, "score": score, "matched": matched, "state": state_of(&row),
        "built_at_commit": opt(row.get("built_at_commit")),
    })).collect();
    if a.flag("--json") {
        return json_answer(&json!({"matches": out}));
    }
    if out.is_empty() {
        return CliAnswer::out(0, vec![format!("fleet expert for-files: no registered expert matches {}", a.words.join(", "))]);
    }
    let mut lines = vec![format!("fleet expert for-files ({}):", out.len())];
    for m in &out {
        let matched: Vec<&str> = m["matched"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        lines.push(format!("  {:<18} {}  score={}  matched={}", s_of(m, "topic"), sid12(&s_of(m, "sid")), m["score"], matched.join(",")));
    }
    CliAnswer::out(0, lines)
}

fn expire(ctx: &Ctx<'_>, k: &Knobs, rest: &[String]) -> CliAnswer {
    let Some(a) = parse(rest, &["--topic"], &["--apply", "--json"], &[]).filter(|a| a.words.is_empty()) else {
        return refused(2, "usage: fleet expert expire [--topic TOPIC] [--apply] [--json]");
    };
    let (topic, applied) = (a.val("--topic"), a.flag("--apply"));
    let expired = match expire_idle(ctx.global, k.expiry, applied, topic, ctx.now) {
        Ok(e) => e,
        Err(why) => return refused(1, format!("fleet expert expire: {why}")),
    };
    let archived: Vec<&Value> = expired.iter().filter(|e| e["archived"] == json!(true)).collect();
    let failed: Vec<&Value> = expired.iter().filter(|e| e.get("cleanup_error").is_some()).collect();
    if a.flag("--json") {
        return json_answer(&json!({"expired": expired, "archived": archived, "cleanup_errors": failed,
            "archived_count": archived.len(), "failed_count": failed.len(), "applied": applied, "topic": topic}));
    }
    if expired.is_empty() {
        return CliAnswer::out(0, vec![match topic {
            Some(t) => format!("fleet expert expire: no warm expert for topic {}", py_repr(t)),
            None => format!("fleet expert expire: 0 warm experts past idle_expire_s ({}s)", k.expiry.idle_s as i64),
        }]);
    }
    let row = |e: &Value| format!("  {:<18} {}  idle={}s  commit={}", s_of(e, "topic"), sid12(&s_of(e, "sid")), e["idle_s"], sha12(e.get("built_at_commit")));
    if !applied {
        let mut lines = vec![format!("fleet expert expire: would archive {} expert(s):", expired.len())];
        lines.extend(expired.iter().map(row));
        return CliAnswer::out(0, lines);
    }
    let mut lines = vec![if failed.is_empty() {
        format!("fleet expert expire: archived {} expert(s):", archived.len())
    } else {
        format!("fleet expert expire: archived {} expert(s), {} cleanup failed:", archived.len(), failed.len())
    }];
    for e in &expired {
        match e.get("cleanup_error") {
            Some(err) => lines.push(format!("  {:<18} {}  CLEANUP_FAILED  idle={}s  error={}", s_of(e, "topic"), sid12(&s_of(e, "sid")), e["idle_s"], err.as_str().unwrap_or(""))),
            None => lines.push(row(e)),
        }
    }
    CliAnswer::out(0, lines)
}

fn rebuild(ctx: &Ctx<'_>, k: &Knobs, rest: &[String]) -> CliAnswer {
    let Some(a) = parse(rest, &["--repo"], &["--dry-run", "--json"], &[]).filter(|a| a.words.len() == 1) else {
        return refused(2, "usage: fleet expert rebuild <topic> [--repo PATH] [--dry-run] [--json]");
    };
    let table = match read(ctx.global) {
        Ok(t) => t,
        Err(why) => return refused(1, format!("fleet expert rebuild: {why}")),
    };
    let want = &a.words[0];
    let Some((sid, row)) = find_expert(&table, want) else {
        return refused(1, format!("fleet expert rebuild: no expert registered for topic {}", py_repr(want)));
    };
    if text(&row, "topic").is_none() {
        return refused(1, format!("fleet expert rebuild: {want} ({}) was registered before the library and has no recipe to rebuild from; build one with fleet expert build {} --repo PATH --files ...", sid12(&sid), py_repr(want)));
    }
    let topic = topic_of(&row);
    if a.flag("--dry-run") {
        let repo = a.val("--repo").or_else(|| text(&row, "session_cwd")).or_else(|| text(&row, "repo"));
        let payload = json!({"topic": topic, "sid": sid, "repo": repo, "files": files_of(&row), "retires": sid});
        return if a.flag("--json") { json_answer(&payload) } else {
            CliAnswer::out(0, vec![format!("fleet expert rebuild (dry-run) {}: pack a fresh session for its topic, register it, retire {}", py_repr(&topic), sid12(&sid))])
        };
    }
    let harness = match pack_harness(ctx, &row, a.val("--seat")) {
        Ok(h) => h,
        Err(why) => return refused(2, format!("fleet expert rebuild: {why}")),
    };
    match rebuild_expert(ctx.global, k, &sid, &row, a.val("--repo"), ctx.now, &harness) {
        Ok((new_sid, new_row)) if a.flag("--json") => json_answer(&json!({"topic": topic, "sid": new_sid, "retired": sid, "expert": new_row})),
        Ok((new_sid, new_row)) => CliAnswer::out(0, vec![format!("fleet expert rebuild: {} -> {} (commit {}); retired {}",
            py_repr(&topic), sid12(&new_sid), sha12(new_row.get("built_at_commit")), sid12(&sid))]),
        Err(why) => refused(1, format!("fleet expert rebuild: {why}")),
    }
}

const BUILD_USAGE: &str = "usage: fleet expert build <topic> [--session SID] [--repo PATH] [--files F1,F2] [--rows R1,R2] [--tasks T1,T2] [--seat NAME] [--limit N] [--dry-run] [--json]";

fn build(ctx: &Ctx<'_>, k: &Knobs, rest: &[String]) -> CliAnswer {
    let Some(a) = parse(rest, &["--session", "--repo", "--seat", "--limit"], &["--dry-run", "--json"], &["--files", "--rows", "--tasks"])
        .filter(|a| a.words.len() == 1) else {
        return refused(2, BUILD_USAGE);
    };
    let topic = &a.words[0];
    let seat = a.val("--seat").map(str::to_owned);
    let repo = a.val("--repo").map(str::to_owned).or_else(|| ctx.cwd.clone());
    let mut files = csv(a.multi.get("--files"));
    if files.is_empty() {
        if let Some(seed) = builtin_topic(topic) {
            files = seed.files.iter().map(|f| (*f).to_owned()).collect();
        }
    }
    let limit = match a.val("--limit").map(|n| n.trim().parse::<i64>()) {
        None => 8,
        Some(Ok(n)) => n.max(1),
        Some(Err(_)) => return refused(2, "fleet expert build: --limit must be an integer"),
    };
    // The harness comes from the target seat, resolved before anything is packed or written: a row stamped with a
    // harness the seat does not run is worse than no row at all.
    let harness = match pack_harness(ctx, &Map::new(), seat.as_deref()) {
        Ok(h) => h,
        Err(why) => return refused(2, format!("fleet expert build: {why}")),
    };
    let rows = csv(a.multi.get("--rows"));
    let tasks = csv(a.multi.get("--tasks"));
    if let Some(src) = a.val("--session") {
        return refused(2, format!("fleet expert build: --session {src} folds a source session's topic into the expert's seed and this verb does not run that read yet; nothing ran"));
    }
    let (seeds, task_seeds) = if rows.is_empty() && tasks.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        match resolve_seeds(ctx, &rows, &tasks) {
            Ok(found) => found,
            Err(why) => return refused(1, format!("fleet expert build: {why}")),
        }
    };
    let out_dir = session_out_dir(ctx.global);
    if a.flag("--dry-run") {
        let payload = json!({"topic": topic, "mode": "cv-pack-session", "harness": harness, "limit": limit, "out_dir": out_dir.display().to_string(),
            "repo": repo, "files": files, "seed_rows": rows.len(), "seed_tasks": tasks.len()});
        return if a.flag("--json") { json_answer(&payload) } else {
            CliAnswer::out(0, vec![format!("fleet expert build (dry-run): cv pack --format session --harness {harness} --limit {limit} --out {} --json {} ({} rows, {} tasks)",
                out_dir.display(), py_repr(topic), rows.len(), tasks.len())])
        };
    }
    let (sid, transcript, mut tokens) = match build_topic_session(k, topic, repo.as_deref(), &out_dir, limit, &harness) {
        Ok(built) => built,
        Err(why) => return refused(1, format!("fleet expert build: {why}")),
    };
    let seed_tokens = seed_tokens(&seeds, &task_seeds);
    let (seed_rows, seed_tasks) = match append_seeds(transcript.as_deref(), &sid, seeds, task_seeds, repo.as_deref(), ctx.now) {
        Ok(seeds) => seeds,
        Err(why) => return refused(1, format!("fleet expert build: {why}")),
    };
    tokens = tokens.max(seed_tokens);
    let n_rows = seed_rows.len();
    let n_tasks = seed_tasks.len();
    let recipe = Recipe { repo, files, tokens, transcript, seat, config_home: None, session_cwd: None, harness: Some(harness), seed_rows, seed_tasks, source_session: None };
    match register(ctx.global, k.expiry.lock_wait_s, &sid, topic, &recipe, "archived", ctx.now) {
        Ok(row) if a.flag("--json") => json_answer(&json!({"sid": sid, "expert": row})),
        Ok(row) => CliAnswer::out(0, vec![format!("fleet expert build: registered {} -> {} (commit {}, {} files, {} rows, {} tasks)",
            py_repr(topic), sid12(&sid), sha12(row.get("built_at_commit")), files_of(&row).len(), n_rows, n_tasks)]),
        Err(why) => refused(1, format!("fleet expert build: {why}")),
    }
}

/// The cv `--harness` word one expert packs under: `seat`'s own when the call names a seat, else the row's own stamp,
/// else the default. [`resolve_pack_harness`] does the reading; this only says which claim wins.
fn pack_harness(ctx: &Ctx<'_>, row: &Map<String, Value>, seat: Option<&str>) -> Result<String, String> {
    resolve_pack_harness(ctx.state_root, seat.or_else(|| text(row, "seat")), row)
}

fn resolve_seeds(ctx: &Ctx<'_>, rows: &[String], tasks: &[String]) -> Result<(Vec<SeedRow>, Vec<SeedTask>), String> {
    let mut seeds: Vec<SeedRow> = Vec::new();
    for token in rows {
        let Some(id) = normalize_row_id(token) else {
            return Err(format!("--rows {token:?} is not a valid 8-40 hex chat row id"));
        };
        match ctx.seed_rows.as_ref() {
            None => return Err("--rows needs the chat row reader, which this front did not bind".into()),
            Some(reader) => match reader(std::slice::from_ref(&id)).into_iter().next() {
                Some(Ok(row)) => seeds.push(row),
                Some(Err(why)) => return Err(format!("--rows {id}: {why}")),
                None => return Err(format!("--rows {id}: the chat row reader answered nothing")),
            },
        }
    }
    let mut task_seeds: Vec<SeedTask> = Vec::new();
    for token in tasks {
        let Some(id) = normalize_task_id(token) else {
            return Err(format!("--tasks {token:?} is not a valid task id (want task/<id>, #<id>, or <id>)"));
        };
        match ctx.seed_tasks.as_ref() {
            None => return Err("--tasks needs the task reader, which this front did not bind".into()),
            Some(reader) => match reader(std::slice::from_ref(&id)).into_iter().next() {
                Some(Ok(row)) => task_seeds.push(row),
                Some(Err(why)) => return Err(format!("--tasks {id}: {why}")),
                None => return Err(format!("--tasks {id}: the task reader answered nothing")),
            },
        }
    }
    Ok((seeds, task_seeds))
}

fn normalize_row_id(token: &str) -> Option<String> {
    let t = token.trim();
    ((8..=40).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_hexdigit())).then(|| t.to_ascii_lowercase())
}

// writes: fleet's own
fn append_seeds(transcript: Option<&str>, sid: &str, seeds: Vec<SeedRow>, task_seeds: Vec<SeedTask>, repo: Option<&str>, now: f64) -> Result<(Vec<Value>, Vec<Value>), String> {
    let (seed_rows, seed_tasks) = seed_texts(&seeds, &task_seeds);
    let texts: Vec<String> = seeds
        .iter()
        .map(|s| s.text.clone())
        .chain(task_seeds.iter().map(|s| s.text.clone()))
        .collect();
    if texts.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let Some(path) = transcript.map(Path::new) else { return Ok((seed_rows, seed_tasks)) };
    let scwd = repo.map(|r| std::fs::canonicalize(r).map_or_else(|_| r.to_owned(), |p| p.display().to_string()))
        .unwrap_or_else(|| std::env::current_dir().map_or_else(|_| ".".to_owned(), |p| p.display().to_string()));
    // The transcript reads through the no-follow door, never a raw `read_to_string` (fail-open-reads): a final link in
    // its name is refused rather than followed, as carry.rs reads every transcript it folds.
    let bytes = fleetd_infra::fs::read_regular(path).map_err(|e| format!("the transcript {} did not read: {e}", path.display()))?;
    let lines = String::from_utf8(bytes).map_err(|e| format!("the transcript {} is not valid utf-8: {e}", path.display()))?;
    let last_uuid = lines
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .rev()
        .find_map(|d| d.get("uuid").and_then(Value::as_str).map(str::to_owned));
    let seed_text = texts.join("\n\n");
    let payload = json!({"type": "user", "uuid": crate::fold::uuid4(), "parentUuid": last_uuid,
        "sessionId": sid, "cwd": scwd, "timestamp": epoch_ts(now), "origin": {"kind": "human"},
        "message": {"role": "user", "content": seed_text}});
    let mut out = lines.trim_end().to_owned();
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(&serde_json::to_string(&payload).map_err(|e| format!("the seed record did not encode: {e}"))?);
    out.push('\n');
    std::fs::write(path, out.as_bytes()).map_err(|e| format!("the seed record did not reach {}: {e}", path.display()))?;
    Ok((seed_rows, seed_tasks))
}

/// The seed texts' token estimate, four bytes to a token (the same estimate [`build_topic_session`] takes when cv
/// names none), so the appended seeds cannot leave the row claiming fewer tokens than it holds.
fn seed_tokens(seeds: &[SeedRow], task_seeds: &[SeedTask]) -> i64 {
    let bytes: usize = seeds.iter().map(|s| s.text.len()).sum::<usize>() + task_seeds.iter().map(|s| s.text.len()).sum::<usize>();
    (bytes / 4) as i64
}

fn ask_record_path(global: &Path, ask_id: &str) -> Option<PathBuf> {
    let ok = (4..=64).contains(&ask_id.len()) && ask_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    ok.then(|| global.join(".state").join("experts").join("asks").join(format!("{ask_id}.json")))
}

fn ask_status(ctx: &Ctx<'_>, a: &Args, ask_id: &str) -> CliAnswer {
    if !a.words.is_empty() {
        return refused(2, "usage: fleet expert ask --status <ask_id> [--json]");
    }
    let Some(path) = ask_record_path(ctx.global, ask_id) else {
        return refused(2, format!("fleet expert ask --status: invalid ask_id {}", py_repr(ask_id)));
    };
    let read_ask_record = |path: &Path| -> std::io::Result<Value> {
        let bytes = fleetd_infra::fs::read_regular(path)?;
        fleetd_infra::json::decode(&bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
    };
    let rec = match read_ask_record(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return refused(1, format!("fleet expert ask --status: unknown ask_id {}", py_repr(ask_id))),
        Err(e) => return refused(1, format!("fleet expert ask --status: unreadable record {ask_id}: {e}")),
        Ok(rec) => rec,
    };
    // The worker holds the running inode through terminal replacement. If it released that inode, re-read
    // the path: the answer may have replaced our first read while we were checking the lock. Older records
    // have only the resident identity, as in crate::foldjob.
    let mut rec = rec;
    if rec["status"] == "running" {
        if rec["worker_lock"] == true {
            match LockGuard::try_existing(&path) {
                Ok(_guard) => {
                    rec = match read_ask_record(&path) {
                        Ok(value) => value,
                        Err(e) => return refused(1, format!("fleet expert ask --status: unreadable record {ask_id}: {e}")),
                    };
                    if rec["status"] == "running" {
                        rec["status"] = json!("lost");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return refused(1, format!("fleet expert ask --status: cannot check worker for {ask_id}: {e}")),
            }
        } else if !owner_alive(&rec) {
            rec["status"] = json!("lost");
        }
    }
    if a.flag("--json") {
        return json_answer(&rec);
    }
    let elapsed = rec.get("elapsed_s").and_then(Value::as_f64).map_or_else(|| "-".to_owned(), |e| format!("{e:.1}s"));
    let topic = rec.get("topic").and_then(Value::as_str).map_or_else(|| "None".to_owned(), py_repr);
    let field = |k: &str| crate::pytext::py_str(rec.get(k));
    let mut lines = vec![format!("fleet expert ask {}: {} (topic={topic}, sid={}, elapsed={elapsed})", field("ask_id"), field("status"), sid12(&s_of(&rec, "sid")))];
    match s_of(&rec, "status").as_str() {
        "done" if !s_of(&rec, "answer").is_empty() => {
            lines.extend(s_of(&rec, "answer").lines().map(str::to_owned));
            let usage = |key: &str| rec["first_usage"].get(key).and_then(Value::as_i64).unwrap_or(0);
            lines.push(format!("  first request: cache read {}, cache write {}, input {}; the author's transcript {}",
                usage("cache_read_input_tokens"), usage("cache_creation_input_tokens"), usage("input_tokens"),
                if rec["author_untouched"].as_bool() == Some(true) { "is untouched" } else { "CHANGED under the ask" }));
        }
        "error" if !s_of(&rec, "error").is_empty() => {
            lines.push(format!("  error: {}", s_of(&rec, "error")));
            if rec["author_untouched"].as_bool() == Some(false) {
                lines.push("  the author's transcript CHANGED under the ask".to_owned());
            }
        }
        "running" => lines.push(format!("  the fork is running, up to {}s (experts.ask_timeout_s)", field("timeout_s"))),
        "lost" => lines.push("  lost: the fork ended without a terminal record".to_owned()),
        _ => lines.push(format!("  out_file: {}", field("out_file"))),
    }
    if let Some(stream) = rec.get("stream").and_then(Value::as_str) {
        lines.push(format!("  stream: {stream}"));
    }
    CliAnswer::out(0, lines)
}

/// Whether the resident that started a running ask (its pid and start time) is still alive.
fn owner_alive(rec: &Value) -> bool {
    let pid = rec.get("owner_pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok());
    let start = rec.get("owner_start").and_then(Value::as_i64);
    matches!((pid, start), (Some(pid), Some(start)) if fleetd_infra::proc::process_starttime(pid) == Some(start))
}

const ASK_USAGE: &str = "usage: fleet expert ask <topic|session> <question...> [--repo PATH] [--family FAMILY] [--cold] [--dry-run] [--json]\n       fleet expert ask --status <ask_id> [--json]";

fn ask_open(ctx: &Ctx<'_>, k: &Knobs, sub: &str, rest: &[String]) -> CliAnswer {
    if sub == "ask" {
        let Some(a) = parse(rest, &["--repo", "--family", "--status"], &["--dry-run", "--json", "--cold"], &[]) else {
            return refused(2, ASK_USAGE);
        };
        if let Some(id) = a.val("--status") {
            return ask_status(ctx, &a, id);
        }
        return ask(ctx, k, &a);
    }
    let usage = "usage: fleet expert open <topic> [--repo PATH] [--family FAMILY] [--dry-run] [--json]";
    let Some(a) = parse(rest, &["--repo", "--family", "--at"], &["--dry-run", "--apply", "--json"], &[]) else {
        return refused(2, usage);
    };
    if a.val("--at").is_some() {
        return refused(2, "fleet expert open --at: opening an expert at a historical commit is not supported in fleet 0.1 yet; use `fleet elder` to read a commit's session; nothing ran");
    }
    if a.words.len() != 1 {
        return refused(2, usage);
    }
    let topic = a.words[0].clone();
    let table = match read(ctx.global) {
        Ok(t) => t,
        Err(why) => return refused(1, format!("fleet expert open: {why}")),
    };
    let Some((sid, row, is_builtin)) = find_expert_or_builtin(&table, &topic) else {
        return refused(1, format!("fleet expert open: no expert registered for topic {} (run `fleet expert list` or `fleet expert build`)", py_repr(&topic)));
    };
    let repo = a.val("--repo").or_else(|| text(&row, "repo")).map(str::to_owned).or_else(|| ctx.cwd.clone());
    let plan = decide_strategy(k, &row, repo.as_deref(), a.val("--family"), ctx.now);
    let (mode, reason) = (s_of(&plan, "mode"), s_of(&plan, "reason"));
    let diff_lines = plan["diff"].get("lines").and_then(Value::as_i64).unwrap_or(0);
    let bg = mode != "bounded-pack" && k.expiry.bg_host && is_claude_harness(&row);
    let dry = a.flag("--dry-run");
    if bg && a.flag("--apply") && !dry {
        return refused(2, "fleet expert open --apply: waking the expert on the Claude --bg host (experts.claude_bg_host) is not supported in fleet 0.1 yet; resume it with the line `fleet expert open TOPIC` prints; nothing ran");
    }
    let cmd = if mode == "bounded-pack" {
        let fam = a
            .val("--family")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| text(&row, "harness").unwrap_or(DEFAULT_HARNESS));
        format!("seed {fam} with bounded cv pack ({} tokens) for topic {}", k.cross_family_pack_tokens, py_repr(&topic))
    } else if bg {
        format!("claude --resume {sid} --bg")
    } else {
        format!("claude --resume {sid} --fork-session")
    };
    if !dry && !is_builtin {
        if let Err(why) = touch_used(ctx.global, k.expiry.lock_wait_s, &sid, "warm", ctx.now) {
            return refused(1, format!("fleet expert open: {why}"));
        }
    }
    let mut payload = json!({"topic": topic, "sid": sid, "mode": mode, "reason": reason, "built_at_commit": opt(row.get("built_at_commit")),
        "head": plan["head"].clone(), "diff_lines": diff_lines, "cmd": cmd});
    if is_builtin {
        payload["builtin"] = json!(true);
        payload["files"] = json!(files_of(&row));
    }
    if bg {
        payload["host"] = json!("claude-bg");
        payload["bg_id"] = json!(clip(&sid, 8));
        payload["attach_cmd"] = json!(format!("claude attach {}", clip(&sid, 8)));
    }
    if a.flag("--json") {
        return json_answer(&payload);
    }
    let mut lines = vec![format!("fleet expert open {} -> {} [{mode}: {reason}]", py_repr(&topic), sid12(&sid)), format!("  {cmd}")];
    if bg {
        lines.push(format!("  attach: claude attach {}", clip(&sid, 8)));
    }
    if let Some(stat) = plan["diff"].get("stat").and_then(Value::as_str).filter(|s| !s.is_empty()) {
        lines.push(format!("  diff since {}:", text(&row, "built_at_commit").map_or_else(|| "?".to_owned(), |s| clip(s, 12))));
        lines.extend(stat.lines().map(str::to_owned));
    }
    CliAnswer::out(0, lines)
}

/// `fleet expert ask <topic|session> <question...>`: the question asked on a fork of the session a registered topic names, or
/// of the session id given, while that session may still be working ([`crate::expert_fork`]). A cold session is refused by
/// name, with its age, unless --cold is given; --dry-run shows the plan and runs nothing.
fn ask(ctx: &Ctx<'_>, k: &Knobs, a: &Args) -> CliAnswer {
    if a.words.len() < 2 {
        return refused(2, ASK_USAGE);
    }
    let target = a.words[0].clone();
    let question = a.words[1..].join(" ");
    let table = match read(ctx.global) {
        Ok(t) => t,
        Err(why) => return refused(1, format!("fleet expert ask: {why}")),
    };
    let homes = crate::home::config_homes(&k.hook_homes, ctx.global.parent().unwrap_or(ctx.global));
    // A registered topic names its expert's session; any other word is read as a session id.
    let (sid, row) = match find_expert(&table, &target) {
        Some((sid, row)) => (sid, Some(row)),
        None if crate::expert_fork::valid_session(&target) => (target.clone(), None),
        None => return refused(1, format!("fleet expert ask: no expert registered for topic {} and it is no session id (run `fleet expert list`)", py_repr(&target))),
    };
    let transcript = crate::expert_fork::locate(&homes, &sid).or_else(|why| {
        row.as_ref().and_then(|r| text(r, "transcript")).map(PathBuf::from).filter(|p| p.is_file()).ok_or(why)
    });
    if let (None, Err(why)) = (&row, &transcript) {
        return refused(1, format!("fleet expert ask: no expert registered for topic {} and {why}", py_repr(&target)));
    }
    let (mode, reason, plan) = match &row {
        Some(row) => {
            let repo = a.val("--repo").or_else(|| text(row, "repo")).map(str::to_owned).or_else(|| ctx.cwd.clone());
            let plan = decide_strategy(k, row, repo.as_deref(), a.val("--family"), ctx.now);
            (s_of(&plan, "mode"), s_of(&plan, "reason"), plan)
        }
        None => ("fork".to_owned(), "a session id, not a registered expert".to_owned(), json!({"diff": null})),
    };
    let diff_lines = plan["diff"].get("lines").and_then(Value::as_i64).unwrap_or(0);
    let mut prompt = question.clone();
    if let (Some(row), Some(patch)) = (&row, plan["diff"].get("patch").and_then(Value::as_str).filter(|p| mode == "resume-with-diff" && !p.is_empty())) {
        prompt = format!("Context update — commits landed since your snapshot ({}..{}):\n{}\n\nDiff:\n{patch}\n\nQuestion:\n{question}",
            clip(text(row, "built_at_commit").unwrap_or(""), 12), clip(plan["head"].as_str().unwrap_or(""), 12), s_of(&plan["diff"], "stat"));
    }
    let warmth = transcript.as_ref().ok().and_then(|t| crate::expert_fork::read_warmth(t, ctx.now, k.ask_warm_ttl_s).ok());
    let live = match ctx.session_home.as_ref() {
        Some(read) => read(sid.as_str()),
        None => Err("no process census is bound to this call".to_owned()),
    };
    let launch = live.as_ref().map_or_else(|_| Ok((Vec::new(), None)), |holders| ask_launch(holders));
    let owner = ask_home(live, transcript.as_ref().ok().map(PathBuf::as_path), &homes);
    let (config_home, config_home_via) = match &owner {
        Ok((home, via)) => (Some(home.clone()), Some(*via)),
        Err(_) => (None, None),
    };
    let (launch_words, launch_pid) = launch.as_ref().map_or_else(|_| (Vec::new(), None), |(words, pid)| (words.clone(), *pid));
    let mut run = crate::expert_fork::Run {
        claude_exe: k.claude_exe.clone(),
        config_home,
        cwd: warmth.as_ref().and_then(|w| w.cwd.clone()).or_else(|| ctx.cwd.clone()),
        // The live process's own model (it names a window, such as `[1m]`, its transcript's records do not), else the
        // transcript's, else the setting.
        model: crate::expert_fork::launch_model(&launch_words)
            .or_else(|| warmth.as_ref().and_then(|w| w.model.clone()))
            .unwrap_or_else(|| k.ask_model.clone()),
        launch: launch_words,
        allowed_tools: k.ask_allowed_tools.clone(),
        settings_file: PathBuf::new(),
        stream_file: PathBuf::new(),
        stream_keep_bytes: k.ask_stream_keep_kib.saturating_mul(1024),
        timeout_s: k.ask_timeout_s,
    };
    let label = if row.is_some() { py_repr(&target) } else { sid.clone() };
    let heat = match &warmth {
        Some(w) => match w.age_s {
            Some(age) => format!("{} session, last request {age:.0}s ago of a {:.0}s cache TTL", if w.warm { "warm" } else { "cold" }, w.ttl_s),
            None => "cold session, no model request on record".to_owned(),
        },
        None => "no transcript".to_owned(),
    };
    let chars = prompt.chars().count();
    let mut payload = json!({
        "topic": row.as_ref().map(|_| target.clone()), "sid": sid, "mode": mode, "reason": reason,
        "prompt_chars": chars, "diff_lines": diff_lines,
        "model": run.model, "timeout_s": k.ask_timeout_s,
        "transcript": transcript.as_ref().ok().map(|t| t.display().to_string()),
        "warm": warmth.as_ref().map(|w| w.warm), "cache_age_s": warmth.as_ref().and_then(|w| w.age_s),
        "ttl_s": warmth.as_ref().map(|w| w.ttl_s), "context_tokens": warmth.as_ref().map(|w| w.context_tokens),
        "cmd": run.line(&sid),
        "config_home": run.config_home, "config_home_via": config_home_via, "claude_exe": run.claude_exe,
        "config_home_refused": owner.as_ref().err(),
        "launch_flags": crate::expert_fork::launch_flags(&run.launch), "launch_pid": launch_pid, "launch_refused": launch.as_ref().err(),
        "permission_mode": "default", "allowed_tools": run.allowed_tools,
    });
    if a.flag("--dry-run") {
        if a.flag("--json") {
            return json_answer(&payload);
        }
        return CliAnswer::out(0, vec![format!("fleet expert ask (dry-run) {label} -> {} [{mode}: {reason}] prompt={chars} chars, {heat}", sid12(&sid))]);
    }
    if mode == "bounded-pack" {
        return refused(2, format!("fleet expert ask: {reason}; asking another family from a bounded pack is not supported in fleet 0.1 yet, and this verb forks Claude sessions only; nothing ran"));
    }
    let transcript = match transcript {
        Ok(t) => t,
        Err(why) => return refused(1, format!("fleet expert ask: {why}; nothing ran")),
    };
    let Some(warmth) = warmth else {
        return refused(1, format!("fleet expert ask: {} did not read; nothing ran", transcript.display()));
    };
    if !warmth.warm && !a.flag("--cold") {
        let age = warmth.age_s.map_or_else(|| "no model request is on record".to_owned(), |s| format!("its last request was {s:.0}s ago"));
        return refused(1, format!("fleet expert ask: session {sid} is cold: {age}, past the {:.0}s prompt-cache TTL (experts.ask_warm_ttl_s), so a fork would pay for its whole context again ({} tokens); pass --cold to ask anyway; nothing ran", warmth.ttl_s, warmth.context_tokens));
    }
    if let Err(why) = &owner {
        return refused(1, format!("fleet expert ask: {why}; nothing ran"));
    }
    if let Err(why) = &launch {
        return refused(1, format!("fleet expert ask: {why}; nothing ran"));
    }
    // The fork runs in the background under the ask's record, and the ask answers its id at once: a fork of a large
    // session runs for minutes, past the front's handler deadline (the fold job's shape, crate::foldjob::Jobs::start).
    let ask_id = crate::fold::uuid4();
    payload["ask_id"] = json!(ask_id);
    payload["asked_at"] = json!(epoch_ts(ctx.now));
    payload["status"] = json!("running");
    payload["owner_pid"] = json!(std::process::id());
    payload["owner_start"] = json!(fleetd_infra::proc::process_starttime(std::process::id()));
    let Some(path) = ask_record_path(ctx.global, &ask_id) else {
        return refused(1, "fleet expert ask: invalid generated ask id; nothing ran");
    };
    payload["worker_lock"] = json!(true);
    if let Err(why) = write_ask_record(ctx.global, &ask_id, &payload) {
        return refused(1, format!("fleet expert ask: its record did not write ({why}); nothing ran"));
    }
    let worker = match LockGuard::try_existing(&path) {
        Ok(guard) => guard,
        Err(e) => return refused(1, format!("fleet expert ask: cannot hold its record ({e}); nothing ran")),
    };
    let (global, id, mut done) = (ctx.global.to_path_buf(), ask_id.clone(), payload.clone());
    // The fork's fenced settings live beside its record while it runs (crate::expert_fork::fork_settings), and the tail
    // of its stream stays there after it ends.
    run.settings_file = path.with_extension("settings.json");
    run.stream_file = path.with_extension("stream.jsonl");
    let fork = run.clone();
    let fork_sid = sid.clone();
    let duty_name = format!("expert-ask-{}", clip(&ask_id, 8));
    let started = std::thread::Builder::new().name(duty_name.clone()).spawn(move || {
        let _worker = worker;
        let asked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fleetd_infra::dutyio::fold(&duty_name, || crate::expert_fork::ask(&transcript, &fork_sid, &prompt, &fork, &id))))
            .unwrap_or_else(|_| Err("the fork's thread panicked".to_owned().into()));
        match asked {
            Ok(ans) => {
                done["status"] = json!("done");
                done["answer"] = json!(ans.text);
                done["elapsed_s"] = json!(ans.elapsed_s);
                done["prep_s"] = json!(ans.prep_s);
                done["first_usage"] = ans.first_usage;
                done["fork_session"] = json!(ans.fork_session);
                done["author_untouched"] = json!(ans.author_untouched);
            }
            Err(failed) => {
                done["status"] = json!("error");
                done["error"] = json!(failed.why);
                // A fork that ran and then failed still says whether the author's transcript held.
                if let Some(held) = failed.author_untouched {
                    done["author_untouched"] = json!(held);
                }
            }
        }
        if fork.stream_file.is_file() {
            done["stream"] = json!(fork.stream_file.display().to_string());
        }
        // Even if replacement fails, dropping the worker lock tells status this fork ended.
        if let Err(why) = write_ask_record(&global, &id, &done) {
            eprintln!("fleet expert ask {id}: terminal record did not write: {why}");
        }
    });
    match started {
        Ok(handle) => keep_ask(&ask_id, handle),
        Err(e) => {
            payload["status"] = json!("error");
            payload["error"] = json!(format!("the fork's thread did not start: {e}"));
            let _ = write_ask_record(ctx.global, &ask_id, &payload);
            return refused(1, format!("fleet expert ask: the fork's thread did not start ({e}); nothing ran"));
        }
    }
    if a.flag("--json") {
        return json_answer(&payload);
    }
    CliAnswer::out(0, vec![
        format!("fleet expert ask {label} -> {} [fork of a {heat}] model={}: asked as {ask_id}", sid12(&sid), run.model),
        format!("  the fork runs under the resident for up to {:.0}s (experts.ask_timeout_s); `fleet expert ask --status {ask_id}` reads its answer", k.ask_timeout_s),
    ])
}

/// An ask's fork thread is detached; tests keep its handle so [`join_ask`] can wait for it.
#[cfg(not(test))]
fn keep_ask(_ask_id: &str, _handle: std::thread::JoinHandle<()>) {}

#[cfg(test)]
static ASK_THREADS: std::sync::Mutex<BTreeMap<String, std::thread::JoinHandle<()>>> = std::sync::Mutex::new(BTreeMap::new());

#[cfg(test)]
fn keep_ask(ask_id: &str, handle: std::thread::JoinHandle<()>) {
    ASK_THREADS.lock().unwrap_or_else(|p| p.into_inner()).insert(ask_id.to_owned(), handle);
}

/// Tests: wait for the fork the ask `ask_id` started to end and its record to be written.
#[cfg(test)]
pub(crate) fn join_ask(ask_id: &str) {
    let handle = ASK_THREADS.lock().unwrap_or_else(|p| p.into_inner()).remove(ask_id);
    if let Some(handle) = handle {
        let _ = handle.join();
    }
}

/// The launch flags a fork of a session carries ([`crate::expert_fork::launch_words`]): those the live processes holding
/// it were started with, with the pid read, or why they are unproven. A holder whose argv did not read, or holders started
/// with different flags, refuse: a fork without the live session's flags may compact it instead of answering. No live
/// holder: none, and no pid.
fn ask_launch(holders: &[Holder]) -> Result<(Vec<String>, Option<i32>), String> {
    let mut unread: Vec<String> = holders.iter().filter_map(|h| h.argv.as_ref().err().map(|why| format!("pid {}: {why}", h.pid))).collect();
    if !unread.is_empty() {
        unread.sort();
        return Err(format!("a live process holds this session but the flags it was started with did not read ({})", unread.join("; ")));
    }
    let mut seen: Vec<(Vec<String>, i32)> = holders.iter()
        .filter_map(|h| h.argv.as_ref().ok().map(|argv| (crate::expert_fork::launch_words(argv), h.pid)))
        .collect();
    seen.sort();
    seen.dedup_by(|a, b| a.0 == b.0);
    match seen.len() {
        0 => Ok((Vec::new(), None)),
        1 => Ok(seen.pop().map_or((Vec::new(), None), |(words, pid)| (words, Some(pid)))),
        n => {
            let pids: Vec<String> = seen.iter().map(|(_, pid)| pid.to_string()).collect();
            Err(format!("live processes hold this session started with {n} different sets of flags (pids {})", pids.join(", ")))
        }
    }
}

/// The Claude config home a fork of a session signs in from, and how it was proven, or why it is not. A fork runs only in
/// a home that owns the session, never a default one:
/// - the census did not read whole: unknown, refused (a process it missed may hold the session);
/// - live processes hold the session: the one home they all run in, read from each; a holder whose home is unproven, or
///   two distinct homes in any census order, refuse;
/// - no live process holds it: the one configured home whose `projects/` folder really holds the transcript. Homes
///   commonly link `projects/` to one shared folder, and a folder two homes share names no owner.
fn ask_home(live: Result<Vec<Holder>, String>, transcript: Option<&Path>, homes: &[PathBuf]) -> Result<(String, &'static str), String> {
    let holders = live.map_err(|why| format!("the process census did not read whole ({why}), so whether a live process holds this session is unknown"))?;
    let mut unproven: Vec<String> = holders.iter().filter_map(|h| h.home.as_ref().err().map(|why| format!("pid {}: {why}", h.pid))).collect();
    if !unproven.is_empty() {
        unproven.sort();
        return Err(format!("a live process holds this session but its config home is unproven ({})", unproven.join("; ")));
    }
    let mut seen: Vec<String> = holders.into_iter().filter_map(|h| h.home.ok()).collect();
    seen.sort();
    seen.dedup();
    let mut reals: Vec<PathBuf> = Vec::new();
    seen.retain(|h| {
        let real = std::fs::canonicalize(h).unwrap_or_else(|_| PathBuf::from(h));
        let fresh = !reals.contains(&real);
        reals.push(real);
        fresh
    });
    match seen.len() {
        0 => {}
        1 => return Ok((seen.remove(0), "live process")),
        n => return Err(format!("live processes hold this session in {n} config homes ({}), so its login home is unproven", seen.join(", "))),
    }
    let Some(transcript) = transcript else {
        return Err("no live process holds this session and no transcript names its home".to_owned());
    };
    let real = std::fs::canonicalize(transcript).map_err(|e| format!("{}: {e}", transcript.display()))?;
    let Some(folder) = real.parent().and_then(Path::parent) else {
        return Err(format!("{} lies in no projects folder", real.display()));
    };
    let mut owners: Vec<String> = homes.iter()
        .filter(|h| std::fs::canonicalize(h.join("projects")).is_ok_and(|p| p == folder))
        .map(|h| h.display().to_string())
        .collect();
    owners.sort();
    match owners.len() {
        1 => Ok((owners.remove(0), "transcript path")),
        0 => Err(format!("no live process holds this session and its transcript {} lies under no configured home's projects folder (door.hook_homes)", real.display())),
        n => Err(format!("no live process holds this session and its transcript's projects folder {} is shared by a link between {n} config homes ({}), so it names no owner", folder.display(), owners.join(", "))),
    }
}

/// The ask's record under `<global>/.state/experts/asks/<ask_id>.json`, which `ask --status` reads.
// writes: fleet's own
fn write_ask_record(global: &Path, ask_id: &str, payload: &Value) -> Result<(), String> {
    let path = ask_record_path(global, ask_id).ok_or_else(|| format!("invalid ask_id {ask_id}"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let doc = serde_json::to_string_pretty(payload).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(&path, doc.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", path.display()))
}

/// Whether `fleet expert <args>` writes (the front's attempts-memo classifier): a build or rebuild, an applied expire and
/// an open write the registry; a live ask writes its record and starts a fork of a model turn, so a retried call never
/// pays for a second fork. None of them when a dry run or a help ask.
pub fn writes(args: &[String]) -> bool {
    let has = |f: &str| args.iter().any(|w| w == f);
    if HELP.iter().any(|h| has(h)) || has("--dry-run") {
        return false;
    }
    match args.first().map(String::as_str) {
        Some("build" | "rebuild" | "open") => true,
        Some("ask") => !has("--status"),
        Some("expire") => has("--apply"),
        _ => false,
    }
}


pub fn session_writes(args: &[String]) -> bool {
    args.iter().any(|w| SESSION_WRITES.contains(&w.as_str()))
}

fn value_of<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let at = args.iter().position(|w| w == flag)?;
    args.get(at + 1).map(String::as_str)
}

fn one(table: &Table, prefix: &str, what: &str) -> Result<String, String> {
    let hits: Vec<&String> = table.keys().filter(|sid| sid.starts_with(prefix)).collect();
    match hits.as_slice() {
        [] => Err(format!("fleet session experts: no expert sid starts '{prefix}'{what}")),
        [one] => Ok((*one).clone()),
        many => Err(format!("fleet session experts: {} expert sids start '{prefix}' — disambiguate", many.len())),
    }
}

pub fn resolve_claude(k: &Knobs, prefix: &str) -> Result<String, String> {
    let sid = prefix.trim();
    if sid.chars().count() < 6 {
        return Err("need a session id (or a unique prefix, 6+ chars)".into());
    }
    let rows = crate::sessions::cv_list(&k.cv()?, k.sessions_all, true, k.cv_tmpdir.as_deref())?;
    let id = |r: &Value| s_of(r, "id");
    let hit = match rows.iter().find(|r| id(r) == sid) {
        Some(r) => r,
        None => {
            let hits: Vec<&Value> = rows.iter().filter(|r| id(r).starts_with(sid)).collect();
            match hits.as_slice() {
                [one] => *one,
                [] => return Err(format!("unknown session {sid} (not in catalog)")),
                many => return Err(format!("ambiguous prefix {sid} matches {} sessions", many.len())),
            }
        }
    };
    match hit.get("harness") {
        None | Some(Value::Null) => Ok(id(hit)),
        Some(Value::String(h)) if h == "claude" => Ok(id(hit)),
        _ => Err(format!("session '{sid}' is not a Claude session (v1 supports Claude)")),
    }
}

/// The resolver `--register` and `--retire --to` name a session with: cv's catalog in the resident, a double in a test.
pub type Resolve<'a> = &'a dyn Fn(&Knobs, &str) -> Result<String, String>;

pub fn serve_session(ctx: &Ctx<'_>, args: &[String], resolve: Resolve<'_>) -> CliAnswer {
    if args.iter().any(|w| HELP.contains(&w.as_str())) {
        return refused(2, SESSION_USAGE);
    }
    let k = match &ctx.knobs {
        Ok(k) => k,
        Err(why) => return refused(1, format!("fleet session experts: its settings did not read: {why}")),
    };
    if args.is_empty() {
        return session_read(ctx, k);
    }
    match session_write(ctx, k, args, resolve) {
        Ok(answer) => answer,
        Err(Fault::Busy) => refused(BUSY_RC, format!("fleet session experts: {}", Fault::Busy)),
        Err(Fault::Bad(why)) => refused(1, format!("fleet session experts: {why}")),
    }
}

fn fresh(stamp: Option<&Value>, now: f64) -> String {
    let Some(at) = parse_iso(stamp) else { return "?".into() };
    let days = (now - at) / 86_400.0;
    if days < 0.04 { "now".into() } else if days < 1.0 { format!("{}h", (days * 24.0) as i64) } else { format!("{}d", days as i64) }
}

fn project_registered(global: &Path, name: &str) -> bool {
    let Ok(bytes) = fleetd_infra::fs::read_regular(&global.join("registry.json")) else { return false };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else { return false };
    doc.get("projects").and_then(|p| p.get(name)).and_then(|r| r.get("path")).is_some_and(truthy)
}

type Freshest<'a> = BTreeMap<(Option<String>, String), (&'a String, &'a Map<String, Value>)>;

fn session_read(ctx: &Ctx<'_>, k: &Knobs) -> CliAnswer {
    let table = match read(ctx.global) {
        Ok(t) => t,
        Err(why) => return CliAnswer::out(1, vec![format!("fleet session experts: UNKNOWN, not empty — the expert registry {} did not read ({why}). Re-read with `fleet session experts` once it is repaired; `fleet session experts --register` writes it.", registry_path(ctx.global).display())]),
    };
    let mut best: Freshest<'_> = BTreeMap::new();
    for (sid, row) in active(&table) {
        let key = match text(row, "seat") { Some(seat) => (Some(seat.to_owned()), text(row, "domain").unwrap_or("?").to_owned()), None => (None, sid.clone()) };
        let refreshed = |r: &Map<String, Value>| r.get("last_refreshed").and_then(Value::as_str).unwrap_or("").to_owned();
        if best.get(&key).is_none_or(|(_, old)| refreshed(row) > refreshed(old)) {
            best.insert(key, (sid, row));
        }
    }
    let mut rows: Vec<(&String, &Map<String, Value>)> = best.into_values().collect();
    rows.sort_by_key(|(sid, r)| (text(r, "domain").unwrap_or("?").to_owned(), clip(sid, 12)));
    if rows.is_empty() {
        return CliAnswer::out(0, vec!["no experts registered".into()]);
    }
    let mut lines = vec![format!("fleet session experts ({}):", rows.len())];
    for (sid, row) in rows {
        let stamp = got(row, "last_refreshed").or_else(|| row.get("registered"));
        let age = fresh(stamp, ctx.now);
        let stale = if age.ends_with('d') && age.trim_end_matches('d').parse::<i64>().unwrap_or(0) > k.stale_d { "  STALE" } else { "" };
        let domain = text(row, "domain").unwrap_or("?");
        // The recorded-commit count needs fab's post-land log, which is not here: a registered project's reads unknown.
        let drift = if project_registered(ctx.global, domain) { ", commit drift unknown" } else { "" };
        let mut worn: Vec<String> = text(row, "face").map(str::to_owned).into_iter().collect();
        if let Some(sources) = got(row, "source_faces").and_then(Value::as_object) {
            worn.extend(sources.iter().map(|(seat, face)| format!("{seat} {}", face.as_str().unwrap_or(""))));
        }
        let worn = if worn.is_empty() { String::new() } else { format!("  faces: {}", worn.join(", ")) };
        let when = if age == "now" { "just now".to_owned() } else { format!("{age} ago") };
        let on = stamp.and_then(Value::as_str).filter(|s| !s.is_empty()).map_or_else(|| "?".to_owned(), |s| clip(s, 10));
        lines.push(format!("  {domain:<14} {}  ({}, refreshed {when} on {on}{drift}{stale}{worn})", sid12(sid), clip(text(row, "note").unwrap_or(""), 40)));
    }
    CliAnswer::out(0, lines)
}

fn session_write(ctx: &Ctx<'_>, k: &Knobs, args: &[String], resolve: Resolve<'_>) -> Result<CliAnswer, Fault> {
    let has = |f: &str| args.iter().any(|w| w == f);
    let wait = k.expiry.lock_wait_s;
    let now = epoch_ts(ctx.now);
    if has("--drift-apply") {
        let row = value_of(args, "--drift-apply").and_then(|raw| fleetd_infra::json::decode::<Value>(raw.as_bytes()).ok()).filter(Value::is_object);
        let Some(row) = row else { return Ok(refused(2, "usage: fleet session experts --drift-apply '<row json>'")) };
        return drift_apply(ctx.global, wait, &row);
    }
    if has("--register") {
        let (sid, domain, note) = (value_of(args, "--register"), value_of(args, "--domain"), value_of(args, "--note"));
        let (Some(sid), Some(domain)) = (sid.filter(|s| !s.is_empty()), domain.filter(|s| !s.is_empty())) else {
            return Ok(refused(2, "usage: fleet session experts --register <sid> --domain D [--note N] [--face G]"));
        };
        let full = match resolve(k, sid) {
            Ok(full) => full,
            Err(why) => return Ok(refused(1, format!("fleet session experts: {why}"))),
        };
        // The expert's own face, planted once like a seat's (identity::validate: NFKC, the invisible class, face.max_chars).
        let face = match has("--face").then(|| value_of(args, "--face").unwrap_or("")) {
            None => None,
            Some(glyph) => match crate::identity::validate(glyph, k.face_max_chars) {
                Ok(face) => Some(face),
                Err(why) => return Ok(refused(1, format!("fleet session experts --face: {why}"))),
            },
        };
        let said = with_table(ctx.global, wait, |table| {
            let old = table.get(&full).and_then(Value::as_object).cloned().unwrap_or_default();
            let held = text(&old, "face").map(str::to_owned);
            if let (Some(held), Some(face)) = (&held, &face) {
                if held != face {
                    return Ok((Err(format!("fleet session experts --face: the expert's face is planted once; it already wears {held}")), false));
                }
            }
            let mut row = Map::new();
            for (key, value) in [("domain", json!(domain)), ("registered", json!(now)), ("last_refreshed", json!(now)), ("note", json!(note.unwrap_or(""))), ("harness", json!("claude"))] {
                row.insert(key.into(), value);
            }
            if let Some(planted) = face.clone().or(held) {
                row.insert("face".into(), json!(planted));
            }
            if let Some(sources) = old.get("source_faces").filter(|v| v.as_object().is_some_and(|o| !o.is_empty())) {
                row.insert("source_faces".into(), sources.clone());
            }
            table.insert(full.clone(), Value::Object(row));
            Ok((Ok(()), true))
        })?;
        return Ok(match said {
            Ok(()) => CliAnswer::out(0, vec![format!("registered {} as expert: {domain}{}", sid12(&full), face.map_or_else(String::new, |f| format!(" (face {f})")))]),
            Err(why) => refused(1, why),
        });
    }
    if has("--refresh") {
        let prefix = value_of(args, "--refresh").unwrap_or("");
        let said = with_table(ctx.global, wait, |table| {
            let full = match one(table, prefix, "") {
                Ok(f) => f,
                Err(why) => return Ok((Err(why), false)),
            };
            let row = table.get_mut(&full).and_then(Value::as_object_mut).ok_or_else(|| Fault::Bad("invalid expert registry shape".into()))?;
            row.insert("last_refreshed".into(), json!(now));
            let line = format!("refreshed {} ({})", sid12(&full), text(row, "domain").unwrap_or(""));
            Ok((Ok(line), true))
        })?;
        return Ok(match said { Ok(line) => CliAnswer::out(0, vec![line]), Err(why) => refused(1, why) });
    }
    if has("--retire") {
        let sid = value_of(args, "--retire").filter(|s| !s.is_empty());
        let to = has("--to").then(|| value_of(args, "--to").unwrap_or(""));
        let (Some(sid), false) = (sid, to == Some("")) else {
            return Ok(refused(2, "usage: fleet session experts --retire <sid> [--to <sid2>]"));
        };
        // The successor is a SESSION, resolved as --register resolves one: a raw prefix stored as a key is unreachable.
        let to = match to.map(|t| resolve(k, t)) {
            None => None,
            Some(Ok(full)) => Some(full),
            Some(Err(why)) => return Ok(refused(1, format!("fleet session experts: --to: {why}"))),
        };
        let said = with_table(ctx.global, wait, |table| {
            let full = match one(table, sid, " to retire") {
                Ok(f) => f,
                Err(why) => return Ok((Err(why), false)),
            };
            if let Some(to) = &to {
                let retired_to = table.get(to).and_then(Value::as_object).is_some_and(|r| got(r, "retired").is_some());
                if *to == full || retired_to {
                    let what = if *to == full { "the expert being retired" } else { "itself retired" };
                    return Ok((Err(format!("fleet session experts: --to {} is {what} — nothing retired", sid12(to))), false));
                }
            }
            let entry = table.get_mut(&full).and_then(Value::as_object_mut).ok_or_else(|| Fault::Bad("invalid expert registry shape".into()))?;
            let arrow = to.as_ref().map_or_else(String::new, |t| format!(" (-> {t})"));
            if got(entry, "retired").is_some() && to.as_ref().is_none_or(|t| entry.get("successor").and_then(Value::as_str) == Some(t.as_str())) {
                return Ok((Ok(format!("fleet session experts --retire {}: already retired{arrow}", sid12(&full))), false));
            }
            entry.entry("retired").or_insert_with(|| json!(now)); // a re-retire keeps the first stamp
            entry.entry("successor").or_insert(Value::Null);
            let domain = entry.get("domain").cloned().unwrap_or(Value::Null);
            if let Some(to) = &to {
                entry.insert("successor".into(), json!(to));
                table.entry(to.clone()).or_insert_with(|| json!({"domain": domain, "registered": now, "last_refreshed": now, "note": "",
                    "handoff": null, "subdomains": [], "harness": "claude"}));
            }
            Ok((Ok(format!("retired {}{arrow}", sid12(&full))), true))
        })?;
        return Ok(match said { Ok(line) => CliAnswer::out(0, vec![line]), Err(why) => refused(1, why) });
    }
    Ok(refused(2, SESSION_USAGE))
}

fn finite(v: Option<&Value>) -> Option<f64> {
    v.filter(|v| !v.is_boolean()).and_then(Value::as_f64).filter(|f| f.is_finite())
}

fn drift_apply(global: &Path, wait: f64, row: &Value) -> Result<CliAnswer, Fault> {
    let Some(scope) = row.get("drift_scope").and_then(Value::as_object).filter(|s| s.get("project").is_some_and(truthy)) else {
        return Ok(CliAnswer::out(0, Vec::new()));
    };
    let head = row.get("head").and_then(Value::as_str).filter(|h| !h.is_empty());
    let (Some(head), Some(commits)) = (head, finite(scope.get("commits")).filter(|c| *c >= 1.0)) else {
        return Ok(refused(2, "fleet session experts: --drift-apply: the row's drift scope carries no head or no commit count"));
    };
    let at = finite(row.get("at"));
    let ts = row.get("ts").and_then(Value::as_str).unwrap_or("");
    let project = scope.get("project").cloned().unwrap_or(Value::Null);
    let before = scope.get("before").cloned().unwrap_or(Value::Null);
    with_table(global, wait, |table| {
        let mut touched = false;
        for entry in table.values_mut().filter_map(Value::as_object_mut) {
            if got(entry, "retired").is_some() || entry.get("domain") != Some(&project) {
                continue;
            }
            // Second-resolution stamps can alias a handoff and a land: equality cannot prove the expert predates it.
            if let Some(cutoff) = finite(entry.get("drift_refresh_cutoff")) {
                if at.is_none_or(|a| a <= cutoff) {
                    continue;
                }
            } else if let Some(refreshed) = entry.get("last_refreshed").and_then(Value::as_str) {
                if refreshed.get(..4).is_some_and(|y| y.bytes().all(|b| b.is_ascii_digit())) && refreshed >= ts {
                    continue;
                }
            }
            let mut applied: Vec<Value> = entry.get("drift_heads").and_then(Value::as_array).cloned().unwrap_or_default();
            if applied.iter().any(|h| h.as_str() == Some(head)) {
                continue;
            }
            if entry.get("drift_tip").unwrap_or(&Value::Null) != &before {
                entry.insert("drift_gap".into(), json!(true)); // a preceding land was not accounted
            }
            let drift = entry.get("drift").and_then(Value::as_f64).unwrap_or(0.0) as i64 + commits as i64;
            entry.insert("drift".into(), json!(drift));
            applied.push(json!(head));
            entry.insert("drift_heads".into(), Value::Array(applied));
            let at0 = at.unwrap_or(0.0);
            if at0 >= entry.get("drift_tip_at").and_then(Value::as_f64).unwrap_or(0.0) {
                entry.insert("drift_tip".into(), json!(head));
                entry.insert("drift_repo".into(), row.get("repo").cloned().unwrap_or(Value::Null));
                entry.insert("drift_tip_at".into(), json!(at0));
            }
            touched = true;
        }
        Ok((CliAnswer::out(0, Vec::new()), touched))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let home = std::env::temp_dir().join(format!("experts-{tag}-{}-{nanos}", std::process::id()));
        let global = home.join("_global");
        std::fs::create_dir_all(&global).unwrap();
        global
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| (*s).to_owned()).collect()
    }

    /// The verbs' context over `global`: the settings the duty reads (file, else the shipped catalog), `cv` as the cv program.
    fn ctx(global: &Path, cv: Option<&Path>, now: f64) -> Ctx<'static> {
        ctx_over(global, global, cv, now, None, None)
    }

    /// The same context with a state root (where seat records live) and the front-bound seed readers, for a build that
    /// names a target seat or seeds. Every reader is `Option` because the front binds them at composition, and a tooth
    /// that does not plant them sees the refusal the unbound seam gives.
    fn ctx_over(global: &Path, state_root: &Path, cv: Option<&Path>, now: f64, rows: Option<SeedRowReader>, tasks: Option<SeedTaskReader>) -> Ctx<'static> {
        let global: &'static Path = Box::leak(global.to_path_buf().into_boxed_path());
        let state_root: &'static Path = Box::leak(state_root.to_path_buf().into_boxed_path());
        // Each reader Arc is moved onto the heap; `Box::leak` hands back a `&'static mut Arc<..>`, and the field holds
        // `Option<&Arc<dyn Fn>>`, so the deref through `&*` lands on the `&Arc` the Arc holds. The context outlives the
        // call that built it. `None` stays `None`, never a leak of nothing.
        let rows: Option<&'static SeedRowReader> = rows.map(|r| &*Box::leak(Box::new(r)));
        let tasks: Option<&'static SeedTaskReader> = tasks.map(|t| &*Box::leak(Box::new(t)));
        let mut knobs = crate::duty::expert_knobs(global, global);
        if let (Ok(k), Some(cv)) = (knobs.as_mut(), cv) {
            k.cv_exe = cv.display().to_string();
        }
        Ctx { global, knobs, cwd: None, now, state_root: Some(state_root), seed_rows: rows, seed_tasks: tasks, session_home: None }
    }

    fn rows_reader(rows: Vec<(&'static str, &'static str, &'static str, &'static str, &'static str)>) -> SeedRowReader {
        Arc::new(move |ids: &[String]| {
            ids.iter().map(|id| {
                match rows.iter().find(|(rid, ..)| rid == id) {
                    Some((rid, room, from, ts, text)) => Ok(SeedRow {
                        value: json!({"id": rid, "room": room, "from": from, "ts": ts, "text": text}),
                        text: (*text).to_owned(),
                    }),
                    None => Err(format!("no message matches id {id}")),
                }
            }).collect()
        })
    }

    /// One task reader answering a fixed set of ids, for a seeded build's tooth.
    fn tasks_reader(tasks: Vec<(&'static str, &'static str, &'static str)>) -> SeedTaskReader {
        Arc::new(move |ids: &[String]| {
            ids.iter().map(|id| {
                match tasks.iter().find(|(tid, ..)| tid == id) {
                    Some((tid, title, text)) => Ok(SeedTask {
                        value: json!({"id": tid, "title": title}),
                        text: (*text).to_owned(),
                    }),
                    None => Err(format!("task not found: {id}")),
                }
            }).collect()
        })
    }

    /// A cv double: `pack --out DIR` writes an empty transcript under DIR and answers its id, path and tokens.
    fn fake_cv(global: &Path) -> PathBuf {
        let path = global.join("fake-cv");
        let script = r#"#!/bin/sh
out=""; prev=""
for a in "$@"; do [ "$prev" = "--out" ] && out="$a"; prev="$a"; done
mkdir -p "$out/slug" && : > "$out/slug/s-built.jsonl"
printf '{"session_id":"s-built","path":"%s/slug/s-built.jsonl","tokens":91234}\n' "$out"
"#;
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn table(global: &Path) -> Table {
        read(global).unwrap()
    }

    #[test]
    fn read_strict_refuses_shapes_a_write_would_erase() {
        assert!(read_strict(br#"{"s1":{"domain":"d","state":"warm"}}"#).is_ok());
        assert!(read_strict(br#"[1,2]"#).is_err());
        assert!(read_strict(br#"{"s1":{"state":"warm"}}"#).is_err());
        assert!(read_strict(br#"{"s1":{"domain":"d","subdomains":[1]}}"#).is_err());
        assert!(read_strict(br#"{"s1":{"domain":"d","last_refreshed":3}}"#).is_err());
        assert!(read_strict(br#"{"s1":{"domain":"d","source_faces":{"a":1}}}"#).is_err());
    }

    #[test]
    fn claude_bg_verbs_refuse_an_id_that_reads_as_a_flag() {
        let stop = claude_bg_verb("stop", "--help", None).unwrap_err();
        assert!(stop.contains("invalid background id"), "{stop}");
        let rm = claude_bg_verb("rm", "--version", None).unwrap_err();
        assert!(rm.contains("invalid background id"), "{rm}");
    }

    #[test]
    fn build_registers_an_expert_the_library_reads() {
        let global = scratch("build");
        let cv = fake_cv(&global);
        let c = ctx(&global, Some(&cv), 1_800_000_000.0);
        // No target seat named: the harness is the row's own claim (absent), so the default. `--seat` with no record
        // under the state root refuses by name and writes nothing, which the tooth below proves.
        let built = serve(&c, &words(&["build", "fleet seats", "--files", "rust/crates/fleetd-seats,docs/seats.md"]));
        assert_eq!(built.rc, 0, "{built:?}");
        assert_eq!(built.lines, vec!["fleet expert build: registered 'fleet seats' -> s-built (commit -, 2 files, 0 rows, 0 tasks)".to_owned()]);
        let t = table(&global);
        let row = t["s-built"].as_object().unwrap();
        assert_eq!(row["domain"], "fleet seats");
        assert_eq!(row["topic"], "fleet seats");
        assert_eq!(row["state"], "archived");
        assert_eq!(row["harness"], DEFAULT_HARNESS, "no target seat named: the row claims the registry's default");
        assert_eq!(row["seed_rows"], json!([]), "no seeds: the row carries an empty list, never an absent key");
        assert_eq!(row["seed_tasks"], json!([]));
        assert_eq!(row["tokens"], 91234);
        assert_eq!(row["size_class"], "medium");
        assert_eq!(row["files"], json!(["rust/crates/fleetd-seats", "docs/seats.md"]));
        assert_eq!(row["registered"], "2027-01-15T08:00:00Z");
        assert!(row["transcript"].as_str().unwrap().ends_with("experts-sessions/slug/s-built.jsonl"));
        assert_eq!(row["sources_digest"].as_str().unwrap().len(), 16);
        // The strict reader every other writer takes accepts what build wrote.
        read_strict(&std::fs::read(registry_path(&global)).unwrap()).unwrap();

        let listed = serve(&c, &words(&["list"]));
        assert_eq!(listed.rc, 0);
        assert_eq!(listed.lines[0], "fleet expert list (1):");
        assert!(listed.lines[1].contains("fleet seats") && listed.lines[1].contains("s-built") && listed.lines[1].contains("(2 files)"), "{listed:?}");
        let found = serve(&c, &words(&["for-files", "rust/crates/fleetd-seats/src/experts.rs", "--json"]));
        let doc: Value = serde_json::from_str(&found.lines.join("\n")).unwrap();
        assert_eq!(doc["matches"][0]["sid"], "s-built");
        assert_eq!(doc["matches"][0]["score"], 2);

        let state_root = global.join("state");
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        let mut record = json!({"v": 2, "seat": "seats-expert", "harness": "agy"}).as_object().cloned().unwrap();
        crate::record::put_map(&crate::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.clone()), "seats-expert", &mut record).unwrap();
        let with_root = ctx_over(&global, &state_root, Some(&cv), 1_800_000_000.0, None, None);
        let refused = serve(&with_root, &words(&["build", "no pack", "--seat", "seats-expert"]));
        assert_eq!(refused.rc, 2, "{refused:?}");
        assert!(refused.notes[0].contains("a harness fleet cannot pack an expert through"), "{refused:?}");
        assert_eq!(table(&global).len(), 1, "the refusal wrote no row");

        // A vendor seat whose fold port names a cv harness packs under that word, resolved from the record and not
        // stamped as a literal.
        let mut record = json!({"v": 2, "seat": "seats-devin", "harness": "vendor-cli", "cli": "devin"}).as_object().cloned().unwrap();
        crate::record::put_map(&crate::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.clone()), "seats-devin", &mut record).unwrap();
        let devin = serve(&with_root, &words(&["build", "devin seats", "--seat", "seats-devin"]));
        assert_eq!(devin.rc, 0, "{devin:?}");
        // The double answers one sid for every pack, so this leg overwrites the row the first build wrote; the
        // assertion is that the row now claims the harness the target seat's record resolved, not the default.
        assert_eq!(table(&global)["s-built"]["harness"], "devin");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn seeds_feed_the_pack_and_the_row_stamps_what_was_seeded() {
        let global = scratch("seeds");
        let cv = fake_cv(&global);
        let rows = rows_reader(vec![("aabbccddee", "room-a", "lead", "2027-01-15T07:00:00Z", "the first row")]);
        let tasks = tasks_reader(vec![("task/23144", "Folded roles", "the first task")]);
        let c = ctx_over(&global, &global, Some(&cv), 1_800_000_000.0, Some(rows), Some(tasks));
        let built = serve(&c, &words(&["build", "seeded", "--rows", "aabbccddee", "--tasks", "task/23144"]));
        assert_eq!(built.rc, 0, "{built:?}");
        assert!(built.lines[0].contains("1 rows, 1 tasks"), "{built:?}");
        let t = table(&global);
        let row = t["s-built"].as_object().unwrap();
        assert_eq!(row["seed_rows"], json!([{"id": "aabbccddee", "room": "room-a", "from": "lead", "ts": "2027-01-15T07:00:00Z", "text": "the first row"}]));
        assert_eq!(row["seed_tasks"], json!([{"id": "task/23144", "title": "Folded roles", "text": "the first task"}]));
        // The seed texts are appended to the transcript cv wrote, as one user record keyed to the last record's uuid.
        let transcript = std::fs::read_to_string(row["transcript"].as_str().unwrap()).unwrap();
        let last: Value = serde_json::from_str(transcript.lines().last().unwrap()).unwrap();
        assert_eq!(last["type"], "user");
        assert_eq!(last["sessionId"], "s-built");
        assert_eq!(last["message"]["content"], "the first row\n\nthe first task");
        // The seeds are part of the digest: a row whose seeds change is not the digest of the one before.
        assert_eq!(row["sources_digest"].as_str().unwrap().len(), 16);

        // A dry run names the harness and the ids without packing or writing.
        let dry = serve(&c, &words(&["build", "dry", "--rows", "aabbccddee", "--dry-run"]));
        assert_eq!(dry.rc, 0, "{dry:?}");
        assert!(dry.lines[0].contains("--harness claude"), "{dry:?}");
        assert!(dry.lines[0].contains("(1 rows, 0 tasks)"), "{dry:?}");
        assert_eq!(table(&global).len(), 1, "a dry run wrote nothing");

        // A token the front's reader cannot locate stops the build with nothing written.
        let missing = serve(&c, &words(&["build", "missing", "--rows", "ffffffff"]));
        assert_eq!(missing.rc, 1, "{missing:?}");
        assert_eq!(table(&global).len(), 1, "a refusal wrote nothing");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn open_warms_an_expert_and_expire_archives_it() {
        let global = scratch("open");
        std::fs::write(registry_path(&global), r#"{"s-old":{"domain":"land","topic":"land","state":"archived","last_used":"2026-12-01T00:00:00Z"}}"#).unwrap();
        let c = ctx(&global, None, 1_800_000_000.0);
        let dry = serve(&c, &words(&["open", "land", "--dry-run"]));
        assert_eq!(dry.rc, 0, "{dry:?}");
        assert_eq!(table(&global)["s-old"]["state"], "archived", "a dry open writes nothing");
        let opened = serve(&c, &words(&["open", "LAND"]));
        assert_eq!(opened.lines[1], "  claude --resume s-old --fork-session", "{opened:?}");
        assert_eq!(table(&global)["s-old"]["state"], "warm");
        let would = serve(&c, &words(&["expire", "--topic", "land"]));
        assert_eq!(would.lines[0], "fleet expert expire: would archive 1 expert(s):", "{would:?}");
        assert_eq!(table(&global)["s-old"]["state"], "warm");
        let idle = serve(&c, &words(&["expire", "--apply"]));
        assert_eq!(idle.lines, vec!["fleet expert expire: 0 warm experts past idle_expire_s (3600s)".to_owned()], "just opened: not idle");
        let later = Ctx { now: 1_800_000_000.0 + 3_601.0, ..ctx(&global, None, 0.0) };
        let applied = serve(&later, &words(&["expire", "--apply"]));
        assert_eq!(applied.lines[0], "fleet expert expire: archived 1 expert(s):", "{applied:?}");
        let row = table(&global)["s-old"].clone();
        assert_eq!(row["state"], "archived");
        assert!(row["archived_at"].is_string());
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn the_unported_steps_refuse_by_name_and_write_nothing() {
        let global = scratch("unported");
        std::fs::write(registry_path(&global), r#"{"s1":{"domain":"land","topic":"land","state":"archived"}}"#).unwrap();
        let before = std::fs::read(registry_path(&global)).unwrap();
        let c = ctx(&global, None, 1_800_000_000.0);
        let at = serve(&c, &words(&["open", "land", "--at", "abc"]));
        assert_eq!(at.rc, 2, "{at:?}");
        assert!(at.notes[0].contains("not supported in fleet 0.1 yet"), "{at:?}");
        // A live ask of an expert whose session has no transcript under any config home refuses by name, running nothing.
        let ask = serve(&c, &words(&["ask", "land", "why?"]));
        assert_eq!(ask.rc, 1, "{ask:?}");
        assert!(ask.notes[0].contains("no transcript of session s1") && ask.notes[0].contains("nothing ran"), "{ask:?}");
        // The flags the detached worker took are gone: an unknown flag is the usage.
        assert_eq!(serve(&c, &words(&["ask", "land", "why?", "--reply-to", "x"])).rc, 2);
        // `--session` is a read this verb does not run yet, and refuses by name rather than folding one.
        let session = serve(&c, &words(&["build", "x", "--session", "abc"]));
        assert_eq!(session.rc, 2, "{session:?}");
        assert!(session.notes[0].contains("does not run that read yet"), "{session:?}");
        // `--rows`/`--tasks` fail closed on a reader the front did not bind, each naming what is missing, and neither
        // writes a row.
        let no_rows = serve(&c, &words(&["build", "x", "--rows", "deadbeef"]));
        assert_eq!(no_rows.rc, 1, "{no_rows:?}");
        assert!(no_rows.notes[0].contains("needs the chat row reader"), "{no_rows:?}");
        let no_tasks = serve(&c, &words(&["build", "x", "--tasks", "task/1"]));
        assert_eq!(no_tasks.rc, 1, "{no_tasks:?}");
        assert!(no_tasks.notes[0].contains("needs the task reader"), "{no_tasks:?}");
        // A token that names no row is refused before any reader is consulted.
        let bad_row = serve(&c, &words(&["build", "x", "--rows", "nope"]));
        assert_eq!(bad_row.rc, 1, "{bad_row:?}");
        assert!(bad_row.notes[0].contains("not a valid 8-40 hex chat row id"), "{bad_row:?}");
        let bad_task = serve(&c, &words(&["build", "x", "--tasks", "!!"]));
        assert_eq!(bad_task.rc, 1, "{bad_task:?}");
        assert!(bad_task.notes[0].contains("not a valid task id"), "{bad_task:?}");
        assert_eq!(std::fs::read(registry_path(&global)).unwrap(), before, "a seed refusal wrote nothing");
        let plan = serve(&c, &words(&["ask", "land", "why?", "--dry-run"]));
        assert_eq!(plan.lines, vec!["fleet expert ask (dry-run) 'land' -> s1 [resume: no built_at_commit stamp; resuming archived session] prompt=4 chars, no transcript".to_owned()]);
        assert_eq!(std::fs::read(registry_path(&global)).unwrap(), before);
        assert_eq!(serve(&c, &words(&[])).rc, 0, "bare is the usage");
        assert_eq!(serve(&c, &words(&["nope"])).rc, 2);
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    /// A session's transcript under a scratch fleet home's Claude config home, whose last line is a record the author is
    /// still writing. Answers (fleet-demopb-claude-home, transcript, the epoch second of its last request).
    fn author_session(global: &Path, sid: &str) -> (PathBuf, PathBuf, f64) {
        let home = global.parent().unwrap().join("fleet-demopb-claude-home");
        let project = home.join("projects").join("-w");
        std::fs::create_dir_all(&project).unwrap();
        let cwd = global.parent().unwrap().join("w");
        std::fs::create_dir_all(&cwd).unwrap();
        let t = project.join(format!("{sid}.jsonl"));
        let lines = [
            json!({"type": "user", "cwd": cwd.display().to_string(), "sessionId": sid, "message": {"role": "user", "content": "remember PERSIMMON"}}).to_string(),
            json!({"type": "assistant", "timestamp": "2026-12-18T09:00:00Z", "cwd": cwd.display().to_string(), "sessionId": sid, "message": {"model": "claude-test-1",
                "usage": {"input_tokens": 2, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 36348, "cache_creation": {"ephemeral_1h_input_tokens": 36348, "ephemeral_5m_input_tokens": 0}}}}).to_string(),
        ];
        std::fs::write(&t, format!("{}\n{}", lines.join("\n"), r#"{"type":"assistant","partial"#)).unwrap();
        let at = parse_iso(Some(&json!("2026-12-18T09:00:00Z"))).unwrap();
        (std::fs::canonicalize(&home).unwrap(), std::fs::canonicalize(&t).unwrap(), at)
    }

    /// A Claude Code double that logs what it was run with into `dir` and, like Claude Code, appends to the transcript it
    /// resumed unless it runs as an unsaved fork (`--fork-session --no-session-persistence`): if an ask ever resumed the
    /// author's session without both, the author's bytes would change.
    fn fake_claude(dir: &Path) -> PathBuf {
        fake_claude_gated(dir, None)
    }

    /// The stream a fork that answers PERSIMMON prints.
    const ANSWERS: &str = r#"{"type":"system","subtype":"init","session_id":"f-new"}
{"type":"assistant","message":{"model":"claude-test-1","usage":{"input_tokens":2,"cache_read_input_tokens":36348,"cache_creation_input_tokens":3646}}}
{"type":"result","subtype":"success","is_error":false,"result":"PERSIMMON","session_id":"f-new"}"#;

    /// [`fake_claude`] that, once it has logged its argv, waits for a writer to open the fifo `gate` before it answers.
    fn fake_claude_gated(dir: &Path, gate: Option<&Path>) -> PathBuf {
        fake_claude_with(dir, gate, ANSWERS, false)
    }

    /// [`fake_claude_gated`] that prints `stream` as its stream-json, and with `writes_anyway` appends a record naming
    /// its own fork id to the transcript it resumed even as an unsaved fork, as a Claude Code that broke that contract would.
    fn fake_claude_with(dir: &Path, gate: Option<&Path>, stream: &str, writes_anyway: bool) -> PathBuf {
        let path = dir.join("fake-claude");
        let wait = gate.map_or_else(String::new, |g| format!("cat '{}' > /dev/null\n", g.display()));
        let mut script = format!(r#"#!/bin/sh
d='{}'
printf '%s\n' "$@" > "$d/args"
{wait}
printf '%s' "$CLAUDE_CONFIG_DIR" > "$d/config"
printf '%s' "$CLAUDE_SECURESTORAGE_CONFIG_DIR" > "$d/securestorage"
pwd > "$d/cwd"
cat > "$d/stdin"
prev=""; sid=""; forked=0; unsaved=0
for a in "$@"; do [ "$prev" = "--resume" ] && sid="$a"; [ "$prev" = "--settings" ] && cp "$a" "$d/settings"; [ "$a" = "--fork-session" ] && forked=1; [ "$a" = "--no-session-persistence" ] && unsaved=1; prev="$a"; done
f=$(ls "$CLAUDE_CONFIG_DIR"/projects/*/"$sid.jsonl")
ls "$(dirname "$f")" > "$d/dir"
if [ "$forked$unsaved" != 11 ] || [ {} = 1 ]; then printf '{{"type":"user","sessionId":"f-new","note":"appended by the resume"}}\n' >> "$f"; fi
cp "$f" "$d/seen"
cat <<'STREAM'
"#, dir.display(), u8::from(writes_anyway));
        script.push_str(stream);
        script.push_str("\nSTREAM\n");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// The verbs' context with `claude` as Claude Code, over a census that read whole and finds no live process holding
    /// any session.
    fn ctx_with_claude(global: &Path, claude: &Path, now: f64) -> Ctx<'static> {
        let mut c = ctx(global, None, now);
        c.session_home = Some(Box::new(|_: &str| Ok(Vec::new())));
        if let Ok(k) = c.knobs.as_mut() {
            k.claude_exe = claude.display().to_string();
        }
        c
    }

    #[test]
    fn ask_answers_on_a_fork_and_leaves_the_author_transcript_unchanged() {
        let global = scratch("askfork");
        let sid = "a1b2c3d4-0000-4000-8000-000000000001";
        let (home, transcript, last) = author_session(&global, sid);
        let before = std::fs::read(&transcript).unwrap();
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let claude = fake_claude(&logs);
        let c = ctx_with_claude(&global, &claude, last + 60.0);

        let plan = serve(&c, &words(&["ask", sid, "what word?", "--dry-run", "--json"]));
        assert_eq!(plan.rc, 0, "{plan:?}");
        let doc: Value = serde_json::from_str(&plan.lines.join("\n")).unwrap();
        assert_eq!((doc["warm"].clone(), doc["model"].clone(), doc["ttl_s"].clone()), (json!(true), json!("claude-test-1"), json!(3600.0)), "{doc}");
        // No live process holds it, and its projects folder is one home's own: that home is proven.
        assert_eq!((doc["config_home"].as_str(), doc["config_home_via"].as_str()), (Some(home.display().to_string().as_str()), Some("transcript path")), "{doc}");
        assert!(!logs.join("args").exists(), "a dry run runs nothing");

        let asked = serve(&c, &words(&["ask", sid, "what", "word?"]));
        assert_eq!(asked.rc, 0, "{asked:?}");
        let ask_id = settle(&asked);
        let answered = serve(&c, &words(&["ask", "--status", &ask_id]));
        assert!(answered.lines.iter().any(|l| l == "PERSIMMON"), "{answered:?}");
        assert!(answered.lines.iter().any(|l| l.contains("cache read 36348") && l.contains("the author's transcript is untouched")), "{answered:?}");
        assert!(answered.lines.last().is_some_and(|l| l.starts_with("  stream: ") && l.ends_with(".stream.jsonl")), "{answered:?}");

        // The guard: the author's transcript is byte for byte what it was, and nothing was left beside it.
        assert_eq!(std::fs::read(&transcript).unwrap(), before, "the ask changed the author's transcript");
        let left: Vec<_> = std::fs::read_dir(transcript.parent().unwrap()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, vec![transcript.file_name().unwrap().to_owned()], "the ask left a file beside the author's transcript");
        // What the double was run with: an unsaved fork of a copy named by the ask's id (never the author's own id), the
        // author's model, home and cwd, the question on stdin, and a copy of only the author's complete lines.
        let args: Vec<String> = std::fs::read_to_string(logs.join("args")).unwrap().lines().map(str::to_owned).collect();
        let resumed = args[args.iter().position(|a| a == "--resume").unwrap() + 1].clone();
        assert_eq!(resumed, ask_id, "the ask resumed something other than its own copy");
        for want in ["-p", "--fork-session", "--no-session-persistence", "claude-test-1", "stream-json"] {
            assert!(args.iter().any(|a| a == want), "{want} missing from {args:?}");
        }
        assert_eq!(std::fs::read_to_string(logs.join("config")).unwrap(), home.display().to_string());
        assert_eq!(std::fs::read_to_string(logs.join("securestorage")).unwrap(), home.display().to_string(), "the credential store rides with the config dir");
        assert_eq!(std::fs::read_to_string(logs.join("stdin")).unwrap(), "what word?");
        let complete = &before[..=before.iter().rposition(|b| *b == b'\n').unwrap()];
        assert_eq!(std::fs::read(logs.join("seen")).unwrap(), complete, "the copy is not the author's complete lines");
        // The record `ask --status` reads is named by the ask's id.
        let status = serve(&c, &words(&["ask", "--status", &ask_id]));
        assert_eq!(status.rc, 0, "{status:?}");
        assert!(status.lines[0].contains(": done") && status.lines.iter().any(|l| l == "PERSIMMON"), "{status:?}");
        // A registered topic naming the same session asks the same way.
        let mut registry = serde_json::Map::new();
        registry.insert(sid.to_string(), json!({"domain": "land", "topic": "land", "state": "warm"}));
        std::fs::write(registry_path(&global), serde_json::Value::Object(registry).to_string()).unwrap();
        let by_topic = serve(&c, &words(&["ask", "land", "what word?"]));
        assert_eq!(by_topic.rc, 0, "{by_topic:?}");
        settle(&by_topic);
        assert!(by_topic.lines[0].starts_with("fleet expert ask 'land' -> a1b2c3d4-000"), "{by_topic:?}");
        assert_eq!(std::fs::read(&transcript).unwrap(), before);
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }


    #[test]
    fn an_ask_whose_fork_ends_with_no_answer_fails_by_name_and_keeps_the_forks_stream() {
        // A fork that exits with success but writes no text (its last reply only thought) must not read as a done ask with
        // an empty answer: it fails, saying how its stream ended, and the stream is kept beside the record to read after.
        let global = scratch("askempty");
        let sid = "a1b2c3d4-0000-4000-8000-000000000021";
        let (_, _, last) = author_session(&global, sid);
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let silent = r#"{"type":"system","subtype":"init","session_id":"f-new"}
{"type":"assistant","message":{"id":"m-1","model":"claude-test-1","content":[{"type":"tool_use","name":"Bash","input":{}}],"usage":{"input_tokens":2,"cache_read_input_tokens":36348,"cache_creation_input_tokens":3646}}}
{"type":"user","message":{"content":[{"type":"tool_result","is_error":true,"content":"an expert ask fork may run only: Read, Grep, Glob"}]}}
{"type":"assistant","message":{"id":"m-2","model":"claude-test-1","content":[{"type":"thinking","thinking":""}]}}
{"type":"result","subtype":"success","is_error":false,"result":"","num_turns":2,"stop_reason":"end_turn","session_id":"f-new"}"#;
        let claude = fake_claude_with(&logs, None, silent, false);
        let c = ctx_with_claude(&global, &claude, last + 60.0);
        let ask_id = settle(&serve(&c, &words(&["ask", sid, "what word?", "--json"])));
        let rec = status_of(&c, &ask_id);
        assert_eq!(rec["status"].as_str(), Some("error"), "an empty answer read as done: {rec}");
        let why = rec["error"].as_str().unwrap_or_default();
        assert!(why.contains("no answer") && why.contains("thinking") && why.contains("1 tool call came back as an error") && why.contains("2 turns"), "{why}");
        let kept = std::fs::read_to_string(rec["stream"].as_str().expect("the record names the kept stream")).unwrap();
        assert!(kept.contains(r#""result":"""#) && kept.lines().count() == 5, "{kept}");
        let text = serve(&c, &words(&["ask", "--status", &ask_id]));
        assert!(text.lines.iter().any(|l| l.contains("stream: ")), "{text:?}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn an_ask_forks_a_copy_so_a_writing_fork_never_reaches_the_author_and_a_failed_fork_still_says_so() {
        // The fork resumes a copy of the author's complete records under the ask's id, never the author's own id: a Claude
        // Code that wrote into the session it resumed writes into the copy, and the author's file holds.
        let global = scratch("askcopy");
        let sid = "a1b2c3d4-0000-4000-8000-000000000031";
        let (_, transcript, last) = author_session(&global, sid);
        let before = std::fs::read(&transcript).unwrap();
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let writes = fake_claude_with(&logs, None, ANSWERS, true);
        let c = ctx_with_claude(&global, &writes, last + 60.0);
        let ask_id = settle(&serve(&c, &words(&["ask", sid, "what word?", "--json"])));
        let rec = status_of(&c, &ask_id);
        assert_eq!((rec["status"].as_str(), rec["answer"].as_str(), rec["author_untouched"].as_bool()), (Some("done"), Some("PERSIMMON"), Some(true)), "{rec}");
        let args: Vec<String> = std::fs::read_to_string(logs.join("args")).unwrap().lines().map(str::to_owned).collect();
        let at = args.iter().position(|a| a == "--resume").unwrap();
        assert_eq!(args[at..at + 4], ["--resume", ask_id.as_str(), "--fork-session", "--no-session-persistence"], "{args:?}");
        let seen = std::fs::read_to_string(logs.join("dir")).unwrap();
        assert!(seen.lines().any(|l| l == format!("{ask_id}.jsonl")), "the fork saw no copy beside the author's transcript: {seen}");
        assert_eq!(std::fs::read(&transcript).unwrap(), before, "a fork that writes reached the author's transcript");
        let left: Vec<_> = std::fs::read_dir(transcript.parent().unwrap()).unwrap().flatten().map(|e| e.file_name()).collect();
        assert_eq!(left, vec![transcript.file_name().unwrap().to_owned()], "the fork's copy was left behind");

        // A fork that touched the author's file and then failed still records it, and the status says so.
        let bad = logs.join("fake-claude-bad");
        let (touch, init) = (json!({"type": "user", "sessionId": "f-bad"}).to_string(), json!({"type": "system", "subtype": "init", "session_id": "f-bad"}).to_string());
        std::fs::write(&bad, format!("#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' '{touch}' >> '{}'\nprintf '%s\\n' '{init}'\nexit 3\n", transcript.display())).unwrap();
        std::fs::set_permissions(&bad, std::fs::Permissions::from_mode(0o755)).unwrap();
        let c = ctx_with_claude(&global, &bad, last + 60.0);
        let ask_id = settle(&serve(&c, &words(&["ask", sid, "what word?", "--json"])));
        let rec = status_of(&c, &ask_id);
        assert_eq!((rec["status"].as_str(), rec["author_untouched"].as_bool()), (Some("error"), Some(false)), "a failed fork that touched the author went unseen: {rec}");
        let text = serve(&c, &words(&["ask", "--status", &ask_id]));
        assert!(text.lines.iter().any(|l| l.contains("CHANGED under the ask")), "{text:?}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }


    /// Wait for the fork a live ask started (its id read from the --json payload or the text answer's first line) to end,
    /// and answer its id.
    fn settle(asked: &CliAnswer) -> String {
        let id = match serde_json::from_str::<Value>(&asked.lines.join("\n")) {
            Ok(doc) => doc["ask_id"].as_str().unwrap_or_default().to_owned(),
            Err(_) => asked.lines.first().and_then(|l| l.split("asked as ").nth(1)).unwrap_or_default().to_owned(),
        };
        assert!(!id.is_empty(), "the ask named no id: {asked:?}");
        join_ask(&id);
        id
    }

    /// The answer an ask started in the background ends with, once its fork has ended: `ask --status` read whole.
    fn status_of(c: &Ctx<'_>, ask_id: &str) -> Value {
        let status = serve(c, &words(&["ask", "--status", ask_id, "--json"]));
        assert_eq!(status.rc, 0, "{status:?}");
        serde_json::from_str(&status.lines.join("\n")).unwrap()
    }

    #[test]
    fn ask_answers_with_its_id_at_once_and_status_reads_the_fork_when_it_ends() {
        // A fork of a large session runs for minutes; the ask must hand back its id while the fork still runs, never
        // hold the caller (and the front's handler) until it ends. The double waits on a fifo nobody writes until the
        // test has read the ask's answer, so a verb that waits for the fork can only return once the watchdog below
        // gives up on it and opens the fifo itself.
        check_ask_completion("askasync", false);
    }

    #[test]
    fn ask_status_stops_reporting_running_when_the_terminal_write_fails() {
        check_ask_completion("askwritefail", true);
    }

    fn check_ask_completion(tag: &str, fail_write: bool) {
        let global = scratch(tag);
        let sid = "a1b2c3d4-0000-4000-8000-000000000011";
        let (_, transcript, last) = author_session(&global, sid);
        let before = std::fs::read(&transcript).unwrap();
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let gate = logs.join("gate");
        assert!(Command::new("mkfifo").arg(&gate).status().unwrap().success());
        let claude = fake_claude_gated(&logs, Some(&gate));
        let c = ctx_with_claude(&global, &claude, last + 60.0);

        let (go, wait) = std::sync::mpsc::channel::<()>();
        let gave_up = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (fifo, flag) = (gate.clone(), Arc::clone(&gave_up));
        std::thread::spawn(move || {
            if wait.recv_timeout(Duration::from_secs(10)).is_err() {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            // Opening the fifo for writing lets the double read its end of file and answer.
            let _ = std::fs::OpenOptions::new().write(true).open(&fifo);
        });

        let asked = serve(&c, &words(&["ask", sid, "what word?", "--json"]));
        assert!(!gave_up.load(std::sync::atomic::Ordering::SeqCst), "the ask held its caller until the fork ended: {asked:?}");
        assert_eq!(asked.rc, 0, "{asked:?}");
        let doc: Value = serde_json::from_str(&asked.lines.join("\n")).unwrap();
        let ask_id = doc["ask_id"].as_str().expect("the ask names its id").to_owned();
        assert_eq!(doc["status"].as_str(), Some("running"), "{doc}");
        let running = status_of(&c, &ask_id);
        assert_eq!(running["status"].as_str(), Some("running"), "{running}");

        if fail_write {
            // Keep the original running record, but make its atomic replacement fail even as root.
            let path = ask_record_path(&global, &ask_id).unwrap();
            let saved = path.with_extension("saved");
            std::fs::rename(&path, &saved).unwrap();
            std::fs::create_dir(&path).unwrap();
            go.send(()).unwrap();
            join_ask(&ask_id);
            std::fs::remove_dir(&path).unwrap();
            std::fs::rename(saved, path).unwrap();
            assert!(owner_alive(&running));
            assert_eq!(status_of(&c, &ask_id)["status"], "lost");
            let text = serve(&c, &words(&["ask", "--status", &ask_id]));
            assert!(text.lines.iter().any(|l| l.contains("lost") && l.contains("record")), "{text:?}");
            let _ = std::fs::remove_dir_all(global.parent().unwrap());
            return;
        }
        go.send(()).unwrap();
        join_ask(&ask_id);
        let done = status_of(&c, &ask_id);
        assert_eq!((done["status"].as_str(), done["answer"].as_str()), (Some("done"), Some("PERSIMMON")), "{done}");
        assert_eq!(done["first_usage"]["cache_read_input_tokens"].as_i64(), Some(36348), "{done}");
        assert_eq!(done["author_untouched"].as_bool(), Some(true), "{done}");
        let text = serve(&c, &words(&["ask", "--status", &ask_id]));
        assert!(text.lines.iter().any(|l| l == "PERSIMMON") && text.lines.iter().any(|l| l.contains("cache read 36348")), "{text:?}");
        assert_eq!(std::fs::read(&transcript).unwrap(), before, "the ask changed the author's transcript");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn ask_forks_with_the_live_processs_launch_flags() {
        // The live session runs with its own settings (an auto-compact window above the home's), permission mode and
        // MCP servers. A fork without them is another Claude Code: under the home's smaller window it compacts the
        // whole session as its first request instead of answering. The fork carries the flags the live process was
        // started with, read from its argv, and none of the words that name that process's own run.
        let global = scratch("asklaunch");
        let sid = "a1b2c3d4-0000-4000-8000-000000000012";
        let (home, _, last) = author_session(&global, sid);
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let claude = fake_claude(&logs);
        let mut c = ctx_with_claude(&global, &claude, last + 60.0);
        let settings = r#"{"env":{"CLAUDE_CODE_AUTO_COMPACT_WINDOW":"700000"}}"#;
        let argv: Vec<String> = [
            "/opt/claude/versions/9.9.9", "--settings", settings, "--permission-mode", "bypassPermissions", "--model", "claude-test-1[1m]",
            "--name", "lead (o_o)", "--resume", "e0100b44-0000-4000-8000-000000000000", "Back after a restart.",
            "--disallowedTools", "EnterPlanMode", "Artifact", "--strict-mcp-config", "--mcp-config", "/srv/mcp/lead/servers.json",
        ].map(str::to_owned).to_vec();
        let live = (home.display().to_string(), argv);
        c.session_home = Some(Box::new(move |s: &str| Ok(if s == sid { vec![Holder { pid: 101, home: Ok(live.0.clone()), argv: Ok(live.1.clone()) }] } else { Vec::new() })));

        // The plan names the carried flags but never prints their values: a --settings document may carry secrets.
        let plan = serve(&c, &words(&["ask", sid, "what word?", "--dry-run", "--json"]));
        assert_eq!(plan.rc, 0, "{plan:?}");
        let shown = plan.lines.join("\n");
        assert!(!shown.contains("700000") && !shown.contains("/srv/mcp/lead"), "the plan printed a launch value: {shown}");
        let doc: Value = serde_json::from_str(&shown).unwrap();
        assert_eq!(doc["launch_flags"], json!(["--settings", "--model", "--disallowedTools", "--strict-mcp-config", "--mcp-config"]), "{doc}");

        let asked = serve(&c, &words(&["ask", sid, "what word?", "--json"]));
        assert_eq!(asked.rc, 0, "{asked:?}");
        settle(&asked);
        let args: Vec<String> = std::fs::read_to_string(logs.join("args")).unwrap().lines().map(str::to_owned).collect();
        let carried: Vec<String> = [
            "--model", "claude-test-1[1m]", "--disallowedTools", "EnterPlanMode", "Artifact", "--strict-mcp-config", "--mcp-config", "/srv/mcp/lead/servers.json",
        ].map(str::to_owned).to_vec();
        assert_eq!(args.get(..carried.len()), Some(&carried[..]), "the fork did not start with the live process's flags: {args:?}");
        // The live session's settings ride in the fork's own settings document, its env (the auto-compact window) whole.
        assert_eq!(args.get(carried.len()).map(String::as_str), Some("--settings"), "{args:?}");
        let fenced: Value = serde_json::from_str(&std::fs::read_to_string(logs.join("settings")).unwrap()).unwrap();
        assert_eq!(fenced["env"], json!({"CLAUDE_CODE_AUTO_COMPACT_WINDOW": "700000"}), "{fenced}");
        for gone in ["--name", "lead (o_o)", "e0100b44-0000-4000-8000-000000000000", "Back after a restart.", "/opt/claude/versions/9.9.9"] {
            assert!(!args.iter().any(|a| a == gone), "{gone} rode into the fork: {args:?}");
        }
        assert_eq!(args.iter().filter(|a| *a == "--model").count(), 1, "two models named: {args:?}");
        for want in ["-p", "--fork-session", "--no-session-persistence", "stream-json"] {
            assert!(args.iter().any(|a| a == want), "{want} missing from {args:?}");
        }

        // A live holder whose argv did not read leaves the fork's flags unproven: refused, and nothing runs.
        let _ = std::fs::remove_file(logs.join("args"));
        let own = home.display().to_string();
        c.session_home = Some(Box::new(move |_: &str| Ok(vec![Holder { pid: 4243, home: Ok(own.clone()), argv: Err("Permission denied".to_owned()) }])));
        let refused = serve(&c, &words(&["ask", sid, "what word?"]));
        assert_ne!(refused.rc, 0, "{refused:?}");
        assert!(!logs.join("args").exists(), "a fork ran without the live process's flags: {refused:?}");
        let note = refused.notes.join("\n");
        assert!(note.contains("pid 4243") && note.contains("Permission denied") && note.contains("nothing ran"), "{note}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn ask_fork_never_runs_with_the_authors_permission_bypass() {
        // A question to a session must not be able to write files, run commands or post through MCP in the author's
        // folder, however the author runs. The fork's argv carries no bypass of the author's, it runs in the default
        // permission mode with only experts.ask_allowed_tools allowed, and its settings carry a PreToolUse fence that
        // refuses every other tool: the home's own allow rules (Bash(touch:*) on this estate) would let a default-mode
        // fork run them.
        let global = scratch("askfence");
        let sid = "a1b2c3d4-0000-4000-8000-000000000013";
        let (home, _, last) = author_session(&global, sid);
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let claude = fake_claude(&logs);
        let mut c = ctx_with_claude(&global, &claude, last + 60.0);
        let settings = r#"{"env":{"CLAUDE_CODE_AUTO_COMPACT_WINDOW":"700000"},"permissions":{"defaultMode":"bypassPermissions","allow":["Bash(touch:*)"]}}"#;
        let argv: Vec<String> = [
            "/opt/claude", "--dangerously-skip-permissions", "--allow-dangerously-skip-permissions", "--settings", settings,
            "--permission-mode", "bypassPermissions", "--allowedTools", "Bash", "Write", "--permission-mode=bypassPermissions",
            "--model", "claude-test-1",
        ].map(str::to_owned).to_vec();
        let live = (home.display().to_string(), argv);
        c.session_home = Some(Box::new(move |_: &str| Ok(vec![Holder { pid: 101, home: Ok(live.0.clone()), argv: Ok(live.1.clone()) }])));

        let asked = serve(&c, &words(&["ask", sid, "what word?", "--json"]));
        assert_eq!(asked.rc, 0, "{asked:?}");
        let ask_id = settle(&asked);
        let args: Vec<String> = std::fs::read_to_string(logs.join("args")).unwrap().lines().map(str::to_owned).collect();
        for gone in ["--dangerously-skip-permissions", "--allow-dangerously-skip-permissions", "--permission-mode=bypassPermissions", "bypassPermissions", "Bash", "Write"] {
            assert!(!args.iter().any(|a| a == gone), "{gone} rode into the fork: {args:?}");
        }
        let mode = args.iter().position(|a| a == "--permission-mode").expect("the fork names its permission mode");
        assert_eq!(args[mode + 1], "default", "{args:?}");
        assert_eq!(args.iter().filter(|a| *a == "--permission-mode").count(), 1, "{args:?}");
        let allowed = args.iter().position(|a| a == "--allowedTools").expect("the fork names the tools it may run");
        assert_eq!(args[allowed + 1..allowed + 4], ["Read", "Grep", "Glob"], "{args:?}");
        assert_eq!(args[allowed + 4], "-p", "{args:?}");

        // Its settings document: the author's env, the default mode, no bypass, and the fence as a PreToolUse hook.
        let fenced = std::fs::read_to_string(logs.join("settings")).unwrap();
        assert!(!fenced.contains("bypassPermissions"), "{fenced}");
        let doc: Value = serde_json::from_str(&fenced).unwrap();
        assert_eq!(doc["permissions"]["defaultMode"].as_str(), Some("default"), "{doc}");
        assert_eq!(doc["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"].as_str(), Some("700000"), "{doc}");
        let hook = doc["hooks"]["PreToolUse"][0]["hooks"][0]["command"].as_str().expect("a fence hook").to_owned();
        assert_eq!(doc["hooks"]["PreToolUse"][0]["matcher"].as_str(), Some("*"), "{doc}");
        // The fence, run as Claude Code runs a hook: a Read goes on, a Bash or an MCP post is refused (exit 2).
        let run_hook = |input: &str| {
            let mut child = Command::new("sh").arg("-c").arg(&hook).stdin(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
            std::io::Write::write_all(child.stdin.as_mut().unwrap(), input.as_bytes()).unwrap();
            child.wait_with_output().unwrap().status.code()
        };
        assert_eq!(run_hook(r#"{"session_id":"s","hook_event_name":"PreToolUse","tool_name":"Read","tool_input":{"file_path":"/x"}}"#), Some(0));
        assert_eq!(run_hook(r#"{"session_id":"s","hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"touch /x"}}"#), Some(2));
        assert_eq!(run_hook(r#"{"session_id":"s","tool_name":"mcp__chat__post","tool_input":{"text":"\"tool_name\":\"Read\""}}"#), Some(2));
        assert_eq!(run_hook(r#"{"session_id":"s","tool_name":"ReadMcpResourceTool","tool_input":{}}"#), Some(2));
        // The settings file lived only while the fork ran.
        let left = global.join(".state").join("experts").join("asks").join(format!("{ask_id}.settings.json"));
        assert!(!left.exists(), "the fork's settings were left behind");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn ask_forks_in_the_home_its_live_session_runs_in_when_every_home_shares_one_projects_folder() {
        // The estate's homes each link `projects/` to one folder, so the transcript is found under the first home the
        // lookup names, which is not the home the session signs in from. The live process names its own home.
        let global = scratch("askhome");
        let sid = "a1b2c3d4-0000-4000-8000-000000000009";
        let (own_home, _, last) = author_session(&global, sid);
        let root = global.parent().unwrap();
        // The projects folder really lies in the first home; the session's own home links to it, as every home does.
        let first = std::fs::canonicalize(root).unwrap().join("first-home");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::rename(own_home.join("projects"), first.join("projects")).unwrap();
        std::os::unix::fs::symlink(first.join("projects"), own_home.join("projects")).unwrap();
        let own = own_home.display().to_string();
        let other = first.display().to_string();
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let claude = fake_claude(&logs);
        let mut c = ctx_with_claude(&global, &claude, last + 60.0);
        if let Ok(k) = c.knobs.as_mut() {
            k.hook_homes = vec![other.clone(), own.clone()];
        }
        let live = own.clone();
        c.session_home = Some(Box::new(move |s: &str| Ok(if s == sid { vec![Holder { pid: 101, home: Ok(live.clone()), argv: Ok(Vec::new()) }] } else { Vec::new() })));

        let asked = serve(&c, &words(&["ask", sid, "what word?", "--json"]));
        assert_eq!(asked.rc, 0, "{asked:?}");
        settle(&asked);
        let doc: Value = serde_json::from_str(&asked.lines.join("\n")).unwrap();
        assert!(doc["transcript"].as_str().unwrap().starts_with(&other), "the lookup found the shared copy first: {doc}");
        assert_eq!(std::fs::read_to_string(logs.join("config")).unwrap(), own, "the fork ran under another home's login");
        assert_eq!(std::fs::read_to_string(logs.join("securestorage")).unwrap(), own, "the credential store rode another home");
        // The record names the home, how it was read and the program, so the next failure says whose login it used.
        assert_eq!((doc["config_home"].as_str(), doc["config_home_via"].as_str()), (Some(own.as_str()), Some("live process")), "{doc}");
        assert_eq!(doc["claude_exe"].as_str(), Some(claude.display().to_string().as_str()), "{doc}");
        let ran = |logs: &Path| ["args", "config", "securestorage", "stdin"].iter().any(|f| logs.join(f).exists());
        let clear = |logs: &Path| ["args", "config", "securestorage", "stdin", "cwd", "seen"].iter().for_each(|f| { let _ = std::fs::remove_file(logs.join(f)); });
        clear(&logs);

        // Two live processes hold the session in two homes: ownership is unproven, so no fork runs, whichever order the
        // census lists them in, and the refusal names both homes in one order.
        let mut notes = Vec::new();
        for seen in [vec![own.clone(), other.clone()], vec![other.clone(), own.clone()]] {
            let holders: Vec<Holder> = seen.into_iter().zip([101, 102]).map(|(home, pid)| Holder { pid, home: Ok(home), argv: Ok(Vec::new()) }).collect();
            c.session_home = Some(Box::new(move |_: &str| Ok(holders.clone())));
            let refused = serve(&c, &words(&["ask", sid, "what word?"]));
            assert_ne!(refused.rc, 0, "{refused:?}");
            assert!(!ran(&logs), "a fork ran with two live homes: {refused:?}");
            notes.push(refused.notes.join("\n"));
        }
        assert_eq!(notes[0], notes[1], "the refusal depends on the census order");
        let (lo, hi) = if other < own { (&other, &own) } else { (&own, &other) };
        assert!(notes[0].contains(&format!("{lo}, {hi}")), "{}", notes[0]);

        // No live process, and the transcript's projects folder is shared by a link between two homes: refused, no fork,
        // and never the default home.
        c.session_home = Some(Box::new(|_: &str| Ok(Vec::new())));
        let refused = serve(&c, &words(&["ask", sid, "what word?"]));
        assert_ne!(refused.rc, 0, "{refused:?}");
        assert!(!ran(&logs), "a fork ran with no proven home: {refused:?}");
        let note = refused.notes.join("\n");
        assert!(note.contains("shared") && note.contains(&own) && note.contains(&other), "{note}");
        let plan = serve(&c, &words(&["ask", sid, "what word?", "--dry-run", "--json"]));
        let doc: Value = serde_json::from_str(&plan.lines.join("\n")).unwrap();
        assert_eq!((doc["config_home"].clone(), doc["config_home_refused"].is_string()), (Value::Null, true), "{doc}");

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn ask_refuses_when_a_live_holders_home_or_the_census_did_not_read() {
        // The transcript lies in one home's own projects folder, which alone would prove that home: a live holder whose
        // home is unread, or a census that did not read, must still refuse rather than fall through to it.
        let global = scratch("askunread");
        let sid = "a1b2c3d4-0000-4000-8000-000000000010";
        let (_, _, last) = author_session(&global, sid);
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let claude = fake_claude(&logs);
        let mut c = ctx_with_claude(&global, &claude, last + 60.0);
        let ran = |logs: &Path| ["args", "config", "securestorage", "stdin"].iter().any(|f| logs.join(f).exists());

        c.session_home = Some(Box::new(|_: &str| Ok(vec![Holder { pid: 4242, home: Err("its config home is unattributed (home-unproven)".to_owned()), argv: Ok(Vec::new()) }])));
        let unattributed = serve(&c, &words(&["ask", sid, "what word?"]));
        assert_ne!(unattributed.rc, 0, "{unattributed:?}");
        assert!(!ran(&logs), "a fork ran beside a holder whose home is unread: {unattributed:?}");
        let note = unattributed.notes.join("\n");
        assert!(note.contains("pid 4242") && note.contains("unattributed") && note.contains("nothing ran"), "{note}");

        c.session_home = Some(Box::new(|_: &str| Err("1 source(s) unread [ProcListing: denied]".to_owned())));
        let unread = serve(&c, &words(&["ask", sid, "what word?"]));
        assert_ne!(unread.rc, 0, "{unread:?}");
        assert!(!ran(&logs), "a fork ran on a census that did not read: {unread:?}");
        let note = unread.notes.join("\n");
        assert!(note.contains("census did not read") && note.contains("ProcListing: denied"), "{note}");

        // Unbound is no census read at all: refused the same way.
        c.session_home = None;
        let unbound = serve(&c, &words(&["ask", sid, "what word?"]));
        assert_ne!(unbound.rc, 0, "{unbound:?}");
        assert!(!ran(&logs), "{unbound:?}");

        // The control: the census read whole and no process holds it, so the transcript's own home is proven.
        c.session_home = Some(Box::new(|_: &str| Ok(Vec::new())));
        let asked = serve(&c, &words(&["ask", sid, "what word?"]));
        assert_eq!(asked.rc, 0, "{asked:?}");
        settle(&asked);
        assert!(ran(&logs));
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn ask_refuses_a_cold_session_by_name_unless_told_cold() {
        let global = scratch("askcold");
        let sid = "a1b2c3d4-0000-4000-8000-000000000002";
        let (_, transcript, last) = author_session(&global, sid);
        let before = std::fs::read(&transcript).unwrap();
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let claude = fake_claude(&logs);
        let c = ctx_with_claude(&global, &claude, last + 3601.0);
        let cold = serve(&c, &words(&["ask", sid, "what word?"]));
        assert_eq!(cold.rc, 1, "{cold:?}");
        let note = &cold.notes[0];
        assert!(note.contains(&format!("session {sid} is cold")) && note.contains("3601s ago") && note.contains("3600s prompt-cache TTL") && note.contains("--cold"), "{note}");
        assert!(note.contains("36350 tokens"), "{note}");
        assert!(!logs.join("args").exists(), "a cold refusal runs nothing");
        // An unknown word that is no topic and has no transcript refuses by name.
        let none = serve(&c, &words(&["ask", "no-such-session", "q"]));
        assert_eq!(none.rc, 1, "{none:?}");
        assert!(none.notes[0].contains("no transcript of session no-such-session"), "{none:?}");
        let forced = serve(&c, &words(&["ask", sid, "what word?", "--cold"]));
        assert_eq!(forced.rc, 0, "{forced:?}");
        assert!(forced.lines[0].contains("[fork of a cold session, last request 3601s ago of a 3600s cache TTL]"), "{forced:?}");
        settle(&forced);
        assert_eq!(std::fs::read(&transcript).unwrap(), before);
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn session_experts_registers_refreshes_and_retires_under_the_lock() {
        let global = scratch("session");
        let c = ctx(&global, None, 1_800_000_000.0);
        let resolve = |_: &Knobs, p: &str| -> Result<String, String> {
            if p.len() < 6 { Err("need a session id (or a unique prefix, 6+ chars)".into()) } else { Ok(format!("{p}-0000-full")) }
        };
        assert_eq!(serve_session(&c, &[], &resolve).lines, vec!["no experts registered".to_owned()]);
        let reg = serve_session(&c, &words(&["--register", "abcdef", "--domain", "fleet", "--note", "lead"]), &resolve);
        assert_eq!(reg.lines, vec!["registered abcdef-0000- as expert: fleet".to_owned()], "{reg:?}");
        let row = table(&global)["abcdef-0000-full"].clone();
        assert_eq!(row["domain"], "fleet");
        assert_eq!(row["harness"], "claude");
        assert_eq!(row["note"], "lead");
        let short = serve_session(&c, &words(&["--register", "abc", "--domain", "fleet"]), &resolve);
        assert_eq!(short.rc, 1);
        let refreshed = serve_session(&c, &words(&["--refresh", "abcdef"]), &resolve);
        assert_eq!(refreshed.lines, vec!["refreshed abcdef-0000- (fleet)".to_owned()]);
        let listed = serve_session(&c, &[], &resolve);
        assert_eq!(listed.lines[0], "fleet session experts (1):", "{listed:?}");
        let retired = serve_session(&c, &words(&["--retire", "abcdef", "--to", "fedcba"]), &resolve);
        assert_eq!(retired.lines, vec!["retired abcdef-0000- (-> fedcba-0000-full)".to_owned()], "{retired:?}");
        let t = table(&global);
        assert_eq!(t["abcdef-0000-full"]["successor"], "fedcba-0000-full");
        assert_eq!(t["fedcba-0000-full"]["domain"], "fleet");
        let _held = LockGuard::try_exclusive(&global.join(format!("{FILE}.lock"))).unwrap();
        let mut busy_ctx = ctx(&global, None, 1_800_000_000.0);
        busy_ctx.knobs.as_mut().unwrap().expiry.lock_wait_s = 0.0;
        let busy = serve_session(&busy_ctx, &words(&["--refresh", "fedcba"]), &resolve);
        assert_eq!(busy.rc, BUSY_RC, "{busy:?}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn writes_names_each_registry_write() {
        assert!(writes(&words(&["build", "t"])));
        assert!(!writes(&words(&["build", "t", "--dry-run"])));
        assert!(writes(&words(&["expire", "--apply"])));
        assert!(!writes(&words(&["expire"])));
        assert!(writes(&words(&["open", "t"])));
        assert!(writes(&words(&["ask", "t", "why?"])));
        assert!(!writes(&words(&["ask", "t", "why?", "--dry-run"])));
        assert!(!writes(&words(&["ask", "--status", "abcd"])));
        assert!(!writes(&words(&["list"])));
        assert!(session_writes(&words(&["--register", "x", "--domain", "d"])));
        assert!(!session_writes(&[]));
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn scratch_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!("experts-harden-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run_git(repo: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["-c", "user.name=tester", "-c", "user.email=tester"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    #[test]
    fn diff_since_commit_rejects_option_injection_since() {
        let root = scratch_dir("gitopt");
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init"]);
        std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
        run_git(&repo, &["add", "a.txt"]);
        run_git(&repo, &["commit", "-m", "init"]);
        std::fs::write(repo.join("a.txt"), "v2\n").unwrap();
        run_git(&repo, &["commit", "-am", "second"]);

        let sink = root.join("sink");
        std::fs::create_dir_all(&sink).unwrap();
        let injected = format!("--output={}", sink.join("injected").display());
        let diff = diff_since_commit(repo.to_str().unwrap(), &injected, &[], 4096);
        assert_eq!(diff["ok"], json!(false), "option-like since must be refused: {diff}");
        let created: Vec<_> = std::fs::read_dir(&sink).unwrap().flatten().collect();
        assert!(created.is_empty(), "git diff created unexpected files: {created:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn build_topic_session_separates_topic_with_double_dash() {
        let root = scratch_dir("cvopt");
        let cv = root.join("fake-cv");
        let out_dir = root.join("out");
        let script = r#"#!/bin/sh
out=""; prev=""
for a in "$@"; do [ "$prev" = "--out" ] && out="$a"; prev="$a"; done
mkdir -p "$out/slug" && : > "$out/slug/s-opt.jsonl"
printf '%s\n' "$@" > "$out/argv.txt"
printf '{"session_id":"s-opt","path":"%s/slug/s-opt.jsonl","tokens":10}\n' "$out"
"#;
        std::fs::write(&cv, script).unwrap();
        std::fs::set_permissions(&cv, std::fs::Permissions::from_mode(0o755)).unwrap();

        let knobs = Knobs {
            expiry: Expiry { idle_s: 300.0, lock_wait_s: 1.0, bg_host: false },
            diff_rebuild_lines: 200,
            cross_family_pack_tokens: 8000,
            cv_exe: cv.display().to_string(),
            cv_timeout_s: 1e30,
            stale_d: 7,
            face_max_chars: 48,
            sessions_all: 50,
            cv_tmpdir: None,
            ask_model: "claude-opus-5-5".into(),
            ask_timeout_s: 180.0,
            ask_warm_ttl_s: 3600.0,
            ask_allowed_tools: vec!["Read".into(), "Grep".into(), "Glob".into()],
            ask_stream_keep_kib: 256,
            claude_exe: "claude".into(),
            hook_homes: Vec::new(),
        };
        let (sid, _, _) = build_topic_session(&knobs, "--evil-flag", None, &out_dir, 4, DEFAULT_HARNESS).unwrap();
        assert_eq!(sid, "s-opt");
        let argv = std::fs::read_to_string(out_dir.join("argv.txt")).unwrap();
        let args: Vec<&str> = argv.lines().collect();
        let dd = args.iter().position(|a| *a == "--").expect("expected -- before topic");
        assert_eq!(args.get(dd + 1), Some(&"--evil-flag"), "args={args:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn knobs_read_rejects_non_finite_string_and_lock_guards_huge_wait() {
        let get_with = |bad_key: &'static str, bad_val: &'static str| {
            move |key: &str| -> Result<Value, String> {
                if key == bad_key {
                    return Ok(json!(bad_val));
                }
                Ok(match key {
                    "sessions.cv_exe" => json!("cv"),
                    "sessions.cv_tmpdir" => json!(""),
                    "experts.idle_expire_s" => json!(300),
                    "handoff.experts_lock_wait_s" => json!(2.0),
                    "experts.claude_bg_host" => json!(false),
                    "experts.diff_rebuild_lines" => json!(200),
                    "experts.cross_family_pack_tokens" => json!(8000),
                    "sessions.cv_timeout_s" => json!(15.0),
                    "sessions.expert_stale_d" => json!(7),
                    "face.max_chars" => json!(48),
                    "console.sessions_all" => json!(50),
                    "experts.ask_model" => json!("claude-opus-5-5"),
                    "experts.ask_timeout_s" => json!(180),
                    "experts.ask_allowed_tools" => json!(["Read", "Grep", "Glob"]),
                    other => return Err(format!("unexpected key {other}")),
                })
            }
        };
        assert!(Knobs::read(&get_with("sessions.cv_timeout_s", "NaN")).is_err());
        assert!(Knobs::read(&get_with("handoff.experts_lock_wait_s", "inf")).is_err());
        assert!(Knobs::read(&get_with("experts.ask_timeout_s", "0")).is_err());
        let base = get_with("", "");
        // A tool list that names no tool (a shell word, a non-list) is an error naming the key, never a wider fork.
        for bad in [json!(["Read", "rm -rf /"]), json!(["Bash(git log:*"]), json!("Read"), json!([1])] {
            let read = Knobs::read(&|key: &str| if key == "experts.ask_allowed_tools" { Ok(bad.clone()) } else { base(key) });
            assert!(read.as_ref().is_err_and(|e| e.contains("experts.ask_allowed_tools")), "{bad} read as {read:?}");
        }
        let custom = Knobs::read(&|key: &str| match key {
            "experts.ask_model" => Ok(json!("claude-sonnet-4-6")),
            "experts.ask_timeout_s" => Ok(json!(95)),
            other => base(other),
        })
        .expect("read custom ask knobs");
        assert_eq!(custom.ask_model, "claude-sonnet-4-6");
        assert_eq!(custom.ask_timeout_s, 95.0);
        assert_eq!(custom.ask_allowed_tools, ["Read", "Grep", "Glob"]);
        let dry_global = scratch_dir("ask-knobs-json");
        let reg = registry_path(&dry_global);
        std::fs::create_dir_all(reg.parent().unwrap()).unwrap();
        std::fs::write(&reg, r#"{"s1":{"domain":"land","topic":"land","state":"archived"}}"#).unwrap();
        let dry_ctx = Ctx { global: &dry_global, cwd: None, now: 1_800_000_000.0, knobs: Ok(custom), state_root: None, seed_rows: None, seed_tasks: None, session_home: None };
        let dry_args: Vec<String> = ["ask", "land", "why?", "--dry-run", "--json"].into_iter().map(str::to_owned).collect();
        let dry_json = serve(&dry_ctx, &dry_args);
        assert_eq!(dry_json.rc, 0, "{dry_json:?}");
        let dry_doc: Value = serde_json::from_str(&dry_json.lines.join("\n")).unwrap();
        assert_eq!(dry_doc["model"], json!("claude-sonnet-4-6"));
        assert_eq!(dry_doc["timeout_s"], json!(95.0));
        let _ = std::fs::remove_dir_all(&dry_global);

        let root = scratch_dir("lock");
        assert!(lock(&root, 1e30).is_ok());
        assert!(lock(&root, f64::INFINITY).is_ok());
        assert!(lock(&root, f64::NAN).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }
}
