//! `fab console follow`: the console walk follows the live release.
//!
//! Gen3 source: `fabd/consolefollow.py` at `3d1013742d` (629 lines).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fleetd_infra::fs::{read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

pub const STATE_SUBDIR: &str = ".state/console-follow";
pub const STATE_NAME: &str = "state.json";
pub const LOCK_NAME: &str = "run.lock";
pub const LOG_SUBDIR: &str = "logs";
pub const WALKER: &str = "fleetd.console_walk";
pub const LEGACY_WALKER: &str = "staging/console_walk_q21.py";
pub const ARTIFACT_DIR: &str = "artifacts";
pub const OUT: &str = "out";
pub const RECEIPT_KEY: &str = "bones.goal.console_pass_file";
pub const RECEIPT_DEFAULT: &str = "staging/console-pass.json";
pub const CONSOLE_PORT_KEY: &str = "console.port";
pub const CANDIDATE_KEY: &str = "bones.goal.candidate";
pub const RECEIPTS_DIR_KEY: &str = "bones.goal.receipts_dir";
pub const WIDTHS_KEY: &str = "bones.goal.console_walk_widths";
pub const SURFACE_KEY: &str = "bones.goal.console_walk_surface";

pub const DUE: &str = "due";
pub const CURRENT: &str = "current";
pub const WAITING: &str = "waiting";
pub const BACKOFF: &str = "backoff";
pub const OFF: &str = "off";
pub const BUSY: &str = "busy";
pub const WALKED: &str = "walked";
pub const FAILED: &str = "failed";
pub const USAGE: &str = "usage: fab console follow [status] | run [--timer]";
pub const FAIL_BACKOFF_BASE_S: u64 = 120;
pub const FAIL_BACKOFF_MAX_S: u64 = 1800;
pub const NODE_WALK_CORES: &str = "2:4";
pub const NODE_WALK_COMPILER_USE: &str = "none";

pub const LINK_RULES: &[&str] = &["dead-link", "flaky-link", "slow-link", "door-unverified"];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConsoleFollowConfig {
    pub enabled: bool,
    pub python: String,
    pub browser_require: String,
    pub timeout_s: u64,
    pub walks: u64,
    pub settle_s: u64,
}

impl Default for ConsoleFollowConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            python: String::new(),
            browser_require: "chromium_headless_shell".into(),
            timeout_s: 3600,
            walks: 2,
            settle_s: 420,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SiteSettings {
    pub console_pass_file: Option<String>,
    pub console_port: Option<u16>,
    pub candidate: Option<String>,
    pub receipts_dir: Option<String>,
}

pub trait ConsoleFollowHost {
    fn live_release(&self, estate: &Path) -> Option<String>;
    fn home_repo(&self, estate: &Path, live: &str) -> Option<String>;
    fn node_browsers(&self) -> Option<Vec<Vec<String>>>;
    fn run_walk(&mut self, argv: &[String], log: &Path, artifact_dir: &Path, work: &Path, timeout_s: u64) -> Option<i32>;
    fn write_receipt(&mut self, tree: &Path, path: &Path, doc: &Value, candidate: &str, store_dir: Option<&Path>, repo: &str) -> Result<(), String>;
    fn walk_begin(&mut self, _estate: &Path, _live: &str) {}
    fn walk_end(&mut self, _estate: &Path, _live: &str) {}
    /// Fail-closed check whether `git diff <old_release>..<new_release>` in `repo` touches any
    /// console-rendered file (`fleetd-console` src, `console.css` / assets, page registry).
    fn console_surface_changed(&self, _repo: &str, _old_release: &str, _new_release: &str) -> Result<bool, String> {
        Err("console surface diff unavailable".into())
    }
    /// Browser viewport widths (CSS px) to walk when dispatching a node browser walk.
    fn walk_widths(&self) -> Vec<String> {
        vec!["1440".into(), "1024".into(), "390".into()]
    }
    /// Canonical regular-file path to the hub's `fleetd` binary to ship to the Fab node via `--input`.
    fn fleetd_bin(&self, _estate: &Path, _live: &str) -> Option<PathBuf> {
        std::env::current_exe()
            .ok()
            .and_then(|p| fs::canonicalize(p).ok())
            .filter(|p| p.is_file())
    }
}

fn short12(s: &str) -> &str {
    &s[..s.floor_char_boundary(12)]
}

fn now_unix_f64() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn day_stamp(epoch: f64) -> String {
    let ts = UtcTimestamp::from_unix_parts(epoch as i64, 0)
        .map(|t| t.format_utc_seconds())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".into());
    ts.replace(['-', ':'], "")
}

pub fn state_dir(global_dir: &Path) -> PathBuf {
    global_dir.join(STATE_SUBDIR)
}

pub fn load_state(where_dir: &Path) -> Map<String, Value> {
    read_regular(&where_dir.join(STATE_NAME))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_else(|| Map::from_iter([("last".into(), Value::Null)]))
}

fn sorted_json(v: &Value) -> String {
    fn sort_val(v: &Value) -> Value {
        match v {
            Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), sort_val(v))).collect::<BTreeMap<_, _>>().into_iter().collect()),
            Value::Array(a) => Value::Array(a.iter().map(sort_val).collect()),
            other => other.clone(),
        }
    }
    let mut s = serde_json::to_string_pretty(&sort_val(v)).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    s
}

pub fn save_state(where_dir: &Path, state: &Value) {
    let _ = fs::create_dir_all(where_dir);
    let _ = replace_atomic(&where_dir.join(STATE_NAME), sorted_json(state).as_bytes(), ReplaceOptions { mode: 0o644 });
}

pub fn walks_done(state: &Map<String, Value>, live: &str) -> Option<u64> {
    let held = state.get("walks")?.as_object()?;
    if held.get("release").and_then(Value::as_str) != Some(live) {
        return None;
    }
    held.get("done")?.as_u64()
}

/// Exponential failure backoff in seconds: `min(120 * 2^(n-1), 1800)`.
pub fn failure_backoff_s(fail_count: u64) -> u64 {
    let shift = fail_count.saturating_sub(1).min(30) as u32;
    FAIL_BACKOFF_BASE_S
        .saturating_mul(1u64 << shift)
        .min(FAIL_BACKOFF_MAX_S)
}

/// Remaining backoff `(fail_count, remaining_s)` when `state` records a failed walk for `live`
/// whose `next_retry_at` has not yet elapsed. Returns `None` once the window expires or when
/// `live` advances to a different release SHA.
pub fn failure_backoff_remaining(state: &Map<String, Value>, live: &str, now: f64) -> Option<(u64, u64)> {
    let fail_rel = state.get("fail_release").and_then(Value::as_str)?;
    if !same_release(fail_rel, live) {
        return None;
    }
    if let Some(last) = state.get("last_fail_at").and_then(Value::as_f64) {
        if last.is_finite() && now + 60.0 < last {
            return None;
        }
    }
    let next_retry_at = state.get("next_retry_at").and_then(Value::as_f64)?;
    if !next_retry_at.is_finite() || now >= next_retry_at {
        return None;
    }
    let fail_count = state.get("fail_count").and_then(Value::as_u64).unwrap_or(1).max(1);
    let rem_s = (next_retry_at - now).ceil().max(1.0) as u64;
    Some((fail_count, rem_s))
}

