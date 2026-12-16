//! Rust-only standing scoreboard follower (`fabd/scoreboardfollow.py`): dispatches a detached,
//! bounded 1-round scoreboard plus 11-verb live smoke check on a release flip, validates and
//! atomically publishes `scoreboard.json`, and runs the regression ratchet with confirming reruns,
//! 3-run hysteresis, and 24h storm cooldown. All errors fail open.

use fleetd_infra::fs::configwrite::expand_path;
use fleetd_infra::fs::{open_no_follow, read_regular, replace_atomic, LockGuard, ReplaceOptions};
use fleetd_infra::json::encode_compact_sorted;
use fleetd_infra::proc::spawn_new_session;
use fleetd_infra::time::UtcTimestamp;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub const CORPUS_PATH_KEY: &str = "scoreboard.corpus_path";
pub const AUTORUN_TIMEOUT_KEY: &str = "scoreboard.autorun_timeout_s";
pub const SMOKE_WARMING_TIMEOUT_KEY: &str = "scoreboard.smoke_warming_timeout_s";
pub const SMOKE_PREMISE_ID_KEY: &str = "scoreboard.smoke_premise_id";
pub const SMOKE_KEY_FILE_KEY: &str = "scoreboard.smoke_key_file";
pub const SMOKE_RESTART_WINDOW_KEY: &str = "scoreboard.smoke_restart_window_s";
pub const RATCHET_CONFIRM_RUNS_KEY: &str = "scoreboard.ratchet_confirm_runs";
pub const SEAT_UNKNOWN_MAX_SHARE_KEY: &str = "scoreboard.seat_unknown_max_share";

pub const CORPUS_DEFAULT: &str = "{global}/artifacts/fleet/rust-only/corpus.tar";
pub const DEFAULT_TIMEOUT_S: u64 = 900;
/// One smoke call's backstop above fleetc's 60s cliCallTimeout (`a6fbb0643c`).
pub const LIVE_SMOKE_TIMEOUT_S: u64 = 65;
pub const LIVE_SMOKE_WARMING_TIMEOUT_S: f64 = 180.0;
pub const LIVE_SMOKE_WARMING_BACKOFF_INITIAL_S: f64 = 1.0;
pub const LIVE_SMOKE_WARMING_BACKOFF_MAX_S: f64 = 5.0;
pub const LIVE_SMOKE_RESTART_WINDOW_S: f64 = 300.0;
pub const DEFAULT_SMOKE_PREMISE_ID: &str = "a2a-comms-vision-taxonomy";
pub const DEFAULT_SEAT_UNKNOWN_MAX_SHARE: f64 = 0.5;
pub const ALERT_TIMEOUT_S: u64 = 15;
pub const RATCHET_CHAT_ROOM: &str = "fleet-rebuild";
pub const SYSTEMD_LAUNCH_TIMEOUT_S: u64 = 15;
pub const INSTRUMENT_FAULT: &str = "instrument_fault";
pub const STALE_VENDOR_METER: &str = "stale_vendor_meter";
pub const UNMEASURED: &str = "unmeasured";
pub const RATCHET_HISTORY_LIMIT: usize = 10;
pub const RATCHET_HYSTERESIS_RUNS: usize = 3;
pub const RATCHET_STORM_COOLDOWN_S: f64 = 86_400.0;
pub const RATCHET_CONFIRM_RUNS: usize = 2;

pub const DEFAULT_SMOKE_KEY_NAMES: &[&str] = &[
    "fleet-scoreboard.service.json",
    "fab-release-follow.service.json",
    "read-only.json",
    "observer.json",
    "scoreboard.json",
];

pub const SCOREBOARD_REL: &str = "artifacts/fleet/rust-only/scoreboard.json";
/// This crate's `fabd-scoreboard-follow` binary (src/bin), the program `worker_argv` launches.
pub const WORKER_BIN: &str = "fabd-scoreboard-follow";
pub const STATE_SUBDIR: &str = ".state/scoreboard-follow";
pub const RELEASE_FOLLOW_STATE_SUBDIR: &str = ".state/release-follow";
pub const LOCK_NAME: &str = "run.lock";
pub const LIVE_SMOKE_NAME: &str = "live-smoke.json";
pub const RATCHET_STATE_NAME: &str = "ratchet-state.json";
pub const OUT_DIR: &str = "out";
pub const UNIT_PREFIX: &str = "fleet-scoreboard-follow-";
pub const PREMISE_ID_TOKEN: &str = "<premise_id>";

pub const PUBLISHED: &str = "published";
pub const DISPATCHED: &str = "dispatched";
pub const NOOP: &str = "noop";
pub const SKIPPED: &str = "skipped";
pub const BUSY: &str = "busy";
pub const FAILED: &str = "failed";
pub const UNCONFIRMED: &str = "unconfirmed";

pub const DROP_CONFIRMED: &str = "confirmed";
pub const DROP_SUSPECT: &str = "suspect";
pub const DROP_UNAVAILABLE: &str = "unavailable";

const NATIVE_PILOTS_KEY: &str = "seats.native_pilots";
const NATIVE_OPS_KEY: &str = "fleetd.rust_native_ops";
const NATIVE_EVENTS_KEY: &str = "fleetd.rust_native_hook_events";
const NATIVE_WRITE_KEY: &str = "fleetd.rust_write_families";
const NATIVE_OPS_PILOTS_KEY: &str = "fleetd.rust_native_ops_pilots";

const RED_VERTEX_STATUSES: &[&str] = &["differing", "refused", "failed", "red"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckUnknown {
    Disabled,
    AllLines,
    HeaderOnly,
    SeatState,
}

#[derive(Clone, Copy, Debug)]
pub struct SmokeVerbSpec {
    pub name: &'static str,
    pub tool: &'static str,
    pub args: &'static [&'static str],
    pub check_unknown: CheckUnknown,
}

pub const LIVE_SMOKE_VERBS: &[SmokeVerbSpec] = &[
    SmokeVerbSpec {
        name: "store_get_hook_doorbell",
        tool: "fleet",
        args: &["store", "get", "hook:doorbell"],
        check_unknown: CheckUnknown::Disabled,
    },
    SmokeVerbSpec {
        name: "store_list",
        tool: "fleet",
        args: &["store", "list"],
        check_unknown: CheckUnknown::Disabled,
    },
    SmokeVerbSpec {
        name: "chat_rooms",
        tool: "fleet",
        args: &["chat", "rooms"],
        check_unknown: CheckUnknown::Disabled,
    },
    SmokeVerbSpec {
        name: "q_lanes",
        tool: "fleet",
        args: &["q", "lanes"],
        check_unknown: CheckUnknown::AllLines,
    },
    SmokeVerbSpec {
        name: "capacity_board",
        tool: "fleet",
        args: &["capacity", "board"],
        check_unknown: CheckUnknown::HeaderOnly,
    },
    SmokeVerbSpec {
        name: "fab_work_list",
        tool: "fab",
        args: &["work", "list"],
        check_unknown: CheckUnknown::HeaderOnly,
    },
    SmokeVerbSpec {
        name: "fab_task_list",
        tool: "fab",
        args: &["task", "list"],
        check_unknown: CheckUnknown::Disabled,
    },
    SmokeVerbSpec {
        name: "seat_list",
        tool: "fleet",
        args: &["seat", "list"],
        check_unknown: CheckUnknown::SeatState,
    },
    SmokeVerbSpec {
        name: "chat_seats",
        tool: "fleet",
        args: &["chat", "seats"],
        check_unknown: CheckUnknown::SeatState,
    },
    SmokeVerbSpec {
        name: "notify_push_dry_run",
        tool: "fleet",
        args: &["notify", "push", "--dry-run", "--kind", "milestone"],
        check_unknown: CheckUnknown::Disabled,
    },
    SmokeVerbSpec {
        name: "store_get_premise",
        tool: "fleet",
        args: &["store", "get", PREMISE_ID_TOKEN],
        check_unknown: CheckUnknown::Disabled,
    },
];

#[derive(Clone, Debug, PartialEq)]
pub struct ScoreboardSettings {
    pub corpus_path: String,
    pub autorun_timeout_s: u64,
    pub smoke_warming_timeout_s: f64,
    pub smoke_premise_id: String,
    pub smoke_key_file: String,
    pub smoke_restart_window_s: f64,
    pub ratchet_confirm_runs: usize,
    pub seat_unknown_max_share: f64,
}

impl Default for ScoreboardSettings {
    fn default() -> Self {
        Self {
            corpus_path: CORPUS_DEFAULT.to_string(),
            autorun_timeout_s: DEFAULT_TIMEOUT_S,
            smoke_warming_timeout_s: LIVE_SMOKE_WARMING_TIMEOUT_S,
            smoke_premise_id: String::new(),
            smoke_key_file: String::new(),
            smoke_restart_window_s: LIVE_SMOKE_RESTART_WINDOW_S,
            ratchet_confirm_runs: RATCHET_CONFIRM_RUNS,
            seat_unknown_max_share: DEFAULT_SEAT_UNKNOWN_MAX_SHARE,
        }
    }
}

pub fn settings(overrides: Option<&BTreeMap<String, Value>>) -> ScoreboardSettings {
    let mut cfg = ScoreboardSettings::default();
    let Some(map) = overrides else {
        return cfg;
    };
    if let Some(s) = map.get(CORPUS_PATH_KEY).and_then(Value::as_str) {
        if !s.trim().is_empty() {
            cfg.corpus_path = s.to_string();
        }
    }
    if let Some(v) = map.get(AUTORUN_TIMEOUT_KEY).and_then(value_as_u64) {
        cfg.autorun_timeout_s = v;
    }
    if let Some(v) = map.get(SMOKE_WARMING_TIMEOUT_KEY).and_then(value_as_f64) {
        cfg.smoke_warming_timeout_s = v;
    }
    if let Some(s) = map.get(SMOKE_PREMISE_ID_KEY).and_then(Value::as_str) {
        cfg.smoke_premise_id = s.to_string();
    }
    if let Some(s) = map.get(SMOKE_KEY_FILE_KEY).and_then(Value::as_str) {
        cfg.smoke_key_file = s.to_string();
    }
    if let Some(v) = map.get(SMOKE_RESTART_WINDOW_KEY).and_then(value_as_f64) {
        cfg.smoke_restart_window_s = v;
    }
    if let Some(v) = map.get(RATCHET_CONFIRM_RUNS_KEY).and_then(value_as_u64) {
        cfg.ratchet_confirm_runs = (v as usize).max(1);
    }
    if let Some(v) = map.get(SEAT_UNKNOWN_MAX_SHARE_KEY).and_then(value_as_f64) {
        cfg.seat_unknown_max_share = v;
    }
    cfg
}

fn value_as_u64(v: &Value) -> Option<u64> {
    if v.is_boolean() {
        return None;
    }
    v.as_u64()
        .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

fn value_as_f64(v: &Value) -> Option<f64> {
    if v.is_boolean() {
        return None;
    }
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
}

fn now_unix_s() -> f64 {
    UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)
}

fn sha_prefix(sha: &str) -> &str {
    &sha[..sha.len().min(12)]
}

