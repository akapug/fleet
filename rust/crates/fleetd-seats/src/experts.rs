//! The expert library: `fleet expert` and `fleet session experts`, over ONE registry, `<global>/session-experts.json` (an
//! object keyed by session id). The console's Experts page reads that file (fleetd-console estate_readers `read_experts`)
//! and the bones clock's idle pass archives through [`expire_idle`] here (fleetd-actuators resident `ExpertExpire`). Ported
//! from gen3 fleetd/experts.py (the library verbs, `serve`) and fleetd/sessions/experts.py (gen 1's registry writes) at
//! fleet-rebuild 8262f656f1.
//!
//! Every read-modify-write holds the sibling `session-experts.json.lock` for `handoff.experts_lock_wait_s`, reads the file
//! strictly ([`read_strict`]: a registry that will not parse is refused, never rewritten as `{}`, which would erase every
//! other expert) and replaces it whole (fleetd_infra::fs::replace_atomic). A busy registry writes nothing.
//!
//! Served: `expert list | for-files | expire | build | rebuild | open | ask --status | ask --dry-run`, and `session experts`
//! bare, `--register`, `--refresh`, `--retire`, `--drift-apply`. Refused by name with nothing written (rc 2): a live `ask`
//! (gen3's detached model-turn worker), `open --at` (the elder door), `open --apply` on the Claude --bg host, and
//! `build --session/--rows/--tasks` (seeded recipes).

use crate::pytext::{clip, epoch_ts, py_repr, truthy};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::fs::{LockGuard, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// The registry's file name under the fleet global dir (gen3 `registry.FILE`).
pub const FILE: &str = "session-experts.json";
/// gen 1's answer to a busy registry (EX_TEMPFAIL): `fleet session experts` exits with it and writes nothing.
pub const BUSY_RC: i32 = 75;

pub const USAGE: &str = "usage: fleet expert list [--json]\n       fleet expert ask <topic> <question...> [--repo PATH] [--family FAMILY] [--reply-to SEAT] [--sync] [--dry-run] [--json]\n       fleet expert ask --status <ask_id> [--json]\n       fleet expert open <topic> [--repo PATH] [--family FAMILY] [--at SHA] [--apply] [--json]\n       fleet expert build <topic> [--session SID] [--repo PATH] [--files F1,F2] [--rows R1,R2] [--tasks T1,T2] [--seat NAME] [--limit N] [--dry-run] [--json]\n       fleet expert for-files <path...> [--json]\n       fleet expert expire [--topic TOPIC] [--apply] [--json]\n       fleet expert rebuild <topic> [--repo PATH] [--dry-run] [--json]";
pub const SESSION_USAGE: &str = "usage: fleet session experts [--register <sid> --domain D [--note N] [--face G]] [--refresh <sid>] [--retire <sid> [--to <sid2>]] [--drift-apply '<row json>']";
/// gen 1's registry write flags (gen3 `experts.WRITES`): any of them makes `session experts` a write.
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
        Ok(Knobs {
            expiry: Expiry {
                // gen3 `int(get_setting(...))`: truncated toward zero.
                idle_s: num("experts.idle_expire_s")?.trunc(),
                lock_wait_s: num("handoff.experts_lock_wait_s")?,
                bg_host: truthy(&get("experts.claude_bg_host")?),
            },
            diff_rebuild_lines: num("experts.diff_rebuild_lines")? as i64,
            cross_family_pack_tokens: num("experts.cross_family_pack_tokens")? as i64,
            // gen3 `home.setting("sessions.cv_exe") or "cv"`: an empty word is the program on PATH.
            cv_exe: if cv_exe.trim().is_empty() { "cv".to_owned() } else { cv_exe },
            cv_timeout_s: num("sessions.cv_timeout_s")?,
            stale_d: num("sessions.expert_stale_d")? as i64,
            face_max_chars: num("face.max_chars")?.max(1.0) as usize,
            sessions_all: num("console.sessions_all")?.max(1.0) as usize,
            cv_tmpdir: tmpdir,
        })
    }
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