fn backoff_why(live: &str, fail_count: u64, remaining_s: u64) -> String {
    format!(
        "backing off after {fail_count} failed walk(s) of the live release {}; next retry in {remaining_s}s",
        short12(live)
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DueDecision {
    Due(String),
    Backoff { fail_count: u64, remaining_s: u64 },
    NotDue,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RestartTs {
    At(f64),
    Absent,
    Malformed(String),
}

#[derive(Clone, Debug, PartialEq)]
pub enum JournalConfirm {
    Row { commit: Option<String>, ts: RestartTs },
    None,
    Corrupt(String),
}

fn gen5_selected_release(estate: &Path) -> Option<(PathBuf, String)> {
    let estate_canon = fs::canonicalize(estate).ok()?;
    let gen5_root = estate_canon.join("gen5");
    let gen5_releases = fs::canonicalize(estate.join("gen5").join("releases"))
        .ok()
        .filter(|p| p.is_dir() && p.parent() == Some(gen5_root.as_path()))?;
    let gen3_releases = fs::canonicalize(estate.join("releases"))
        .ok()
        .filter(|p| p.is_dir() && p.parent() == Some(estate_canon.as_path()));
    for name in ["front", "current", "gen5/live"] {
        let Ok(resolved) = fs::canonicalize(estate.join(name)) else { continue };
        if !resolved.is_dir() {
            continue;
        }
        if resolved.parent() == Some(gen5_releases.as_path()) {
            if let Some(sha) = resolved.file_name().and_then(|s| s.to_str()).filter(|s| !s.is_empty()) {
                return Some((gen5_root, sha.to_string()));
            }
        }
        if gen3_releases.as_deref() == resolved.parent() {
            return None;
        }
    }
    None
}

fn parse_gen5_ts_value(v: &Value) -> RestartTs {
    match v {
        Value::Null => RestartTs::Absent,
        Value::Number(n) => match n.as_f64().filter(|t| t.is_finite() && *t >= 0.0) {
            Some(t) => RestartTs::At(t),
            None => RestartTs::Malformed(n.to_string()),
        },
        Value::String(s) if s.is_empty() => RestartTs::Absent,
        Value::String(s) => UtcTimestamp::parse_rfc3339(s)
            .or_else(|| UtcTimestamp::parse_iso_utc(s))
            .map(|t| RestartTs::At(t.as_unix_f64()))
            .unwrap_or_else(|| RestartTs::Malformed(s.clone())),
        other => RestartTs::Malformed(other.to_string()),
    }
}

fn parse_gen5_flip_ts(state: &Map<String, Value>) -> RestartTs {
    match state.get("last_flip_at") {
        Some(v) if !v.is_null() => parse_gen5_ts_value(v),
        _ => match state.get("watch").and_then(Value::as_object).and_then(|w| w.get("armed_at")) {
            Some(v) => parse_gen5_ts_value(v),
            None => RestartTs::Absent,
        },
    }
}

fn confirmed_gen5(gen5_root: &Path, live_sha: &str) -> JournalConfirm {
    let activation_path = gen5_root.join("follow-activation.json");
    match read_regular(&activation_path) {
        Ok(bytes) => {
            let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
                return JournalConfirm::Corrupt("corrupt gen5/follow-activation.json: invalid JSON".into());
            };
            if !val.is_null() {
                return JournalConfirm::None;
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return JournalConfirm::Corrupt(format!("unreadable gen5/follow-activation.json: {e}"));
        }
    }
    let state_path = gen5_root.join("follow-state.json");
    let bytes = match read_regular(&state_path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return JournalConfirm::None,
        Err(e) => return JournalConfirm::Corrupt(format!("unreadable gen5/follow-state.json: {e}")),
    };
    let Value::Object(state) = (match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) => v,
        Err(_) => {
            return JournalConfirm::Corrupt("corrupt gen5/follow-state.json: invalid JSON".into());
        }
    }) else {
        return JournalConfirm::Corrupt("corrupt gen5/follow-state.json: expected JSON object".into());
    };
    let watch_sha = state
        .get("watch")
        .and_then(|w| w.get("sha"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let lag_sha = state
        .get("lag")
        .and_then(|l| l.get("release"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let last_sha = state.get("last").and_then(Value::as_object).and_then(|last| {
        match last.get("action").and_then(Value::as_str) {
            Some("hold" | "build") => last.get("live").and_then(Value::as_str).filter(|s| !s.is_empty()),
            Some("follow")
                if last
                    .get("said")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s.starts_with("followed:")) =>
            {
                last.get("candidate").and_then(Value::as_str).filter(|s| !s.is_empty())
            }
            _ => None,
        }
    });
    let commit = if [watch_sha, last_sha, lag_sha].contains(&Some(live_sha)) {
        Some(live_sha.to_string())
    } else {
        watch_sha.or(last_sha).or(lag_sha).map(str::to_string)
    };
    let Some(commit) = commit else {
        return JournalConfirm::None;
    };
    JournalConfirm::Row { commit: Some(commit), ts: parse_gen5_flip_ts(&state) }
}

pub fn confirmed_journal(estate: &Path) -> JournalConfirm {
    if let Some((gen5_root, live_sha)) = gen5_selected_release(estate) {
        return confirmed_gen5(&gen5_root, &live_sha);
    }
    let path = estate.join("journal.jsonl");
    let bytes = match read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return JournalConfirm::None,
        Err(e) => return JournalConfirm::Corrupt(format!("unreadable journal.jsonl: {e}")),
    };
    let Ok(raw) = String::from_utf8(bytes) else {
        return JournalConfirm::Corrupt("corrupt journal.jsonl: invalid utf-8".into());
    };
    let mut last: Option<Map<String, Value>> = None;
    for line in raw.lines() {
        if !line.contains("\"restart-complete\"") {
            continue;
        }
        // gen3 parses every marker line first (a bad row fails the whole read) but keeps only dict rows:
        // `row.get("action") == "restart-complete" and row.get("channel", "production") == "production"`.
        // A valid-JSON non-object line is skipped, never an error; an unparseable one is the corrupt-journal case.
        let parsed = match serde_json::from_str::<Value>(line) {
            Ok(v) => v,
            Err(_) => {
                return JournalConfirm::Corrupt(
                    "corrupt journal.jsonl: malformed restart-complete JSON row".into(),
                );
            }
        };
        let Value::Object(row) = parsed else { continue };
        // gen3 `.get("channel", "production")`: absent defaults to production; a present null or
        // non-string channel never equals "production" and the row is skipped.
        let production = match row.get("channel") {
            None => true,
            Some(Value::String(s)) => s == "production",
            Some(_) => false,
        };
        if row.get("action").and_then(Value::as_str) == Some("restart-complete") && production {
            last = Some(row);
        }
    }
    let Some(row) = last else { return JournalConfirm::None };
    let commit = row.get("commit").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
    let ts = match row.get("ts") {
        None | Some(Value::Null) => RestartTs::Absent,
        Some(Value::String(s)) if s.is_empty() => RestartTs::Absent,
        Some(Value::String(s)) => UtcTimestamp::parse_rfc3339(s)
            .or_else(|| UtcTimestamp::parse_iso_utc(s))
            .map(|t| RestartTs::At(t.as_unix_f64()))
            .unwrap_or_else(|| RestartTs::Malformed(s.clone())),
        Some(other) => RestartTs::Malformed(other.to_string()),
    };
    JournalConfirm::Row { commit, ts }
}

pub fn confirmed_at(estate: &Path) -> (Option<String>, Option<f64>) {
    match confirmed_journal(estate) {
        JournalConfirm::Row { commit, ts: RestartTs::At(t) } => (commit, Some(t)),
        JournalConfirm::Row { commit, .. } => (commit, None),
        JournalConfirm::None | JournalConfirm::Corrupt(_) => (None, None),
    }
}

fn expand_place(raw: &str, global_dir: Option<&Path>) -> PathBuf {
    let g_str = global_dir.map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "-".into());
    let f_str = global_dir
        .and_then(Path::parent)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| "-".into());
    let replaced = raw.replace("{global}", &g_str).replace("{fleet}", &f_str);
    fleetd_infra::fs::configwrite::expand_path(&replaced, None)
}

pub fn receipt_path(global_dir: Option<&Path>, tree: &Path, site: &SiteSettings) -> PathBuf {
    let raw = site.console_pass_file.as_deref().filter(|s| !s.is_empty()).unwrap_or(RECEIPT_DEFAULT);
    let p = expand_place(raw, global_dir);
    if p.is_absolute() { p } else { tree.join(p) }
}

pub fn receipts_dir(global_dir: Option<&Path>, site: &SiteSettings) -> Option<PathBuf> {
    let raw = site.receipts_dir.as_deref().unwrap_or("{global}/.state/goal-receipts");
    if raw.trim().is_empty() || ((raw.contains("{global}") || raw.contains("{fleet}")) && global_dir.is_none()) {
        return None;
    }
    Some(expand_place(raw, global_dir))
}

pub fn pinned_candidate(site: &SiteSettings) -> Option<String> {
    let raw = site.candidate.as_deref()?.trim();
    if raw.len() == 40 && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        Some(raw.to_string())
    } else {
        None
    }
}