pub fn expand_fleet_path(raw: &str, global_dir: Option<&Path>) -> PathBuf {
    let global_str = global_dir
        .and_then(Path::to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("-");
    let fleet_str = global_dir
        .and_then(Path::parent)
        .and_then(Path::to_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("-");
    let expanded = raw
        .replace("{global}", global_str)
        .replace("{fleet}", fleet_str);
    expand_path(&expanded, None)
}

pub fn scoreboard_path(global_dir: &Path) -> PathBuf {
    global_dir.join(SCOREBOARD_REL)
}

pub fn live_smoke_path(global_dir: &Path) -> PathBuf {
    global_dir.join(STATE_SUBDIR).join(LIVE_SMOKE_NAME)
}

pub fn ratchet_state_path(global_dir: &Path) -> PathBuf {
    global_dir.join(STATE_SUBDIR).join(RATCHET_STATE_NAME)
}

pub fn corpus_path(global_dir: &Path, read: Option<&BTreeMap<String, Value>>) -> PathBuf {
    let cfg = settings(read);
    let raw = if cfg.corpus_path.trim().is_empty() {
        CORPUS_DEFAULT
    } else {
        cfg.corpus_path.as_str()
    };
    expand_fleet_path(raw, Some(global_dir))
}

fn read_json_object(path: &Path) -> Option<Map<String, Value>> {
    let bytes = read_regular(path).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    val.as_object().cloned()
}

pub fn current_main_sha(path: &Path) -> Option<String> {
    let obj = read_json_object(path)?;
    obj.get("main_sha")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NeedsRunDecision {
    pub should_run: bool,
    pub status: String,
    pub reason: String,
    pub corpus: Option<PathBuf>,
    pub scoreboard_file: PathBuf,
}

pub fn needs_run(
    global_dir: &Path,
    new_sha: &str,
    read: Option<&BTreeMap<String, Value>>,
) -> NeedsRunDecision {
    let sb_file = scoreboard_path(global_dir);
    if new_sha.trim().is_empty() {
        return NeedsRunDecision {
            should_run: false,
            status: SKIPPED.to_string(),
            reason: "no target main_sha provided (fail-open)".to_string(),
            corpus: None,
            scoreboard_file: sb_file,
        };
    }
    let cur = current_main_sha(&sb_file);
    if cur.as_deref() == Some(new_sha) {
        return NeedsRunDecision {
            should_run: false,
            status: NOOP.to_string(),
            reason: format!("scoreboard already at {}", sha_prefix(new_sha)),
            corpus: None,
            scoreboard_file: sb_file,
        };
    }
    let corpus = corpus_path(global_dir, read);
    if !corpus.is_file() {
        return NeedsRunDecision {
            should_run: false,
            status: SKIPPED.to_string(),
            reason: format!("corpus tar missing at {} (fail-open)", corpus.display()),
            corpus: None,
            scoreboard_file: sb_file,
        };
    }
    let cur_short = cur.as_deref().map(sha_prefix).unwrap_or("none");
    NeedsRunDecision {
        should_run: true,
        status: "due".to_string(),
        reason: format!("scoreboard at {cur_short} != {}", sha_prefix(new_sha)),
        corpus: Some(corpus),
        scoreboard_file: sb_file,
    }
}

fn setting_words(map: &BTreeMap<String, Value>, key: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Some(items) = map.get(key).and_then(Value::as_array) else {
        return out;
    };
    for item in items {
        let word = match item {
            Value::String(s) => s.trim().to_string(),
            Value::Null => String::new(),
            other => other.to_string().trim().to_string(),
        };
        if !word.is_empty() && word != "none" && !out.contains(&word) {
            out.push(word);
        }
    }
    out
}

/// Resolve the live native route (exact `fleetd/seats/nativeroute.py` semantics),
/// or `None` when it routes nothing or settings do not supply ops + pilots.
pub fn live_native_route(read: Option<&BTreeMap<String, Value>>) -> Option<Value> {
    let map = read?;
    let pilots = setting_words(map, NATIVE_PILOTS_KEY);
    let ops = setting_words(map, NATIVE_OPS_KEY);
    let events = setting_words(map, NATIVE_EVENTS_KEY);
    let write = setting_words(map, NATIVE_WRITE_KEY);
    let raw_ops_pilots = setting_words(map, NATIVE_OPS_PILOTS_KEY);
    if ops.is_empty() || pilots.is_empty() {
        return None;
    }
    let mut ops_pilots: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for entry in raw_ops_pilots {
        let Some((op_raw, seats_csv)) = entry.split_once('=') else {
            continue;
        };
        let op = op_raw.trim();
        if op.is_empty() {
            continue;
        }
        let seats = ops_pilots.entry(op.to_string()).or_default();
        for seat_raw in seats_csv.split(',') {
            let seat = seat_raw.trim();
            if !seat.is_empty() && seat != "none" && !seats.iter().any(|s| s == seat) {
                seats.push(seat.to_string());
            }
        }
    }
    ops_pilots.retain(|_, seats| !seats.is_empty());

    let mut route = Map::new();
    route.insert(
        "pilots".to_string(),
        if pilots.iter().any(|p| p == "*") {
            Value::String("*".to_string())
        } else {
            json!(pilots)
        },
    );
    route.insert("ops".to_string(), json!(ops));
    route.insert("events".to_string(), json!(events));
    if !write.is_empty() {
        route.insert("write".to_string(), json!(write));
    }
    if !ops_pilots.is_empty() {
        route.insert("ops_pilots".to_string(), json!(ops_pilots));
    }
    Some(Value::Object(route))
}

fn shlex_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    let safe = s.bytes().all(|b| {
        b.is_ascii_alphanumeric() || matches!(b, b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-')
    });
    if safe {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }
}

fn pretty_sorted_json(v: &Value) -> serde_json::Result<String> {
    let mut sorted = v.clone();
    sorted.sort_all_objects();
    serde_json::to_string_pretty(&sorted)
}

pub fn fab_argv(
    repo: Option<&Path>,
    new_sha: &str,
    corpus_file: &Path,
    cores: u32,
    out_dir: &str,
    native_route: Option<&Value>,
) -> Vec<String> {
    let real_corpus = fs::canonicalize(corpus_file).unwrap_or_else(|_| corpus_file.to_path_buf());
    let corpus_name = real_corpus
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("corpus.tar");
    let q_out = shlex_quote(out_dir);
    let q_corpus = shlex_quote(corpus_name);
    let mut script = format!(
        "scripts/build-fleetd-rs.sh --binary \"$PWD/\"{q_out}/fleetd-rs && \
         python3 staging/accel_stack.py \"$FAB_INPUT_DIR/\"{q_corpus} \"$PWD/\"{q_out}/fleetd-rs \"$PWD/\"{q_out} \
         --modes rust-alone --standing --standing-max-rounds 1"
    );
    if let Some(route) = native_route {
        let encoded = encode_compact_sorted(route).unwrap_or_else(|_| "{}".to_string());
        script.push_str(&format!(" --native-route {}", shlex_quote(&encoded)));
    }
    let mut argv = vec!["fab".to_string(), "run".to_string()];
    if let Some(r) = repo.and_then(Path::to_str).filter(|s| !s.is_empty()) {
        argv.push("--repo".to_string());
        argv.push(r.to_string());
    }
    argv.extend([
        "--ref".to_string(),
        new_sha.to_string(),
        "--isolated-home".to_string(),
        "--cores".to_string(),
        cores.to_string(),
        "--input".to_string(),
        real_corpus.display().to_string(),
        "--artifact".to_string(),
        out_dir.to_string(),
        "--".to_string(),
        "sh".to_string(),
        "-eu".to_string(),
        "-c".to_string(),
        script,
    ]);
    argv
}

pub fn find_artifact_scoreboard(artifact_root: &Path, out_dir: &str) -> Result<PathBuf, String> {
    let mut candidates = Vec::new();
    let direct = artifact_root
        .join(out_dir)
        .join("rust-alone")
        .join("scoreboard.json");
    if direct.is_file() {
        candidates.push(direct);
    }
    if artifact_root.is_dir() {
        if let Ok(entries) = fs::read_dir(artifact_root) {
            let mut names: Vec<PathBuf> = entries
                .filter_map(Result::ok)
                .map(|e| e.path())
                .collect();
            names.sort();
            for entry in names {
                let path = entry.join(out_dir).join("rust-alone").join("scoreboard.json");
                if path.is_file() {
                    candidates.push(path);
                }
            }
        }
    }
    if candidates.len() != 1 {
        return Err(format!(
            "expected 1 scoreboard.json artifact, found {}",
            candidates.len()
        ));
    }
    Ok(candidates.remove(0))
}

pub fn scoreboard_problem(doc: &Value, expected_sha: &str) -> Option<String> {
    let Some(obj) = doc.as_object() else {
        return Some("scoreboard document is not a JSON object".to_string());
    };
    let got_sha = obj.get("main_sha").and_then(Value::as_str);
    if got_sha != Some(expected_sha) {
        return Some(format!(
            "scoreboard main_sha {:?} != expected {:?}",
            got_sha, expected_sha
        ));
    }
    let needle = format!("main={}", sha_prefix(expected_sha));
    match obj.get("summary_line").and_then(Value::as_str) {
        Some(summary) if summary.contains(&needle) => None,
        _ => Some(format!("scoreboard summary_line missing {:?}", needle)),
    }
}

pub fn publish_scoreboard(doc: &Value, sb_file: &Path, expected_sha: &str) -> io::Result<PathBuf> {
    if let Some(problem) = scoreboard_problem(doc, expected_sha) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, problem));
    }
    if let Some(parent) = sb_file.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut rendered = pretty_sorted_json(doc)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    rendered.push('\n');
    replace_atomic(sb_file, rendered.as_bytes(), ReplaceOptions { mode: 0o644 })
        .map_err(|e| io::Error::other(e.to_string()))?;
    Ok(sb_file.to_path_buf())
}

fn log_line(log_path: Option<&Path>, message: &str) {
    let Some(path) = log_path else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut fh) = open_no_follow(path, OpenOptions::new().create(true).append(true), false) {
        let _ = writeln!(fh, "fab scoreboard follow: {message}");
    }
}

pub fn resolve_smoke_key_file(
    global_dir: Option<&Path>,
    key_file: Option<&str>,
    read: Option<&BTreeMap<String, Value>>,
    environ: Option<&BTreeMap<String, String>>,
) -> Option<PathBuf> {
    if let Some(k) = key_file.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(expand_fleet_path(k, global_dir));
    }
    let configured = settings(read).smoke_key_file;
    if !configured.trim().is_empty() {
        return Some(expand_fleet_path(configured.trim(), global_dir));
    }
    let from_env = match environ {
        Some(env) => env.get("FLEETD_KEY_FILE").cloned(),
        None => std::env::var("FLEETD_KEY_FILE").ok(),
    };
    if let Some(v) = from_env.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        return Some(expand_path(v, None));
    }
    if let Some(g) = global_dir {
        let keys_dir = g.join("keys");
        for name in DEFAULT_SMOKE_KEY_NAMES {
            let candidate = keys_dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

fn which_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub fn resolve_cli_bin(name: &str, global_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(g) = global_dir {
        let front_bin = g
            .join("artifacts")
            .join("fleet")
            .join("front")
            .join("entry-points")
            .join(name);
        if is_executable_file(&front_bin) {
            return Some(front_bin);
        }
    }
    which_in_path(name)
}

pub fn resolve_fleet_bin(global_dir: Option<&Path>) -> Option<PathBuf> {
    resolve_cli_bin("fleet", global_dir)
}

pub fn resolve_fab_bin(global_dir: Option<&Path>, fleet_bin: Option<&Path>) -> Option<PathBuf> {
    if let Some(fb) = fleet_bin {
        if let Some(parent) = fb.parent() {
            let sibling = parent.join("fab");
            if is_executable_file(&sibling) || !fb.exists() {
                return Some(sibling);
            }
        }
    }
    resolve_cli_bin("fab", global_dir)
}

pub fn is_instrument_fault(
    rc: Option<i32>,
    stdout: &str,
    stderr: &str,
    binary_not_found: bool,
) -> Option<&'static str> {
    if binary_not_found {
        return Some("binary_not_found");
    }
    if rc == Some(127) {
        return Some("command_not_found");
    }
    let combined = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    if combined.contains("no seat key") {
        return Some("no_seat_key");
    }
    if combined.contains("command not found") {
        return Some("command_not_found");
    }
    None
}

/// Parse `fleet seat list` (`<seat>  <harness> <State> ...`) and `fleet chat seats`
/// (`  <icon> <seat> [...]` + indented `state: <State> ...`) rows (`ea4ae63891`, `a9f8e66946`).
pub fn seat_states(stdout: &str) -> (Option<String>, Vec<(String, String)>) {
    let mut seats = Vec::new();
    let mut pending_name: Option<String> = None;
    for line in stdout.lines() {
        if line.trim_start().to_ascii_lowercase().starts_with("unread:") {
            return (Some(line.trim().to_string()), seats);
        }
        if let Some(state) = parse_roster_state_line(line) {
            seats.push((pending_name.take().unwrap_or_else(|| "?".to_string()), state));
            continue;
        }
        if let Some(name) = parse_roster_seat_line(line) {
            pending_name = Some(name);
            continue;
        }
        if let Some((name, state)) = parse_seat_list_row(line) {
            seats.push((name, state));
        }
    }
    (None, seats)
}

fn parse_roster_state_line(line: &str) -> Option<String> {
    let first = line.chars().next()?;
    if !first.is_whitespace() {
        return None;
    }
    let rest = line.trim_start().strip_prefix("state:")?;
    let next = rest.chars().next()?;
    if !next.is_whitespace() {
        return None;
    }
    rest.split_whitespace().next().map(ToString::to_string)
}

fn parse_roster_seat_line(line: &str) -> Option<String> {
    let first = line.chars().next()?;
    if !first.is_whitespace() {
        return None;
    }
    let mut parts = line.split_whitespace();
    let _icon = parts.next()?;
    let seat = parts.next()?;
    let bracket = parts.next()?;
    if bracket.starts_with('[') {
        Some(seat.to_string())
    } else {
        None
    }
}

fn parse_seat_list_row(line: &str) -> Option<(String, String)> {
    let first = line.chars().next()?;
    if first.is_whitespace() {
        return None;
    }
    let ws_idx = line.find(char::is_whitespace)?;
    let seat = &line[..ws_idx];
    let after_seat = &line[ws_idx..];
    let ws_count = after_seat.chars().take_while(|c| c.is_whitespace()).count();
    if ws_count < 2 {
        return None;
    }
    let mut rest = after_seat.split_whitespace();
    let _harness = rest.next()?;
    let state = rest.next()?;
    Some((seat.to_string(), state.to_string()))
}

pub fn seat_state_answer(stdout: &str, max_share: f64) -> (Option<&'static str>, String) {
    let (unread, seats) = seat_states(stdout);
    if let Some(u) = unread {
        return (Some("stdout_unread"), u);
    }
    if seats.is_empty() {
        let first = stdout
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("(empty)");
        return (Some("stdout_no_seat_state"), first.to_string());
    }
    let unknown: Vec<&str> = seats
        .iter()
        .filter(|(_, st)| st.eq_ignore_ascii_case("unknown"))
        .map(|(s, _)| s.as_str())
        .collect();
    if unknown.is_empty() {
        return (None, String::new());
    }
    let said = format!(
        "{} of {} seats read Unknown: {}",
        unknown.len(),
        seats.len(),
        unknown.join(", ")
    );
    if (unknown.len() as f64) / (seats.len() as f64) > max_share {
        (Some("stdout_unknown"), format!("{said} (share over {max_share})"))
    } else {
        (None, said)
    }
}

pub fn stdout_red_reason(stdout: &str, check_unknown: CheckUnknown) -> (Option<&'static str>, String) {
    if check_unknown == CheckUnknown::SeatState {
        let (reason, detail) = seat_state_answer(stdout, DEFAULT_SEAT_UNKNOWN_MAX_SHARE);
        return if reason.is_some() {
            (reason, detail)
        } else {
            (None, String::new())
        };
    }
    let mut saw_header = false;
    let mut stale_vendor_line = String::new();
    let mut sessionless = false;
    for line in stdout.lines() {
        if line.trim_start().to_ascii_lowercase().starts_with("unread:") {
            return (Some("stdout_unread"), line.trim().to_string());
        }
        if line.trim().is_empty() {
            continue;
        }
        let is_header = !saw_header;
        saw_header = true;
        let low = line.to_ascii_lowercase();
        if low.contains("no live session of") {
            sessionless = true;
            continue;
        }
        if sessionless {
            if line.chars().next().is_some_and(char::is_whitespace) {
                continue;
            }
            sessionless = false;
        }
        let check_line = check_unknown == CheckUnknown::AllLines
            || (check_unknown == CheckUnknown::HeaderOnly && is_header);
        if check_line && line.contains("UNKNOWN") {
            if low.contains("vendor meter") {
                if stale_vendor_line.is_empty() {
                    stale_vendor_line = line.trim().to_string();
                }
                continue;
            }
            return (Some("stdout_unknown"), line.trim().to_string());
        }
    }
    if !stale_vendor_line.is_empty() {
        return (Some(STALE_VENDOR_METER), stale_vendor_line);
    }
    (None, String::new())
}

pub fn parse_premise_id_from_store_list(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        let Some(after_dash) = trimmed.strip_prefix('-') else {
            continue;
        };
        if !after_dash.chars().next().is_some_and(char::is_whitespace) {
            continue;
        }
        let after_ws = after_dash.trim_start();
        let tok_len = after_ws
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'/' | b'-'))
            .count();
        if tok_len == 0 {
            continue;
        }
        let candidate = &after_ws[..tok_len];
        let rest = &after_ws[tok_len..];
        let valid_tail = rest.trim().is_empty()
            || (rest.chars().next().is_some_and(char::is_whitespace)
                && rest.trim_start().starts_with('['));
        if valid_tail && candidate != "hook:doorbell" {
            return Some(candidate.to_string());
        }
    }
    None
}