/// The registry's sibling lock, waited for `wait_s` (gen3 `registry.locked`); [`Fault::Busy`] past it.
fn lock(global: &Path, wait_s: f64) -> Result<LockGuard, Fault> {
    let path = global.join(format!("{FILE}.lock"));
    let deadline = Instant::now().checked_add(safe_duration_secs(wait_s, 0.0)).unwrap_or_else(Instant::now);
    LockGuard::exclusive_until(&path, deadline, Duration::from_millis(50))
        .map_err(|_| Fault::Busy)
}

/// gen3 fleetd/sessions/experts.py `read_strict`: the registry shape a write must never erase. Err on any row it would
/// have to drop or rewrite.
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

// ---------------------------------------------------------------------------------------------------------------------
// Row reads (gen3's `x or y` spellings)
// ---------------------------------------------------------------------------------------------------------------------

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

/// gen3 `_norm_topic`: lowercased, whitespace collapsed.
pub fn norm_topic(topic: &str) -> String {
    topic.to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ")
}

/// gen3 `size_class_of`.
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

/// gen3 `_parse_iso`: an ISO stamp to epoch seconds, None when unreadable.
pub fn parse_iso(stamp: Option<&Value>) -> Option<f64> {
    stamp?.as_str().and_then(UtcTimestamp::parse_iso_utc).map(UtcTimestamp::as_unix_f64)
}

/// gen3 `_active_entries`: every row that is an object and is not retired.
pub fn active(table: &Table) -> Vec<(&String, &Map<String, Value>)> {
    table.iter().filter_map(|(sid, row)| row.as_object().map(|r| (sid, r))).filter(|(_, r)| got(r, "retired").is_none()).collect()
}

/// gen3 `find_expert`: the freshest active expert whose topic or domain is `topic` (a warm one first).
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

/// gen3 `match_files`: active experts ranked by file/module prefix overlap with `paths`.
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

/// gen3 `commit_stamp`: `repo`'s HEAD, a 40-hex sha, or None.
pub fn commit_stamp(repo: &str) -> Option<String> {
    if repo.is_empty() || !Path::new(repo).is_dir() {
        return None;
    }
    let done = git(repo, &["rev-parse", "HEAD"]).filter(|d| d.ok())?;
    let sha = done.out_text().trim().to_owned();
    (sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
}

/// gen3 `diff_since_commit`: the stat, the changed line count and a bounded patch since `since` over `files`.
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

/// gen3 `decide_strategy`: resume warm, resume with the diff, rebuild from the recipe, or seed another family.
pub fn decide_strategy(k: &Knobs, row: &Map<String, Value>, repo: Option<&str>, family: Option<&str>, now: f64) -> Value {
    let harness = text(row, "harness").unwrap_or("claude").to_lowercase();
    let req = family.unwrap_or("").trim().to_lowercase();
    let row_repo = text(row, "repo");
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

/// gen3 `_session_out_dir`: the fleet's Claude home's projects dir when it exists, else `<global>/experts-sessions`.
pub fn session_out_dir(global: &Path) -> PathBuf {
    let claude_home = global.parent().unwrap_or(global).join("fleet-claude-home");
    if claude_home.is_dir() { claude_home.join("projects") } else { global.join("experts-sessions") }
}

/// gen3 `_claude_config_dir_for`: the config dir a transcript's layout (`<cfg>/projects/<slug>/<sid>.jsonl`) or the fleet
/// home implies.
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
    let candidate = global.parent().unwrap_or(global).join("fleet-claude-home");
    candidate.is_dir().then(|| candidate.display().to_string())
}

/// gen3 `build_topic_session`: a fresh resumable Claude session for `topic` from `cv pack --format session --harness
/// claude`, run in `repo` so its slug is the one `claude --resume` looks up. -> (sid, transcript, tokens).
pub fn build_topic_session(k: &Knobs, topic: &str, repo: Option<&str>, out_dir: &Path, limit: i64) -> Result<(String, Option<String>, i64), String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("cv pack --format session failed: {}: {e}", out_dir.display()))?;
    let mut cmd = Command::new(&k.cv_exe);
    cmd.args(["pack", "--format", "session", "--harness", "claude", "--limit"])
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
        // gen3 estimated from the transcript it had just clipped (sessionfold.clip_jsonl_commands_run); here the
        // transcript is not rewritten, and its size at four bytes a token is the estimate.
        tokens = transcript.as_deref().and_then(|t| std::fs::metadata(t).ok()).map_or(0, |m| (m.len() / 4) as i64);
    }
    Ok((sid, transcript, tokens))
}