pub fn walked_release(path: &Path) -> Option<String> {
    let bytes = read_regular(path).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    doc.get("detail")?.get("walked")?.get("release")?.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

fn keeps_candidate_for(walked: Option<&str>, live: &str, site: &SiteSettings) -> Option<String> {
    let cand = pinned_candidate(site)?;
    let walked = walked?;
    (cand != live && cand.starts_with(walked)).then_some(cand)
}

pub fn keeps_candidate(path: &Path, live: &str, site: &SiteSettings) -> Option<String> {
    let walked = walked_release(path);
    keeps_candidate_for(walked.as_deref(), live, site)
}

fn same_release(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    let is_hex_sha = |s: &str| s.len() >= 7 && s.bytes().all(|c| c.is_ascii_hexdigit());
    if is_hex_sha(a) && is_hex_sha(b) {
        let (al, bl) = (a.to_ascii_lowercase(), b.to_ascii_lowercase());
        return al.starts_with(&bl) || bl.starts_with(&al);
    }
    false
}

fn doc_has_browser(doc: &Value) -> bool {
    doc.get("detail")
        .and_then(|d| d.get("walked"))
        .and_then(|w| w.get("browser"))
        .is_some_and(Value::is_object)
}

fn json_error_count(v: Option<&Value>) -> u64 {
    match v {
        Some(Value::Number(n)) => n.as_u64().unwrap_or(0),
        Some(Value::Array(a)) => a.len() as u64,
        Some(Value::Bool(true)) => 1,
        _ => 0,
    }
}

fn browser_leg_is_passing(browser: &Map<String, Value>) -> bool {
    if browser.get("ok").and_then(Value::as_bool) == Some(false) {
        return false;
    }
    if browser.get("error").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty()) {
        return false;
    }
    if json_error_count(browser.get("errors"))
        + json_error_count(browser.get("console_errors"))
        + json_error_count(browser.get("page_errors"))
        > 0
    {
        return false;
    }
    let widths_ok = match browser.get("widths") {
        Some(Value::Array(arr)) => !arr.is_empty(),
        Some(Value::Object(map)) => {
            !map.is_empty()
                && map.values().all(|v| {
                    let Some(obj) = v.as_object() else { return true };
                    obj.get("ok").and_then(Value::as_bool) != Some(false)
                        && !obj.get("error").and_then(Value::as_str).is_some_and(|s| !s.trim().is_empty())
                        && json_error_count(obj.get("errors"))
                            + json_error_count(obj.get("console_errors"))
                            + json_error_count(obj.get("page_errors"))
                            == 0
                })
        }
        _ => false,
    };
    if !widths_ok {
        return false;
    }
    let Some(rows) = browser.get("rows").and_then(Value::as_array).filter(|r| !r.is_empty()) else {
        return false;
    };
    rows.iter().all(|row| {
        let Some(obj) = row.as_object() else { return false };
        obj.get("status").and_then(Value::as_u64) == Some(200)
            && obj.get("styled").and_then(Value::as_bool) != Some(false)
            && obj.get("body_len").and_then(Value::as_u64) != Some(0)
            && obj.get("overflow").and_then(Value::as_bool) != Some(true)
            && obj.get("split_words").and_then(Value::as_u64).unwrap_or(0) == 0
            && json_error_count(obj.get("page_errors")) == 0
            && json_error_count(obj.get("errors")) == 0
            && json_error_count(obj.get("console_errors")) == 0
    })
}

/// Extract `(origin_release, browser_object)` when `path` holds a passing browser-verified receipt
/// (`agent.majors_open == 0` and `detail.walked.browser` has passing `rows` and `widths`).
/// When the prior receipt was itself carried, `origin_release` is `browser.carried_from` (else
/// `browser.walked_release`, else `walked.release`) so chained non-console flips diff against
/// the original walked commit.
pub fn passing_browser_leg(path: &Path) -> Option<(String, Map<String, Value>)> {
    let bytes = read_regular(path).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    if doc.get("agent").and_then(|a| a.get("majors_open")).and_then(Value::as_u64) != Some(0) {
        return None;
    }
    let walked = doc.get("detail")?.get("walked")?.as_object()?;
    let browser = walked.get("browser")?.as_object()?;
    if !browser_leg_is_passing(browser) {
        return None;
    }
    let origin = browser
        .get("carried_from")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| browser.get("walked_release").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
        .or_else(|| walked.get("release").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))?;
    Some((origin.to_string(), browser.clone()))
}