pub fn discover_premise_id(
    explicit: Option<&str>,
    store_list_stdout: &str,
    read: Option<&BTreeMap<String, Value>>,
) -> String {
    if let Some(e) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return e.to_string();
    }
    let configured = settings(read).smoke_premise_id;
    if !configured.trim().is_empty() {
        return configured.trim().to_string();
    }
    if let Some(parsed) = parse_premise_id_from_store_list(store_list_stdout) {
        return parsed;
    }
    DEFAULT_SMOKE_PREMISE_ID.to_string()
}

pub fn front_phase_time(global_dir: &Path, now: Option<f64>) -> Option<f64> {
    let record = read_json_object(&global_dir.join("fleetd-front").join("serve-phase.json"))?;
    if record.get("phase").and_then(Value::as_str) != Some("ready") {
        return Some(now.unwrap_or_else(now_unix_s));
    }
    record.get("since").and_then(value_as_f64)
}

fn env_value(environ: Option<&BTreeMap<String, String>>, key: &str) -> Option<String> {
    match environ {
        Some(env) => env.get(key).cloned(),
        None => std::env::var(key).ok(),
    }
}

/// gen3 `fleetd/fleethome.py` `resolve`: the fleet home the environment names (`fleetd_infra::fabhome::named`), user-expanded
/// and absolute, else `<HOME>/.fleet`.
pub fn fleet_home(environ: Option<&BTreeMap<String, String>>) -> Option<PathBuf> {
    let env = |k: &str| env_value(environ, k);
    let named = fleetd_infra::fabhome::named(&env);
    let home = env_value(environ, "HOME");
    if !named.is_empty() {
        let cwd = std::env::current_dir().ok();
        return Some(fleetd_infra::fabhome::absolute(&named, home.as_deref().filter(|h| !h.is_empty()), cwd.as_deref()));
    }
    home.map(|h| PathBuf::from(h).join(".fleet"))
}

/// The fab home the environment names (`fleetd_infra::fabhome`, the one rule every reader shares).
pub fn fab_home(environ: Option<&BTreeMap<String, String>>) -> Option<PathBuf> {
    fleetd_infra::fabhome::fab_home_in(&|k| env_value(environ, k))
}

/// gen3 `fabd/releasefollow.py` `fleet_global`: `<fleet home>/_global`.
pub fn fleet_global(environ: Option<&BTreeMap<String, String>>) -> Option<PathBuf> {
    fleet_home(environ).map(|h| h.join("_global"))
}

/// The release follower's own state dir (gen3 `fabd/releasefollow.py` `state_dir()`): under the FAB home's `_global`,
/// never the fleet home this worker's global_dir names (gen3 ffc8e54a36, 12-01 review: on the hub only
/// `~/.fab/_global/.state/release-follow/state.json` exists).
pub fn release_follow_state_dir(environ: Option<&BTreeMap<String, String>>) -> Option<PathBuf> {
    fab_home(environ).map(|h| h.join("_global").join(RELEASE_FOLLOW_STATE_SUBDIR))
}

/// gen3 `_front_restart_time` (scoreboardfollow.py:568-587): the later of the release follower's `deployed_at`
/// (`releasefollow.load_state(releasefollow.state_dir())`, the FAB home) and the front's own READY time.
pub fn front_restart_time(
    global_dir: Option<&Path>,
    now: Option<f64>,
    environ: Option<&BTreeMap<String, String>>,
) -> Option<f64> {
    let mut times = Vec::new();
    // load_state raises ValueError on a record that is not a {tried: {...}} object: no deployed_at then.
    let deployed_at = release_follow_state_dir(environ)
        .and_then(|dir| read_json_object(&dir.join("state.json")))
        .filter(|obj| obj.get("tried").is_some_and(Value::is_object))
        .and_then(|obj| obj.get("deployed_at").and_then(Value::as_f64));
    if let Some(at) = deployed_at {
        times.push(at);
    }
    if let Some(phase) = global_dir.and_then(|g| front_phase_time(g, now)) {
        times.push(phase);
    }
    times.into_iter().reduce(f64::max)
}

pub fn explicit_unmeasured(rc: i32, stdout: &str, stderr: &str) -> Option<&'static str> {
    for stream in [stderr, stdout] {
        for line in stream.lines() {
            let low = line.to_ascii_lowercase();
            if low.contains("unknown") && low.contains("warming") {
                return Some("warming");
            }
        }
    }
    if rc == 0 {
        return None;
    }
    for stream in [stderr, stdout] {
        for line in stream.lines() {
            let low = line.to_ascii_lowercase();
            if low.contains("unknown") && (low.contains("not absent") || low.contains("read again")) {
                return Some("unknown_read_again");
            }
            if low.contains("not ready") {
                return Some("not_ready");
            }
            if low.contains("i/o timeout") {
                return Some("io_timeout");
            }
            if low.contains("work_saturated") {
                return Some("work_saturated");
            }
            if low.contains("leaves its board for the next call") {
                return Some("board_budget");
            }
        }
    }
    None
}

pub fn front_starting_unmeasured(rc: i32, stdout: &str, stderr: &str) -> Option<&'static str> {
    if rc == 0 {
        return None;
    }
    for stream in [stderr, stdout] {
        for line in stream.lines() {
            let low = line.to_ascii_lowercase();
            if low.contains("connection refused") || (low.contains("dial") && low.contains("no such file")) {
                return Some("front_restarting");
            }
        }
    }
    None
}

pub fn in_restart_window(front_restart_at: Option<f64>, restart_window_s: Option<f64>, now: f64) -> bool {
    match (front_restart_at, restart_window_s) {
        (Some(at), Some(win)) => {
            let elapsed = now - at;
            elapsed >= 0.0 && elapsed <= win
        }
        _ => false,
    }
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        s.chars().skip(count - max_chars).collect()
    }
}

pub fn classify_answer(
    rc: i32,
    stdout: &str,
    stderr: &str,
    check_unknown: CheckUnknown,
    in_window: bool,
    seat_unknown_max_share: Option<f64>,
) -> (&'static str, Option<&'static str>, String) {
    let detail_raw = if !stderr.is_empty() { stderr } else { stdout }.trim().to_string();
    if let Some(fault_reason) = is_instrument_fault(Some(rc), stdout, stderr, false) {
        return (INSTRUMENT_FAULT, Some(fault_reason), detail_raw);
    }
    if let Some(why) = explicit_unmeasured(rc, stdout, stderr) {
        return (UNMEASURED, Some(why), detail_raw);
    }
    if rc != 0 {
        if in_window {
            if let Some(why) = front_starting_unmeasured(rc, stdout, stderr) {
                return (UNMEASURED, Some(why), detail_raw);
            }
        }
        return ("red", Some("nonzero_exit"), detail_raw);
    }
    let mut note = String::new();
    let (stdout_reason, bad_line) = if check_unknown == CheckUnknown::SeatState {
        let share = seat_unknown_max_share.unwrap_or(DEFAULT_SEAT_UNKNOWN_MAX_SHARE);
        let (r, d) = seat_state_answer(stdout, share);
        if r.is_none() {
            note = d;
            (None, String::new())
        } else {
            (r, d)
        }
    } else {
        stdout_red_reason(stdout, check_unknown)
    };
    if stdout_reason == Some("stdout_unread") && in_window {
        return (UNMEASURED, Some("stdout_unread"), bad_line);
    }
    if let Some(r) = stdout_reason {
        return ("red", Some(r), format!("{r}: {}", tail_chars(&bad_line, 200)));
    }
    ("ok", None, note)
}

pub fn smoke_bound(
    started: f64,
    warming_timeout_s: f64,
    front_restart_at: Option<f64>,
    restart_window_s: Option<f64>,
    now_wall: f64,
) -> f64 {
    let mut bound = warming_timeout_s.max(0.0);
    if let (Some(at), Some(win)) = (front_restart_at, restart_window_s) {
        bound = bound.max(at + win - now_wall);
    }
    started + bound
}

#[derive(Clone, Debug)]
pub enum SmokeExecResult {
    Completed { rc: i32, stdout: String, stderr: String },
    TimedOut(String),
    NotFound(String),
    Error { kind: String, message: String },
}

pub trait SmokeRunner {
    fn run(&mut self, argv: &[String], timeout_s: u64, key_file: Option<&Path>) -> SmokeExecResult;
}

pub struct ProcessSmokeRunner;

impl SmokeRunner for ProcessSmokeRunner {
    fn run(&mut self, argv: &[String], timeout_s: u64, key_file: Option<&Path>) -> SmokeExecResult {
        let Some((program, args)) = argv.split_first() else {
            return SmokeExecResult::Error {
                kind: "ValueError".to_string(),
                message: "empty argv".to_string(),
            };
        };
        let mut cmd = Command::new(program);
        cmd.args(args);
        if let Some(k) = key_file {
            cmd.env("FLEETD_KEY_FILE", k);
        }
        match run_captured(cmd, None, timeout_s) {
            Ok(Captured::Done { rc, stdout, stderr }) => SmokeExecResult::Completed {
                rc,
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            },
            Ok(Captured::TimedOut) => SmokeExecResult::TimedOut(format!(
                "Command {:?} timed out after {timeout_s} seconds",
                argv
            )),
            Err(e) if e.kind() == io::ErrorKind::NotFound => SmokeExecResult::NotFound(e.to_string()),
            Err(e) => SmokeExecResult::Error {
                kind: "OSError".to_string(),
                message: e.to_string(),
            },
        }
    }
}

/// How a bounded, captured child ended.
enum Captured {
    Done { rc: i32, stdout: Vec<u8>, stderr: Vec<u8> },
    TimedOut,
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    })
}

/// Wait for `child` up to `timeout_s` (at least 1 s); kill and reap it past that. -> its exit code, or None on timeout.
fn wait_bounded(child: &mut Child, timeout_s: u64) -> io::Result<Option<i32>> {
    let deadline = Instant::now() + fleetd_infra::time::safe_duration_secs(timeout_s.max(1) as f64);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status.code().unwrap_or(-1)));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(25));
    }
}

/// gen3's `subprocess.run(..., stdout=PIPE, stderr=PIPE, timeout=...)`: both pipes drain while the child runs (a child
/// that writes past the pipe buffer, as `fleet store list`'s ~550 KB does, never blocks on a reader that is not reading),
/// `input` is written on its own thread, and past `timeout_s` the child is killed.
fn run_captured(mut cmd: Command, input: Option<&str>, timeout_s: u64) -> io::Result<Captured> {
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn()?;
    let feeder = match (input, child.stdin.take()) {
        (Some(text), Some(mut stdin)) => {
            let bytes = text.as_bytes().to_vec();
            Some(thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            }))
        }
        _ => None,
    };
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let Some(rc) = wait_bounded(&mut child, timeout_s)? else {
        // A grandchild may still hold the pipes open: the readers are left to finish on their own.
        return Ok(Captured::TimedOut);
    };
    if let Some(f) = feeder {
        let _ = f.join();
    }
    Ok(Captured::Done {
        rc,
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

struct VerbRun {
    spec: SmokeVerbSpec,
    binary: Option<PathBuf>,
    argv: Vec<String>,
    attempts: usize,
    first_at: Option<f64>,
    unmeasured: Option<String>,
    rc: Option<i32>,
    stdout: String,
    entry: Option<Value>,
}

impl VerbRun {
    fn finish(&mut self, now: f64, status: &str, reason: Option<&str>, detail: &str) {
        let saw = self.unmeasured.is_some();
        let span_s = (now - self.first_at.unwrap_or(now)).max(0.0);
        let mut entry = Map::new();
        entry.insert("name".to_string(), json!(self.spec.name));
        entry.insert("argv".to_string(), json!(self.argv));
        entry.insert("returncode".to_string(), json!(self.rc));
        entry.insert("ok".to_string(), json!(status == "ok"));
        entry.insert("status".to_string(), json!(status));
        entry.insert("attempts".to_string(), json!(self.attempts));
        entry.insert("saw_warming".to_string(), json!(saw));
        entry.insert(
            "warmed_s".to_string(),
            json!(if saw { (span_s * 1000.0).round() / 1000.0 } else { 0.0 }),
        );
        entry.insert("elapsed_ms".to_string(), json!((span_s * 1000.0) as u64));
        if let Some(ref u) = self.unmeasured {
            entry.insert("unmeasured_reason".to_string(), json!(u));
        }
        if let Some(r) = reason {
            entry.insert("reason".to_string(), json!(r));
        }
        if status == UNMEASURED {
            entry.insert("ok".to_string(), json!(false));
            entry.insert("status".to_string(), json!("red"));
            entry.insert("reason".to_string(), json!("warming_timeout"));
            let suffix = if detail.is_empty() {
                String::new()
            } else {
                format!(": {}", tail_chars(detail, 200))
            };
            entry.insert(
                "error".to_string(),
                json!(format!("warming timeout after {span_s:.1}s{suffix}")),
            );
        } else if status != "ok" && !detail.is_empty() {
            entry.insert("error".to_string(), json!(tail_chars(detail, 240)));
        } else if !detail.is_empty() {
            entry.insert("note".to_string(), json!(tail_chars(detail, 400)));
        }
        self.entry = Some(Value::Object(entry));
    }
}

pub struct LiveSmokeOptions<'a> {
    pub global_dir: Option<&'a Path>,
    pub log: Option<&'a Path>,
    pub timeout_s: u64,
    pub fleet_bin: Option<&'a Path>,
    pub fab_bin: Option<&'a Path>,
    pub premise_id: Option<&'a str>,
    pub read: Option<&'a BTreeMap<String, Value>>,
    pub warming_timeout_s: Option<f64>,
    pub key_file: Option<&'a str>,
    pub environ: Option<&'a BTreeMap<String, String>>,
    pub front_restart_override: Option<Option<f64>>,
    pub now_wall: Option<f64>,
}

impl Default for LiveSmokeOptions<'_> {
    fn default() -> Self {
        Self {
            global_dir: None,
            log: None,
            timeout_s: LIVE_SMOKE_TIMEOUT_S,
            fleet_bin: None,
            fab_bin: None,
            premise_id: None,
            read: None,
            warming_timeout_s: None,
            key_file: None,
            environ: None,
            front_restart_override: None,
            now_wall: None,
        }
    }
}