/// gen3 `_claude_bg_env`: the resident's environment minus the seat and key names, `CLAUDE_CONFIG_DIR` when bound.
fn claude(config_home: Option<&str>, args: &[&str], what: &str) -> Result<fleetd_infra::child::Bounded, String> {
    let mut cmd = Command::new("claude");
    cmd.args(args).env("GIT_CONFIG_GLOBAL", "/dev/null").env_remove("FLEET_CHAT_NAME").env_remove("FLEETD_KEY_FILE");
    if let Some(dir) = config_home {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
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

/// gen3 `claude_bg_find` over `claude agents --json --all`: the background job (else any job) whose id or session the
/// needle names.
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

/// gen3 `claude_bg_stop` / `claude_bg_rm`: an id that could read as a flag is refused before claude runs.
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

/// gen3 `claude_bg_close`: stop and remove a background Claude expert session; fails closed on the lookup and the stop.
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

/// gen3 `expire_idle`: each warm expert idle past `idle_s` (or, with `topic`, that topic's warm experts whatever their idle
/// time: the console's "expire now"); `apply` archives them. On the Claude --bg host a job whose cleanup fails stays warm
/// and says why. One entry per expert found.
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

/// What a library expert is registered from (gen3 `register_expert`'s keywords).
#[derive(Debug, Clone, Default)]
pub struct Recipe {
    pub repo: Option<String>,
    pub files: Vec<String>,
    pub tokens: i64,
    pub transcript: Option<String>,
    pub seat: Option<String>,
    pub config_home: Option<String>,
    pub session_cwd: Option<String>,
}

/// gen3 `register_expert`'s `sources_digest`: the first 16 hex of sha256 over the recipe as sorted-key JSON. gen5 spells
/// that JSON compactly (fleetd_infra::pyjson::dumps); gen3's `json.dumps` default separators put a space after each
/// comma and colon, so the same recipe's digest differs across the generations. Nothing compares them: it is a change
/// stamp on its own row.
fn sources_digest(sid: &str, topic: &str, files: &[String]) -> String {
    use fleetd_infra::pyjson::PyJson;
    let mut sorted = files.to_vec();
    sorted.sort();
    let doc = PyJson::obj([
        ("files", PyJson::Array(sorted.iter().map(|f| PyJson::str(f)).collect())),
        ("seed_rows", PyJson::Array(Vec::new())),
        ("seed_tasks", PyJson::Array(Vec::new())),
        ("sid", PyJson::str(sid)),
        ("source_session", PyJson::Null),
        ("topic", PyJson::str(topic)),
    ]);
    clip(&fleetd_infra::crypto::sha256_hex(fleetd_infra::pyjson::dumps(&doc).as_bytes()), 16)
}

/// gen3 `register_expert`: upsert a library expert's row, stamped with the repo's commit, its config home and cwd.
pub fn register(global: &Path, wait_s: f64, sid: &str, topic: &str, recipe: &Recipe, state: &str, now: f64) -> Result<Map<String, Value>, Fault> {
    let stamp = epoch_ts(now);
    let sha = recipe.repo.as_deref().and_then(commit_stamp);
    let files: Vec<String> = recipe.files.iter().map(|f| f.trim().to_owned()).filter(|f| !f.is_empty()).collect();
    let digest = sources_digest(sid, topic, &files);
    let cfg = recipe.config_home.clone().or_else(|| claude_config_dir_for(global, recipe.transcript.as_deref()));
    let scwd = recipe.session_cwd.clone().or_else(|| {
        recipe.repo.as_deref().map(|r| std::fs::canonicalize(r).map_or_else(|_| r.to_owned(), |p| p.display().to_string()))
    });
    with_table(global, wait_s, |table| {
        let mut row = table.get(sid).and_then(Value::as_object).cloned().unwrap_or_default();
        let tokens = if recipe.tokens != 0 { recipe.tokens } else { row.get("tokens").and_then(Value::as_i64).unwrap_or(0) };
        let kept_files = if files.is_empty() { got(&row, "files").cloned().unwrap_or(json!([])) } else { json!(files) };
        for (key, value) in [
            ("domain", json!(topic)),
            ("topic", json!(topic)),
            ("harness", json!("claude")),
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
        row.entry("registered").or_insert_with(|| json!(stamp));
        row.entry("subdomains").or_insert_with(|| json!([]));
        table.insert(sid.to_owned(), Value::Object(row.clone()));
        Ok((row, true))
    })
}

/// gen3 `_retire_expert`: the old row stays, stamped retired and naming its successor.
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

/// gen3 `_touch_used`: an ask or open marks the expert used (warm).
pub fn touch_used(global: &Path, wait_s: f64, sid: &str, state: &str, now: f64) -> Result<(), Fault> {
    with_table(global, wait_s, |table| {
        let Some(row) = table.get_mut(sid).and_then(Value::as_object_mut) else { return Ok(((), false)) };
        row.insert("last_used".into(), json!(epoch_ts(now)));
        row.insert("state".into(), json!(state));
        Ok(((), true))
    })
}

/// gen3 `rebuild_expert`: a fresh session packed for the row's topic, registered with its files and seat, and the old sid
/// retired to it. -> (new sid, new row).
pub fn rebuild_expert(global: &Path, k: &Knobs, sid: &str, row: &Map<String, Value>, repo: Option<&str>, now: f64) -> Result<(String, Map<String, Value>), Fault> {
    let topic = topic_of(row);
    let session_cwd = repo.or_else(|| text(row, "session_cwd")).or_else(|| text(row, "repo")).map(str::to_owned);
    let config_home = text(row, "config_home").map(str::to_owned).or_else(|| claude_config_dir_for(global, text(row, "transcript")));
    let (new_sid, transcript, tokens) = build_topic_session(k, &topic, session_cwd.as_deref(), &session_out_dir(global), 8)?;
    let new_cfg = claude_config_dir_for(global, transcript.as_deref()).or(config_home);
    let recipe = Recipe {
        repo: text(row, "repo").map(str::to_owned).or_else(|| session_cwd.clone()),
        files: files_of(row),
        tokens,
        transcript,
        seat: text(row, "seat").map(str::to_owned),
        config_home: new_cfg,
        session_cwd,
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
}

/// One parsed argument list (gen3 `seats.verbs.parse`): positionals, valued flags, bare flags, repeatable flags. A help
/// word, a repeated or valueless valued flag, and an unknown `--` word each read as None (the verb's usage).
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

/// gen3 `_split_csv_tokens`.
fn csv(values: Option<&Vec<String>>) -> Vec<String> {
    values.into_iter().flatten().flat_map(|raw| raw.split(',')).map(str::trim).filter(|t| !t.is_empty()).map(str::to_owned).collect()
}

/// gen3 `json_answer`: the value as indented, key-sorted JSON, one line per line.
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

/// `fleet expert <words>` (gen3 fleetd/experts.py `serve`).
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
        return json_answer(&json!({"experts": items}));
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
    if ["source_session", "seed_rows", "seed_tasks"].iter().any(|f| got(&row, f).is_some()) {
        return refused(1, format!("fleet expert rebuild: {want} ({}) was built from a seeded recipe (a source session, chat rows or tasks) this verb cannot replay yet; the existing expert is unchanged", sid12(&sid)));
    }
    let topic = topic_of(&row);
    if a.flag("--dry-run") {
        let repo = a.val("--repo").or_else(|| text(&row, "session_cwd")).or_else(|| text(&row, "repo"));
        let payload = json!({"topic": topic, "sid": sid, "repo": repo, "files": files_of(&row), "retires": sid});
        return if a.flag("--json") { json_answer(&payload) } else {
            CliAnswer::out(0, vec![format!("fleet expert rebuild (dry-run) {}: pack a fresh session for its topic, register it, retire {}", py_repr(&topic), sid12(&sid))])
        };
    }
    match rebuild_expert(ctx.global, k, &sid, &row, a.val("--repo"), ctx.now) {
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
    if a.val("--session").is_some() || !csv(a.multi.get("--rows")).is_empty() || !csv(a.multi.get("--tasks")).is_empty() {
        return refused(2, "fleet expert build: a seeded recipe (--session, --rows, --tasks) is not supported in fleet 0.1 yet; build from the topic's cv pack instead; nothing ran");
    }
    let topic = &a.words[0];
    let repo = a.val("--repo").map(str::to_owned).or_else(|| ctx.cwd.clone());
    let files = csv(a.multi.get("--files"));
    let limit = match a.val("--limit").map(|n| n.trim().parse::<i64>()) {
        None => 8,
        Some(Ok(n)) => n.max(1),
        Some(Err(_)) => return refused(2, "fleet expert build: --limit must be an integer"),
    };
    let out_dir = session_out_dir(ctx.global);
    if a.flag("--dry-run") {
        let payload = json!({"topic": topic, "mode": "cv-pack-session", "limit": limit, "out_dir": out_dir.display().to_string(),
            "repo": repo, "files": files, "seed_rows": [], "seed_tasks": []});
        return if a.flag("--json") { json_answer(&payload) } else {
            CliAnswer::out(0, vec![format!("fleet expert build (dry-run): cv pack --format session --harness claude --limit {limit} --out {} --json {}", out_dir.display(), py_repr(topic))])
        };
    }
    let (sid, transcript, tokens) = match build_topic_session(k, topic, repo.as_deref(), &out_dir, limit) {
        Ok(built) => built,
        Err(why) => return refused(1, format!("fleet expert build: {why}")),
    };
    let recipe = Recipe { repo, files, tokens, transcript, seat: a.val("--seat").map(str::to_owned), config_home: None, session_cwd: None };
    match register(ctx.global, k.expiry.lock_wait_s, &sid, topic, &recipe, "archived", ctx.now) {
        Ok(row) if a.flag("--json") => json_answer(&json!({"sid": sid, "expert": row})),
        Ok(row) => CliAnswer::out(0, vec![format!("fleet expert build: registered {} -> {} (commit {}, {} files, 0 rows, 0 tasks)",
            py_repr(topic), sid12(&sid), sha12(row.get("built_at_commit")), files_of(&row).len())]),
        Err(why) => refused(1, format!("fleet expert build: {why}")),
    }
}

/// gen3 `_ask_record_path`: `<global>/.state/experts/asks/<id>.json` for a well-formed id.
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
    let rec: Value = match fleetd_infra::fs::read_regular(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return refused(1, format!("fleet expert ask --status: unknown ask_id {}", py_repr(ask_id))),
        Err(e) => return refused(1, format!("fleet expert ask --status: unreadable record {ask_id}: {e}")),
        Ok(bytes) => match fleetd_infra::json::decode(&bytes) {
            Ok(v) => v,
            Err(e) => return refused(1, format!("fleet expert ask --status: unreadable record {ask_id}: {e}")),
        },
    };
    if a.flag("--json") {
        return json_answer(&rec);
    }
    let elapsed = rec.get("elapsed_s").and_then(Value::as_f64).map_or_else(|| "-".to_owned(), |e| format!("{e:.1}s"));
    let topic = rec.get("topic").and_then(Value::as_str).map_or_else(|| "None".to_owned(), py_repr);
    let field = |k: &str| crate::pytext::py_str(rec.get(k));
    let mut lines = vec![format!("fleet expert ask {}: {} (topic={topic}, sid={}, elapsed={elapsed})", field("ask_id"), field("status"), sid12(&s_of(&rec, "sid")))];
    match s_of(&rec, "status").as_str() {
        "done" if !s_of(&rec, "answer").is_empty() => lines.extend(s_of(&rec, "answer").lines().map(str::to_owned)),
        "error" if !s_of(&rec, "error").is_empty() => lines.push(format!("  error: {}", s_of(&rec, "error"))),
        _ => lines.push(format!("  out_file: {}", field("out_file"))),
    }
    CliAnswer::out(0, lines)
}

fn ask_open(ctx: &Ctx<'_>, k: &Knobs, sub: &str, rest: &[String]) -> CliAnswer {
    let usage = format!("usage: fleet expert {sub} <topic>{} [--repo PATH] [--family FAMILY] [--dry-run] [--json]", if sub == "ask" { " <question...>" } else { "" });
    let Some(a) = parse(rest, &["--repo", "--family", "--at", "--status", "--reply-to"], &["--dry-run", "--apply", "--json", "--sync", "--async"], &[]) else {
        return refused(2, usage);
    };
    if let Some(id) = a.val("--status").filter(|_| sub == "ask") {
        return ask_status(ctx, &a, id);
    }
    if sub == "open" && a.val("--at").is_some() {
        return refused(2, "fleet expert open --at: opening an expert at a historical commit is not supported in fleet 0.1 yet; use `fleet elder` to read a commit's session; nothing ran");
    }
    if (sub == "ask" && a.words.len() < 2) || (sub == "open" && a.words.len() != 1) {
        return refused(2, usage);
    }
    let topic = a.words[0].clone();
    let question = a.words[1..].join(" ");
    let table = match read(ctx.global) {
        Ok(t) => t,
        Err(why) => return refused(1, format!("fleet expert {sub}: {why}")),
    };
    let Some((sid, row)) = find_expert(&table, &topic) else {
        return refused(1, format!("fleet expert {sub}: no expert registered for topic {} (run `fleet expert list` or `fleet expert build`)", py_repr(&topic)));
    };
    let repo = a.val("--repo").or_else(|| text(&row, "repo")).map(str::to_owned).or_else(|| ctx.cwd.clone());
    let plan = decide_strategy(k, &row, repo.as_deref(), a.val("--family"), ctx.now);
    let (mode, reason) = (s_of(&plan, "mode"), s_of(&plan, "reason"));
    let diff_lines = plan["diff"].get("lines").and_then(Value::as_i64).unwrap_or(0);
    let bg = mode != "bounded-pack" && k.expiry.bg_host && is_claude_harness(&row);
    let dry = a.flag("--dry-run");
    if sub == "open" {
        if bg && a.flag("--apply") && !dry {
            return refused(2, "fleet expert open --apply: waking the expert on the Claude --bg host (experts.claude_bg_host) is not supported in fleet 0.1 yet; resume it with the line `fleet expert open TOPIC` prints; nothing ran");
        }
        let cmd = if mode == "bounded-pack" {
            format!("seed {} with bounded cv pack ({} tokens) for topic {}", a.val("--family").unwrap_or(""), k.cross_family_pack_tokens, py_repr(&topic))
        } else if bg {
            format!("claude --resume {sid} --bg")
        } else {
            format!("claude --resume {sid} --fork-session")
        };
        if !dry {
            if let Err(why) = touch_used(ctx.global, k.expiry.lock_wait_s, &sid, "warm", ctx.now) {
                return refused(1, format!("fleet expert open: {why}"));
            }
        }
        let mut payload = json!({"topic": topic, "sid": sid, "mode": mode, "reason": reason, "built_at_commit": opt(row.get("built_at_commit")),
            "head": plan["head"].clone(), "diff_lines": diff_lines, "cmd": cmd});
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
        return CliAnswer::out(0, lines);
    }
    // sub == "ask": the plan and the prompt it would send. The model turn itself is not served here yet.
    if !dry {
        return refused(2, format!("fleet expert ask: running the model turn is not supported in fleet 0.1 yet; `fleet expert open {topic}` prints the resume line and --dry-run shows the plan; nothing ran"));
    }
    let mut prompt = question.clone();
    if let Some(patch) = plan["diff"].get("patch").and_then(Value::as_str).filter(|p| mode == "resume-with-diff" && !p.is_empty()) {
        prompt = format!("Context update — commits landed since your snapshot ({}..{}):\n{}\n\nDiff:\n{patch}\n\nQuestion:\n{question}",
            clip(text(&row, "built_at_commit").unwrap_or(""), 12), clip(plan["head"].as_str().unwrap_or(""), 12), s_of(&plan["diff"], "stat"));
    }
    let chars = prompt.chars().count();
    let mut payload = json!({"topic": topic, "sid": sid, "mode": mode, "reason": reason, "prompt_chars": chars, "diff_lines": diff_lines});
    if bg {
        payload["host"] = json!("claude-bg");
    }
    if a.flag("--json") {
        return json_answer(&payload);
    }
    CliAnswer::out(0, vec![format!("fleet expert ask (dry-run) {} -> {} [{mode}: {reason}] prompt={chars} chars", py_repr(&topic), sid12(&sid))])
}

/// Whether `fleet expert <args>` writes the registry (the front's attempts-memo classifier): a build or rebuild, an
/// applied expire, and an open, each unless it is a dry run or a help ask.
pub fn writes(args: &[String]) -> bool {
    let has = |f: &str| args.iter().any(|w| w == f);
    if HELP.iter().any(|h| has(h)) || has("--dry-run") {
        return false;
    }
    match args.first().map(String::as_str) {
        Some("build" | "rebuild" | "open") => true,
        Some("expire") => has("--apply"),
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// `fleet session experts` (gen 1's registry, gen3 fleetd/sessions/experts.py + sessions/verbs.py)
// ---------------------------------------------------------------------------------------------------------------------

/// Whether `fleet session experts <args>` writes: any of gen 1's write flags.
pub fn session_writes(args: &[String]) -> bool {
    args.iter().any(|w| SESSION_WRITES.contains(&w.as_str()))
}

/// gen 1's spelling (gen3 `_value`): the word after `flag`, or None (absent, or the flag is last).
fn value_of<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let at = args.iter().position(|w| w == flag)?;
    args.get(at + 1).map(String::as_str)
}

/// gen3 `_one`: the one registry sid `prefix` names.
fn one(table: &Table, prefix: &str, what: &str) -> Result<String, String> {
    let hits: Vec<&String> = table.keys().filter(|sid| sid.starts_with(prefix)).collect();
    match hits.as_slice() {
        [] => Err(format!("fleet session experts: no expert sid starts '{prefix}'{what}")),
        [one] => Ok((*one).clone()),
        many => Err(format!("fleet session experts: {} expert sids start '{prefix}' — disambiguate", many.len())),
    }
}

/// gen3 `catalog.resolve` for a Claude session: an exact id, else exactly one prefix of six characters or more, in cv's
/// catalog; a session of another harness is refused (gen 1's `_resolve_sid`).
pub fn resolve_claude(k: &Knobs, prefix: &str) -> Result<String, String> {
    let sid = prefix.trim();
    if sid.chars().count() < 6 {
        return Err("need a session id (or a unique prefix, 6+ chars)".into());
    }
    let rows = crate::sessions::cv_list(&k.cv_exe, k.sessions_all, true, k.cv_tmpdir.as_deref())?;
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

/// `fleet session experts <args>`: the bare read, or one of gen 1's writes.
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

/// gen3 `catalog.fresh`: an ISO stamp's age as `3d`, `5h` or `now`; `?` when it does not read.
fn fresh(stamp: Option<&Value>, now: f64) -> String {
    let Some(at) = parse_iso(stamp) else { return "?".into() };
    let days = (now - at) / 86_400.0;
    if days < 0.04 { "now".into() } else if days < 1.0 { format!("{}h", (days * 24.0) as i64) } else { format!("{}d", days as i64) }
}

/// gen3 `catalog.registered`: the project registry names the project with a path.
fn project_registered(global: &Path, name: &str) -> bool {
    let Ok(bytes) = fleetd_infra::fs::read_regular(&global.join("registry.json")) else { return false };
    let Ok(doc) = fleetd_infra::json::decode::<Value>(&bytes) else { return false };
    doc.get("projects").and_then(|p| p.get(name)).and_then(|r| r.get("path")).is_some_and(truthy)
}

/// gen3 `catalog.experts`'s fold: (seat, domain) or (no seat, sid) -> its freshest row.
type Freshest<'a> = BTreeMap<(Option<String>, String), (&'a String, &'a Map<String, Value>)>;

fn session_read(ctx: &Ctx<'_>, k: &Knobs) -> CliAnswer {
    let table = match read(ctx.global) {
        Ok(t) => t,
        Err(why) => return CliAnswer::out(1, vec![format!("fleet session experts: UNKNOWN, not empty — the expert registry {} did not read ({why}). Re-read with `fleet session experts` once it is repaired; `fleet session experts --register` writes it.", registry_path(ctx.global).display())]),
    };
    // gen3 `catalog.experts`: active rows, the freshest per seat and domain (a seatless row stands alone).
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
            // The face planted by the first build stands (owner 11-22): a re-register keeps it unless --face names one.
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

/// gen3 `drift_apply`: the post-land drift count on the registry's side of the seam, idempotent per head through each
/// expert's applied-head marker; a scope that names no project applies nothing.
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
        let global: &'static Path = Box::leak(global.to_path_buf().into_boxed_path());
        let mut knobs = crate::duty::expert_knobs(global, global);
        if let (Ok(k), Some(cv)) = (knobs.as_mut(), cv) {
            k.cv_exe = cv.display().to_string();
        }
        Ctx { global, knobs, cwd: None, now }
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

    /// The owner's 12-08 P0: nothing registered experts in gen5. `fleet expert build` registers one in the file the
    /// console's Experts page reads, and the library's reads find it.
    #[test]
    fn build_registers_an_expert_the_library_reads() {
        let global = scratch("build");
        let cv = fake_cv(&global);
        let c = ctx(&global, Some(&cv), 1_800_000_000.0);
        let built = serve(&c, &words(&["build", "fleet seats", "--files", "rust/crates/fleetd-seats,docs/seats.md", "--seat", "seats-expert"]));
        assert_eq!(built.rc, 0, "{built:?}");
        assert_eq!(built.lines, vec!["fleet expert build: registered 'fleet seats' -> s-built (commit -, 2 files, 0 rows, 0 tasks)".to_owned()]);
        let t = table(&global);
        let row = t["s-built"].as_object().unwrap();
        assert_eq!(row["domain"], "fleet seats");
        assert_eq!(row["topic"], "fleet seats");
        assert_eq!(row["state"], "archived");
        assert_eq!(row["seat"], "seats-expert");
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
        for w in [&["ask", "land", "why?"][..], &["build", "x", "--session", "abc"][..], &["build", "x", "--rows", "deadbeef"][..], &["open", "land", "--at", "abc"][..]] {
            let a = serve(&c, &words(w));
            assert_eq!(a.rc, 2, "{w:?}: {a:?}");
            assert!(a.notes[0].contains("not supported in fleet 0.1 yet"), "{w:?}: {a:?}");
        }
        let plan = serve(&c, &words(&["ask", "land", "why?", "--dry-run"]));
        assert_eq!(plan.lines, vec!["fleet expert ask (dry-run) 'land' -> s1 [resume: no built_at_commit stamp; resuming archived session] prompt=4 chars".to_owned()]);
        assert_eq!(std::fs::read(registry_path(&global)).unwrap(), before);
        assert_eq!(serve(&c, &words(&[])).rc, 0, "bare is the usage");
        assert_eq!(serve(&c, &words(&["nope"])).rc, 2);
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
        // A held lock: nothing written, gen 1's busy answer.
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
        };
        let (sid, _, _) = build_topic_session(&knobs, "--evil-flag", None, &out_dir, 4).unwrap();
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
                    other => return Err(format!("unexpected key {other}")),
                })
            }
        };
        assert!(Knobs::read(&get_with("sessions.cv_timeout_s", "NaN")).is_err());
        assert!(Knobs::read(&get_with("handoff.experts_lock_wait_s", "inf")).is_err());

        let root = scratch_dir("lock");
        assert!(lock(&root, 1e30).is_ok());
        assert!(lock(&root, f64::INFINITY).is_ok());
        assert!(lock(&root, f64::NAN).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }
}