fn prior_has_other_release_browser(path: &Path, live: &str) -> bool {
    let Ok(bytes) = read_regular(path) else { return false };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else { return false };
    let Some(walked) = doc.get("detail").and_then(|d| d.get("walked")).and_then(Value::as_object) else {
        return false;
    };
    if !walked.get("browser").is_some_and(Value::is_object) {
        return false;
    }
    walked
        .get("release")
        .and_then(Value::as_str)
        .is_none_or(|rel| !same_release(rel, live))
}

pub fn attach_carried_browser(doc: &mut Value, mut browser: Map<String, Value>, origin_release: &str) {
    browser.insert("carried_from".into(), Value::String(origin_release.to_string()));
    browser
        .entry("walked_release".to_string())
        .or_insert_with(|| Value::String(origin_release.to_string()));
    if let Some(walked) = doc
        .get_mut("detail")
        .and_then(|d| d.get_mut("walked"))
        .and_then(Value::as_object_mut)
    {
        walked.insert("browser".into(), Value::Object(browser));
    }
}

fn strip_carried_from(doc: &mut Value) {
    if let Some(browser) = doc
        .get_mut("detail")
        .and_then(|d| d.get_mut("walked"))
        .and_then(|w| w.get_mut("browser"))
        .and_then(Value::as_object_mut)
    {
        browser.remove("carried_from");
    }
}

pub fn keeps_browser_receipt(path: &Path, live: &str) -> bool {
    let Ok(bytes) = read_regular(path) else { return false };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else { return false };
    let Some(walked) = doc.get("detail").and_then(|d| d.get("walked")).and_then(Value::as_object) else {
        return false;
    };
    if !walked.get("browser").is_some_and(Value::is_object) {
        return false;
    }
    walked
        .get("release")
        .and_then(Value::as_str)
        .is_some_and(|rel| same_release(rel, live))
}

pub fn canary_settling(estate: &Path, live: &str) -> Option<String> {
    let bytes = read_regular(&estate.join(".state/release-canary.json")).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    let active = doc.get("active")?.as_object()?;
    if active.get("state").and_then(Value::as_str) != Some("watching")
        || active.get("candidate").and_then(Value::as_str) != Some(live)
        || !active.get("settle_settings").is_some_and(Value::is_object)
    {
        return None;
    }
    if let Some(settle) = active.get("settle").and_then(Value::as_object) {
        if settle.get("settled_at").is_some_and(|v| !v.is_null())
            || settle.get("end_line").and_then(Value::as_str).is_some_and(|s| !s.is_empty())
        {
            return None;
        }
    }
    Some(format!(
        "the live release {}'s release canary is still settling its front CPU baseline; the console walk waits until settled_at is recorded so walk draws do not spike the settle window",
        short12(live)
    ))
}

pub fn browser_node_available(cfg: &ConsoleFollowConfig, nodes: Option<&[Vec<String>]>) -> Option<String> {
    let want = cfg.browser_require.trim();
    if want.is_empty() {
        return None;
    }
    let held = nodes?;
    if let Some((engine, build)) = want.rsplit_once('-') {
        if !engine.is_empty() && !build.is_empty() && build.bytes().all(|b| b.is_ascii_digit()) {
            return held.iter().flatten().any(|b| b == want).then(|| want.to_string());
        }
    }
    browser_build(cfg, Some(held)).ok()
}

#[allow(clippy::too_many_arguments)]
fn due_inner(
    estate: &Path,
    global_dir: &Path,
    tree: &Path,
    cfg: &ConsoleFollowConfig,
    site: &SiteSettings,
    live: Option<&str>,
    now: Option<f64>,
    probe_browser: impl FnOnce(&str) -> Option<String>,
) -> (DueDecision, String) {
    if !cfg.enabled {
        return (DueDecision::NotDue, "consolefollow.enabled is off".into());
    }
    let Some(live) = live.filter(|s| !s.is_empty()) else {
        return (DueDecision::NotDue, "the estate's front selects no release".into());
    };
    let (done, ts) = match confirmed_journal(estate) {
        JournalConfirm::Corrupt(why) => {
            let source = if why.contains("gen5/") {
                "release deploy state"
            } else {
                "the door's journal.jsonl"
            };
            return (
                DueDecision::NotDue,
                format!("{source} cannot confirm the live release {}: {why}", short12(live)),
            );
        }
        JournalConfirm::None => (None, RestartTs::Absent),
        JournalConfirm::Row { commit, ts } => (commit, ts),
    };
    if done.as_deref() != Some(live) {
        return (
            DueDecision::NotDue,
            format!(
                "the door's last finished restart names {}, not the live release {}: a flip is in progress",
                short12(done.as_deref().unwrap_or("nothing")),
                short12(live)
            ),
        );
    }
    let now = now.unwrap_or_else(now_unix_f64);
    match ts {
        RestartTs::Malformed(raw) => {
            return (
                DueDecision::NotDue,
                format!(
                    "the live release {}'s restart-complete row carries malformed ts {raw:?}; refusing to bypass consolefollow.settle_s ({})",
                    short12(live), cfg.settle_s
                ),
            );
        }
        RestartTs::At(t) if cfg.settle_s > 0 && now - t < cfg.settle_s as f64 => {
            return (
                DueDecision::NotDue,
                format!(
                    "the live release {} finished restarting {} s ago, inside consolefollow.settle_s ({}): its start's warm threads still hold the interpreter, so it is walked after that",
                    short12(live), (now - t) as i64, cfg.settle_s
                ),
            );
        }
        RestartTs::At(_) | RestartTs::Absent => {}
    }
    if let Some(why) = canary_settling(estate, live) {
        return (DueDecision::NotDue, why);
    }
    let path = receipt_path(Some(global_dir), tree, site);
    let walked = walked_release(&path);
    let state = load_state(&state_dir(global_dir));
    if let Some(cand) = keeps_candidate_for(walked.as_deref(), live, site) {
        let made = walks_done(&state, live).unwrap_or(0);
        if made < cfg.walks {
            if let Some((fail_count, remaining_s)) = failure_backoff_remaining(&state, live, now) {
                return (DueDecision::Backoff { fail_count, remaining_s }, backoff_why(live, fail_count, remaining_s));
            }
            return (
                DueDecision::Due(live.into()),
                format!(
                    "walk {} of {} of the live release {} is owed for the release canary (consolefollow.walks); the receipt {} stays the pinned candidate {}'s walk ({CANDIDATE_KEY})",
                    made + 1, cfg.walks, short12(live), path.display(), short12(&cand)
                ),
            );
        }
        return (
            DueDecision::NotDue,
            format!(
                "the receipt {} names the pinned candidate {} ({CANDIDATE_KEY}); the live release {} is not walked into it",
                path.display(), short12(&cand), short12(live)
            ),
        );
    }
    if let Some(w) = walked.as_deref().filter(|w| live.starts_with(w)) {
        if let Some(made) = walks_done(&state, live) {
            if made < cfg.walks {
                if let Some((fail_count, remaining_s)) = failure_backoff_remaining(&state, live, now) {
                    return (DueDecision::Backoff { fail_count, remaining_s }, backoff_why(live, fail_count, remaining_s));
                }
                return (
                    DueDecision::Due(live.into()),
                    format!(
                        "walk {} of {} of the live release {} is owed: one walk is one reading of a page, and the release canary judges a page on two (consolefollow.walks)",
                        made + 1, cfg.walks, short12(live)
                    ),
                );
            }
        }
        // State counts dispatches; only the current receipt proves it still carries the browser walk.
        if !uses_legacy_python(cfg) && !cfg.browser_require.trim().is_empty() && !keeps_browser_receipt(&path, live) {
            if let Some((fail_count, remaining_s)) = failure_backoff_remaining(&state, live, now) {
                return (DueDecision::Backoff { fail_count, remaining_s }, backoff_why(live, fail_count, remaining_s));
            }
            if let Some(build) = probe_browser(live) {
                return (
                    DueDecision::Due(live.into()),
                    format!(
                        "the receipt {} for the live release {} is HTTP-only (missing detail.walked.browser) and browser node build {build} is now available to upgrade it",
                        path.display(),
                        short12(live)
                    ),
                );
            }
        }
        let _ = w;
        return (DueDecision::NotDue, format!("the receipt {} already names the live release {}", path.display(), short12(live)));
    }
    if let Some((fail_count, remaining_s)) = failure_backoff_remaining(&state, live, now) {
        return (DueDecision::Backoff { fail_count, remaining_s }, backoff_why(live, fail_count, remaining_s));
    }
    (
        DueDecision::Due(live.into()),
        format!(
            "the receipt {} names {}, not the live release {}",
            path.display(),
            short12(walked.as_deref().unwrap_or("no release")),
            short12(live)
        ),
    )
}