pub fn run_live_verb_smoke(
    opts: &LiveSmokeOptions<'_>,
    runner: &mut dyn SmokeRunner,
    sleep_fn: &mut dyn FnMut(f64),
    monotonic_fn: &mut dyn FnMut() -> f64,
) -> Value {
    let checked_at = opts.now_wall.unwrap_or_else(now_unix_s);
    let resolved_key = resolve_smoke_key_file(opts.global_dir, opts.key_file, opts.read, opts.environ);
    let resolved_fleet = opts
        .fleet_bin
        .map(Path::to_path_buf)
        .or_else(|| resolve_fleet_bin(opts.global_dir));
    let Some(fleet_path) = resolved_fleet else {
        let receipt = json!({
            "status": SKIPPED,
            "ok": false,
            "checked_at": checked_at,
            "fleet_bin": Value::Null,
            "fab_bin": Value::Null,
            "key_file": resolved_key.as_ref().map(|p| p.display().to_string()),
            "passed": 0,
            "total": LIVE_SMOKE_VERBS.len(),
            "red_verbs": [],
            "instrument_fault": false,
            "instrument_fault_verbs": [],
            "warming_retries": 0,
            "reason": "fleet binary not found (fail-open)",
            "checks": [],
        });
        log_line(opts.log, "live-verb smoke skipped (fleet binary not found (fail-open))");
        return receipt;
    };
    let resolved_fab = opts
        .fab_bin
        .map(Path::to_path_buf)
        .or_else(|| resolve_fab_bin(opts.global_dir, Some(&fleet_path)));
    let cfg = settings(opts.read);
    let bound_timeout = opts.timeout_s.max(1);
    let warming_bound = opts.warming_timeout_s.unwrap_or(cfg.smoke_warming_timeout_s);
    let front_restart_at = opts
        .front_restart_override
        .unwrap_or_else(|| front_restart_time(opts.global_dir, opts.now_wall, opts.environ));
    let restart_window_s = cfg.smoke_restart_window_s;
    let seat_max_share = cfg.seat_unknown_max_share;

    let mut runs: Vec<VerbRun> = Vec::with_capacity(LIVE_SMOKE_VERBS.len());
    for &spec in LIVE_SMOKE_VERBS {
        let bin = if spec.tool == "fab" {
            resolved_fab.clone()
        } else {
            Some(fleet_path.clone())
        };
        let mut r = VerbRun {
            spec,
            binary: bin.clone(),
            argv: Vec::new(),
            attempts: 0,
            first_at: None,
            unmeasured: None,
            rc: None,
            stdout: String::new(),
            entry: None,
        };
        if bin.is_none() {
            r.argv = std::iter::once(spec.tool.to_string())
                .chain(spec.args.iter().map(|s| (*s).to_string()))
                .collect();
            r.finish(0.0, INSTRUMENT_FAULT, Some("binary_not_found"), &format!("{} binary not found", spec.tool));
            if let Some(obj) = r.entry.as_mut().and_then(Value::as_object_mut) {
                obj.insert("elapsed_ms".to_string(), json!(0));
            }
        }
        runs.push(r);
    }

    let mut premise_resolved: Option<String> = None;
    let started = monotonic_fn();
    let deadline = smoke_bound(started, warming_bound, front_restart_at, Some(restart_window_s), checked_at);
    let mut pending: Vec<usize> = runs
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.entry.is_none().then_some(i))
        .collect();
    let mut backoff = LIVE_SMOKE_WARMING_BACKOFF_INITIAL_S;

    while !pending.is_empty() {
        let mut retry = Vec::new();
        for idx in pending {
            let needs_premise = runs[idx].spec.args.contains(&PREMISE_ID_TOKEN);
            if needs_premise {
                let store_list_done = runs
                    .iter()
                    .find(|r| r.spec.name == "store_list")
                    .is_some_and(|r| r.entry.is_some());
                if !store_list_done && monotonic_fn() < deadline {
                    retry.push(idx);
                    continue;
                }
            }
            let store_list_stdout = runs
                .iter()
                .find(|r| r.spec.name == "store_list")
                .map(|r| r.stdout.clone())
                .unwrap_or_default();
            let bin = runs[idx]
                .binary
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            let mut argv = vec![bin];
            for &arg in runs[idx].spec.args {
                if arg == PREMISE_ID_TOKEN {
                    let pid = discover_premise_id(opts.premise_id, &store_list_stdout, opts.read);
                    premise_resolved = Some(pid.clone());
                    argv.push(pid);
                } else {
                    argv.push(arg.to_string());
                }
            }
            runs[idx].argv = argv;
            runs[idx].attempts += 1;
            if runs[idx].first_at.is_none() {
                runs[idx].first_at = Some(monotonic_fn());
            }
            let wall_now = opts.now_wall.unwrap_or_else(now_unix_s);
            let in_win = in_restart_window(front_restart_at, Some(restart_window_s), wall_now);
            let exec = runner.run(&runs[idx].argv, bound_timeout, resolved_key.as_deref());
            let (status, reason, detail): (&str, Option<String>, String) = match exec {
                SmokeExecResult::Completed { rc, stdout, stderr } => {
                    runs[idx].rc = Some(rc);
                    runs[idx].stdout = stdout.clone();
                    let (st, rsn, det) = classify_answer(
                        rc,
                        &stdout,
                        &stderr,
                        runs[idx].spec.check_unknown,
                        in_win,
                        Some(seat_max_share),
                    );
                    (st, rsn.map(ToString::to_string), det)
                }
                SmokeExecResult::NotFound(msg) => {
                    runs[idx].rc = None;
                    (INSTRUMENT_FAULT, Some("binary_not_found".to_string()), format!("FileNotFoundError: {msg}"))
                }
                SmokeExecResult::TimedOut(msg) => {
                    runs[idx].rc = None;
                    let det = format!("TimeoutExpired: {msg}");
                    if in_win {
                        (UNMEASURED, Some("timeout".to_string()), det)
                    } else {
                        ("red", Some("TimeoutExpired".to_string()), det)
                    }
                }
                SmokeExecResult::Error { kind, message } => {
                    runs[idx].rc = None;
                    ("red", Some(kind.clone()), format!("{kind}: {message}"))
                }
            };
            let now = monotonic_fn();
            if status == UNMEASURED {
                runs[idx].unmeasured = reason.clone();
                if now < deadline {
                    retry.push(idx);
                    continue;
                }
            }
            let final_reason = if status != "ok" { reason.as_deref() } else { None };
            runs[idx].finish(now, status, final_reason, &detail);
        }
        pending = retry;
        if !pending.is_empty() {
            let remaining = deadline - monotonic_fn();
            if remaining > 0.0 {
                sleep_fn(backoff.min(remaining));
                backoff = (backoff * 2.0).min(LIVE_SMOKE_WARMING_BACKOFF_MAX_S);
            }
        }
    }

    if let Some(ref pid) = premise_resolved {
        if let Some(r) = runs.iter_mut().find(|r| r.spec.name == "store_get_premise") {
            if let Some(obj) = r.entry.as_mut().and_then(Value::as_object_mut) {
                obj.insert("premise_id".to_string(), json!(pid));
            }
        }
    }

    let checks: Vec<Value> = runs.into_iter().filter_map(|r| r.entry).collect();
    let passed = checks
        .iter()
        .filter(|c| c.get("ok").and_then(Value::as_bool) == Some(true))
        .count();
    let all_ok = !checks.is_empty() && passed == checks.len();
    let red_verbs: Vec<String> = checks
        .iter()
        .filter(|c| c.get("status").and_then(Value::as_str) == Some("red"))
        .filter_map(|c| c.get("name").and_then(Value::as_str).map(ToString::to_string))
        .collect();
    let fault_verbs: Vec<String> = checks
        .iter()
        .filter(|c| c.get("status").and_then(Value::as_str) == Some(INSTRUMENT_FAULT))
        .filter_map(|c| c.get("name").and_then(Value::as_str).map(ToString::to_string))
        .collect();
    let warming_retries: u64 = checks
        .iter()
        .filter(|c| c.get("saw_warming").and_then(Value::as_bool) == Some(true))
        .map(|c| c.get("attempts").and_then(Value::as_u64).unwrap_or(1).saturating_sub(1))
        .sum();
    let overall_status = if all_ok {
        "ok"
    } else if !fault_verbs.is_empty() && red_verbs.is_empty() {
        INSTRUMENT_FAULT
    } else {
        FAILED
    };
    let verbs_map: BTreeMap<String, String> = checks
        .iter()
        .filter_map(|c| {
            Some((
                c.get("name")?.as_str()?.to_string(),
                c.get("status")?.as_str()?.to_string(),
            ))
        })
        .collect();
    let receipt = json!({
        "status": overall_status,
        "ok": all_ok,
        "checked_at": checked_at,
        "fleet_bin": fleet_path.display().to_string(),
        "fab_bin": resolved_fab.as_ref().map(|p| p.display().to_string()),
        "key_file": resolved_key.as_ref().map(|p| p.display().to_string()),
        "premise_id": premise_resolved,
        "passed": passed,
        "total": checks.len(),
        "verbs": verbs_map,
        "red_verbs": red_verbs,
        "instrument_fault": !fault_verbs.is_empty(),
        "instrument_fault_verbs": fault_verbs,
        "warming_retries": warming_retries,
        "bound_s": ((deadline - started).max(0.0) * 1000.0).round() / 1000.0,
        "front_restart_at": front_restart_at,
        "checks": checks,
    });
    if all_ok {
        log_line(
            opts.log,
            &format!("live-verb smoke ok ({passed}/{}, warming_retries={warming_retries})", checks.len()),
        );
    } else {
        let bad: Vec<String> = checks
            .iter()
            .filter(|c| c.get("ok").and_then(Value::as_bool) != Some(true))
            .map(|c| {
                format!(
                    "{}({},rc={})",
                    c.get("name").and_then(Value::as_str).unwrap_or("?"),
                    c.get("status").and_then(Value::as_str).unwrap_or("?"),
                    c.get("returncode").map(ToString::to_string).unwrap_or_else(|| "None".to_string())
                )
            })
            .collect();
        log_line(
            opts.log,
            &format!(
                "live-verb smoke {overall_status} ({passed}/{}: {}) (fail-open)",
                checks.len(),
                bad.join(", ")
            ),
        );
    }
    receipt
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RatchetState {
    pub verb_history: BTreeMap<String, Vec<String>>,
    pub stormed_at: BTreeMap<String, f64>,
    pub unconfirmed_drops: u64,
}

pub fn normalize_ratchet_state(doc: Option<&Value>) -> RatchetState {
    let mut state = RatchetState::default();
    let Some(obj) = doc.and_then(Value::as_object) else {
        return state;
    };
    if let Some(n) = obj.get("unconfirmed_drops").and_then(value_as_u64) {
        state.unconfirmed_drops = n;
    }
    if let Some(hist) = obj.get("verb_history").and_then(Value::as_object) {
        for (verb, items) in hist {
            if verb.is_empty() {
                continue;
            }
            if let Some(arr) = items.as_array() {
                let mut cleaned: Vec<String> = arr
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect();
                if cleaned.len() > RATCHET_HISTORY_LIMIT {
                    cleaned = cleaned.split_off(cleaned.len() - RATCHET_HISTORY_LIMIT);
                }
                state.verb_history.insert(verb.clone(), cleaned);
            }
        }
    }
    if let Some(stormed) = obj.get("stormed_at").and_then(Value::as_object) {
        for (verb, ts) in stormed {
            if !verb.is_empty() {
                if let Some(v) = value_as_f64(ts) {
                    state.stormed_at.insert(verb.clone(), v);
                }
            }
        }
    }
    state
}

pub fn read_ratchet_state(global_dir: Option<&Path>) -> RatchetState {
    let Some(g) = global_dir else {
        return RatchetState::default();
    };
    let val = read_regular(&ratchet_state_path(g))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    normalize_ratchet_state(val.as_ref())
}