pub fn due(
    estate: &Path,
    global_dir: &Path,
    tree: &Path,
    cfg: &ConsoleFollowConfig,
    site: &SiteSettings,
    live: Option<&str>,
    now: Option<f64>,
) -> (Option<String>, String) {
    let (decision, why) = due_inner(estate, global_dir, tree, cfg, site, live, now, |_| None);
    match decision {
        DueDecision::Due(rel) => (Some(rel), why),
        DueDecision::Backoff { .. } | DueDecision::NotDue => (None, why),
    }
}

pub fn browser_build(cfg: &ConsoleFollowConfig, nodes: Option<&[Vec<String>]>) -> Result<String, String> {
    let want = &cfg.browser_require;
    if let Some((engine, build)) = want.rsplit_once('-') {
        if !engine.is_empty() && !build.is_empty() && build.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(want.clone());
        }
    }
    let Some(held) = nodes else {
        return Err(format!("`fab nodes --json` did not read, so no {want} build could be chosen"));
    };
    let prefix = format!("{want}-");
    let builds: BTreeSet<u64> = held
        .iter()
        .flat_map(|row| row.iter())
        .filter_map(|b| b.strip_prefix(&prefix)?.parse::<u64>().ok())
        .collect();
    let Some(&newest) = builds.iter().next_back() else {
        return Err(format!(
            "no up node lists a {want} build (`fab nodes`); on a node, as its login: PLAYWRIGHT_BROWSERS_PATH=~/.cache/ms-playwright npx playwright install --only-shell chromium"
        ));
    };
    Ok(format!("{want}-{newest}"))
}

pub fn uses_legacy_python(cfg: &ConsoleFollowConfig) -> bool {
    !cfg.python.trim().is_empty()
}

pub fn walk_argv(repo: &str, live: &str, cfg: &ConsoleFollowConfig, port: u16, links: bool, browser: Option<&str>) -> Vec<String> {
    if !uses_legacy_python(cfg) {
        let mut argv = vec![
            "fleetd".into(), "tick".into(), "console_follow".into(), "walk".into(),
            "--port".into(), port.to_string(),
            "--out".into(), format!("{ARTIFACT_DIR}/local/{OUT}"),
            "--release-sha".into(), live.into(),
        ];
        if !links { argv.push("--no-links".into()); }
        return argv;
    }
    let mut argv = vec![
        "fab".into(), "test".into(), "--repo".into(), repo.into(), "--ref".into(), live.into(),
        "--hub-port".into(), port.to_string(),
        "--require".into(), format!("browser={}", browser.unwrap_or(&cfg.browser_require)),
        "--isolated-home".into(), "--artifact".into(), OUT.into(), "--".into(),
        cfg.python.clone(), LEGACY_WALKER.into(), "--out".into(), OUT.into(), "--release-sha".into(), live.into(),
    ];
    if !links { argv.push("--no-links".into()); }
    argv
}

fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    if s.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-')
    }) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

/// Build the `fab test` command that runs the native Rust headless browser walk on a node
/// discovered via `node_browsers()`, shipping the hub's `fleetd` binary via `--input` (mounted
/// read-only at `$FAB_INPUT_DIR/<basename>` inside `bwrap`), bounding CPU cores, forwarding the
/// hub console port, and collecting `out/walk.json`.
pub fn node_browser_walk_argv(
    repo: &str,
    live: &str,
    port: u16,
    links: bool,
    browser: &str,
    widths: &[String],
    fleetd_bin: &Path,
) -> Vec<String> {
    let shipped = fs::canonicalize(fleetd_bin).unwrap_or_else(|_| fleetd_bin.to_path_buf());
    let bin_name = shipped
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && !s.contains(['/', '\\', '\0']))
        .unwrap_or("fleetd");
    let launch = format!(
        r#"b="$FAB_INPUT_DIR/"{}; [ -x "$b" ] || {{ echo "console_follow[node]: FAB_INPUT_DIR carries no executable binary ($b)" >&2; exit 97; }}; exec "$b" "$@""#,
        shlex_quote(bin_name),
    );
    let mut argv = vec![
        "fab".into(), "test".into(),
        "--repo".into(), repo.into(),
        "--ref".into(), live.into(),
        "--hub-port".into(), port.to_string(),
        "--require".into(), format!("browser={browser}"),
        "--cores".into(), NODE_WALK_CORES.into(),
        "--compiler-use".into(), NODE_WALK_COMPILER_USE.into(),
        "--isolated-home".into(),
        "--input".into(), shipped.to_string_lossy().into_owned(),
        "--artifact".into(), OUT.into(),
        "--".into(),
        "sh".into(), "-c".into(), launch,
        "fleetd".into(),
        "tick".into(), "console_follow".into(), "walk".into(),
        "--port".into(), port.to_string(),
        "--out".into(), OUT.into(),
        "--release-sha".into(), live.into(),
        "--browser".into(),
        "--browser-build".into(), browser.into(),
    ];
    if !widths.is_empty() {
        argv.push("--widths".into());
        argv.push(widths.join(","));
    }
    if !links {
        argv.push("--no-links".into());
    }
    argv
}