pub fn persist_ratchet_state(global_dir: Option<&Path>, state: &RatchetState) {
    let Some(g) = global_dir else {
        return;
    };
    let path = ratchet_state_path(g);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(val) = serde_json::to_value(state) {
        if let Ok(mut text) = pretty_sorted_json(&val) {
            text.push('\n');
            let _ = replace_atomic(&path, text.as_bytes(), ReplaceOptions { mode: 0o644 });
        }
    }
}

fn read_live_smoke(global_dir: Option<&Path>) -> Option<Value> {
    let path = live_smoke_path(global_dir?);
    let bytes = read_regular(&path).ok()?;
    let val: Value = serde_json::from_slice(&bytes).ok()?;
    val.is_object().then_some(val)
}

fn persist_live_smoke(global_dir: &Path, receipt: &Value) {
    let path = live_smoke_path(global_dir);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut text) = pretty_sorted_json(receipt) {
        text.push('\n');
        let _ = replace_atomic(&path, text.as_bytes(), ReplaceOptions { mode: 0o644 });
    }
}

pub fn scoreboard_pass_count(doc: Option<&Value>) -> Option<i64> {
    let cov = doc?.as_object()?.get("coverage")?.as_object()?;
    for key in ["census_passed", "passed"] {
        if let Some(val) = cov.get(key) {
            if !val.is_boolean() {
                if let Some(n) = val.as_i64() {
                    return Some(n);
                }
            }
        }
    }
    None
}

type VertexStatus<'a> = ((Option<&'a str>, &'a str), &'a str);

fn vertex_statuses(doc: Option<&Value>) -> Option<impl Iterator<Item = VertexStatus<'_>>> {
    let vertices = doc?.pointer("/coverage/vertices")?.as_array()?;
    if vertices.is_empty() {
        return None;
    }
    Some(vertices.iter().filter_map(|v| {
        let id = v.get("id")?.as_str().filter(|s| !s.is_empty())?;
        let kind = v.get("kind").and_then(Value::as_str);
        Some(((kind, id), v.get("status").and_then(Value::as_str).unwrap_or("")))
    }))
}

fn census_source(doc: Option<&Value>) -> &str {
    doc.and_then(|d| d.pointer("/coverage/census_source"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
}

#[derive(Default)]
struct BoardComparison {
    prev_pass: Option<i64>,
    cur_pass: Option<i64>,
    shared_vertices: Option<usize>,
    prev_shared_pass: Option<usize>,
    cur_shared_pass: Option<usize>,
    regressed_vertices: Vec<String>,
    census_change: Option<Value>,
    census_note: Option<String>,
}

impl BoardComparison {
    fn drop_seen(&self) -> bool {
        // A recovery elsewhere can hide a regression even when the shared count rises.
        if self.shared_vertices.is_some() {
            !self.regressed_vertices.is_empty()
        } else {
            matches!((self.prev_pass, self.cur_pass), (Some(p), Some(c)) if c < p)
        }
    }
}

// Only (kind, id) pairs on both boards can regress. A census change is a separate observation.
fn compare_boards(prev_doc: Option<&Value>, cur_doc: Option<&Value>) -> BoardComparison {
    let mut out = BoardComparison {
        prev_pass: scoreboard_pass_count(prev_doc),
        cur_pass: scoreboard_pass_count(cur_doc),
        ..BoardComparison::default()
    };
    let (Some(prev), Some(cur)) = (vertex_statuses(prev_doc), vertex_statuses(cur_doc)) else {
        return out;
    };
    let prev: BTreeMap<_, _> = prev.collect();
    let cur: BTreeMap<_, _> = cur.collect();
    let (mut shared, mut before, mut after) = (0, 0, 0);
    let mut regressed = BTreeSet::new();
    for (key, &old) in &prev {
        let Some(&new) = cur.get(key) else { continue };
        shared += 1;
        before += usize::from(old == "passed");
        after += usize::from(new == "passed");
        if old == "passed" && new != "passed" {
            regressed.insert(key.1.to_string());
        }
    }
    out.shared_vertices = Some(shared);
    out.prev_shared_pass = Some(before);
    out.cur_shared_pass = Some(after);
    out.regressed_vertices = regressed.into_iter().collect();
    let (removed, added) = (prev.len() - shared, cur.len() - shared);
    if removed != 0 || added != 0 {
        let (from, to) = (census_source(prev_doc), census_source(cur_doc));
        out.census_change = Some(json!({
            "removed": removed, "added": added, "prev_vertices": prev.len(), "cur_vertices": cur.len(),
            "prev_source": from, "cur_source": to,
        }));
        out.census_note = Some(format!(
            "census {} -> {} vertices: {removed} removed, {added} added ({from} -> {to}); passes compared over the shared vertices",
            prev.len(), cur.len()
        ));
    }
    out
}

pub fn red_vertices(prev_doc: Option<&Value>, cur_doc: Option<&Value>) -> Vec<String> {
    let mut found = BTreeSet::new();
    if let Some(cur) = vertex_statuses(cur_doc) {
        let prev: BTreeMap<_, _> = vertex_statuses(prev_doc).into_iter().flatten().collect();
        for (key, status) in cur {
            if RED_VERTEX_STATUSES.contains(&status) || (prev.get(&key) == Some(&"passed") && status != "passed") {
                found.insert(key.1.to_string());
            }
        }
    } else if let Some(by_op) = cur_doc.and_then(|d| d.get("by_op")).and_then(Value::as_object) {
        for (op, info) in by_op {
            if info
                .as_object()
                .and_then(|o| o.get("differing"))
                .and_then(value_as_u64)
                .unwrap_or(0)
                > 0
            {
                found.insert(op.clone());
            }
        }
    }
    found.into_iter().collect()
}

pub fn is_live_release(global_dir: Option<&Path>, sha: &str) -> bool {
    let Some(g) = global_dir else {
        return false;
    };
    if sha.is_empty() {
        return false;
    }
    // gen3 releasefollow.live_release + seatpins._release_of: `front`, else `current`, counts only when it resolves to a
    // directory directly in <estate>/releases.
    let estate = g.join("artifacts").join("fleet");
    let Ok(releases) = fs::canonicalize(estate.join("releases")) else {
        return false;
    };
    for name in ["front", "current"] {
        let Ok(target) = fs::canonicalize(estate.join(name)) else {
            continue;
        };
        if target.parent() != Some(releases.as_path()) || !target.is_dir() {
            continue;
        }
        return target.file_name().and_then(|n| n.to_str()) == Some(sha);
    }
    false
}

fn smoke_verb_buckets(smoke_doc: Option<&Value>) -> (Vec<String>, Vec<String>) {
    let Some(obj) = smoke_doc.and_then(Value::as_object) else {
        return (Vec::new(), Vec::new());
    };
    if obj.contains_key("red_verbs") || obj.contains_key("instrument_fault_verbs") {
        let reds = obj
            .get("red_verbs")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let faults = obj
            .get("instrument_fault_verbs")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        return (reds, faults);
    }
    let mut reds = Vec::new();
    let mut faults = Vec::new();
    if let Some(checks) = obj.get("checks").and_then(Value::as_array) {
        for c in checks {
            let Some(co) = c.as_object() else { continue };
            let Some(name) = co.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let st = co.get("status").and_then(Value::as_str);
            if st == Some(INSTRUMENT_FAULT) {
                faults.push(name.to_string());
            } else if st == Some("red")
                || (co.get("ok").and_then(Value::as_bool) != Some(true) && st != Some(SKIPPED))
            {
                reds.push(name.to_string());
            }
        }
    }
    if reds.is_empty() && faults.is_empty() && obj.get("status").and_then(Value::as_str) == Some(FAILED) {
        reds.push("live_smoke".to_string());
    }
    (reds, faults)
}

fn smoke_verb_statuses(smoke_doc: Option<&Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(obj) = smoke_doc.and_then(Value::as_object) else {
        return out;
    };
    if let Some(verbs) = obj.get("verbs").and_then(Value::as_object) {
        for (name, st) in verbs {
            if !name.is_empty() {
                if let Some(s) = st.as_str() {
                    out.insert(name.clone(), s.to_string());
                }
            }
        }
        return out;
    }
    if let Some(checks) = obj.get("checks").and_then(Value::as_array) {
        for c in checks {
            let Some(co) = c.as_object() else { continue };
            let Some(name) = co.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let status = co
                .get("status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if co.get("ok").and_then(Value::as_bool) == Some(true) {
                        "ok"
                    } else {
                        "red"
                    }
                });
            out.insert(name.to_string(), status.to_string());
        }
    }
    out
}

fn smoke_data_gap_verbs(smoke_doc: Option<&Value>) -> BTreeSet<String> {
    let mut gaps = BTreeSet::new();
    if let Some(checks) = smoke_doc
        .and_then(Value::as_object)
        .and_then(|o| o.get("checks"))
        .and_then(Value::as_array)
    {
        for c in checks {
            if let Some(co) = c.as_object() {
                if co.get("status").and_then(Value::as_str) == Some("red")
                    && co.get("reason").and_then(Value::as_str) == Some(STALE_VENDOR_METER)
                {
                    if let Some(name) = co.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                        gaps.insert(name.to_string());
                    }
                }
            }
        }
    }
    gaps
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RatchetVerdict {
    pub regressed: bool,
    pub new_regression: bool,
    pub pass_dropped: bool,
    pub unconfirmed_drop: bool,
    pub unconfirmed_reason: Option<String>,
    pub prev_pass: Option<i64>,
    pub cur_pass: Option<i64>,
    pub shared_vertices: Option<usize>,
    pub prev_shared_pass: Option<usize>,
    pub cur_shared_pass: Option<usize>,
    pub census_change: Option<Value>,
    pub census_note: Option<String>,
    pub regressed_vertices: Vec<String>,
    pub red_vertices: Vec<String>,
    pub red_verbs: Vec<String>,
    pub new_red_verbs: Vec<String>,
    pub stormable_red_verbs: Vec<String>,
    pub hysteresis_suppressed_verbs: Vec<String>,
    pub cooldown_suppressed_verbs: Vec<String>,
    pub data_gap_red_verbs: Vec<String>,
    pub baseline_red_verbs: Vec<String>,
    pub repeated_red_verbs: Vec<String>,
    pub instrument_fault: bool,
    pub instrument_fault_verbs: Vec<String>,
    pub new_instrument_fault_verbs: Vec<String>,
    pub repeated_instrument_fault_verbs: Vec<String>,
    pub should_chat: bool,
    pub should_storm: bool,
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_ratchet(
    prev_doc: Option<&Value>,
    cur_doc: Option<&Value>,
    live_smoke: Option<&Value>,
    prev_live_smoke: Option<&Value>,
    ratchet_state: Option<&RatchetState>,
    now: Option<f64>,
    drop_check: &str,
    drop_reason: Option<&str>,
) -> RatchetVerdict {
    let now_ts = now.unwrap_or_else(now_unix_s);
    let default_state = RatchetState::default();
    let state = ratchet_state.unwrap_or(&default_state);
    let boards = compare_boards(prev_doc, cur_doc);
    let drop_seen = boards.drop_seen();
    let pass_dropped = drop_seen && drop_check != DROP_SUSPECT;
    let red_verts = if pass_dropped {
        red_vertices(prev_doc, cur_doc)
    } else {
        Vec::new()
    };

    let (red_verbs, fault_verbs) = smoke_verb_buckets(live_smoke);
    let data_gap_set = smoke_data_gap_verbs(live_smoke);
    let (prev_red_verbs, prev_fault_verbs) = smoke_verb_buckets(prev_live_smoke);
    let prev_statuses = smoke_verb_statuses(prev_live_smoke);
    let prev_red_set: BTreeSet<&str> = prev_red_verbs.iter().map(String::as_str).collect();
    let prev_fault_set: BTreeSet<&str> = prev_fault_verbs.iter().map(String::as_str).collect();

    let mut new_red_verbs = Vec::new();
    let mut stormable_red_verbs = Vec::new();
    let mut hysteresis_suppressed_verbs = Vec::new();
    let mut cooldown_suppressed_verbs = Vec::new();
    let mut data_gap_red_verbs = Vec::new();
    let mut baseline_red_verbs = Vec::new();
    let mut repeated_red_verbs = Vec::new();

    for v in &red_verbs {
        let hist = state.verb_history.get(v).map(Vec::as_slice).unwrap_or(&[]);
        let prev_st = prev_statuses
            .get(v)
            .map(String::as_str)
            .or_else(|| prev_red_set.contains(v.as_str()).then_some("red"))
            .or_else(|| hist.last().map(String::as_str));
        if prev_st == Some("red") {
            repeated_red_verbs.push(v.clone());
        } else if data_gap_set.contains(v) {
            data_gap_red_verbs.push(v.clone());
        } else if prev_st == Some("ok") {
            new_red_verbs.push(v.clone());
            let all_ok = hist.len() >= RATCHET_HYSTERESIS_RUNS
                && hist[hist.len() - RATCHET_HYSTERESIS_RUNS..]
                    .iter()
                    .all(|s| s == "ok");
            if all_ok {
                if let Some(&last_storm) = state.stormed_at.get(v) {
                    if (now_ts - last_storm) < RATCHET_STORM_COOLDOWN_S {
                        cooldown_suppressed_verbs.push(v.clone());
                        continue;
                    }
                }
                stormable_red_verbs.push(v.clone());
            } else {
                hysteresis_suppressed_verbs.push(v.clone());
            }
        } else {
            baseline_red_verbs.push(v.clone());
        }
    }

    let new_fault_verbs: Vec<String> = fault_verbs
        .iter()
        .filter(|v| !prev_fault_set.contains(v.as_str()))
        .cloned()
        .collect();
    let repeated_fault_verbs: Vec<String> = fault_verbs
        .iter()
        .filter(|v| prev_fault_set.contains(v.as_str()))
        .cloned()
        .collect();

    let regressed = pass_dropped || !red_verbs.is_empty();
    let new_regression = pass_dropped || !new_red_verbs.is_empty();
    let should_chat = new_regression
        || !baseline_red_verbs.is_empty()
        || !data_gap_red_verbs.is_empty()
        || !new_fault_verbs.is_empty();
    let should_storm = pass_dropped || !stormable_red_verbs.is_empty();
    let unconfirmed_drop = drop_seen && drop_check == DROP_UNAVAILABLE;

    RatchetVerdict {
        regressed,
        new_regression,
        pass_dropped,
        unconfirmed_drop,
        unconfirmed_reason: unconfirmed_drop.then(|| drop_reason.unwrap_or("unreadable").to_string()),
        prev_pass: boards.prev_pass,
        cur_pass: boards.cur_pass,
        shared_vertices: boards.shared_vertices,
        prev_shared_pass: boards.prev_shared_pass,
        cur_shared_pass: boards.cur_shared_pass,
        census_change: boards.census_change,
        census_note: boards.census_note,
        regressed_vertices: boards.regressed_vertices,
        red_vertices: red_verts,
        red_verbs,
        new_red_verbs,
        stormable_red_verbs,
        hysteresis_suppressed_verbs,
        cooldown_suppressed_verbs,
        data_gap_red_verbs,
        baseline_red_verbs,
        repeated_red_verbs,
        instrument_fault: !fault_verbs.is_empty(),
        instrument_fault_verbs: fault_verbs,
        new_instrument_fault_verbs: new_fault_verbs,
        repeated_instrument_fault_verbs: repeated_fault_verbs,
        should_chat,
        should_storm,
    }
}

pub fn format_ratchet_message(new_sha: &str, verdict: &RatchetVerdict) -> String {
    let mut parts = Vec::new();
    if verdict.pass_dropped {
        let board = format!("{} -> {}", py_opt(verdict.prev_pass), py_opt(verdict.cur_pass));
        let mut drop = match (verdict.shared_vertices, verdict.prev_shared_pass, verdict.cur_shared_pass) {
            (Some(n), Some(prev), Some(cur)) => {
                let mut line = format!("pass {prev} -> {cur} on {n} shared vertices (board {board})");
                if prev == cur && !verdict.regressed_vertices.is_empty() {
                    line.push_str(" (count held; a shared vertex regressed)");
                }
                line
            }
            _ => format!("pass {board}"),
        };
        if verdict.unconfirmed_drop {
            drop.push_str(&format!(
                " UNCONFIRMED (confirming rerun: {}; baseline {} kept)",
                verdict.unconfirmed_reason.as_deref().unwrap_or("unreadable"),
                py_opt(verdict.prev_pass)
            ));
        }
        parts.push(drop);
        if !verdict.red_vertices.is_empty() {
            parts.push(format!("red vertices: {}", verdict.red_vertices.join(", ")));
        }
        if let Some(note) = &verdict.census_note {
            parts.push(note.clone());
        }
    }
    if !verdict.new_red_verbs.is_empty() {
        parts.push(format!("red smoke verbs: {}", verdict.new_red_verbs.join(", ")));
    }
    if !verdict.data_gap_red_verbs.is_empty() {
        parts.push(format!(
            "data-gap red smoke verbs: {}",
            verdict.data_gap_red_verbs.join(", ")
        ));
    }
    if !verdict.baseline_red_verbs.is_empty() {
        parts.push(format!(
            "baseline red smoke verbs: {}",
            verdict.baseline_red_verbs.join(", ")
        ));
    }
    if !verdict.new_instrument_fault_verbs.is_empty() {
        parts.push(format!(
            "instrument_fault verbs: {}",
            verdict.new_instrument_fault_verbs.join(", ")
        ));
    }
    let sha12 = if new_sha.is_empty() {
        "unknown"
    } else {
        sha_prefix(new_sha)
    };
    let kind_label = if verdict.new_regression {
        "regression"
    } else if !verdict.baseline_red_verbs.is_empty() {
        "baseline"
    } else if !verdict.data_gap_red_verbs.is_empty() {
        "data-gap"
    } else {
        INSTRUMENT_FAULT
    };
    format!("scoreboard ratchet {kind_label} ({sha12}): {}", parts.join("; "))
}

pub fn update_ratchet_state(
    state: &RatchetState,
    live_smoke: Option<&Value>,
    storm_verbs: &[String],
    now_ts: f64,
    unconfirmed_drop: bool,
) -> RatchetState {
    let mut updated = state.clone();
    if unconfirmed_drop {
        updated.unconfirmed_drops += 1;
    }
    for (verb, status) in smoke_verb_statuses(live_smoke) {
        let hist = updated.verb_history.entry(verb).or_default();
        hist.push(status);
        if hist.len() > RATCHET_HISTORY_LIMIT {
            *hist = hist.split_off(hist.len() - RATCHET_HISTORY_LIMIT);
        }
    }
    for verb in storm_verbs {
        updated.stormed_at.insert(verb.clone(), now_ts);
    }
    updated
}

pub trait AlertRunner {
    fn run(
        &mut self,
        argv: &[String],
        input_text: Option<&str>,
        timeout_s: u64,
        key_file: Option<&Path>,
    ) -> Result<i32, String>;
}

pub struct ProcessAlertRunner;

impl AlertRunner for ProcessAlertRunner {
    fn run(
        &mut self,
        argv: &[String],
        input_text: Option<&str>,
        timeout_s: u64,
        key_file: Option<&Path>,
    ) -> Result<i32, String> {
        let Some((program, args)) = argv.split_first() else {
            return Err("empty alert argv".to_string());
        };
        let mut cmd = Command::new(program);
        cmd.args(args);
        if let Some(k) = key_file {
            cmd.env("FLEETD_KEY_FILE", k);
        }
        match run_captured(cmd, input_text, timeout_s) {
            Ok(Captured::Done { rc, .. }) => Ok(rc),
            Ok(Captured::TimedOut) => Err(format!(
                "TimeoutExpired: Command {argv:?} timed out after {timeout_s} seconds"
            )),
            Err(e) => Err(e.to_string()),
        }
    }
}

pub struct AlertOptions<'a> {
    pub global_dir: Option<&'a Path>,
    pub log: Option<&'a Path>,
    pub fleet_bin: Option<&'a Path>,
    pub on_live_release: Option<bool>,
    pub timeout_s: u64,
    pub key_file: Option<&'a str>,
    pub read: Option<&'a BTreeMap<String, Value>>,
    pub environ: Option<&'a BTreeMap<String, String>>,
    pub ratchet_state: Option<RatchetState>,
    pub now: Option<f64>,
    pub drop_check: &'a str,
    pub drop_reason: Option<&'a str>,
}

impl Default for AlertOptions<'_> {
    fn default() -> Self {
        Self {
            global_dir: None,
            log: None,
            fleet_bin: None,
            on_live_release: None,
            timeout_s: ALERT_TIMEOUT_S,
            key_file: None,
            read: None,
            environ: None,
            ratchet_state: None,
            now: None,
            drop_check: DROP_CONFIRMED,
            drop_reason: None,
        }
    }
}

pub fn alert_ratchet(
    new_sha: &str,
    prev_doc: Option<&Value>,
    cur_doc: Option<&Value>,
    live_smoke: Option<&Value>,
    prev_live_smoke: Option<&Value>,
    opts: &AlertOptions<'_>,
    alert_runner: &mut dyn AlertRunner,
) -> Value {
    let now_ts = opts.now.unwrap_or_else(now_unix_s);
    let state = opts
        .ratchet_state
        .clone()
        .unwrap_or_else(|| read_ratchet_state(opts.global_dir));
    let verdict = evaluate_ratchet(
        prev_doc,
        cur_doc,
        live_smoke,
        prev_live_smoke,
        Some(&state),
        Some(now_ts),
        opts.drop_check,
        opts.drop_reason,
    );
    if let Some(note) = &verdict.census_note {
        let sha = if new_sha.is_empty() { "unknown" } else { sha_prefix(new_sha) };
        log_line(opts.log, &format!("scoreboard {sha}: {note}"));
    }
    let live = opts
        .on_live_release
        .unwrap_or_else(|| is_live_release(opts.global_dir, new_sha));
    let mut result = serde_json::to_value(&verdict).unwrap_or_else(|_| json!({}));
    if let Some(obj) = result.as_object_mut() {
        obj.insert("on_live_release".to_string(), json!(live));
        obj.insert("chat_posted".to_string(), json!(false));
        obj.insert("storm_pushed".to_string(), json!(false));
        obj.insert("message".to_string(), Value::Null);
    }

    if !verdict.should_chat {
        let updated = update_ratchet_state(&state, live_smoke, &[], now_ts, verdict.unconfirmed_drop);
        persist_ratchet_state(opts.global_dir, &updated);
        if let Some(obj) = result.as_object_mut() {
            obj.insert("unconfirmed_drops".to_string(), json!(updated.unconfirmed_drops));
        }
        return result;
    }

    let message = format_ratchet_message(new_sha, &verdict);
    if let Some(obj) = result.as_object_mut() {
        obj.insert("message".to_string(), json!(message));
    }
    let resolved_fleet = opts
        .fleet_bin
        .map(Path::to_path_buf)
        .or_else(|| resolve_fleet_bin(opts.global_dir));
    let Some(fleet_path) = resolved_fleet else {
        log_line(opts.log, &format!("ratchet alert ({message}) skipped: fleet binary not found (fail-open)"));
        let updated = update_ratchet_state(&state, live_smoke, &[], now_ts, verdict.unconfirmed_drop);
        persist_ratchet_state(opts.global_dir, &updated);
        if let Some(obj) = result.as_object_mut() {
            obj.insert("unconfirmed_drops".to_string(), json!(updated.unconfirmed_drops));
        }
        return result;
    };

    let resolved_key = resolve_smoke_key_file(opts.global_dir, opts.key_file, opts.read, opts.environ);
    let bound = opts.timeout_s.max(1);
    let chat_argv = vec![
        fleet_path.display().to_string(),
        "chat".to_string(),
        "post".to_string(),
        "--room".to_string(),
        RATCHET_CHAT_ROOM.to_string(),
        "--".to_string(),
        message.clone(),
    ];
    let chat_posted = match alert_runner.run(&chat_argv, None, bound, resolved_key.as_deref()) {
        Ok(0) => true,
        Ok(rc) => {
            log_line(opts.log, &format!("ratchet chat post exited {rc} (fail-open)"));
            false
        }
        Err(e) => {
            log_line(opts.log, &format!("ratchet chat post failed ({e}) (fail-open)"));
            false
        }
    };
    let mut storm_pushed = false;
    if live && verdict.should_storm {
        let sha12 = if new_sha.is_empty() { "unknown" } else { sha_prefix(new_sha) };
        let title = format!("scoreboard ratchet regression ({sha12})");
        let notify_argv = vec![
            fleet_path.display().to_string(),
            "notify".to_string(),
            "push".to_string(),
            "--title".to_string(),
            title,
            "--kind".to_string(),
            "storm".to_string(),
        ];
        storm_pushed = match alert_runner.run(&notify_argv, Some(&message), bound, resolved_key.as_deref()) {
            Ok(0) => true,
            Ok(rc) => {
                log_line(opts.log, &format!("ratchet storm push exited {rc} (fail-open)"));
                false
            }
            Err(e) => {
                log_line(opts.log, &format!("ratchet storm push failed ({e}) (fail-open)"));
                false
            }
        };
    }

    let stormed = if storm_pushed {
        verdict.stormable_red_verbs.as_slice()
    } else {
        &[]
    };
    let updated = update_ratchet_state(&state, live_smoke, stormed, now_ts, verdict.unconfirmed_drop);
    persist_ratchet_state(opts.global_dir, &updated);
    if let Some(obj) = result.as_object_mut() {
        obj.insert("chat_posted".to_string(), json!(chat_posted));
        obj.insert("storm_pushed".to_string(), json!(storm_pushed));
        obj.insert("unconfirmed_drops".to_string(), json!(updated.unconfirmed_drops));
    }
    log_line(
        opts.log,
        &format!("ratchet alert ({message}; live={live}, chat={chat_posted}, storm={storm_pushed})"),
    );
    result
}

pub fn worker_argv(
    new_sha: &str,
    global_dir: &Path,
    repo: Option<&Path>,
    log: Option<&Path>,
    timeout_s: Option<u64>,
    cores: u32,
    bin: Option<&str>,
) -> Vec<String> {
    let mut argv = vec![
        bin.unwrap_or(WORKER_BIN).to_string(),
        "--run".to_string(),
        "--sha".to_string(),
        new_sha.to_string(),
        "--global-dir".to_string(),
        global_dir.display().to_string(),
        "--cores".to_string(),
        cores.to_string(),
    ];
    if let Some(r) = repo {
        argv.push("--repo".to_string());
        argv.push(r.display().to_string());
    }
    if let Some(l) = log {
        argv.push("--log".to_string());
        argv.push(l.display().to_string());
    }
    if let Some(t) = timeout_s {
        argv.push("--timeout-s".to_string());
        argv.push(t.to_string());
    }
    argv
}

pub fn systemd_run_argv(
    worker_cmd: &[String],
    new_sha: &str,
    cwd: Option<&Path>,
    log: Option<&Path>,
    systemd_bin: &str,
) -> (String, Vec<String>) {
    let unit = format!("{UNIT_PREFIX}{}", sha_prefix(new_sha));
    let mut argv = vec![
        systemd_bin.to_string(),
        "--user".to_string(),
        "--quiet".to_string(),
        "--collect".to_string(),
        format!("--unit={unit}"),
    ];
    if let Some(dir) = cwd {
        argv.push(format!("--working-directory={}", dir.display()));
    }
    if let Some(l) = log {
        argv.push("-p".to_string());
        argv.push(format!("StandardOutput=append:{}", l.display()));
        argv.push("-p".to_string());
        argv.push(format!("StandardError=append:{}", l.display()));
    }
    argv.push("--".to_string());
    argv.extend(worker_cmd.iter().cloned());
    (unit, argv)
}