pub fn links_held(path: &Path, live: &str) -> Option<Value> {
    let bytes = read_regular(path).ok()?;
    let doc: Value = serde_json::from_slice(&bytes).ok()?;
    let detail = doc.get("detail")?.as_object()?;
    let walked = detail.get("walked")?.as_object()?;
    let rel = walked.get("release")?.as_str().filter(|s| !s.is_empty())?;
    if !live.starts_with(rel) || walked.get("links_checked") == Some(&json!(false)) || !detail.get("findings")?.is_array() {
        return None;
    }
    Some(doc)
}

pub fn carry_links(mut doc: Value, held: &Value) -> Value {
    let held_findings: Vec<Value> = held
        .get("detail")
        .and_then(|d| d.get("findings"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|f| f.get("rule").and_then(Value::as_str).is_some_and(|r| LINK_RULES.contains(&r)))
        .cloned()
        .collect();
    if let Some(arr) = doc.get_mut("findings").and_then(Value::as_array_mut) {
        arr.extend(held_findings.iter().cloned());
    }
    if let Some(detail) = doc.get_mut("detail").and_then(Value::as_object_mut) {
        let mut df = detail.get("findings").and_then(Value::as_array).cloned().unwrap_or_default();
        df.extend(held_findings);
        detail.insert("findings".into(), Value::Array(df));
        if let (Some(walked), Some(was)) = (
            detail.get_mut("walked").and_then(Value::as_object_mut),
            held.get("detail").and_then(|d| d.get("walked")).and_then(Value::as_object),
        ) {
            for k in ["links", "door_paths", "other_host_links"] {
                walked.insert(k.into(), was.get(k).cloned().unwrap_or(Value::Null));
            }
            let at = was.get("at").and_then(Value::as_str).unwrap_or("None");
            walked.insert("links_checked".into(), json!(format!("carried from this release's walk at {at}")));
        }
    }
    doc
}

pub fn walked_doc(work: &Path) -> Result<Value, String> {
    let base = work.join(ARTIFACT_DIR);
    let mut found = Vec::new();
    if let Ok(rd) = fs::read_dir(&base) {
        let mut names: Vec<String> = rd.flatten().filter_map(|e| e.file_name().into_string().ok()).collect();
        names.sort();
        for job in names {
            let p = base.join(job).join(OUT).join("walk.json");
            if p.is_file() { found.push(p); }
        }
    }
    if found.len() != 1 {
        return Err(format!("the walk job left {} walk.json file(s) back, not one", found.len()));
    }
    let bytes = read_regular(&found[0]).map_err(|e| format!("the walk job's walk.json did not read: {e}"))?;
    let doc: Value = serde_json::from_slice(&bytes).map_err(|e| format!("the walk job's walk.json did not read: {e}"))?;
    if !doc.is_object() || !doc.get("findings").is_some_and(Value::is_array) || !doc.get("detail").is_some_and(Value::is_object) {
        return Err("the walk job's walk.json is not {findings, detail}".into());
    }
    Ok(doc)
}

fn log_tail(path: &Path, since: usize) -> String {
    let Ok(bytes) = read_regular(path) else { return String::new() };
    let slice = bytes.get(since..).unwrap_or(&[]);
    let text = String::from_utf8_lossy(slice);
    let trimmed = text.trim();
    let mut start = trimmed.len().saturating_sub(400);
    while start < trimmed.len() && !trimmed.is_char_boundary(start) {
        start += 1;
    }
    trimmed[start..].to_string()
}

pub fn run(
    estate: &Path,
    global_dir: &Path,
    tree: &Path,
    cfg: &ConsoleFollowConfig,
    site: &SiteSettings,
    host: &mut dyn ConsoleFollowHost,
    now: Option<f64>,
) -> Value {
    let now = now.unwrap_or_else(now_unix_f64);
    let where_dir = state_dir(global_dir);
    let _ = fs::create_dir_all(&where_dir);
    let lock_path = where_dir.join(LOCK_NAME);
    let Ok(_guard) = LockGuard::try_exclusive(&lock_path) else {
        return json!({"action": BUSY, "why": format!("another console follow run holds {}", lock_path.display())});
    };
    let live_opt = host.live_release(estate);
    let mut probed_repo: Option<Option<String>> = None;
    let mut probed_nodes: Option<Option<Vec<Vec<String>>>> = None;
    let (decision, why) = due_inner(
        estate,
        global_dir,
        tree,
        cfg,
        site,
        live_opt.as_deref(),
        Some(now),
        |live| {
            let has_repo = probed_repo
                .get_or_insert_with(|| host.home_repo(estate, live))
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
            if !has_repo {
                return None;
            }
            let nodes = probed_nodes.get_or_insert_with(|| host.node_browsers());
            browser_node_available(cfg, nodes.as_deref())
        },
    );
    let live = match decision {
        DueDecision::Due(rel) => rel,
        DueDecision::Backoff { fail_count, remaining_s } => {
            return json!({"action": BACKOFF, "why": why, "fail_count": fail_count, "retry_in_s": remaining_s});
        }
        DueDecision::NotDue => {
            return json!({"action": if !cfg.enabled { OFF } else { CURRENT }, "why": why});
        }
    };
    let Some(port) = site.console_port.filter(|&p| p > 0) else {
        return json!({"action": FAILED, "step": "port", "why": format!("the console's loopback port is unread ({CONSOLE_PORT_KEY})")});
    };
    let legacy = uses_legacy_python(cfg);
    let repo_opt = match probed_repo {
        Some(r) => r,
        None => host.home_repo(estate, &live),
    };
    let repo = match repo_opt {
        Some(r) => r,
        None if !legacy => String::new(),
        None => {
            return json!({"action": FAILED, "step": "repo", "why": format!("the live release {} names no home repo to ship the walker from", short12(&live))});
        }
    };
    let day = day_stamp(now);
    let log = where_dir.join(LOG_SUBDIR).join(format!("{day}-{}.log", short12(&live)));
    if let Some(p) = log.parent() { let _ = fs::create_dir_all(p); }
    // fail-open-allow: touch per-run console-follow log under .state/console-follow/logs
    let _ = OpenOptions::new().create(true).append(true).open(&log);
    let work = where_dir.join(format!("work-{}-{day}", short12(&live)));
    let _ = fs::create_dir_all(&work);
    if let Ok(rd) = fs::read_dir(&where_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p != work && p.is_dir() && e.file_name().to_str().is_some_and(|n| n.starts_with("work-")) {
                let _ = fs::remove_dir_all(&p);
            }
        }
    }
    let prev_state = load_state(&where_dir);
    let made = walks_done(&prev_state, &live).unwrap_or(0);
    let prev_fail_count = if prev_state
        .get("fail_release")
        .and_then(Value::as_str)
        .is_some_and(|r| same_release(r, &live))
    {
        prev_state.get("fail_count").and_then(Value::as_u64).unwrap_or(0)
    } else {
        0
    };
    let keep_ok = |row: &Value, count: u64| {
        save_state(&where_dir, &json!({"last": row, "walks": {"release": live, "done": count}}));
    };
    let keep_fail = |row: &Value, count: u64| {
        let fail_count = prev_fail_count.saturating_add(1);
        let wait_s = failure_backoff_s(fail_count);
        save_state(
            &where_dir,
            &json!({
                "last": row,
                "walks": {"release": live, "done": count},
                "fail_release": live,
                "fail_count": fail_count,
                "last_fail_at": now,
                "next_retry_at": now + wait_s as f64,
            }),
        );
    };
    let path = receipt_path(Some(global_dir), tree, site);
    let held = if made > 0 { links_held(&path, &live) } else { None };
    let kept = keeps_candidate(&path, &live, site);
    let same_release_browser = keeps_browser_receipt(&path, &live);
    let carry_candidate = if !legacy && !same_release_browser && !repo.is_empty() {
        passing_browser_leg(&path).and_then(|(origin, browser_obj)| {
            match host.console_surface_changed(&repo, &origin, &live) {
                Ok(false) => Some((origin, browser_obj)),
                Ok(true) | Err(_) => None,
            }
        })
    } else {
        None
    };
    let mut node_browser_skip: Option<String> = None;
    let browser = if legacy {
        let nodes = host.node_browsers();
        match browser_build(cfg, nodes.as_deref()) {
            Ok(b) => Some(b),
            Err(why) => {
                let row = json!({"at": day, "result": FAILED, "step": "browser", "release": live, "log": log.to_string_lossy(), "why": why});
                keep_fail(&row, made);
                let mut out = row;
                out["action"] = json!(FAILED);
                return out;
            }
        }
    } else if !same_release_browser && carry_candidate.is_none() && !repo.is_empty() {
        let nodes = match probed_nodes {
            Some(n) => n,
            None => host.node_browsers(),
        };
        match browser_build(cfg, nodes.as_deref()) {
            Ok(b) => Some(b),
            Err(why) => {
                node_browser_skip = Some(why);
                None
            }
        }
    } else {
        None
    };
    let use_node_browser = !legacy && browser.is_some();
    let node_bin = if use_node_browser {
        match host.fleetd_bin(estate, &live) {
            Some(bin) => Some(bin),
            None => {
                let row = json!({
                    "at": day, "result": FAILED, "step": "binary", "release": live, "log": log.to_string_lossy(),
                    "why": format!("no fleetd binary found to ship via --input for live release {}", short12(&live)),
                });
                keep_fail(&row, made);
                let mut out = row;
                out["action"] = json!(FAILED);
                return out;
            }
        }
    } else {
        None
    };
    if use_node_browser && kept.is_none() && prior_has_other_release_browser(&path, &live) {
        let at_iso = UtcTimestamp::from_unix_parts(now as i64, 0)
            .map(|t| t.format_utc_seconds())
            .unwrap_or_else(|| "1970-01-01T00:00:00Z".into());
        let pending_doc = json!({
            "findings": [],
            "detail": {
                "by": WALKER,
                "findings": [],
                "walked": {
                    "release": live,
                    "at": at_iso,
                    "browser_pending": browser.as_deref().unwrap_or("")
                }
            }
        });
        let _ = host.write_receipt(tree, &path, &pending_doc, &live, None, &repo);
    }
    let argv = if let Some(ref bin) = node_bin {
        let widths = host.walk_widths();
        node_browser_walk_argv(&repo, &live, port, held.is_none(), browser.as_deref().unwrap_or(&cfg.browser_require), &widths, bin)
    } else {
        walk_argv(&repo, &live, cfg, port, held.is_none(), browser.as_deref())
    };
    let since = fs::metadata(&log).map(|m| m.len() as usize).unwrap_or(0);
    host.walk_begin(estate, &live);
    let code = host.run_walk(&argv, &log, &work.join(ARTIFACT_DIR), &work, cfg.timeout_s);
    host.walk_end(estate, &live);
    if code != Some(0) {
        let tail = log_tail(&log, since);
        let msg = if tail.is_empty() { "no output".into() } else { tail };
        let row = json!({"at": day, "result": FAILED, "step": "walk", "release": live, "log": log.to_string_lossy(),
            "why": format!("the walk job exited {}: {msg}", code.map(|c| c.to_string()).unwrap_or_else(|| "None".into()))});
        keep_fail(&row, made);
        let mut out = row;
        out["action"] = json!(FAILED);
        return out;
    }
    let mut doc = match walked_doc(&work) {
        Ok(d) => d,
        Err(why) => {
            let row = json!({"at": day, "result": FAILED, "step": "artifacts", "release": live, "log": log.to_string_lossy(), "why": why});
            keep_fail(&row, made);
            let mut out = row;
            out["action"] = json!(FAILED);
            return out;
        }
    };
    let walked = doc.get("detail").and_then(|d| d.get("walked")).and_then(|w| w.get("release")).and_then(Value::as_str);
    if !walked.is_some_and(|w| !w.is_empty() && live.starts_with(w)) {
        let row = json!({"at": day, "result": FAILED, "step": "release", "release": live, "log": log.to_string_lossy(),
            "why": format!("the walk job's receipt names {}, not the live release {}", short12(walked.unwrap_or("no release")), short12(&live))});
        keep_fail(&row, made);
        let mut out = row;
        out["action"] = json!(FAILED);
        return out;
    }
    if let Some(h) = held.as_ref() {
        if doc.get("detail").and_then(|d| d.get("walked")).and_then(|w| w.get("links_checked")) == Some(&json!(false)) {
            doc = carry_links(doc, h);
        }
    }
    let findings_arr = doc.get("findings").and_then(Value::as_array);
    let n_findings = findings_arr.map(|a| a.len()).unwrap_or(0);
    let n_majors = findings_arr.into_iter().flatten().filter(|f| f.get("severity").and_then(Value::as_str) == Some("major")).count();
    if let Some(cand) = kept {
        let row = json!({
            "at": day, "result": WALKED, "step": Value::Null, "release": live, "receipt": Value::Null,
            "kept": path.to_string_lossy(), "log": log.to_string_lossy(), "walk": made + 1,
            "findings": n_findings, "majors": n_majors,
            "why": format!("the receipt {} stays the pinned candidate {}'s walk ({CANDIDATE_KEY})", path.display(), short12(&cand)),
        });
        keep_ok(&row, made + 1);
        let mut out = row;
        out["action"] = json!(WALKED);
        return out;
    }
    if !doc_has_browser(&doc) && same_release_browser {
        let row = json!({
            "at": day, "result": WALKED, "step": Value::Null, "release": live, "receipt": Value::Null,
            "kept": path.to_string_lossy(), "log": log.to_string_lossy(), "walk": made + 1,
            "findings": n_findings, "majors": n_majors,
            "why": format!("the receipt {} already carries a browser walk for the live release {}; HTTP-only walk did not overwrite it", path.display(), short12(&live)),
        });
        keep_ok(&row, made + 1);
        let mut out = row;
        out["action"] = json!(WALKED);
        return out;
    }
    let mut carried_from_release: Option<String> = None;
    if doc_has_browser(&doc) {
        strip_carried_from(&mut doc);
    } else if n_majors == 0 {
        if let Some((origin, browser_obj)) = carry_candidate {
            attach_carried_browser(&mut doc, browser_obj, &origin);
            carried_from_release = Some(origin);
        }
    }
    let store_dir = receipts_dir(Some(global_dir), site);
    if let Err(exc) = host.write_receipt(tree, &path, &doc, &live, store_dir.as_deref(), &repo) {
        let row = json!({
            "at": day, "result": FAILED, "step": "write", "release": live, "log": log.to_string_lossy(),
            "why": format!("the receipt {} could not be written ({exc}); set bones.goal.console_pass_file to a path outside the sealed release tree", path.display()),
        });
        keep_fail(&row, made);
        let mut out = row;
        out["action"] = json!(FAILED);
        return out;
    }
    let mut row = json!({
        "at": day, "result": WALKED, "step": Value::Null, "release": live, "receipt": path.to_string_lossy(),
        "log": log.to_string_lossy(), "walk": made + 1, "findings": n_findings, "majors": n_majors,
    });
    if let Some(origin) = carried_from_release {
        row["carried_from"] = json!(origin);
    }
    if use_node_browser {
        row["browser"] = json!(browser.as_deref().unwrap_or(""));
    } else if let Some(why) = node_browser_skip {
        row["browser_walk_skipped"] = json!(why);
    }
    keep_ok(&row, made + 1);
    let mut out = row;
    out["action"] = json!(WALKED);
    out
}