pub fn systemd_user_available() -> Option<PathBuf> {
    let sd = which_in_path("systemd-run")?;
    if std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .ok()
        .is_some_and(|v| !v.is_empty())
    {
        return Some(sd);
    }
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
        if Path::new(&rt).join("bus").exists() {
            return Some(sd);
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpawnInfo {
    pub backend: String,
    pub unit: Option<String>,
    pub pid: Option<u32>,
    pub launch_argv: Vec<String>,
}

pub fn spawn_detached(
    argv: &[String],
    new_sha: &str,
    repo: Option<&Path>,
    log: Option<&Path>,
) -> io::Result<SpawnInfo> {
    let work_cwd = repo.filter(|p| p.is_dir());
    if let Some(sd) = systemd_user_available() {
        let (unit, sd_argv) = systemd_run_argv(argv, new_sha, work_cwd, log, &sd.display().to_string());
        if let Some((prog, args)) = sd_argv.split_first() {
            let mut sd_cmd = Command::new(prog);
            sd_cmd.args(args);
            match run_captured(sd_cmd, None, SYSTEMD_LAUNCH_TIMEOUT_S) {
                Ok(Captured::Done { rc: 0, .. }) => {
                    return Ok(SpawnInfo {
                        backend: "systemd-run".to_string(),
                        unit: Some(unit),
                        pid: None,
                        launch_argv: sd_argv,
                    });
                }
                Ok(Captured::Done { rc, stdout, stderr }) => {
                    let detail = String::from_utf8_lossy(if !stderr.is_empty() {
                        &stderr
                    } else {
                        &stdout
                    });
                    log_line(
                        log,
                        &format!(
                            "systemd-run --user exited Some({rc}) ({}); falling back to detached spawn",
                            tail_chars(detail.trim(), 160)
                        ),
                    );
                }
                Ok(Captured::TimedOut) => {
                    log_line(
                        log,
                        &format!(
                            "systemd-run --user timed out after {SYSTEMD_LAUNCH_TIMEOUT_S}s; falling back to detached spawn"
                        ),
                    );
                }
                Err(e) => {
                    log_line(
                        log,
                        &format!("systemd-run --user failed ({e}); falling back to detached spawn"),
                    );
                }
            }
        }
    }
    let Some((program, args)) = argv.split_first() else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty worker argv"));
    };
    let out_file = match log {
        Some(l) => {
            if let Some(p) = l.parent() {
                fs::create_dir_all(p)?;
            }
            open_no_follow(l, OpenOptions::new().create(true).append(true), false)?
        }
        None => open_no_follow(Path::new("/dev/null"), OpenOptions::new().write(true), false)?,
    };
    let err_file = out_file.try_clone()?;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));
    if let Some(dir) = work_cwd {
        cmd.current_dir(dir);
    }
    let child = spawn_new_session(&mut cmd)?;
    Ok(SpawnInfo {
        backend: "popen".to_string(),
        unit: None,
        pid: Some(child.id()),
        launch_argv: argv.to_vec(),
    })
}

pub fn lock_is_busy(lock_path: &Path) -> io::Result<bool> {
    match LockGuard::try_exclusive(lock_path) {
        Ok(_guard) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(true),
        Err(e) => Err(e),
    }
}

pub trait BoardRunner {
    fn run(&mut self, argv: &[String], artifact_dir: &Path, timeout_s: u64, log: Option<&Path>) -> Result<i32, String>;
}

pub struct ProcessBoardRunner;

impl BoardRunner for ProcessBoardRunner {
    fn run(&mut self, argv: &[String], artifact_dir: &Path, timeout_s: u64, log: Option<&Path>) -> Result<i32, String> {
        let Some((program, args)) = argv.split_first() else {
            return Err("empty fab argv".to_string());
        };
        let out_file = match log {
            Some(l) => open_no_follow(l, OpenOptions::new().create(true).append(true), false)
                .map_err(|e| e.to_string())?,
            None => open_no_follow(Path::new("/dev/null"), OpenOptions::new().write(true), false)
                .map_err(|e| e.to_string())?,
        };
        let err_file = out_file.try_clone().map_err(|e| e.to_string())?;
        let mut child = Command::new(program)
            .args(args)
            .env("FAB_ARTIFACT_DIR", artifact_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file))
            .spawn()
            .map_err(|e| e.to_string())?;
        // gen3 _board_run: subprocess.run(..., timeout=timeout_s) -> "scoreboard job timed out after Ns".
        match wait_bounded(&mut child, timeout_s).map_err(|e| e.to_string())? {
            Some(rc) => Ok(rc),
            None => Err(format!("scoreboard job timed out after {timeout_s}s")),
        }
    }
}

struct BoardRunOutcome {
    doc: Option<Value>,
    pass: Option<i64>,
    job_id: Option<String>,
    error: Option<String>,
}

fn board_run(
    argv: &[String],
    work: &Path,
    n: usize,
    expected_sha: &str,
    runner: &mut dyn BoardRunner,
    timeout_s: u64,
    log: Option<&Path>,
) -> BoardRunOutcome {
    let art_root = work.join(format!("artifacts-{n}"));
    if let Err(e) = fs::create_dir_all(&art_root) {
        return BoardRunOutcome {
            doc: None,
            pass: None,
            job_id: None,
            error: Some(format!("scoreboard job raised OSError: {e}")),
        };
    }
    match runner.run(argv, &art_root, timeout_s, log) {
        Ok(0) => {}
        Ok(rc) => {
            return BoardRunOutcome {
                doc: None,
                pass: None,
                job_id: None,
                error: Some(format!("scoreboard job exited {rc}")),
            };
        }
        Err(e) => {
            return BoardRunOutcome {
                doc: None,
                pass: None,
                job_id: None,
                error: Some(e),
            };
        }
    }
    let art_sb = match find_artifact_scoreboard(&art_root, OUT_DIR) {
        Ok(p) => p,
        Err(e) => {
            return BoardRunOutcome {
                doc: None,
                pass: None,
                job_id: None,
                error: Some(e),
            };
        }
    };
    let doc: Value = match read_regular(&art_sb).and_then(|b| {
        serde_json::from_slice(&b).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }) {
        Ok(v) => v,
        Err(e) => {
            return BoardRunOutcome {
                doc: None,
                pass: None,
                job_id: None,
                error: Some(format!("scoreboard artifact unreadable: {e}")),
            };
        }
    };
    if let Some(err) = scoreboard_problem(&doc, expected_sha) {
        return BoardRunOutcome {
            doc: None,
            pass: None,
            job_id: None,
            error: Some(err),
        };
    }
    let job_id = art_sb
        .strip_prefix(&art_root)
        .ok()
        .and_then(|rel| rel.components().next())
        .and_then(|c| c.as_os_str().to_str())
        .filter(|s| s.starts_with("job_"))
        .map(ToString::to_string);
    let pass = scoreboard_pass_count(Some(&doc));
    BoardRunOutcome {
        doc: Some(doc),
        pass,
        job_id,
        error: None,
    }
}

/// A count as gen3's `%s` renders it: the number, or `None`.
fn py_opt(n: Option<i64>) -> String {
    n.map_or_else(|| "None".to_string(), |v| v.to_string())
}

fn run_dropped(prev_doc: Option<&Value>, run: &BoardRunOutcome) -> bool {
    run.pass.is_some() && compare_boards(prev_doc, run.doc.as_ref()).drop_seen()
}

pub struct WorkerOptions<'a> {
    pub global_dir: &'a Path,
    pub repo: Option<&'a Path>,
    pub log: Option<&'a Path>,
    pub read: Option<&'a BTreeMap<String, Value>>,
    pub timeout_s: Option<u64>,
    pub cores: u32,
    pub smoke_timeout_s: u64,
    pub fleet_bin: Option<&'a Path>,
    pub fab_bin: Option<&'a Path>,
    pub premise_id: Option<&'a str>,
    pub warming_timeout_s: Option<f64>,
    pub on_live_release: Option<bool>,
    pub key_file: Option<&'a str>,
    pub environ: Option<&'a BTreeMap<String, String>>,
    pub now: Option<f64>,
    pub front_restart_override: Option<Option<f64>>,
    /// The worker program a detached dispatch launches (gen3 `worker_argv`'s `sys.executable -m fabd.scoreboardfollow`,
    /// the running program itself); None names [`WORKER_BIN`] on PATH.
    pub worker_bin: Option<&'a Path>,
}