#[allow(clippy::too_many_arguments)]
fn status_lines_with_probe(
    estate: &Path,
    global_dir: &Path,
    tree: &Path,
    cfg: &ConsoleFollowConfig,
    site: &SiteSettings,
    live: Option<&str>,
    now: Option<f64>,
    probe_browser: impl FnOnce(&str) -> Option<String>,
) -> (Vec<String>, Value) {
    let (decision, why) = due_inner(estate, global_dir, tree, cfg, site, live, now, probe_browser);
    let path = receipt_path(Some(global_dir), tree, site);
    let action = match decision {
        DueDecision::Due(_) => DUE,
        DueDecision::Backoff { .. } => BACKOFF,
        DueDecision::NotDue => CURRENT,
    };
    let mut lines = vec![
        format!(
            "fab console follow: live {}; receipt {} names {}",
            short12(live.unwrap_or("none")),
            path.display(),
            short12(walked_release(&path).as_deref().unwrap_or("no release"))
        ),
        format!("fab console follow: next: {action} — {why}"),
    ];
    if let Some(last) = load_state(&state_dir(global_dir)).get("last").and_then(Value::as_object) {
        let step = last.get("step").and_then(Value::as_str).map(|s| format!(" at {s}")).unwrap_or_default();
        let lwhy: String = last.get("why").and_then(Value::as_str).unwrap_or("").chars().take(200).collect();
        lines.push(format!(
            "fab console follow: last run {}: {} {}{} — {lwhy}",
            last.get("at").and_then(Value::as_str).unwrap_or("?"),
            short12(last.get("release").and_then(Value::as_str).unwrap_or("?")),
            last.get("result").and_then(Value::as_str).unwrap_or("?"),
            step,
        ));
    }
    (lines, json!({"action": action, "why": why}))
}

pub fn status_lines(
    estate: &Path,
    global_dir: &Path,
    tree: &Path,
    cfg: &ConsoleFollowConfig,
    site: &SiteSettings,
    live: Option<&str>,
    now: Option<f64>,
) -> (Vec<String>, Value) {
    status_lines_with_probe(estate, global_dir, tree, cfg, site, live, now, |_| None)
}

/// CLI dispatch matching gen3 `fabd/consolefollow.py` `cmd_follow`:
/// `[] | ["status"]` -> rc 0, `["run"] | ["run", "--timer"]` -> rc 0/1, anything else -> rc 2.
#[allow(clippy::too_many_arguments)]
pub fn cmd_follow(
    args: &[String],
    estate: &Path,
    global_dir: &Path,
    tree: &Path,
    cfg: &ConsoleFollowConfig,
    site: &SiteSettings,
    host: &mut dyn ConsoleFollowHost,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        [] | ["status"] => {
            let live = host.live_release(estate);
            let (lines, _) = status_lines_with_probe(
                estate,
                global_dir,
                tree,
                cfg,
                site,
                live.as_deref(),
                None,
                |l| {
                    let has_repo = host.home_repo(estate, l).as_deref().is_some_and(|s| !s.trim().is_empty());
                    if !has_repo {
                        return None;
                    }
                    let nodes = host.node_browsers();
                    browser_node_available(cfg, nodes.as_deref())
                },
            );
            for line in lines {
                let _ = writeln!(out, "{line}");
            }
            0
        }
        ["run"] | ["run", "--timer"] => {
            let facts = run(estate, global_dir, tree, cfg, site, host, None);
            let action = facts.get("action").and_then(Value::as_str).unwrap_or(FAILED);
            if action == WALKED {
                let release = facts.get("release").and_then(Value::as_str).unwrap_or("");
                let walk = facts.get("walk").and_then(Value::as_u64).unwrap_or(0);
                let findings = facts.get("findings").and_then(Value::as_u64).unwrap_or(0);
                let majors = facts.get("majors").and_then(Value::as_u64).unwrap_or(0);
                let tail = match facts.get("receipt").and_then(Value::as_str) {
                    Some(r) => format!("wrote {r}"),
                    None => facts.get("why").and_then(Value::as_str).unwrap_or("").to_string(),
                };
                let _ = writeln!(
                    out,
                    "fab console follow: walked {} (walk {walk}), {findings} findings, {majors} majors open; {tail}",
                    short12(release)
                );
                return 0;
            }
            let why = facts.get("why").and_then(Value::as_str).unwrap_or("");
            if action == CURRENT || action == OFF || action == BACKOFF {
                let _ = writeln!(out, "fab console follow: {action} \u{2014} {why}");
                return 0;
            }
            let _ = writeln!(err, "fab console follow: {action} \u{2014} {why}");
            1
        }
        _ => {
            let _ = writeln!(err, "{USAGE}");
            2
        }
    }
}

#[cfg(test)]
mod prod_panic_audit_tests {
    use super::*;

    #[test]
    fn prod_panic_audit_short12_handles_multibyte_utf8() {
        let s = format!("a{}", "é".repeat(8));
        let cut = short12(&s);
        assert!(cut.len() <= 12);
        assert!(s.starts_with(cut));
    }
}