#[allow(clippy::too_many_arguments)]
pub fn run_worker(
    new_sha: &str,
    opts: &WorkerOptions<'_>,
    board_runner: &mut dyn BoardRunner,
    smoke_runner: &mut dyn SmokeRunner,
    alert_runner: &mut dyn AlertRunner,
    sleep_fn: &mut dyn FnMut(f64),
    monotonic_fn: &mut dyn FnMut() -> f64,
) -> Value {
    let decision = needs_run(opts.global_dir, new_sha, opts.read);
    let sb_file = decision.scoreboard_file;
    if !decision.should_run {
        log_line(opts.log, &format!("{} ({})", decision.status, decision.reason));
        return json!({
            "status": decision.status,
            "published": false,
            "reason": decision.reason,
            "main_sha": new_sha,
            "scoreboard_path": sb_file.display().to_string(),
        });
    }
    let corpus = match decision.corpus {
        Some(c) => c,
        None => {
            return json!({
                "status": SKIPPED,
                "published": false,
                "reason": "corpus missing",
                "main_sha": new_sha,
                "scoreboard_path": sb_file.display().to_string(),
            });
        }
    };
    let cfg = settings(opts.read);
    let bound_s = opts.timeout_s.unwrap_or(cfg.autorun_timeout_s);
    let state = opts.global_dir.join(STATE_SUBDIR);
    if let Err(e) = fs::create_dir_all(&state) {
        let why = format!("OSError: {e} (fail-open)");
        log_line(opts.log, &why);
        return json!({
            "status": FAILED,
            "published": false,
            "reason": why,
            "main_sha": new_sha,
            "scoreboard_path": sb_file.display().to_string(),
        });
    }
    let lock_path = state.join(LOCK_NAME);
    let _lock = match LockGuard::try_exclusive(&lock_path) {
        Ok(g) => g,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            let why = format!("another scoreboard follow run holds {} (fail-open)", lock_path.display());
            log_line(opts.log, &why);
            return json!({
                "status": BUSY,
                "published": false,
                "reason": why,
                "main_sha": new_sha,
                "scoreboard_path": sb_file.display().to_string(),
            });
        }
        Err(e) => {
            let why = format!("OSError: {e} (fail-open)");
            log_line(opts.log, &why);
            return json!({
                "status": FAILED,
                "published": false,
                "reason": why,
                "main_sha": new_sha,
                "scoreboard_path": sb_file.display().to_string(),
            });
        }
    };

    let prev_doc = read_regular(&sb_file)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .filter(Value::is_object);
    let prev_live_smoke = read_live_smoke(Some(opts.global_dir));
    let smoke_opts = LiveSmokeOptions {
        global_dir: Some(opts.global_dir),
        log: opts.log,
        timeout_s: opts.smoke_timeout_s,
        fleet_bin: opts.fleet_bin,
        fab_bin: opts.fab_bin,
        premise_id: opts.premise_id,
        read: opts.read,
        warming_timeout_s: opts.warming_timeout_s,
        key_file: opts.key_file,
        environ: opts.environ,
        front_restart_override: opts.front_restart_override,
        now_wall: opts.now,
    };
    let live_smoke = run_live_verb_smoke(&smoke_opts, smoke_runner, sleep_fn, monotonic_fn);
    persist_live_smoke(opts.global_dir, &live_smoke);

    let native_route = live_native_route(opts.read);
    let argv = fab_argv(
        opts.repo,
        new_sha,
        &corpus,
        opts.cores,
        OUT_DIR,
        native_route.as_ref(),
    );
    let work = state.join(format!(
        "scoreboard-follow-{}-{}",
        std::process::id(),
        (now_unix_s() * 1000.0) as u64
    ));
    let _ = fs::create_dir_all(&work);

    let confirm_runs = cfg.ratchet_confirm_runs.max(1);
    log_line(
        opts.log,
        &format!(
            "starting 1-round rust-only scoreboard for {} (corpus={}, timeout={bound_s}s)",
            sha_prefix(new_sha),
            corpus.display()
        ),
    );
    let first = board_run(&argv, &work, 1, new_sha, board_runner, bound_s, opts.log);
    if let Some(ref err) = first.error {
        let why = format!("{err} for {} (fail-open)", sha_prefix(new_sha));
        log_line(opts.log, &why);
        let alert_opts = AlertOptions {
            global_dir: Some(opts.global_dir),
            log: opts.log,
            fleet_bin: opts.fleet_bin,
            on_live_release: opts.on_live_release,
            key_file: opts.key_file,
            read: opts.read,
            environ: opts.environ,
            now: opts.now,
            ..AlertOptions::default()
        };
        let ratchet = alert_ratchet(
            new_sha,
            None,
            None,
            Some(&live_smoke),
            prev_live_smoke.as_ref(),
            &alert_opts,
            alert_runner,
        );
        let _ = fs::remove_dir_all(&work);
        return json!({
            "status": FAILED,
            "published": false,
            "reason": why,
            "main_sha": new_sha,
            "scoreboard_path": sb_file.display().to_string(),
            "live_smoke": live_smoke,
            "ratchet": ratchet,
        });
    }

    let prev_pass = scoreboard_pass_count(prev_doc.as_ref());
    let mut runs = vec![first];
    let mut unavailable: Option<String> = None;
    while runs.len() < confirm_runs && runs.last().is_some_and(|r| run_dropped(prev_doc.as_ref(), r)) {
        let last = runs.last().expect("runs non-empty");
        log_line(
            opts.log,
            &format!(
                "pass {} -> {} on {} ({}); confirming with board run {} of {confirm_runs}",
                py_opt(prev_pass),
                py_opt(last.pass),
                sha_prefix(new_sha),
                last.job_id.as_deref().unwrap_or("None"),
                runs.len() + 1
            ),
        );
        let again = board_run(&argv, &work, runs.len() + 1, new_sha, board_runner, bound_s, opts.log);
        let unavail = again.error.clone().or_else(|| {
            again
                .pass
                .is_none()
                .then(|| "scoreboard has no pass count".to_string())
        });
        if let Some(reason) = unavail {
            log_line(
                opts.log,
                &format!(
                    "confirming board run {} for {}: {reason}; the drop stays unconfirmed and alerts",
                    runs.len() + 1,
                    sha_prefix(new_sha)
                ),
            );
            unavailable = Some(reason);
            break;
        }
        runs.push(again);
    }

    let board_runs: Vec<Value> = runs
        .iter()
        .map(|r| json!({ "job_id": r.job_id, "pass": r.pass }))
        .collect();
    // Same code, different nodes: judge and publish the highest pass count. Reverse so ties
    // keep the first run, as in gen3's max. Only a first-run drop ever gets a rerun.
    let best = runs.iter_mut().rev().max_by_key(|r| r.pass).expect("runs non-empty");
    let drop_check = if unavailable.is_some() {
        DROP_UNAVAILABLE
    } else if board_runs.len() > 1 && !run_dropped(prev_doc.as_ref(), best) {
        DROP_SUSPECT
    } else {
        DROP_CONFIRMED
    };

    let mut doc = best.doc.take().unwrap_or_else(|| json!({}));
    if let Some(obj) = doc.as_object_mut() {
        obj.insert("live_smoke".to_string(), live_smoke.clone());
        obj.insert("board_runs".to_string(), json!(board_runs));
    }
    if drop_check != DROP_UNAVAILABLE {
        if let Err(e) = publish_scoreboard(&doc, &sb_file, new_sha) {
            let why = format!("OSError: {e} (fail-open)");
            log_line(opts.log, &why);
            let _ = fs::remove_dir_all(&work);
            return json!({
                "status": FAILED,
                "published": false,
                "reason": why,
                "main_sha": new_sha,
                "scoreboard_path": sb_file.display().to_string(),
            });
        }
    }
    let suspect = if drop_check == DROP_SUSPECT {
        let joined: Vec<String> = runs
            .iter()
            .map(|r| {
                format!(
                    "{} pass={}",
                    r.job_id.as_deref().unwrap_or("job_unknown"),
                    py_opt(r.pass)
                )
            })
            .collect();
        log_line(
            opts.log,
            &format!(
                "suspect vertex drop on {}, not alerted: {}",
                sha_prefix(new_sha),
                joined.join(", ")
            ),
        );
        Some(json!({
            "prev_pass": prev_pass,
            "confirm_runs": confirm_runs,
            "runs": board_runs,
        }))
    } else {
        None
    };

    let alert_opts = AlertOptions {
        global_dir: Some(opts.global_dir),
        log: opts.log,
        fleet_bin: opts.fleet_bin,
        on_live_release: opts.on_live_release,
        key_file: opts.key_file,
        read: opts.read,
        environ: opts.environ,
        now: opts.now,
        drop_check,
        drop_reason: unavailable.as_deref(),
        ..AlertOptions::default()
    };
    let mut ratchet = alert_ratchet(
        new_sha,
        prev_doc.as_ref(),
        Some(&doc),
        Some(&live_smoke),
        prev_live_smoke.as_ref(),
        &alert_opts,
        alert_runner,
    );
    if let Some(obj) = ratchet.as_object_mut() {
        obj.insert("board_runs".to_string(), json!(board_runs));
        obj.insert("suspect_drop".to_string(), suspect.unwrap_or(Value::Null));
    }
    let (status, why) = if drop_check == DROP_UNAVAILABLE {
        (
            UNCONFIRMED,
            format!(
                "unconfirmed pass drop on {} ({}); kept {} at pass {}",
                sha_prefix(new_sha),
                unavailable.as_deref().unwrap_or("unreadable"),
                sb_file.display(),
                py_opt(prev_pass)
            ),
        )
    } else {
        (PUBLISHED, format!("published {}", sha_prefix(new_sha)))
    };
    log_line(
        opts.log,
        &format!(
            "{why} ({}; live_smoke={})",
            doc.get("summary_line").and_then(Value::as_str).unwrap_or(""),
            live_smoke.get("status").and_then(Value::as_str).unwrap_or("")
        ),
    );
    let _ = fs::remove_dir_all(&work);
    json!({
        "status": status,
        "published": status == PUBLISHED,
        "reason": why,
        "main_sha": new_sha,
        "scoreboard_path": sb_file.display().to_string(),
        "summary_line": doc.get("summary_line").cloned().unwrap_or(Value::Null),
        "live_smoke": live_smoke,
        "ratchet": ratchet,
    })
}

pub fn trigger_on_flip_detached<F>(
    new_sha: &str,
    opts: &WorkerOptions<'_>,
    mut spawner: F,
) -> Value
where
    F: FnMut(&[String], &str, Option<&Path>, Option<&Path>) -> io::Result<SpawnInfo>,
{
    let decision = needs_run(opts.global_dir, new_sha, opts.read);
    let sb_file = decision.scoreboard_file;
    if !decision.should_run {
        log_line(opts.log, &format!("{} ({})", decision.status, decision.reason));
        return json!({
            "status": decision.status,
            "dispatched": false,
            "published": false,
            "reason": decision.reason,
            "main_sha": new_sha,
            "scoreboard_path": sb_file.display().to_string(),
        });
    }
    let cfg = settings(opts.read);
    let bound_s = opts.timeout_s.unwrap_or(cfg.autorun_timeout_s);
    let state = opts.global_dir.join(STATE_SUBDIR);
    if let Err(e) = fs::create_dir_all(&state) {
        let why = format!("OSError: {e} (fail-open)");
        log_line(opts.log, &why);
        return json!({
            "status": FAILED,
            "dispatched": false,
            "published": false,
            "reason": why,
            "main_sha": new_sha,
            "scoreboard_path": sb_file.display().to_string(),
        });
    }
    let lock_path = state.join(LOCK_NAME);
    match lock_is_busy(&lock_path) {
        Ok(true) => {
            let why = format!("another scoreboard follow run holds {} (fail-open)", lock_path.display());
            log_line(opts.log, &why);
            return json!({
                "status": BUSY,
                "dispatched": false,
                "published": false,
                "reason": why,
                "main_sha": new_sha,
                "scoreboard_path": sb_file.display().to_string(),
            });
        }
        Ok(false) => {}
        Err(e) => {
            let why = format!("OSError: {e} (fail-open)");
            log_line(opts.log, &why);
            return json!({
                "status": FAILED,
                "dispatched": false,
                "published": false,
                "reason": why,
                "main_sha": new_sha,
                "scoreboard_path": sb_file.display().to_string(),
            });
        }
    }
    let argv = worker_argv(
        new_sha,
        opts.global_dir,
        opts.repo,
        opts.log,
        Some(bound_s),
        opts.cores,
        opts.worker_bin.and_then(Path::to_str),
    );
    match spawner(&argv, new_sha, opts.repo, opts.log) {
        Ok(info) => {
            let detail = if let Some(ref u) = info.unit {
                format!("unit={u}")
            } else if let Some(p) = info.pid {
                format!("pid={p}")
            } else {
                "detached".to_string()
            };
            let why = format!(
                "dispatched detached worker for {} via {} ({detail})",
                sha_prefix(new_sha),
                info.backend
            );
            log_line(opts.log, &why);
            json!({
                "status": DISPATCHED,
                "dispatched": true,
                "published": false,
                "backend": info.backend,
                "unit": info.unit,
                "pid": info.pid,
                "argv": argv,
                "reason": why,
                "main_sha": new_sha,
                "scoreboard_path": sb_file.display().to_string(),
            })
        }
        Err(e) => {
            let why = format!("OSError: {e} (fail-open)");
            log_line(opts.log, &why);
            json!({
                "status": FAILED,
                "dispatched": false,
                "published": false,
                "reason": why,
                "main_sha": new_sha,
                "scoreboard_path": sb_file.display().to_string(),
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn trigger_on_flip<F>(
    new_sha: &str,
    opts: &WorkerOptions<'_>,
    detach: bool,
    spawner: F,
    board_runner: &mut dyn BoardRunner,
    smoke_runner: &mut dyn SmokeRunner,
    alert_runner: &mut dyn AlertRunner,
    sleep_fn: &mut dyn FnMut(f64),
    monotonic_fn: &mut dyn FnMut() -> f64,
) -> Value
where
    F: FnMut(&[String], &str, Option<&Path>, Option<&Path>) -> io::Result<SpawnInfo>,
{
    if !detach {
        return run_worker(
            new_sha,
            opts,
            board_runner,
            smoke_runner,
            alert_runner,
            sleep_fn,
            monotonic_fn,
        );
    }
    trigger_on_flip_detached(new_sha, opts, spawner)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliArgs {
    pub worker_mode: bool,
    pub detach: bool,
    pub sha: String,
    pub global_dir: Option<PathBuf>,
    pub repo: Option<PathBuf>,
    pub log: Option<PathBuf>,
    pub timeout_s: Option<u64>,
    pub cores: u32,
}

pub fn parse_cli_args(args: &[String]) -> Result<CliArgs, String> {
    let (worker_mode, mut idx) = match args.first().map(String::as_str) {
        Some("--run") => (true, 1),
        Some("run") => (false, 1),
        other => return Err(format!("expected '--run' or 'run', got {other:?}")),
    };
    let mut detach = false;
    let mut sha = None;
    let mut global_dir = None;
    let mut repo = None;
    let mut log = None;
    let mut timeout_s = None;
    let mut cores = 4u32;
    while idx < args.len() {
        match args[idx].as_str() {
            "--detach" if !worker_mode => {
                detach = true;
                idx += 1;
            }
            "--sha" => {
                sha = Some(args.get(idx + 1).ok_or("--sha requires a value")?.clone());
                idx += 2;
            }
            "--global-dir" => {
                global_dir = Some(PathBuf::from(args.get(idx + 1).ok_or("--global-dir requires a value")?));
                idx += 2;
            }
            "--repo" => {
                repo = Some(PathBuf::from(args.get(idx + 1).ok_or("--repo requires a value")?));
                idx += 2;
            }
            "--log" => {
                log = Some(PathBuf::from(args.get(idx + 1).ok_or("--log requires a value")?));
                idx += 2;
            }
            "--timeout-s" => {
                let raw = args.get(idx + 1).ok_or("--timeout-s requires a value")?;
                timeout_s = Some(raw.parse::<u64>().map_err(|_| format!("invalid --timeout-s: {raw}"))?);
                idx += 2;
            }
            "--cores" => {
                let raw = args.get(idx + 1).ok_or("--cores requires a value")?;
                cores = raw.parse::<u32>().map_err(|_| format!("invalid --cores: {raw}"))?;
                idx += 2;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    let sha = sha.ok_or("--sha is required")?;
    Ok(CliArgs {
        worker_mode,
        detach,
        sha,
        global_dir,
        repo,
        log,
        timeout_s,
        cores,
    })
}

/// gen3 `main` (scoreboardfollow.py:1821-1856): `--run ...` runs the worker synchronously; `run [--detach] ...` is the
/// release follower's trigger. Prints the result as one sorted JSON object and exits 0; a bad command line exits 2
/// (argparse's code). `--global-dir` defaults to `releasefollow.fleet_global()` (`<fleet home>/_global`).
pub fn main_with_args(args: &[String]) -> i32 {
    let cli = match parse_cli_args(args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{WORKER_BIN}: error: {e}");
            return 2;
        }
    };
    let Some(global) = cli.global_dir.clone().or_else(|| fleet_global(None)) else {
        eprintln!("{WORKER_BIN}: error: no --global-dir and no fleet home (HOME is unset)");
        return 2;
    };
    let self_exe = std::env::current_exe().ok();
    let opts = WorkerOptions {
        global_dir: &global,
        repo: cli.repo.as_deref(),
        log: cli.log.as_deref(),
        read: None,
        timeout_s: cli.timeout_s,
        cores: cli.cores,
        smoke_timeout_s: LIVE_SMOKE_TIMEOUT_S,
        fleet_bin: None,
        fab_bin: None,
        premise_id: None,
        warming_timeout_s: None,
        on_live_release: None,
        key_file: None,
        environ: None,
        now: None,
        front_restart_override: None,
        worker_bin: self_exe.as_deref(),
    };
    let started = Instant::now();
    let mut monotonic = move || started.elapsed().as_secs_f64();
    let mut sleep = |s: f64| thread::sleep(fleetd_infra::time::safe_duration_secs(s.max(0.0)));
    let result = if cli.worker_mode {
        run_worker(
            &cli.sha,
            &opts,
            &mut ProcessBoardRunner,
            &mut ProcessSmokeRunner,
            &mut ProcessAlertRunner,
            &mut sleep,
            &mut monotonic,
        )
    } else {
        trigger_on_flip(
            &cli.sha,
            &opts,
            cli.detach,
            spawn_detached,
            &mut ProcessBoardRunner,
            &mut ProcessSmokeRunner,
            &mut ProcessAlertRunner,
            &mut sleep,
            &mut monotonic,
        )
    };
    println!("{}", encode_compact_sorted(&result).unwrap_or_else(|_| "{}".to_string()));
    0
}
