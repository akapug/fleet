//! The expert library: `fleet expert` and `fleet session experts`, over ONE registry, `<global>/session-experts.json` (an object keyed by session id).
//!
//! Every read-modify-write holds the sibling `session-experts.json.lock` for [`LOCK_WAIT_S`] (2 s), reads the file
//! strictly ([`read_strict`]: a registry that will not parse is refused, never rewritten as `{}`, which would erase every
//! other expert) and replaces it whole (fleetd_infra::fs::replace_atomic). A busy registry writes nothing.
//!
//! Served: `expert list | who | for-files | expire | build | rebuild | open | ask | ask --status | ask --dry-run`, and `session
//! experts` bare, `--register`, `--refresh`, `--retire`, `--drift-apply`. A live `ask` runs on a fork of the session
//! ([`crate::expert_fork`]), never on the session itself. Refused by name with nothing written (rc 2): `open --at` (the
//! elder door), `open --apply` on the Claude --bg host, and a cross-family `ask`.

use crate::expert_sources::{self, Keeper};
use crate::pytext::{clip, epoch_ts, py_repr, truthy};
use fleetd_infra::duty::CliAnswer;
use fleetd_infra::filecache::{hold_newest, touch, FileStamp};
use fleetd_infra::fs::{LockGuard, ReplaceOptions};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const FILE: &str = "session-experts.json";
pub const BUSY_RC: i32 = 75;

pub const USAGE: &str = "usage: fleet expert list [--json]\n       fleet expert ask <topic|session>[,TOPIC[,TOPIC]] <question...> [--wait] [--repo PATH] [--family FAMILY] [--cold] [--dry-run] [--json]\n       fleet expert ask --status <ask_id> [--wait] [--json]\n       fleet expert open <topic> [--repo PATH] [--family FAMILY] [--at SHA] [--apply] [--json]\n       fleet expert open <topic> --goal TEXT [--apply] [--dry-run] [--thin WHY]\n       fleet expert build <topic> [--tasks T1,T2] [--words W1,W2] [--session AGENT|SID] [--rows R1,R2] [--files F1,F2] [--repo PATH] [--seat NAME] [--limit N] [--until TIME] [--dry-run [--text]] [--json]\n       fleet expert who <path|words...> [--json]\n       fleet expert for-files <path...> [--json]\n       fleet expert expire [--topic TOPIC] [--apply] [--json]\n       fleet expert rebuild <topic> [--repo PATH] [--dry-run] [--json]";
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

/// Idle seconds before a warm expert is archived by the idle expiry pass.
pub const IDLE_EXPIRE_S: f64 = 3600.0;
/// Seconds to wait for `session-experts.json.lock` on registry read-modify-write.
pub const LOCK_WAIT_S: f64 = 2.0;

/// What the idle pass and `expert expire` use: idle expiry bound, lock wait bound, and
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
    /// `experts.seed_target_tokens`: the size `fleet expert build` fills a new expert's memory to, from what cv holds.
    pub seed_target_tokens: i64,
    /// `experts.seed_floor_tokens`: a new expert whose memory is smaller is not opened without `--thin WHY`.
    pub seed_floor_tokens: i64,
    /// `agy_step_max_bytes`: byte ceiling on the single step text ported into an agy expert store.
    pub agy_step_max_bytes: usize,
    /// `seatconfig.auto_compact_window`: the window a build names its memory's share of.
    pub window_tokens: i64,
    pub cv_exe: String,
    pub cv_timeout_s: f64,
    pub stale_d: i64,
    pub face_max_chars: usize,
    pub sessions_all: usize,
    pub cv_tmpdir: Option<String>,
    pub(crate) ask_model: String,
    pub(crate) ask_timeout_s: f64,
    /// Longest an expert woken for a goal runs (3600 s).
    pub(crate) awake_max_s: f64,
    /// `experts.build_receipt_wait_s`: how long `fleet expert build` packs before it answers its number. A pack not
    /// over in this time runs on under its record, and the build answers its build_id instead.
    pub(crate) build_receipt_wait_s: f64,
    /// `experts.ask_warm_ttl_s`: the ceiling on the prompt-cache TTL a session is judged warm against.
    pub(crate) ask_warm_ttl_s: f64,
    /// `ask_max_tokens`: the context past which an ask, which writes all of it to the cache again, wants
    /// `--cold`. 0 is no line.
    pub(crate) ask_max_tokens: i64,
    /// `seats.claude_exe`: the Claude Code program a fork runs.
    pub(crate) claude_exe: String,
    /// `experts.ask_allowed_tools`: the tools an ask's fork may run; it is refused every other call.
    pub(crate) ask_allowed_tools: Vec<String>,
    /// `experts.ask_stream_keep_kib`: how much of a fork's stream-json tail is kept beside its ask record, in KiB.
    pub(crate) ask_stream_keep_kib: usize,
    /// `experts.ask_code_age_gap_days`: experts asked together whose code ages differ by more are named ([`head_lines`]).
    pub(crate) ask_code_age_gap_days: i64,
    /// `door.hook_homes`: the Claude config homes a session id's transcript is looked up under.
    pub(crate) hook_homes: Vec<String>,
    /// `compaction.fold_journal_dirs`: the folders whose pages a build reads when a row names one.
    pub(crate) journal_dirs: Vec<String>,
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
        let ask_model = "claude-opus-5-5".to_owned();
        let ask_timeout_s = 180.0;
        let ask_warm_ttl_s = 3600.0;
        let ask_max_tokens = 350_000_i64;
        let awake_max_s = 3600.0;
        let build_receipt_wait_s = 5.0;
        let claude_exe = match get("seats.claude_exe") {
            Ok(Value::String(s)) if !s.trim().is_empty() => s.trim().to_owned(),
            Ok(Value::String(_)) | Ok(Value::Null) | Err(_) => "claude".to_owned(),
            Ok(other) => return Err(format!("seats.claude_exe is not text ({other})")),
        };
        const ASK_ALLOWED_TOOLS: &[&str] = &["Read", "Grep", "Glob"];
        let ask_allowed_tools: Vec<String> = ASK_ALLOWED_TOOLS.iter().map(|s| (*s).to_owned()).collect();
        let ask_stream_keep_kib = 256;
        // A whole number of 0 or more with a shipped default: token counts, and days.
        let tokens_or = |key: &str, default: i64| -> Result<i64, String> {
            match get(key) {
                Ok(Value::Null) | Err(_) => Ok(default),
                Ok(_) => Ok(num(key)?.max(0.0) as i64),
            }
        };
        let seed_target_tokens = 150_000;
        const SEED_FLOOR_TOKENS_DEFAULT: i64 = 40_000;
        let seed_floor_tokens = SEED_FLOOR_TOKENS_DEFAULT;
        let agy_step_max_bytes = 180_000_usize;
        let window_tokens = tokens_or("seatconfig.auto_compact_window", 1_000_000)?.max(1);
        let ask_code_age_gap_days = 2;
        let list = |key: &str| -> Vec<String> {
            match get(key) {
                Ok(Value::Array(words)) => words.iter().filter_map(Value::as_str).map(str::to_owned).collect(),
                Ok(Value::String(s)) => s.split(|c: char| c == ',' || c.is_whitespace()).filter(|w| !w.is_empty()).map(str::to_owned).collect(),
                _ => Vec::new(),
            }
        };
        let (hook_homes, journal_dirs) = (list("door.hook_homes"), list(crate::fold::JOURNAL_DIRS_SETTING));
        Ok(Knobs {
            expiry: Expiry {
                idle_s: IDLE_EXPIRE_S,
                lock_wait_s: LOCK_WAIT_S,
                bg_host: truthy(&get("experts.claude_bg_host")?),
            },
            diff_rebuild_lines: 400,
            ask_code_age_gap_days,
            cross_family_pack_tokens: 60_000,
            seed_target_tokens,
            seed_floor_tokens,
            agy_step_max_bytes,
            window_tokens,
            cv_exe,
            cv_timeout_s: 30.0,
            stale_d: 14,
            face_max_chars: 48,
            sessions_all: 20_000,
            cv_tmpdir: tmpdir,
            ask_model,
            ask_timeout_s,
            ask_warm_ttl_s,
            ask_max_tokens,
            awake_max_s,
            build_receipt_wait_s,
            claude_exe,
            ask_allowed_tools,
            ask_stream_keep_kib,
            hook_homes,
            journal_dirs,
        })
    }
}

impl Knobs {
    /// The cv program, or the one line why no session can be packed or looked up: nothing is started without it.
    pub(crate) fn cv(&self) -> Result<String, String> {
        match crate::sessions::cv_here(&self.cv_exe) {
            Ok(read) => read,
            Err(_) => Err(format!("{}, so no expert session is packed or looked up; nothing ran", crate::sessions::NO_CV_HERE)),
        }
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

const REGISTRY_CACHE_CAP: usize = 8;

#[derive(Clone)]
struct CachedRegistry {
    path: PathBuf,
    stamp: FileStamp,
    table: Arc<Table>,
}

static REGISTRY_CACHE: OnceLock<Mutex<Vec<CachedRegistry>>> = OnceLock::new();

fn registry_cache() -> &'static Mutex<Vec<CachedRegistry>> {
    REGISTRY_CACHE.get_or_init(|| {
        Mutex::new(Vec::new())
    })
}

fn evict_registry_cache(path: &Path) {
    if let Some(cache) = REGISTRY_CACHE.get() {
        if let Ok(mut held) = cache.lock() {
            held.retain(|e| e.path != path);
        }
    }
}

fn read_uncached(global: &Path) -> Result<Table, String> {
    let path = registry_path(global);
    match fleetd_infra::fs::read_regular(&path) {
        Ok(bytes) => read_strict(&bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Table::new()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// The registry as it stands: empty when the file is absent, Err when it does not read strictly.
/// Settled regular files hit the bounded `FileStamp` cache (0 B disk read).
pub fn read(global: &Path) -> Result<Table, String> {
    let path = registry_path(global);
    let cache = registry_cache();
    let pre_stamp = FileStamp::of_file(&path);
    if let Some(stamp) = pre_stamp {
        if stamp.settled() {
            if let Ok(mut held) = cache.lock() {
                if let Some(pos) = held.iter().position(|e| e.path == path && e.stamp == stamp) {
                    let table = Arc::clone(&held[pos].table);
                    touch(&mut held, pos);
                    return Ok((*table).clone());
                }
            }
        }
    } else {
        evict_registry_cache(&path);
    }
    let bytes = match fleetd_infra::fs::read_regular(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            evict_registry_cache(&path);
            return Ok(Table::new());
        }
        Err(e) => {
            evict_registry_cache(&path);
            return Err(format!("{}: {e}", path.display()));
        }
    };
    let table = match read_strict(&bytes) {
        Ok(t) => t,
        Err(e) => {
            evict_registry_cache(&path);
            return Err(e);
        }
    };
    if let Some(stamp) = pre_stamp {
        if FileStamp::of_file(&path) == Some(stamp) {
            if let Ok(mut held) = cache.lock() {
                hold_newest(
                    &mut held,
                    REGISTRY_CACHE_CAP,
                    CachedRegistry {
                        path: path.clone(),
                        stamp,
                        table: Arc::new(table.clone()),
                    },
                    |a, b| a.path == b.path,
                );
            }
        }
    }
    Ok(table)
}

fn prune_seed_text(table: &mut Table) {
    for row in table.values_mut() {
        for key in ["seed_rows", "seed_tasks"] {
            let Some(Value::Array(seeds)) = row.get_mut(key) else { continue };
            for seed in seeds.iter_mut() {
                if let Some(seed) = seed.as_object_mut() {
                    seed.remove("text");
                }
            }
        }
    }
}

// writes: fleet's own
fn write(global: &Path, table: &Table) -> Result<(), String> {
    let path = registry_path(global);
    let doc = serde_json::to_string_pretty(table).map_err(|e| e.to_string())?;
    let res = fleetd_infra::fs::replace_atomic(&path, doc.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", path.display()));
    evict_registry_cache(&path);
    res
}

/// One read-modify-write under the lock: `edit` answers its result and whether it changed the table; a changed table is
/// written whole, an unchanged one is not touched.
pub(crate) fn with_table<T>(global: &Path, wait_s: f64, edit: impl FnOnce(&mut Table) -> Result<(T, bool), Fault>) -> Result<T, Fault> {
    let _guard = lock(global, wait_s)?;
    let mut table = read_uncached(global)?;
    let (out, changed) = edit(&mut table)?;
    if changed {
        prune_seed_text(&mut table);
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

pub(crate) fn transcript_tokens(bytes: u64) -> i64 {
    (bytes / 4) as i64
}

/// A session's transcript size in tokens, read from the file it stands on: the row's own `transcript` field first, else the newest transcript under the Claude config homes `homes` names (the ask's own [`crate::expert_fork::locate`] door, minus its restore).
pub(crate) fn transcript_tokens_of(row: &Map<String, Value>, homes: &[PathBuf], sid: &str) -> Option<i64> {
    let named = text(row, "transcript").map(Path::new);
    let found = named
        .as_ref()
        .and_then(|p| fleetd_infra::transcript::in_folder(p.parent()?, sid))
        .or_else(|| {
            homes.iter().find_map(|home| {
                fleetd_infra::transcript::newest_transcript(&home.display().to_string(), sid)
                    .and_then(|path| fleetd_infra::transcript::in_folder(path.parent()?, sid))
            })
        })
        .map(|(path, meta)| {
            // A packed twin reads its plain bytes: the size the plain file would hold.
            if fleetd_infra::transcript::is_packed(&path) {
                std::fs::symlink_metadata(fleetd_infra::transcript::plain_name(&path)).map(|m| m.len()).unwrap_or_else(|_| meta.len())
            } else {
                meta.len()
            }
        });
    found.map(transcript_tokens)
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

pub(crate) fn git(repo: &str, args: &[&str]) -> Option<fleetd_infra::child::Bounded> {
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

pub fn diff_since_commit(repo: &str, since: &str, files: &[String], max_chars: usize, patch_lines: i64) -> Value {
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
    // Judged whole, before any clip: a clipped text can lose the line that says what it holds.
    let kept = |text: String| if holds_secret(&text) { "(left out: it holds a secret's shape)".to_owned() } else { text };
    let patch = if lines > 0 && lines <= patch_lines { run("--unified=2").map(|d| clip(&kept(d.out_text()), max_chars)).unwrap_or_default() } else { String::new() };
    json!({"ok": true, "head": tip, "lines": lines, "stat": kept(stat.out_text().trim().to_owned()), "patch": patch})
}

/// Whether `text` holds a secret's shape, each line also read without a diff's mark.
pub(crate) fn holds_secret(text: &str) -> bool {
    let bare: Vec<&str> = text.lines().map(|l| l.strip_prefix(['+', '-', ' ']).unwrap_or(l)).collect();
    let bare = bare.join("\n");
    fleetd_infra::regex::secret_patterns_default().iter().any(|(_, shape)| shape.is_match(text) || shape.is_match(&bare))
}

/// Whether a file's name is a secret's: it holds a secret's shape, or it is a name secrets are kept under.
fn secret_name(name: &str) -> bool {
    let last = Path::new(name).file_name().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
    let kept_under = last == ".env" || last.starts_with(".env.") || last.ends_with(".key") || last.ends_with(".pem")
        || ["id_rsa", "id_ed25519", "credentials", "credentials.json"].contains(&last.as_str());
    kept_under || holds_secret(name)
}

pub fn decide_strategy(k: &Knobs, row: &Map<String, Value>, repo: Option<&str>, family: Option<&str>, now: f64, read: bool) -> Value {
    let stamp = |repo: &str| read.then(|| commit_stamp(repo)).flatten();
    let harness = text(row, "harness").unwrap_or("claude").to_lowercase();
    let req = family.unwrap_or("").trim().to_lowercase();
    let row_repo = text(row, "repo");
    if row.get("builtin") == Some(&json!(true)) {
        let target_fam = if req.is_empty() { harness.as_str() } else { req.as_str() };
        return json!({
            "mode": "bounded-pack",
            "reason": format!("built-in seed ({target_fam}): bounded cv pack starts any family from one seed"),
            "diff": null,
            "head": stamp(repo.or(row_repo).unwrap_or(""))
        });
    }
    if !req.is_empty()
        && ![harness.as_str(), "claude-native", "claude-proxy"].contains(&req.as_str())
        && !(req == "claude" && harness.starts_with("claude"))
        && !(is_agy_harness(&req) && is_agy_harness(&harness))
    {
        return json!({"mode": "bounded-pack", "reason": format!("cross-family ({harness} -> {req}): bounded cv pack avoids whole-session port"),
            "diff": null, "head": stamp(repo.or(row_repo).unwrap_or(""))});
    }
    let last = parse_iso(used_of(row));
    let warm = row.get("state").and_then(Value::as_str) == Some("warm") && last.is_some_and(|t| now - t < k.expiry.idle_s);
    let target = repo.or(row_repo);
    let (Some(target), Some(built)) = (target, text(row, "built_at_commit")) else {
        let reason = if warm { "warm cache hit" } else { "no built_at_commit stamp; resuming archived session" };
        return json!({"mode": if warm { "resume-warm" } else { "resume" }, "reason": reason, "diff": null, "head": target.and_then(stamp)});
    };
    if !read {
        return json!({"mode": "unread", "reason": "a dry run does not read the code's change since the build", "diff": null, "head": null});
    }
    let limit = k.diff_rebuild_lines;
    let diff = diff_since_commit(target, built, &files_of(row), 16_000, limit);
    let short = clip(built, 12);
    if diff["ok"] != json!(true) {
        return json!({"mode": "unknown-diff", "reason": format!("UNKNOWN diff since {short} (git diff failed); not claiming unchanged"),
            "head": diff["head"].clone(), "diff": diff});
    }
    let lines = diff["lines"].as_i64().unwrap_or(0);
    let (mode, reason) = if lines == 0 {
        (if warm { "resume-warm" } else { "resume" }, format!("at built_at_commit {short}"))
    } else if lines <= limit {
        ("resume-with-diff", format!("{lines} diff lines since {short} <= {limit} threshold"))
    } else {
        (REPACK, format!("{lines} diff lines since {short} > {limit} threshold; recipe rebuild cheaper than large diff"))
    };
    json!({"mode": mode, "reason": reason, "head": diff["head"].clone(), "diff": diff})
}

pub fn session_out_dir(global: &Path) -> PathBuf {
    let claude_home = global.parent().unwrap_or(global).join("fleet-claude-home");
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
    let candidate = global.parent().unwrap_or(global).join("fleet-claude-home");
    candidate.is_dir().then(|| candidate.display().to_string())
}

/// The registry's default harness word, stamped when a build names no target seat and the row carries none. Every
/// reader of the registry assumes this word when `harness` is absent ([`is_claude_harness`], [`decide_strategy`],
/// fleetd-console estate_readers `read_experts`), so it is the default's default and never a claim about a seat.
pub const DEFAULT_HARNESS: &str = "claude";
/// The cv `--harness` word an Antigravity (`agy`) expert ports into and registers under.
pub const ANTIGRAVITY_HARNESS: &str = "antigravity";

pub(crate) fn is_agy_harness(harness: &str) -> bool {
    let h = harness.trim();
    h.eq_ignore_ascii_case(ANTIGRAVITY_HARNESS) || h.eq_ignore_ascii_case("agy")
}

pub(crate) fn is_agy_row(row: &Map<String, Value>) -> bool {
    text(row, "harness").is_some_and(is_agy_harness)
}

/// A Claude seat (`claude-native`, `claude-proxy`) packs through cv's own `claude` vocabulary: fleet's transport words
/// are not cv harness names (cv 0.20.0 answers `unknown target harness: claude-native`). An `agy` vendor seat packs as
/// Claude JSONL and ports into its `antigravity` store (`cv port --harness antigravity`) without setting `recipe.rs`'s
/// `AGY_PORT.cv` (which switches folding). Cursor's `cv` word is refused explicitly because cv cannot write cursor.
/// Every other vendor family packs under `FoldPort.cv`.
///
/// `None` for `seat` reads the row's own stamp, else [`DEFAULT_HARNESS`].
pub fn resolve_pack_harness(state_root: Option<&Path>, seat: Option<&str>, row: &Map<String, Value>) -> Result<String, String> {
    let Some(seat) = seat.map(str::trim).filter(|s| !s.is_empty()) else {
        let stamped = text(row, "harness").unwrap_or(DEFAULT_HARNESS).to_lowercase();
        if stamped == "cursor" {
            return Err("cv target cursor cannot be written by cv; nothing ran".to_owned());
        }
        return Ok(stamped);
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
    if family == "agy" {
        return Ok(ANTIGRAVITY_HARNESS.to_owned());
    }
    match crate::foldresume::fold_port(&record).and_then(|port| port.cv) {
        Some("cursor") => Err(format!("seat {seat} ({family}) uses cv target cursor, which cv cannot write; nothing ran")),
        Some(cv) => Ok(cv.to_owned()),
        None if family.is_empty() => Err(format!("seat {seat} ({harness}) matches no family in the recipe, so no harness packs an expert from it; nothing ran")),
        None => Err(format!("seat {seat} ({family}) names no cv port, so no harness packs an expert from it; nothing ran")),
    }
}

pub fn build_topic_session(k: &Knobs, topic: &str, repo: Option<&str>, out_dir: &Path, limit: i64, harness: &str, sessions: &[String]) -> Result<(String, Option<String>, i64), String> {
    let cv = k.cv()?;
    std::fs::create_dir_all(out_dir).map_err(|e| format!("cv pack --format session failed: {}: {e}", out_dir.display()))?;
    let mut cmd = Command::new(cv);
    cmd.args(["pack", "--format", "session", "--harness", harness, "--limit"])
        .arg(limit.max(1).to_string())
        .arg("--out").arg(out_dir);
    // `--session`: the pack reads those sessions alone, read-only, focused by the topic. Spelled with `=`, so a value
    // that starts with a dash stays a value.
    for src in sessions {
        cmd.arg(format!("--session={src}"));
    }
    // Many sessions make a memory, not a digest: longer excerpts, and cv answers from what it read inside the one cv bound.
    if sessions.len() > 1 {
        cmd.args(["--excerpt-bytes", &SEED_SESSION_BYTES.to_string(), "--wall-secs", &(k.cv_timeout_s.clamp(1.0, 600.0) as u64).to_string()]);
    }
    cmd.args(["--json", "--", topic])
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    if let Some(dir) = repo.map(Path::new).filter(|p| p.is_dir()).and_then(|p| std::fs::canonicalize(p).ok()) {
        cmd.current_dir(dir);
    }
    if let Some(tmp) = k.cv_tmpdir.as_deref().filter(|d| Path::new(d).is_dir()) {
        cmd.env("TMPDIR", tmp);
    }
    let bound = if sessions.len() > 1 { k.cv_timeout_s * 3.0 } else { k.cv_timeout_s };
    let done = fleetd_infra::child::bounded(&mut cmd, Some(b""), safe_duration_secs(bound, 0.1))
        .map_err(|e| format!("cv pack --format session failed: {e}"))?;
    if !done.finished() {
        return Err(format!("cv pack --format session failed: timed out after {:.0} s", bound));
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

/// The bytes of one message an excerpt of a filled memory shows, and about what one conversation adds to it.
const SEED_SESSION_BYTES: usize = 6000;
/// Hits asked of cv for each word.
const SEED_HITS: usize = 400;

/// One conversation cv found: how many of the words matched it, its best score, and whether only a single helper of its
/// session did.
#[derive(Debug, Clone)]
struct Found {
    id: String,
    helper: bool,
    words: usize,
    score: f64,
    from: f64,
    to: f64,
}

/// What `cv search` holds about `words`, best first: a lead's own conversation before a single helper's, then by how
/// many words match, then by score. One frozen call for all words, so no store of cv's is written.
fn recall(k: &Knobs, words: &[String]) -> Result<Vec<Found>, String> {
    let mut cmd = Command::new(k.cv()?);
    cmd.args(["search", "--frozen", "--batch", "--limit", &SEED_HITS.to_string()]).env("CV_FROZEN", "1");
    if let Some(tmp) = k.cv_tmpdir.as_deref().filter(|d| Path::new(d).is_dir()) {
        cmd.env("TMPDIR", tmp);
    }
    let asked: String = words.iter().map(|w| format!("{}\n", json!(w))).collect();
    let done = fleetd_infra::child::bounded(&mut cmd, Some(asked.as_bytes()), safe_duration_secs(k.cv_timeout_s, 0.1))
        .map_err(|e| format!("cv search failed: {e}"))?;
    if !done.finished() || !done.ok() {
        return Err(format!("cv search failed: {}", clip(done.err_text().trim(), 240)));
    }
    let mut found: BTreeMap<String, Found> = BTreeMap::new();
    let mut answered = 0;
    for doc in done.out_text().lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        let Some(hits) = doc.pointer("/answer/hits").and_then(Value::as_array) else { continue };
        answered += 1;
        for hit in hits {
            let Some(id) = hit.get("id").and_then(Value::as_str) else { continue };
            let at = |key: &str| hit.get(key).and_then(Value::as_f64).unwrap_or(0.0);
            let one = found.entry(id.to_owned()).or_insert_with(|| Found {
                id: id.to_owned(), helper: hit.get("agent_id").is_some_and(|a| !a.is_null()), words: 0, score: 0.0,
                from: at("created_at"), to: at("updated_at"),
            });
            one.words += 1;
            one.score = one.score.max(at("score"));
        }
    }
    if answered != words.len() {
        return Err(format!("cv search answered {answered} of {} words, so what it holds is unknown", words.len()));
    }
    let mut found: Vec<Found> = found.into_values().collect();
    found.sort_by(|a, b| a.helper.cmp(&b.helper).then(b.words.cmp(&a.words)).then(b.score.total_cmp(&a.score)));
    Ok(found)
}

/// The text of a pack nobody has asked: what `cv pack` put into its context and what `fleet expert build` appended.
/// None for every other conversation, which is resumed as it is.
pub(crate) fn pack_text(transcript: &Path) -> Result<Option<String>, String> {
    if transcript.extension().and_then(|e| e.to_str()) == Some("db") {
        return Ok(None);
    }
    let bytes = fleetd_infra::fs::read_regular(transcript).map_err(|e| format!("{} did not read: {e}", transcript.display()))?;
    let (mut packed, mut has_render, mut parts, mut named) = (false, false, Vec::new(), Vec::new());
    for line in String::from_utf8_lossy(&bytes).lines().filter(|l| !l.trim().is_empty()) {
        // A line that does not read may be the pack itself, so what the memory holds is unknown.
        let row: Value = serde_json::from_str(line).map_err(|e| format!("{} has a line that does not read ({e}), so what its memory holds is unknown", transcript.display()))?;
        if row.pointer("/attachment/type").and_then(Value::as_str) == Some("injected_context") {
            packed = true;
            for text in row.get("rendered").and_then(Value::as_array).into_iter().flatten().filter_map(|r| r.get("content")?.as_str()) {
                has_render |= !text.trim().is_empty();
                parts.push(text.to_owned());
            }
        } else if row.get("type").and_then(Value::as_str) == Some("user") {
            named.extend(row.pointer("/message/content").and_then(Value::as_str).map(str::to_owned));
        }
    }
    if packed && !has_render {
        return Err(format!("{} has a pack with no rendered text, so what its memory holds is unknown", transcript.display()));
    }
    // What a build named comes first: its head names the lines below it. The word search only filled the rest.
    named.extend(parts);
    Ok(packed.then(|| named.join("\n\n")))
}

/// The files a build was given, as texts for the memory, and the ones left out with why.
#[derive(Default)]
struct Shelf {
    texts: Vec<String>,
    left: Vec<String>,
}

impl Shelf {
    fn bytes(&self) -> usize {
        self.texts.iter().map(String::len).sum()
    }

    /// Each of `files` inside the checkout `repo`, whole, up to `most` bytes together. Only a regular file whose real
    /// path lies below the checkout's is read. A file holding a secret's shape stays out, as cv's own pack redacts one.
    fn read(repo: Option<&str>, files: &[String], most: usize) -> Shelf {
        let root = repo.and_then(|r| std::fs::canonicalize(r).ok());
        let mut shelf = Shelf::default();
        for name in files {
            let room = most.saturating_sub(shelf.bytes()) as u64;
            let real = root.as_ref().filter(|_| !Path::new(name).is_absolute() && !name.split('/').any(|part| part == ".."))
                .and_then(|root| std::fs::canonicalize(root.join(name)).ok().filter(|real| real.starts_with(root)));
            let why = match real {
                _ if secret_name(name) => {
                    shelf.left.push("a file with a secret's name".to_owned());
                    continue;
                }
                None => "no file inside the checkout",
                Some(real) if real.to_str().is_none_or(secret_name) => "leads to a secret's name",
                Some(real) => match fleetd_infra::fs::read_no_follow(&real, room, false).map(|(bytes, _)| String::from_utf8(bytes)) {
                    Err(e) if e.kind() == std::io::ErrorKind::InvalidData => "over the size wanted",
                    Err(_) => "not read",
                    Ok(Err(_)) => "not text",
                    Ok(Ok(body)) if holds_secret(&body) => "holds a secret's shape",
                    Ok(Ok(body)) => {
                        shelf.texts.push(format!("File `{name}`, as it stood when this memory was built:\n\n{body}"));
                        continue;
                    }
                },
            };
            shelf.left.push(format!("{name} ({why})"));
        }
        shelf
    }
}

/// One memory: the pack, and what cv was found to hold.
struct Filled {
    packed: (String, Option<String>, i64),
    recall: Value,
}

/// The folder a memory's conversation belongs to: `repo` as it really lies, else the one this program runs in.
fn folder_of(repo: Option<&str>) -> String {
    repo.map(|r| std::fs::canonicalize(r).map_or_else(|_| r.to_owned(), |p| p.display().to_string()))
        .unwrap_or_else(|| std::env::current_dir().map_or_else(|_| ".".to_owned(), |p| p.display().to_string()))
}

/// A memory that begins with one line and no excerpt: what the build named is appended to it. It lies in the folder
/// Claude Code looks for a conversation of `repo` in, or nobody could ask it.
// writes: fleet's own
fn bare_pack(repo: Option<&str>, out_dir: &Path, said: &str) -> Result<(String, Option<String>, i64), String> {
    let sid = crate::fold::uuid4();
    let cwd = folder_of(repo);
    let out_dir = &out_dir.join(crate::facts::munge(&cwd));
    let path = out_dir.join(format!("{sid}.jsonl"));
    let row = json!({"type": "attachment", "sessionId": sid, "cwd": cwd, "attachment": {"type": "injected_context"}, "rendered": [{"content": said}]});
    std::fs::create_dir_all(out_dir).and_then(|()| std::fs::write(&path, format!("{row}\n"))).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok((sid, Some(path.display().to_string()), 0))
}

/// The pack of as many of the found conversations as make `want` bytes. Where cv holds nothing about the words the
/// memory says so and nothing is packed.
// writes: fleet's own
fn fill(k: &Knobs, topic: &str, words: &[String], repo: Option<&str>, out_dir: &Path, harness: &str, want: usize, most: Option<i64>) -> Result<Filled, String> {
    let found = recall(k, words)?;
    if found.is_empty() {
        let packed = bare_pack(repo, out_dir, &format!("cv holds no earlier conversation about {}.", words.join(", ")))?;
        return Ok(Filled { packed, recall: json!({"words": words, "found": 0, "taken": 0}) });
    }
    let all = most.map_or(found.len(), |m| found.len().min(m.max(1) as usize));
    let want = want.max(1);
    let mut n = want.div_ceil(SEED_SESSION_BYTES).clamp(1, all);
    let mut round = 1;
    let (packed, bytes) = loop {
        let ids: Vec<String> = found[..n].iter().map(|f| f.id.clone()).collect();
        let packed = build_topic_session(k, topic, repo, out_dir, n as i64, harness, &ids)?;
        let bytes = match packed.1.as_deref() { Some(t) => pack_text(Path::new(t))?.map_or(0, |m| m.len()), None => 0 };
        // Under the size with more to take, or far over it: once more with the count the measured size asks for.
        let next = (n * want).div_ceil(bytes.max(1)).clamp(1, all);
        let wrong = (bytes < want / 10 * 9 && next > n) || (bytes > want / 2 * 3 && next < n);
        if bytes == 0 || !wrong || round == 3 {
            break (packed, bytes);
        }
        if let Some(t) = packed.1.as_deref() {
            let _ = std::fs::remove_file(t);
        }
        (n, round) = (next, round + 1);
    };
    let day = |at: f64| epoch_ts(at).chars().take(10).collect::<String>();
    let from = found[..n].iter().map(|f| f.from).filter(|t| *t > 0.0).fold(f64::MAX, f64::min);
    let to = found[..n].iter().map(|f| f.to).fold(0.0, f64::max);
    let recall = json!({"words": words, "found": found.len(), "taken": n, "from": (from < f64::MAX).then(|| day(from)), "to": (to > 0.0).then(|| day(to))});
    let tokens = if bytes == 0 { packed.2 } else { (bytes / 4) as i64 };
    Ok(Filled { packed: (packed.0, packed.1, tokens), recall })
}

/// What a build says about the memory it made.
fn memory_words(k: &Knobs, recall: Option<&Value>, tokens: i64, left_out: &[String]) -> String {
    let count = |key: &str| recall.and_then(|r| r.get(key)).and_then(Value::as_i64);
    let day = |key: &str| recall.and_then(|r| r.get(key)).and_then(Value::as_str).unwrap_or("unknown");
    let mut made = Vec::new();
    if let Some(of) = recall.and_then(|r| r.get("sources")).filter(|s| s.is_object()) {
        let n = |key: &str| of[key].as_i64().unwrap_or(0);
        if recall.is_some_and(|r| r["subject"] == json!(true)) {
            made.push(format!("the subject's page: {} rows, {} helpers' reports, {} commits, {} files, {} documents", n("rows"), n("reports"), n("commits"), of["files"].as_array().map_or(0, Vec::len), n("documents")));
        } else {
            made.push(format!("{} of the owner's messages, {} rows, {} helpers' reports, {} pages, {} commits", n("owner_words"), n("rows"), n("reports"), n("pages"), n("commits")));
        }
        if let Some(keeper) = of["keeper"].as_str().filter(|k| !k.is_empty()) { made.push(format!("{} lines of {keeper}", n("keeper_lines"))); }
    }
    match (count("found"), count("taken")) {
        (Some(0), _) => made.push("cv holds nothing about these words".to_owned()),
        (Some(found), Some(taken)) => made.push(format!("{taken} conversations of {found} found, from {} to {}", day("from"), day("to"))),
        _ => {}
    }
    let mut said = format!("  {}", made.join("; "));
    said.push_str(&format!("; memory {} tokens, {}% of the {} token window", tokens, tokens.saturating_mul(100) / k.window_tokens, k.window_tokens));
    let mut left = Vec::new();
    if let (Some(found), Some(taken)) = (count("found"), count("taken")) {
        if found > taken { left.push(format!("{} conversations past the size wanted", found - taken)); }
    }
    left.extend(left_out.iter().cloned());
    said.push_str(&format!("; left out: {}", if left.is_empty() { "nothing".to_owned() } else { left.join(", ") }));
    said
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

pub struct SeedRow {
    pub value: Value,
    pub text: String,
}

/// One resolved task row: `{id, title, status, next, by, since}` (the first two are what the registry row stamps), and
/// its text with every comment.
pub struct SeedTask {
    pub value: Value,
    pub text: String,
}

/// The seeds as the registry row stamps them, in order: the ids and their names alone.
fn seed_texts(rows: &[SeedRow], tasks: &[SeedTask]) -> (Vec<Value>, Vec<Value>) {
    let row = |r: &SeedRow| json!({"id": r.value.get("id"), "room": r.value.get("room"), "from": r.value.get("from"), "ts": r.value.get("ts")});
    let task = |t: &SeedTask| json!({"id": t.value.get("id"), "title": t.value.get("title")});
    (rows.iter().map(row).collect(), tasks.iter().map(task).collect())
}

pub type SeedRowReader = Arc<dyn Fn(&[String]) -> Vec<Result<SeedRow, String>> + Send + Sync>;
/// What a build asks the task reader.
#[derive(Clone, Copy)]
pub enum TaskAsk<'a> {
    /// The rows of these ids, one answer each and in order (`--tasks`).
    Ids(&'a [String]),
    /// Every row whose title says one of these words as a whole word (a build that names nothing).
    Say(&'a [String]),
}

pub type SeedTaskReader = Arc<dyn Fn(TaskAsk<'_>) -> Vec<Result<SeedTask, String>> + Send + Sync>;

/// How often `text` says `word` as a whole word, whatever the case.
pub fn word_count(text: &str, word: &str) -> usize {
    let (text, word) = (text.to_lowercase(), word.to_lowercase());
    if word.is_empty() { return 0; }
    text.match_indices(&word).filter(|(at, _)| {
        !text[..*at].ends_with(|c: char| c.is_alphanumeric()) && !text[at + word.len()..].starts_with(|c: char| c.is_alphanumeric())
    }).count()
}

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
    /// What cv was found to hold when the memory was filled: the words, how many conversations, how many taken.
    pub recall: Option<Value>,
    /// The session `--session` folded its topic fold from, read-only; the new expert is never that sid itself.
    pub source_session: Option<String>,
    /// Whole uncut pack file kept beside an agy store when the ported step is bounded (None for Claude experts).
    pub pack_file: Option<String>,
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
            ("pack_file", recipe.pack_file.clone()),
        ] {
            if let Some(v) = value.filter(|v| !v.is_empty()) {
                row.insert(key.into(), json!(v));
            }
        }
        let source_session = recipe.source_session.as_deref().map(|s| json!(s)).unwrap_or(Value::Null);
        for (key, value) in [("seed_rows", json!(stamped_rows)), ("seed_tasks", json!(stamped_tasks)), ("source_session", source_session)] {
            row.insert(key.into(), value);
        }
        if let Some(recall) = &recipe.recall {
            row.insert("recall".into(), recall.clone());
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

/// A subject's page gathered again for a repack, and the rows found for it.
pub(crate) struct Afresh {
    page: expert_sources::Gathered,
    tasks: Vec<Value>,
}

/// A memory built from words alone: its recall says `subject`.
fn of_subject(row: &Map<String, Value>) -> bool {
    row.get("recall").and_then(|r| r.get("subject")).and_then(Value::as_bool) == Some(true)
}

/// Whether the repack verb can make this expert again: from its topic alone, or from its words with the rows found
/// afresh. Rows a person named, chat rows and a source session it cannot replay.
fn repackable(row: &Map<String, Value>) -> bool {
    of_subject(row) || !["source_session", "seed_rows", "seed_tasks"].iter().any(|key| got(row, key).is_some_and(truthy))
}

/// The words the memory of `row` was filled from.
fn words_of(row: &Map<String, Value>) -> Vec<String> {
    let mut words: Vec<String> = row.get("recall").and_then(|r| r.get("words")).and_then(Value::as_array)
        .into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    if words.is_empty() {
        words.push(topic_of(row));
    }
    words
}

/// The rows of a subject, as they are found now.
fn find_rows(ctx: &Ctx<'_>, subject: &[String], until: Option<f64>) -> Result<Vec<SeedTask>, String> {
    let Some(reader) = ctx.seed_tasks.as_ref().filter(|_| !subject.is_empty()) else { return Ok(Vec::new()) };
    let said = reader(TaskAsk::Say(subject)).into_iter().collect::<Result<Vec<_>, _>>()?;
    Ok(expert_sources::choose_rows(subject, until, until.unwrap_or(ctx.now), said))
}

/// The build that names nothing, run again over the same topic and words.
fn gather_afresh(ctx: &Ctx<'_>, k: &Knobs, row: &Map<String, Value>, repo: Option<&str>) -> Result<Afresh, String> {
    let (topic, words) = (topic_of(row), words_of(row));
    let subject = expert_sources::subject_words(&topic, &words);
    let tasks = find_rows(ctx, &subject, None)?;
    let repo = repo.or_else(|| text(row, "session_cwd")).or_else(|| text(row, "repo"));
    let his = expert_sources::Words::read(ctx.global)?;
    let page = expert_sources::gather(&expert_sources::Sources { global: ctx.global, state_root: ctx.state_root, k, topic: &topic, repo,
        words: &words, rows: &[], tasks: &tasks, keeper: None, now: ctx.now, room: expert_sources::SUBJECT_BYTES, subject: &subject, until: None }, &his);
    if page.text.is_empty() {
        return Err(format!("no row and no commit says {} now; the existing expert is unchanged", subject.join(", ")));
    }
    Ok(Afresh { page, tasks: seed_texts(&[], &tasks).1 })
}

pub(crate) fn rebuild_expert(global: &Path, k: &Knobs, sid: &str, row: &Map<String, Value>, repo: Option<&str>, now: f64, harness: &str, afresh: Option<Afresh>) -> Result<(String, Map<String, Value>), Fault> {
    let topic = topic_of(row);
    let session_cwd = repo.or_else(|| text(row, "session_cwd")).or_else(|| text(row, "repo")).map(str::to_owned);
    let config_home = text(row, "config_home").map(str::to_owned).or_else(|| claude_config_dir_for(global, text(row, "transcript")));
    let words = words_of(row);
    let mut shelf = Shelf::read(session_cwd.as_deref(), &files_of(row), (k.seed_target_tokens.max(0) as usize).saturating_mul(4));
    let pack_h = if is_agy_harness(harness) { DEFAULT_HARNESS } else { harness };
    let (want, out_dir) = ((k.seed_target_tokens.max(0) as usize).saturating_mul(4).saturating_sub(shelf.bytes()), session_out_dir(global));
    let (filled, seed_tasks) = match afresh {
        None => (fill(k, &topic, &words, session_cwd.as_deref(), &out_dir, pack_h, want, None)?, seed_json_of(row, "seed_tasks")),
        // The page stands alone, as at its first build.
        Some(Afresh { page, tasks }) => {
            shelf.texts.insert(0, page.text);
            let mut filled = if pack_h == DEFAULT_HARNESS {
                let packed = bare_pack(session_cwd.as_deref(), &out_dir, &format!("The memory of the expert for {topic}."))?;
                Filled { packed, recall: json!({"words": words}) }
            } else {
                fill(k, &topic, &words, session_cwd.as_deref(), &out_dir, pack_h, 0, None)?
            };
            filled.recall["sources"] = page.counts;
            filled.recall["subject"] = json!(true);
            (filled, tasks)
        }
    };
    let (mut new_sid, mut transcript, mut tokens) = filled.packed;
    append_seeds(transcript.as_deref(), &new_sid, &shelf.texts, session_cwd.as_deref(), now)?;
    tokens += (shelf.bytes() / 4) as i64;
    // A subject's page is kept beside its topic, so the file must be the new one too.
    if filled.recall["subject"] == json!(true) {
        if let Some(memory) = transcript.as_deref().and_then(|t| pack_text(Path::new(t)).ok().flatten()) {
            crate::expert_demovb::keep(global, &topic, &memory)?;
        }
    }
    let mut pack_file = None;
    let mut new_cfg = claude_config_dir_for(global, transcript.as_deref()).or(config_home.clone());
    if is_agy_harness(harness) {
        let Some(home) = config_home.as_deref().map(PathBuf::from) else {
            return Err(Fault::Bad("agy expert rebuild: row names no config_home for its agy store".into()));
        };
        let store = agy_store_of_home(&home);
        let src = transcript.as_deref().map(Path::new).ok_or_else(|| Fault::Bad("agy expert rebuild: pack returned no transcript".into()))?;
        let build_id = build_key(&topic, session_cwd.as_deref(), text(row, "source_session"), harness, None, &words.join(","));
        let ported = port_pack_to_agy(k, Path::new("/proc"), &store, &build_id, &topic, session_cwd.as_deref(), src, now).map_err(Fault::Bad)?;
        new_sid = ported.sid;
        transcript = Some(ported.db_path.display().to_string());
        pack_file = Some(ported.pack_file.display().to_string());
        tokens = ported.tokens;
        new_cfg = Some(home.display().to_string());
    }
    let recipe = Recipe {
        repo: repo.or_else(|| text(row, "repo")).map(str::to_owned).or_else(|| session_cwd.clone()),
        files: files_of(row),
        tokens,
        transcript,
        seat: text(row, "seat").map(str::to_owned),
        config_home: new_cfg,
        session_cwd,
        // A rebuild packs under the harness the row already claims: the row is the record of what this expert runs.
        harness: text(row, "harness").map(str::to_owned),
        seed_rows: seed_json_of(row, "seed_rows"),
        seed_tasks,
        source_session: text(row, "source_session").map(str::to_owned),
        recall: Some(filled.recall),
        pack_file,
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

pub const UNNAMED_CALLER: &str = "say who asks: run it as your agent";

pub(crate) fn caller_name(raw: Option<&str>) -> Result<&str, &'static str> {
    raw.map(str::trim).filter(|s| !s.is_empty()).ok_or(UNNAMED_CALLER)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpertPosted { pub row_id: String, pub room: String }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpertReply { pub row_id: String, pub from: String, pub ts: String, pub text: String }

#[derive(Debug, Clone)]
pub struct ExpertReplyQuery<'a> {
    pub room: &'a str, pub row_id: &'a str, pub ask_id: &'a str,
    pub target: &'a str, pub asker: &'a str, pub caller: &'a str, pub read_any_lane: bool,
}

/// Post ONE addressed `[ACT]` row to `target` for `ask_id` (bound by the front via `ChatDuty::bind_expert_chat`).
pub type ExpertAskPoster = Arc<dyn Fn(&str, &str, &str, &str) -> Result<ExpertPosted, String> + Send + Sync>;
/// Read the reply to one addressed expert-ask row, enforcing private-lane boundaries for `caller`.
pub type ExpertReplyReader = Arc<dyn Fn(&ExpertReplyQuery<'_>) -> Result<Option<ExpertReply>, String> + Send + Sync>;

/// What one call hands the verbs: the fleet global dir, its settings (or why they did not read), the caller's cwd and now.
pub struct Ctx<'a> {
    pub global: &'a Path,
    pub knobs: Result<Knobs, String>,
    pub cwd: Option<String>,
    pub now: f64,
    /// The state root the seat records live under (`<state_root>/seats/<seat>.json`). `None` names no target seat's
    /// record, so a build resolves the harness from the row's own stamp or the default.
    pub state_root: Option<&'a Path>,
    /// `/proc` root for checking live processes on an agy store (defaults to `/proc` when None).
    pub proc_root: Option<&'a Path>,
    pub seed_rows: Option<&'a SeedRowReader>,
    /// `expert build --tasks`: the task reader, bound by the front, same rule.
    pub seed_tasks: Option<&'a SeedTaskReader>,
    /// `expert ask` / `expert open --goal` for a non-Claude fleet agent: posts ONE addressed `[ACT]` row through the
    /// existing chat post door. Bound by the front via `ChatDuty::bind_expert_chat`.
    pub expert_post: Option<&'a ExpertAskPoster>,
    /// `expert ask --status` for a non-Claude fleet agent: reads the reply to that row through the existing chat store.
    pub expert_reply: Option<&'a ExpertReplyReader>,
    /// The live Claude processes holding a session and the config home each runs in, read from the process census (each
    /// one's own `CLAUDE_CONFIG_DIR`, else its HOME's `.claude`). Every config home may share one `projects/` folder, so
    /// where a transcript lies does not by itself say whose login the session uses. Unbound, no census was read.
    pub session_home: Option<Box<SessionHomeReader<'a>>>,
    /// Whose each of these is ([`crate::realms::Realms::answer`]), the second word asking how each named seat stands now.
    /// Unbound (a tooth of the library alone), `who` refuses and `for-files` names no keeper.
    pub whose: Option<Box<WhoseReader<'a>>>,
    /// Who asks: an expert's turns are paid by the asker's account, never by whoever once held the conversation.
    pub asker: Asker,
}

/// [`Ctx::whose`]: one answer an ask, in their order.
pub type WhoseReader<'a> = dyn Fn(&[String], bool) -> Vec<Value> + 'a;

/// The seat behind one expert call, as its record files it; empty for a caller that is no seat.
#[derive(Debug, Clone, Default)]
pub struct Asker {
    pub home: Option<String>,
    pub project: Option<String>,
    pub name: Option<String>,
    pub read_any_lane: bool,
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
        "who" => who(ctx, rest),
        "for-files" => for_files(ctx, rest),
        "expire" => expire(ctx, k, rest),
        REPACK => rebuild(ctx, k, rest),
        "build" => build(ctx, k, rest),
        sub @ ("ask" | "open") => ask_open(ctx, k, sub, rest),
        _ => refused(2, USAGE),
    }
}

fn list(ctx: &Ctx<'_>, rest: &[String]) -> CliAnswer {
    let Some(a) = parse(rest, &[], &["--json"], &[]).filter(|a| a.words.is_empty()) else {
        return refused(2, "usage: fleet expert list [--json]");
    };
    let k = match &ctx.knobs {
        Ok(k) => k,
        Err(why) => return refused(1, format!("fleet expert list: its settings did not read: {why}")),
    };
    let table = match read(ctx.global) {
        Ok(t) => t,
        Err(why) => return refused(1, format!("fleet expert list: {why}")),
    };
    let mut rows = active(&table);
    rows.sort_by_key(|(_, r)| topic_of(r));
    let homes = crate::home::config_homes(&k.hook_homes, ctx.global.parent().unwrap_or(ctx.global));
    let items: Vec<Value> = rows.iter().map(|(sid, r)| {
        let stamped = got(r, "tokens").and_then(Value::as_i64).unwrap_or(0);
        let tokens = std::cmp::max(stamped, transcript_tokens_of(r, &homes, sid).unwrap_or(0));
        json!({
            "topic": got(r, "topic").or_else(|| r.get("domain")).cloned().unwrap_or(Value::Null),
            "sid": sid,
            "state": state_of(r),
            "built_at_commit": opt(r.get("built_at_commit")),
            "last_used": opt(used_of(r)),
            "size_class": got(r, "size_class").cloned().unwrap_or_else(|| json!(size_class_of(tokens as f64))),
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

/// `fleet expert who PATH|WORDS`: the one seat to ask, by the claims in the seat records. Zero and two are said out loud.
fn who(ctx: &Ctx<'_>, rest: &[String]) -> CliAnswer {
    let Some(a) = parse(rest, &[], &["--json"], &[]).filter(|a| !a.words.is_empty()) else {
        return refused(2, "usage: fleet expert who <path|words...> [--json]");
    };
    let Some(answer) = ctx.whose.as_ref().and_then(|whose| whose(&[a.words.join(" ")], true).pop()) else {
        return refused(1, "fleet expert who: no seat records are bound to this call");
    };
    if a.flag("--json") { json_answer(&answer) } else { CliAnswer::out(0, vec![s_of(&answer, "said")]) }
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
    let kept = ctx.whose.as_ref().map(|whose| whose(&a.words, false)).unwrap_or_default();
    if a.flag("--json") {
        let keeper: Map<String, Value> = a.words.iter().cloned().zip(kept.iter().map(|k| k["keeper"].clone())).collect();
        return json_answer(&json!({"matches": out, "keeper": keeper}));
    }
    let mut lines: Vec<String> = a.words.iter().zip(&kept).map(|(path, k)| format!("{path}: {}", s_of(k, "said"))).collect();
    if out.is_empty() {
        lines.push(format!("fleet expert for-files: no registered expert matches {}", a.words.join(", ")));
        return CliAnswer::out(0, lines);
    }
    lines.push(format!("fleet expert for-files ({}):", out.len()));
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
    // A topic repack would drop the session fold, chat rows and tasks this expert was seeded with, then retire it.
    if !repackable(&row) {
        return refused(1, format!("fleet expert rebuild: {want} ({}) was built from a seeded recipe (a source session, chat rows or tasks) this verb cannot replay; the existing expert is unchanged", sid12(&sid)));
    }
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
    let afresh = match of_subject(&row).then(|| gather_afresh(ctx, k, &row, a.val("--repo"))).transpose() {
        Ok(afresh) => afresh,
        Err(why) => return refused(1, format!("fleet expert {REPACK}: {why}")),
    };
    match rebuild_expert(ctx.global, k, &sid, &row, a.val("--repo"), ctx.now, &harness, afresh) {
        Ok((new_sid, new_row)) if a.flag("--json") => json_answer(&json!({"topic": topic, "sid": new_sid, "retired": sid, "expert": new_row})),
        Ok((new_sid, new_row)) => CliAnswer::out(0, vec![format!("fleet expert rebuild: {} -> {} (commit {}); retired {}",
            py_repr(&topic), sid12(&new_sid), sha12(new_row.get("built_at_commit")), sid12(&sid))]),
        Err(why) => refused(1, format!("fleet expert rebuild: {why}")),
    }
}

const BUILD_USAGE: &str = "usage: fleet expert build <topic> [--tasks T1,T2] [--words W1,W2] [--session AGENT|SID] [--rows R1,R2] [--files F1,F2] [--repo PATH] [--seat NAME] [--limit N] [--until TIME] [--dry-run [--text]] [--json]";

fn build(ctx: &Ctx<'_>, k: &Knobs, rest: &[String]) -> CliAnswer {
    // `fleet expert build --status ID` reads the record a build that outlived its receipt wait left. It is a read:
    // it never packs, and `writes` says so, so the front's attempts memo never holds it.
    if let Some(id) = rest.iter().position(|w| w == "--status").and_then(|at| rest.get(at + 1)) {
        return build_status(ctx, id, rest.iter().any(|w| w == "--json"));
    }
    let Some(a) = parse(rest, &["--session", "--repo", "--seat", "--limit", "--until"], &["--dry-run", "--text", "--json"], &["--files", "--rows", "--tasks", "--words"])
        .filter(|a| a.words.len() == 1 && (a.flag("--dry-run") || !a.flag("--text"))) else {
        return refused(2, BUILD_USAGE);
    };
    let topic = &a.words[0];
    let seat = a.val("--seat").map(str::to_owned);
    let repo = a.val("--repo").map(str::to_owned).or_else(|| ctx.cwd.clone());
    let mut files = csv(a.multi.get("--files"));
    // Before anything is printed or registered, and without saying the name.
    if files.iter().any(|f| secret_name(f)) {
        return refused(1, "fleet expert build: a name in --files is a secret's, so nothing ran; take it out");
    }
    if files.is_empty() {
        if let Some(seed) = builtin_topic(topic) {
            files = seed.files.iter().map(|f| (*f).to_owned()).collect();
        }
    }
    let limit = match a.val("--limit").map(|n| n.trim().parse::<i64>()) {
        None => None,
        Some(Ok(n)) => Some(n.max(1)),
        Some(Err(_)) => return refused(2, "fleet expert build: --limit must be an integer"),
    };
    // The harness comes from the target seat, resolved before anything is packed or written: a row stamped with a
    // harness the seat does not run is worse than no row at all.
    let harness = match pack_harness(ctx, &Map::new(), seat.as_deref()) {
        Ok(h) => h,
        Err(why) => return refused(2, format!("fleet expert build: {why}")),
    };
    let proc_root = ctx.proc_root.unwrap_or_else(|| Path::new("/proc")).to_path_buf();
    let agy_target = if is_agy_harness(&harness) {
        match resolve_agy_target(ctx.state_root, seat.as_deref()) {
            Ok(target) => Some(target),
            Err(why) => return refused(2, format!("fleet expert build: {why}")),
        }
    } else {
        None
    };
    let rows = csv(a.multi.get("--rows"));
    let tasks = csv(a.multi.get("--tasks"));
    // --session: an agent by name, or one conversation. What it kept over its own summaries joins the memory, read-only;
    // it never narrows the memory to that one conversation.
    let source = a.val("--session");
    let keeper = match source.map(|who| expert_sources::Words::read(ctx.global).and_then(|w| Keeper::of(&w, ctx.state_root, who))).transpose() {
        Ok(keeper) => keeper,
        Err(why) => return refused(1, format!("fleet expert build: {why}")),
    };
    // The pack and the row are two halves of one build: a build that runs on carries these to the thread that ends it.
    let mut words = csv(a.multi.get("--words"));
    if words.is_empty() {
        words.push(topic.clone());
    }
    // Naming nothing asks for the subject's own page: its rows are found here.
    let named = !rows.is_empty() || !tasks.is_empty() || source.is_some();
    let until = match a.val("--until") {
        None => None,
        Some(_) if named => return refused(2, "fleet expert build: --until holds for a build that names nothing; take it out, or --tasks, --rows and --session"),
        Some(t) => match parse_iso(Some(&json!(t))) {
            Some(at) => Some(at),
            None => return refused(2, "fleet expert build: --until wants a time like 2027-01-01T20:56:50Z"),
        },
    };
    let subject = if named { Vec::new() } else { expert_sources::subject_words(topic, &words) };
    let pack = Pack { repo: repo.clone(), files: files.clone(), seat: seat.clone(), harness: harness.clone(), keeper: keeper.clone(), words: words.clone(), subject: subject.clone(), until };
    let (seeds, mut task_seeds) = if rows.is_empty() && tasks.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        match resolve_seeds(ctx, &rows, &tasks) {
            Ok(found) => found,
            Err(why) => return refused(1, format!("fleet expert build: {why}")),
        }
    };
    if !subject.is_empty() {
        match find_rows(ctx, &subject, until) {
            Ok(found) => task_seeds = found,
            Err(why) => return refused(1, format!("fleet expert build: {why}")),
        }
    }
    let out_dir = session_out_dir(ctx.global);
    if a.flag("--dry-run") {
        let page = if subject.is_empty() {
            None
        } else {
            match expert_sources::Words::read(ctx.global) {
                Ok(his) => Some(expert_sources::gather(&expert_sources::Sources { global: ctx.global, state_root: ctx.state_root, k, topic,
                    repo: repo.as_deref(), words: &words, rows: &seeds, tasks: &task_seeds, keeper: keeper.as_ref(), now: ctx.now,
                    room: expert_sources::SUBJECT_BYTES, subject: &subject, until }, &his)),
                Err(why) => return refused(1, format!("fleet expert build: {why}")),
            }
        };
        let nothing = page.as_ref().is_some_and(|p| p.text.is_empty());
        let page = page.filter(|p| !p.text.is_empty());
        if a.flag("--text") {
            return match page {
                Some(page) => CliAnswer::out(0, page.text.lines().map(str::to_owned).collect()),
                None => refused(1, "fleet expert build: --text prints the page of a subject, and this build has none (it names its sources, or no row and no commit says the subject)"),
            };
        }
        if let Some(page) = page {
            let of = &page.counts;
            let list = |key: &str| of[key].as_array().into_iter().flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
            let left = if page.left.is_empty() { "nothing".to_owned() } else { page.left.join(", ") };
            return if a.flag("--json") { json_answer(&json!({"topic": topic, "mode": "subject-page", "subject": subject, "sources": of, "left_out": page.left})) } else {
                CliAnswer::out(0, vec![format!("fleet expert build (dry-run): {} the subject's page, {} bytes: rows {}; {} reports, {} commits; files {}; {} documents; left out: {left}",
                    py_repr(topic), of["bytes"], list("row_ids"), of["reports"], of["commits"], list("files"), of["documents"])])
            };
        }
        let payload = json!({"topic": topic, "mode": "cv-pack-session", "harness": harness, "limit": limit, "out_dir": out_dir.display().to_string(),
            "words": words, "seed_target_tokens": k.seed_target_tokens, "repo": repo, "files": files, "seed_rows": rows.len(), "seed_tasks": tasks.len(), "source_session": source});
        return if a.flag("--json") { json_answer(&payload) } else {
            let from = keeper.as_ref().map(|k| format!(", {}", k.said())).unwrap_or_default();
            let how = if nothing { format!("no row and no commit says {}, so filled to {} tokens from cv search {}", subject.join(", "), k.seed_target_tokens, words.join(", ")) }
                else if named { format!("their agents' helpers, commits and the owner's words{from}; cv search {} only up to {} tokens", words.join(", "), k.seed_floor_tokens) }
                else { format!("filled to {} tokens from cv search {}", k.seed_target_tokens, words.join(", ")) };
            CliAnswer::out(0, vec![format!("fleet expert build (dry-run): {} --harness {harness} --out {}: {how} ({} rows, {} tasks)",
                py_repr(topic), out_dir.display(), rows.len(), tasks.len())])
        };
    }
    if let Some((_, ref store)) = agy_target {
        if let Err(why) = agy_store_busy(&proc_root, store) {
            return refused(1, format!("fleet expert build: {why}; nothing ran"));
        }
    }
    let build_id = build_key(topic, repo.as_deref(), source, &harness, limit, &[words.join(","), files.join(","), rows.join(","), tasks.join(","), until.map_or_else(String::new, |u| u.to_string())].join("|"));
    let record = build_record_path(ctx.global, &build_id);
    let running = json!({"build_id": build_id, "topic": topic, "source_session": source, "status": "running",
        "started_at": epoch_ts(ctx.now), "owner_pid": std::process::id(),
        "owner_start": json!(fleetd_infra::proc::process_starttime(std::process::id()))});
    // A record that says the build is running, and a build still under way by the probe below, is one this ask joins
    // instead of packing a second expert for the same words.
    if let Ok(rec) = read_build_record(&record) {
        if rec["status"] == json!("running") && build_is_running(&record) {
            return running_answer(&rec, a.flag("--json"));
        }
    }
    // The record exists before its lock is taken, the way an ask takes its own ([`ask`]): a lock on a path with no
    // directory under it refuses, and a reader must never find a record whose worker never held it.
    if let Err(why) = write_build_record(&record, &running) {
        return refused(1, format!("fleet expert build: its record did not write ({why}); nothing ran"));
    }
    let worker = match LockGuard::try_existing(&record) {
        Ok(guard) => guard,
        Err(e) => return refused(1, format!("fleet expert build: cannot hold its record ({e}); nothing ran")),
    };
    // The pack runs on a thread of its own either way, and the caller waits at most `experts.build_receipt_wait_s` for
    // it: a pack over inside that wait answers its row on this thread exactly as a short build always has, and a pack
    // still going answers its number and the line that reads its end.
    let run = Run { knobs: k.clone(), id: build_id.clone(), record: record.clone(), worker, out_dir: out_dir.clone(), now: ctx.now,
        agy_target, proc_root, state_root: ctx.state_root.map(Path::to_path_buf), plan: Plan { topic: topic.to_owned(), limit, seeds, task_seeds, pack } };
    let (answer_tx, answer_rx) = std::sync::mpsc::sync_channel::<CliAnswer>(1);
    let started = spawn_build(ctx.global.to_path_buf(), run, answer_tx);
    match started {
        Ok(handle) => keep_build(&build_id, handle),
        Err(e) => {
            let _ = write_build_record(&record, &json!({"build_id": build_id, "topic": topic, "status": "error",
                "error": format!("the build's thread did not start: {e}")}));
            return refused(1, format!("fleet expert build: the build's thread did not start ({e}); nothing ran"));
        }
    }
    if let Ok(answer) = answer_rx.recv_timeout(safe_duration_secs(k.build_receipt_wait_s, 0.0)) {
        return answer;
    }
    running_answer(&running, a.flag("--json"))
}

/// What the thread that ends a build runs on: the pack's own words, the knobs and the clock it packs under, the record
/// it writes its end to, and the lock that tells `build --status` the build is still going.
struct Run {
    knobs: Knobs,
    id: String,
    record: PathBuf,
    worker: LockGuard,
    out_dir: PathBuf,
    now: f64,
    agy_target: Option<(PathBuf, PathBuf)>,
    proc_root: PathBuf,
    state_root: Option<PathBuf>,
    plan: Plan,
}

/// What one build call names: the topic and the limit its answer is told in, the seeds that join the transcript, and
/// the pack the row is stamped with.
struct Plan {
    topic: String,
    limit: Option<i64>,
    seeds: Vec<SeedRow>,
    task_seeds: Vec<SeedTask>,
    pack: Pack,
}

/// Whether a build this process started is still going: its record says so and its owner process is alive. The worker
/// lock is not asked: its terminal replacement unlinks the very inode it locked (crate::fleetd_infra::fs's own words:
/// "a lock file its holder unlinked or replaced after this call opened it"), so a build that ended a moment ago would
/// still read as running, and a second try would join nothing and pack a second expert.
fn build_is_running(record: &Path) -> bool {
    match read_build_record(record) {
        Ok(rec) if rec["status"] == json!("running") => owner_alive(&rec),
        _ => false,
    }
}

/// What the row a build registers is stamped with: everything the call named, carried from the caller to whichever
/// thread ends the build, so a build that runs on registers the row its caller asked for and no other.
#[derive(Clone)]
struct Pack {
    repo: Option<String>,
    files: Vec<String>,
    seat: Option<String>,
    harness: String,
    /// `--session`: whose own conversations join the rows'.
    keeper: Option<Keeper>,
    words: Vec<String>,
    /// The words of a build that named nothing, and the time its page is held to.
    subject: Vec<String>,
    until: Option<f64>,
}

/// The pack and the row it registers: one thread, one record, one answer. The record is written before the answer goes
/// back, so a caller that hears "done" reads a record that already says done; the answer itself goes back only when the
/// pack ends inside the receipt wait, and a caller that waits past it answers the build's number instead.
fn spawn_build(global: PathBuf, run: Run, answer_tx: std::sync::mpsc::SyncSender<CliAnswer>) -> std::io::Result<std::thread::JoinHandle<()>> {
    let Run { knobs, id, record, worker, out_dir, now, agy_target, proc_root, state_root, plan } = run;
    let duty_name = format!("expert-build-{}", clip(&id, 8));
    let started = std::thread::Builder::new().name(duty_name).spawn(move || {
        let _worker = worker;
        let ctx = Ctx { global: &global, knobs: Ok(knobs.clone()), cwd: None, now, state_root: None, proc_root: Some(&proc_root), seed_rows: None,
            seed_tasks: None, expert_post: None, expert_reply: None, session_home: None, whose: None, asker: Asker::default() };
        let (topic, repo, harness) = (plan.topic.clone(), plan.pack.repo.clone(), plan.pack.harness.clone());
        let pack_h = if is_agy_harness(&harness) { DEFAULT_HARNESS.to_owned() } else { harness.clone() };
        let bytes_of = |tokens: i64| (tokens.max(0) as usize).saturating_mul(4);
        let target = bytes_of(knobs.seed_target_tokens);
        let mut shelf = Shelf::read(repo.as_deref(), &plan.pack.files, target);
        let packed = expert_sources::Words::read(&global).and_then(|his| {
            let got = expert_sources::gather(&expert_sources::Sources { global: &global, state_root: state_root.as_deref(), k: &knobs, topic: &topic,
                repo: repo.as_deref(), words: &plan.pack.words, rows: &plan.seeds, tasks: &plan.task_seeds, keeper: plan.pack.keeper.as_ref(), now,
                room: (knobs.seed_target_tokens.max(0) as usize * 5 / 2).saturating_sub(shelf.bytes()), subject: &plan.pack.subject, until: plan.pack.until }, &his);
            let named = !got.text.is_empty();
            let of_subject = named && !plan.pack.subject.is_empty();
            if !named && plan.pack.until.is_some() {
                return Err(format!("no row and no commit says {} before --until, and a word search cannot be held to a time", plan.pack.subject.join(", ")));
            }
            if named { shelf.texts.insert(0, got.text); }
            shelf.left.extend(got.left);
            // A word search finds the loudest conversations: beside named sources it only fills what the floor still lacks.
            // A subject's page stands alone: no word search on top of it.
            let want = if of_subject { 0 } else { (if named { bytes_of(knobs.seed_floor_tokens) } else { target }).saturating_sub(shelf.bytes()) };
            let words = &plan.pack.words;
            let bare = || bare_pack(repo.as_deref(), &out_dir, &format!("The memory of the expert for {topic}."))
                .map(|packed| Filled { packed, recall: json!({"words": words}) });
            let filled = if named && want == 0 && pack_h == DEFAULT_HARNESS { bare() } else {
                fill(&knobs, &topic, words, repo.as_deref(), &out_dir, &pack_h, want, plan.limit).or_else(|why| {
                    if !named || pack_h != DEFAULT_HARNESS { return Err(why); }
                    shelf.left.push(format!("the word search ({why})"));
                    bare()
                })
            }?;
            let Filled { packed, mut recall } = filled;
            if named { recall["sources"] = got.counts; }
            if of_subject { recall["subject"] = json!(true); }
            Ok((packed, recall))
        });
        let (done, registered_sid) = match packed {
            Ok((packed, recall)) => build_answer(&ctx, &knobs, false, &id, packed, plan, Some(recall), shelf, agy_target.as_ref(), now),
            Err(why) => {
                let _ = write_build_record(&record, &json!({"build_id": id, "topic": topic, "status": "error", "error": why}));
                (refused(1, format!("fleet expert build: {why}")), None)
            }
        };
        // Even if the replacement fails, dropping the worker lock tells --status this build ended.
        let end = match (&done.rc, &registered_sid) {
            (0, Some(sid)) => json!({"build_id": id, "topic": topic, "status": "done", "sid": sid, "memory": done.lines.get(1).map(|l| l.trim())}),
            _ => json!({"build_id": id, "topic": topic, "status": "error", "error": done.notes.join(" ")}),
        };
        if let Err(why) = write_build_record(&record, &end) {
            eprintln!("fleet expert build {id}: terminal record did not write: {why}");
        }
        let _ = answer_tx.send(done);
    });
    started
}

/// What a build that is running answers: its number, and the line that reads its end.
fn running_answer(rec: &Value, flag_json: bool) -> CliAnswer {
    let id = s_of(rec, "build_id");
    if flag_json {
        return json_answer(rec);
    }
    CliAnswer::out(0, vec![
        format!("fleet expert build {id} is already running for {}", py_repr(&s_of(rec, "topic"))),
        format!("  `fleet expert build --status {id}` reads its end"),
    ])
}

/// `fleet expert build --status ID`: the record a build left. A read, never a pack (`writes` says so), so the front's
/// attempts memo never holds it.
fn build_status(ctx: &Ctx<'_>, id: &str, a_json: bool) -> CliAnswer {
    let Some(path) = build_record_path_opt(ctx.global, id) else {
        return refused(2, format!("fleet expert build --status: invalid build_id {}", py_repr(id)));
    };
    match read_build_record(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => refused(1, format!("fleet expert build --status: unknown build_id {}", py_repr(id))),
        Err(e) => refused(1, format!("fleet expert build --status: unreadable record {id}: {e}")),
        Ok(mut rec) => {
            // The worker holds the running inode through its terminal replacement. If it let that inode go, the end is
            // written, or the build ended without one: say so by name rather than report a build that never finishes.
            if rec["status"] == json!("running") && LockGuard::try_existing(&path).is_ok() {
                rec = read_build_record(&path).unwrap_or(rec);
                if rec["status"] == json!("running") { rec["status"] = json!("lost"); }
            }
            if a_json {
                return json_answer(&rec);
            }
            let mut lines = vec![format!("fleet expert build {}: {} (topic={})", field_str(&rec, "build_id"), field_str(&rec, "status"), field_str(&rec, "topic"))];
            match rec["status"].as_str() {
                Some("done") => {
                    lines.push(format!("  sid {}", s_of(&rec, "sid")));
                    lines.extend(rec["memory"].as_str().map(|m| format!("  {m}")));
                }
                Some("error") => lines.push(format!("  {}", field_str(&rec, "error"))),
                _ => lines.push(format!("  `fleet expert build --status {}` reads its end", field_str(&rec, "build_id"))),
            }
            CliAnswer::out(0, lines)
        }
    }
}

/// The build's own identity: a hash of everything that makes the call the call, so a build asked again while it runs
/// computes the same id and finds the record its first run left. It never reads the clock or random bytes: an id that
/// changes between two runs of one call is an id that starts a second expert.
fn build_key(topic: &str, repo: Option<&str>, source: Option<&str>, harness: &str, limit: Option<i64>, asked: &str) -> String {
    let parts = [topic, repo.unwrap_or(""), source.unwrap_or(""), harness, &limit.unwrap_or(0).to_string(), asked].join("\0");
    fleetd_infra::crypto::sha256_hex(parts.as_bytes())[..16].to_owned()
}

/// A build's record: `<global>/.state/experts/builds/<build_id>.json`, the shape [`ask_record_path`] gives an ask.
fn build_record_path(global: &Path, build_id: &str) -> PathBuf {
    global.join(".state").join("experts").join("builds").join(format!("{build_id}.json"))
}

/// [`build_record_path`] over an id a caller named: `None` for one no record could be filed under.
fn build_record_path_opt(global: &Path, build_id: &str) -> Option<PathBuf> {
    let ok = (4..=64).contains(&build_id.len()) && build_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    ok.then(|| build_record_path(global, build_id))
}

fn read_build_record(path: &Path) -> std::io::Result<Value> {
    let bytes = fleetd_infra::fs::read_regular(path)?;
    fleetd_infra::json::decode(&bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
}

/// A build's record written atomically. The worker holds the path's lock through it, so a reader never sees a half
/// record and never mistakes a running build for an ended one.
// writes: fleet's own
fn write_build_record(path: &Path, payload: &Value) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let doc = serde_json::to_string_pretty(payload).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(path, doc.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", path.display()))
}

/// The record's one string, as py text.
fn field_str(rec: &Value, key: &str) -> String {
    crate::pytext::py_str(rec.get(key))
}

/// The rest of a build once its pack is done: the seeds join the transcript, and the row is registered. Every build
/// ends here: on this thread when the pack is over inside the receipt wait, on the thread [`spawn_build`] hands it to
#[allow(clippy::too_many_arguments)]
fn build_answer(ctx: &Ctx<'_>, k: &Knobs, flag_json: bool, build_id: &str,
    packed: (String, Option<String>, i64), plan: Plan, recall: Option<Value>, mut shelf: Shelf,
    agy_target: Option<&(PathBuf, PathBuf)>, now: f64) -> (CliAnswer, Option<String>) {
    let record = build_record_path(ctx.global, build_id);
    let Plan { topic, seeds, task_seeds, pack, .. } = plan;
    let Pack { repo, files, seat, harness, keeper, .. } = pack;
    let source = keeper.and_then(|k| k.sessions.into_iter().next());
    let (mut sid, mut transcript, mut tokens) = packed;
    let (seed_rows, seed_tasks) = seed_texts(&seeds, &task_seeds);
    // What was gathered and the files become one user record at the end of the transcript, so the session it resumes
    // carries them, and the row never claims fewer tokens than the text now holds.
    if let Err(why) = append_seeds(transcript.as_deref(), &sid, &shelf.texts, repo.as_deref(), now) {
        let _ = write_build_record(&record, &json!({"build_id": build_id, "status": "error", "error": why}));
        return (refused(1, format!("fleet expert build: {why}")), None);
    }
    // The memory is a file beside the conversation: what the agent reads again after each summary of its own.
    let memory = transcript.as_deref().and_then(|t| pack_text(Path::new(t)).ok().flatten());
    if let Some(Err(why)) = memory.as_deref().map(|m| crate::expert_demovb::keep(ctx.global, &topic, m)) { shelf.left.push(why); }
    let mut config_home = None;
    let mut pack_file = None;
    if is_agy_harness(&harness) {
        let Some((home, store)) = agy_target else {
            let why = "agy expert build has no target store".to_owned();
            let _ = write_build_record(&record, &json!({"build_id": build_id, "status": "error", "error": why}));
            return (refused(1, format!("fleet expert build: {why}")), None);
        };
        let Some(src) = transcript.as_deref().map(Path::new) else {
            let why = "pack produced no transcript to port into agy".to_owned();
            let _ = write_build_record(&record, &json!({"build_id": build_id, "status": "error", "error": why}));
            return (refused(1, format!("fleet expert build: {why}")), None);
        };
        let proc_root = ctx.proc_root.unwrap_or_else(|| Path::new("/proc"));
        match port_pack_to_agy(k, proc_root, store, build_id, &topic, repo.as_deref(), src, now) {
            Ok(ported) => {
                sid = ported.sid;
                transcript = Some(ported.db_path.display().to_string());
                config_home = Some(home.display().to_string());
                pack_file = Some(ported.pack_file.display().to_string());
                tokens = ported.tokens;
            }
            Err(why) => {
                let _ = write_build_record(&record, &json!({"build_id": build_id, "status": "error", "error": why}));
                return (refused(1, format!("fleet expert build: {why}")), None);
            }
        }
    } else {
        // The row's size is the memory as it stands now: pack, seeds and files.
        tokens = memory.map_or_else(|| tokens + (shelf.bytes() / 4) as i64, |m| (m.len() / 4) as i64);
    }
    let said = memory_words(k, recall.as_ref(), tokens, &shelf.left);
    let n_rows = seed_rows.len();
    let n_tasks = seed_tasks.len();
    let recipe = Recipe { repo, files, tokens, transcript, seat, config_home, session_cwd: None, harness: Some(harness.to_owned()), seed_rows, seed_tasks, source_session: source, recall: recall.clone(), pack_file };
    match register(ctx.global, k.expiry.lock_wait_s, &sid, topic.as_str(), &recipe, "archived", now) {
        Ok(row) if flag_json => (json_answer(&json!({"build_id": build_id, "status": "done", "sid": sid, "expert": row, "memory": said.trim()})), Some(sid)),
        Ok(row) => (CliAnswer::out(0, vec![format!("fleet expert build: registered {} -> {} (commit {}, {} files, {} rows, {} tasks)",
            py_repr(&topic), sid12(&sid), sha12(row.get("built_at_commit")), files_of(&row).len(), n_rows, n_tasks), said]), Some(sid)),
        Err(why) => {
            let _ = write_build_record(&record, &json!({"build_id": build_id, "status": "error", "error": why.to_string()}));
            (refused(1, format!("fleet expert build: {why}")), None)
        }
    }
}

/// Ported agy expert artifact: the registered conversation id, its `.db` path, the full uncut sidecar pack file, and
/// token estimate of the whole pack.
struct PortedAgy {
    sid: String,
    db_path: PathBuf,
    pack_file: PathBuf,
    tokens: i64,
}

fn agy_store_of_home(home: &Path) -> PathBuf {
    if home.ends_with(".gemini/antigravity-cli") { home.to_path_buf() } else { home.join(".gemini").join("antigravity-cli") }
}

/// Resolve an `agy` seat's `(home_dir, store_dir)` from its seat record (`HOME=` in `agent_cmd`, else `config_home`,
/// else ambient `HOME`, matching `crate::foldcarry::homes`).
fn resolve_agy_target(state_root: Option<&Path>, seat: Option<&str>) -> Result<(PathBuf, PathBuf), String> {
    let Some(seat) = seat.map(str::trim).filter(|s| !s.is_empty()) else {
        return Err("agy expert build requires --seat NAME so its store home is known".to_owned());
    };
    let Some(state_root) = state_root else {
        return Err(format!("seat {seat}: no state root is mounted"));
    };
    let Some(record) = crate::record::record_read(state_root, seat).map_err(|e| format!("seat {seat}: {e}"))? else {
        return Err(format!("seat {seat} has no record"));
    };
    let user_home = std::env::var_os("HOME").map(PathBuf::from).filter(|h| h.is_absolute());
    if let Some(home) = user_home.as_deref().and_then(|u| crate::home::agy_launch_home(&record, u))
        .or_else(|| text(&record, "agent_cmd").and_then(crate::foldcarry::launch_home))
    {
        return Ok((home.clone(), agy_store_of_home(&home)));
    }
    if let Some(ch) = text(&record, "config_home").map(PathBuf::from) {
        let store = agy_store_of_home(&ch);
        return Ok((ch, store));
    }
    if let Some(home) = user_home {
        return Ok((home.clone(), agy_store_of_home(&home)));
    }
    Err(format!("seat {seat} names no agy home (no HOME= in agent_cmd, no config_home, and no HOME)"))
}

/// Refuse when another `agy` process is running on `store`: checks held flocks on `<store>/presence/*.lock` and live
/// processes in `proc_root` via `crate::wake::relaunch::agy_presence` plus open fds under `store`.
fn agy_store_busy(proc_root: &Path, store: &Path) -> Result<(), String> {
    let presence = store.join("presence");
    if let Ok(entries) = std::fs::read_dir(&presence) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("lock") { continue; }
            match LockGuard::try_existing(&p) {
                Ok(_guard) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    return Err(format!("an agy process holds presence lock {} on store {}; stop it first", p.display(), store.display()));
                }
                Err(_) => {}
            }
        }
    }
    let mut roots = vec![store.to_path_buf()];
    for sub in [store.to_path_buf(), store.join("presence"), store.join("conversations")] {
        if let Ok(real) = std::fs::canonicalize(&sub) {
            if !roots.contains(&real) { roots.push(real); }
        }
    }
    let self_pid = std::process::id() as i32;
    let procs = std::fs::read_dir(proc_root).map_err(|e| format!("cannot scan {} for live agy processes: {e}", proc_root.display()))?;
    for entry in procs.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        if pid == self_pid { continue; }
        if let Ok(held) = crate::wake::relaunch::agy_presence(proc_root, pid) {
            for (conv, homes) in held {
                if homes.iter().any(|h| roots.iter().any(|r| h == r || std::fs::canonicalize(h).is_ok_and(|c| c == *r))) {
                    return Err(format!("live agy process (pid {pid}) holds conversation {conv} on store {}; stop it first", store.display()));
                }
            }
        }
        let Ok(fds) = std::fs::read_dir(proc_root.join(pid.to_string()).join("fd")) else { continue };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else { continue };
            if roots.iter().any(|r| target.starts_with(r)) {
                return Err(format!("live process (pid {pid}) holds {} open on store {}; stop it first", target.display(), store.display()));
            }
        }
    }
    Ok(())
}

fn msg_text(content: Option<&Value>) -> Option<String> {
    match content? {
        Value::String(s) => Some(s.clone()),
        Value::Array(items) => {
            let parts: Vec<&str> = items.iter().filter_map(|it| it.get("text").and_then(Value::as_str)).collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        _ => None,
    }
}

/// Extract all text segments from a packed Claude JSONL transcript in order (start brief -> turns -> appended seeds).
fn extract_pack_text(transcript: &Path, topic: &str) -> Result<String, String> {
    let bytes = fleetd_infra::fs::read_regular(transcript).map_err(|e| format!("{} did not read: {e}", transcript.display()))?;
    let mut parts = Vec::new();
    for line in String::from_utf8_lossy(&bytes).lines().filter(|l| !l.trim().is_empty()) {
        let row: Value = serde_json::from_str(line).map_err(|e| format!("{} has an unreadable line ({e})", transcript.display()))?;
        if row.pointer("/attachment/type").and_then(Value::as_str) == Some("injected_context") {
            for text in row.get("rendered").and_then(Value::as_array).into_iter().flatten().filter_map(|r| r.get("content")?.as_str()) {
                if !text.trim().is_empty() { parts.push(text.to_owned()); }
            }
        } else if matches!(row.get("type").and_then(Value::as_str), Some("user" | "assistant")) {
            if let Some(t) = msg_text(row.pointer("/message/content")).filter(|s| !s.trim().is_empty()) {
                parts.push(t);
            }
        }
    }
    Ok(if parts.is_empty() { format!("Expert memory for topic {topic}.") } else { parts.join("\n\n") })
}

pub(crate) fn floor_char(s: &str, mut at: usize) -> usize {
    at = at.min(s.len());
    while at > 0 && !s.is_char_boundary(at) { at -= 1; }
    at
}

fn ceil_char(s: &str, mut at: usize) -> usize {
    at = at.min(s.len());
    while at < s.len() && !s.is_char_boundary(at) { at += 1; }
    at
}

/// Hold `full_text` under `max_bytes` (leaving framing headroom for `cv port --harness antigravity`) by cutting ONLY
/// from the middle so both the opening brief/start and newest turns/seeds remain intact. When cut, the last line names
/// `whole_pack` and exactly what was left out from the middle.
fn bound_agy_pack_text(full_text: &str, max_bytes: usize, whole_pack: &Path) -> Result<String, String> {
    // cv port --harness antigravity adds a small markdown header (`# title\n- harness: ...\n## user\n\n`).
    let headroom = if max_bytes >= 2048 { 384 } else { 0 };
    let budget = max_bytes.saturating_sub(headroom).max(1);
    if full_text.len() <= budget {
        return Ok(full_text.to_owned());
    }
    let path = whole_pack.display().to_string();
    let total = full_text.len();
    let max_lines = full_text.lines().count().max(1);
    let mid_cap = format!("\n\n[... {total} bytes ({max_lines} lines) cut from the middle; whole pack: {path} ...]\n\n").len();
    let foot_cap = format!("\nWhole pack ({total} bytes): {path} — left out {total} bytes ({max_lines} lines) from the middle.").len();
    let overhead = mid_cap + foot_cap;
    if budget <= overhead {
        return Err(format!("the limit of one step ({max_bytes} bytes) is too small for the middle-cut notice ({overhead} bytes)"));
    }
    let avail = budget - overhead;
    let head_budget = avail / 2;
    let tail_budget = avail - head_budget;
    let mut head_end = floor_char(full_text, head_budget);
    if let Some(nl) = full_text[..head_end].rfind('\n').filter(|&i| i >= head_budget.saturating_sub(head_budget / 10)) {
        head_end = nl;
    }
    let mut tail_start = ceil_char(full_text, total.saturating_sub(tail_budget));
    if let Some(rel) = full_text[tail_start..].find('\n').filter(|&r| r <= tail_budget / 10) {
        tail_start += rel + 1;
    }
    if tail_start <= head_end {
        return Ok(full_text.to_owned());
    }
    let cut_slice = &full_text[head_end..tail_start];
    let cut_bytes = cut_slice.len();
    let cut_lines = cut_slice.lines().count().max(1);
    let mid_note = format!("\n\n[... {cut_bytes} bytes ({cut_lines} lines) cut from the middle; whole pack: {path} ...]\n\n");
    let last_line = format!("\nWhole pack ({total} bytes): {path} — left out {cut_bytes} bytes ({cut_lines} lines) from the middle.");
    Ok(format!("{}{}{}{}", &full_text[..head_end], mid_note, &full_text[tail_start..], last_line))
}

/// Port a packed Claude JSONL expert into an `agy` store: refuse if live, save the whole pack beside the store, cut
/// only from the middle under `agy_step_max_bytes`, run `cv port --harness antigravity --out <store> --json`,
/// and verify the emitted `.db`.
#[allow(clippy::too_many_arguments)]
// writes: ~/.gemini/antigravity-cli/expert-packs/, ~/.gemini/antigravity-cli/conversations/ (via cv port --out); asked fleet expert build
fn port_pack_to_agy(k: &Knobs, proc_root: &Path, store: &Path, build_id: &str, topic: &str, repo: Option<&str>, transcript: &Path, now: f64) -> Result<PortedAgy, String> {
    agy_store_busy(proc_root, store)?;
    let full_text = extract_pack_text(transcript, topic)?;
    let slug: String = norm_topic(topic).chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let slug = slug.split('-').filter(|w| !w.is_empty()).collect::<Vec<_>>().join("-");
    let slug = if slug.is_empty() { "expert".to_owned() } else { slug.chars().take(32).collect() };
    let packs_dir = store.join("expert-packs");
    std::fs::create_dir_all(&packs_dir).map_err(|e| format!("{}: {e}", packs_dir.display()))?;
    let whole_pack = packs_dir.join(format!("{slug}-{build_id}.md"));
    fleetd_infra::fs::replace_atomic(&whole_pack, full_text.as_bytes(), ReplaceOptions { mode: 0o600 })
        .map_err(|e| format!("whole pack did not write to {}: {e}", whole_pack.display()))?;

    let bounded_text = bound_agy_pack_text(&full_text, k.agy_step_max_bytes, &whole_pack)?;
    let scwd = repo.map(|r| std::fs::canonicalize(r).map_or_else(|_| r.to_owned(), |p| p.display().to_string()))
        .unwrap_or_else(|| ".".to_owned());
    let temp_jsonl = packs_dir.join(format!("{slug}-{build_id}.port.jsonl"));
    let row = json!({"type": "user", "uuid": crate::fold::uuid4(), "sessionId": build_id, "cwd": scwd,
        "timestamp": epoch_ts(now), "origin": {"kind": "human"}, "message": {"role": "user", "content": bounded_text}});
    std::fs::write(&temp_jsonl, format!("{row}\n")).map_err(|e| format!("{}: {e}", temp_jsonl.display()))?;

    let cv = k.cv()?;
    std::fs::create_dir_all(store).map_err(|e| format!("{}: {e}", store.display()))?;
    let mut cmd = Command::new(cv);
    cmd.args(["port"]).arg(&temp_jsonl).args(["--harness", ANTIGRAVITY_HARNESS, "--out"]).arg(store).arg("--json")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    if let Some(tmp) = k.cv_tmpdir.as_deref().filter(|d| Path::new(d).is_dir()) {
        cmd.env("TMPDIR", tmp);
    }
    let done = fleetd_infra::child::bounded(&mut cmd, Some(b""), safe_duration_secs(k.cv_timeout_s, 0.1));
    let _ = std::fs::remove_file(&temp_jsonl);
    let done = done.map_err(|e| format!("cv port --harness antigravity failed: {e}"))?;
    if !done.finished() {
        return Err(format!("cv port --harness antigravity failed: timed out after {:.0} s", k.cv_timeout_s));
    }
    if !done.ok() {
        let said = if done.err.is_empty() { done.out_text() } else { done.err_text() };
        return Err(format!("cv port --harness antigravity failed: {}", clip(said.trim(), 240)));
    }
    let doc: Value = fleetd_infra::json::decode(&done.out).map_err(|e| format!("cv port --harness antigravity returned non-JSON: {e}"))?;
    let sid = doc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty())
        .ok_or("cv port --harness antigravity output named no id")?.to_owned();
    let db_path = doc.get("path").and_then(Value::as_str).filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| store.join("conversations").join(format!("{sid}.db")));
    if !db_path.is_file() {
        return Err(format!("cv port --harness antigravity returned id {sid}, but {} does not exist", db_path.display()));
    }
    let _ = std::fs::remove_file(transcript);
    Ok(PortedAgy { sid, db_path, pack_file: whole_pack, tokens: (full_text.len() / 4) as i64 })
}

/// The cv `--harness` word one expert packs under: `seat`'s own when the call names a seat, else the row's own stamp,
/// else the default. [`resolve_pack_harness`] does the reading; this only says which claim wins.
fn pack_harness(ctx: &Ctx<'_>, row: &Map<String, Value>, seat: Option<&str>) -> Result<String, String> {
    resolve_pack_harness(ctx.state_root, seat.or_else(|| text(row, "seat")), row)
}

fn resolve_seeds(ctx: &Ctx<'_>, rows: &[String], tasks: &[String]) -> Result<(Vec<SeedRow>, Vec<SeedTask>), String> {
    let mut seeds: Vec<SeedRow> = Vec::new();
    if !rows.is_empty() {
        let mut ids = Vec::with_capacity(rows.len());
        for token in rows {
            let Some(id) = normalize_row_id(token) else {
                return Err(format!("--rows {token:?} is not a valid 8-40 hex chat row id"));
            };
            ids.push(id);
        }
        let Some(reader) = ctx.seed_rows.as_ref() else {
            return Err("--rows needs the chat row reader, which this front did not bind".into());
        };
        let mut answers = reader(&ids).into_iter();
        for id in &ids {
            match answers.next() {
                Some(Ok(row)) => seeds.push(row),
                Some(Err(why)) => return Err(format!("--rows {id}: {why}")),
                None => return Err(format!("--rows {id}: the chat row reader answered nothing")),
            }
        }
    }
    let mut task_seeds: Vec<SeedTask> = Vec::new();
    if !tasks.is_empty() {
        let mut ids = Vec::with_capacity(tasks.len());
        for token in tasks {
            let Some(id) = normalize_task_id(token) else {
                return Err(format!("--tasks {token:?} is not a valid task id (want task/<id>, #<id>, or <id>)"));
            };
            ids.push(id);
        }
        let Some(reader) = ctx.seed_tasks.as_ref() else {
            return Err("--tasks needs the task reader, which this front did not bind".into());
        };
        let mut answers = reader(TaskAsk::Ids(&ids)).into_iter();
        for id in &ids {
            match answers.next() {
                Some(Ok(row)) => task_seeds.push(row),
                Some(Err(why)) => return Err(format!("--tasks {id}: {why}")),
                None => return Err(format!("--tasks {id}: the task reader answered nothing")),
            }
        }
    }
    Ok((seeds, task_seeds))
}

fn normalize_row_id(token: &str) -> Option<String> {
    let t = token.trim();
    ((8..=40).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_hexdigit())).then(|| t.to_ascii_lowercase())
}

// writes: fleet's own
fn append_seeds(transcript: Option<&str>, sid: &str, texts: &[String], repo: Option<&str>, now: f64) -> Result<(), String> {
    let Some(path) = transcript.map(Path::new).filter(|_| !texts.is_empty()) else { return Ok(()) };
    if path.extension().and_then(|e| e.to_str()) == Some("db") {
        return Err(format!("{} is a SQLite conversation store, not a JSONL transcript; seeds must be appended before porting", path.display()));
    }
    let scwd = folder_of(repo);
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
    std::fs::write(path, out.as_bytes()).map_err(|e| format!("the seed record did not reach {}: {e}", path.display()))
}

fn ask_record_path(global: &Path, ask_id: &str) -> Option<PathBuf> {
    let ok = (4..=64).contains(&ask_id.len()) && ask_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    ok.then(|| global.join(".state").join("experts").join("asks").join(format!("{ask_id}.json")))
}

/// The record of `ask_id` as it stands now, or why it does not read. A record still `running` whose worker is gone reads
/// `lost`; a finished one says its seconds and tokens; one that joins several topics' asks holds each of theirs.
fn load_ask(ctx: &Ctx<'_>, ask_id: &str) -> Result<Value, CliAnswer> {
    let Some(path) = ask_record_path(ctx.global, ask_id) else {
        return Err(refused(2, format!("fleet expert ask --status: invalid ask_id {}", py_repr(ask_id))));
    };
    let read_ask_record = |path: &Path| -> std::io::Result<Value> {
        let bytes = fleetd_infra::fs::read_regular(path)?;
        fleetd_infra::json::decode(&bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))
    };
    let unreadable = |e: std::io::Error| refused(1, format!("fleet expert ask --status: unreadable record {ask_id}: {e}"));
    let mut rec = match read_ask_record(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(refused(1, format!("fleet expert ask --status: unknown ask_id {}", py_repr(ask_id)))),
        Err(e) => return Err(unreadable(e)),
        Ok(rec) => rec,
    };
    if rec["asks"].is_array() {
        return joined_ask(ctx, rec);
    }
    if rec["mode"] == "chat-row" {
        return load_chat_row_ask(ctx, ask_id, rec);
    }
    // The worker holds the running inode through terminal replacement. If it released that inode, re-read
    // the path: the answer may have replaced our first read while we were checking the lock. Older records
    // have only the resident identity, as in crate::foldjob.
    if rec["status"] == "running" {
        if rec["worker_lock"] == true {
            match LockGuard::try_existing(&path) {
                Ok(_guard) => {
                    rec = read_ask_record(&path).map_err(unreadable)?;
                    if rec["status"] == "running" {
                        rec["status"] = json!("lost");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(refused(1, format!("fleet expert ask --status: cannot check worker for {ask_id}: {e}"))),
            }
        } else if !owner_alive(&rec) {
            rec["status"] = json!("lost");
        }
    }
    if let Some(u) = rec.get("usage").filter(|u| u.is_object()) {
        let of = |key: &str| u.get(key).and_then(Value::as_i64).unwrap_or(0);
        rec["tokens"] = json!({"cache_read": of("cache_read_input_tokens"), "cache_written": of("cache_creation_input_tokens"), "out": of("output_tokens")});
    }
    if let Some(seconds) = rec.get("elapsed_s").cloned() {
        rec["seconds"] = seconds;
    }
    Ok(rec)
}

/// The record that joins several topics' asks, with each one's record in its place, the sum of their tokens and the
/// longest of their seconds (they ran side by side). Running while one runs; else done when one answered.
fn joined_ask(ctx: &Ctx<'_>, mut rec: Value) -> Result<Value, CliAnswer> {
    let mut asks = Vec::new();
    for entry in rec["asks"].as_array().cloned().unwrap_or_default() {
        asks.push(match entry.get("ask_id").and_then(Value::as_str) {
            Some(id) => load_ask(ctx, id)?,
            None => entry,
        });
    }
    let status = |want: &str| asks.iter().any(|a| a["status"] == want);
    rec["status"] = json!(if status("running") { "running" } else if status("done") { "done" } else { "error" });
    let sum = |key: &str| asks.iter().filter_map(|a| a["tokens"][key].as_i64()).sum::<i64>();
    rec["tokens"] = json!({"cache_read": sum("cache_read"), "cache_written": sum("cache_written"), "out": sum("out")});
    rec["seconds"] = json!(asks.iter().filter_map(|a| a["seconds"].as_f64()).fold(0.0, f64::max));
    rec["asks"] = Value::Array(asks);
    Ok(rec)
}

/// `--wait`: hold the call until the ask (every topic of a joined one) is over, or `ask_timeout_s` has passed.
/// The caller's client asks again with the same attempt past the front's handler deadline, as it does for a land.
fn wait_for(ctx: &Ctx<'_>, k: &Knobs, ask_id: &str) {
    let until = std::time::Instant::now() + safe_duration_secs(k.ask_timeout_s, 0.0);
    while std::time::Instant::now() < until && load_ask(ctx, ask_id).is_ok_and(|rec| rec["status"] == "running") {
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn ask_status(ctx: &Ctx<'_>, k: &Knobs, a: &Args, ask_id: &str) -> CliAnswer {
    if !a.words.is_empty() {
        return refused(2, "usage: fleet expert ask --status <ask_id> [--wait] [--json]");
    }
    if a.flag("--wait") {
        wait_for(ctx, k, ask_id);
    }
    ask_show(ctx, k, a, ask_id)
}

/// The three lines every asked expert is told to begin with; [`head_of`] reads them back.
const HEAD_ASK: &str = "Begin your answer with these three lines, each on one line, then the rest:\n\
ANSWER: <one sentence>\n\
SEEN IN: <repository>@<commit> of <YYYY-MM-DD, that commit's date> (the code you read)\n\
NOT CHECKED: <what you did not check>";

/// What an asked expert's order keeps of `ask_timeout_s` for the fork to start and write its answer out.
const ASK_ANSWER_MARGIN_S: f64 = 80.0;

fn ask_order(k: &Knobs) -> String {
    let secs = (k.ask_timeout_s - ASK_ANSWER_MARGIN_S).max(k.ask_timeout_s / 2.0);
    format!("{HEAD_ASK}\nThe asker waits: answer within {secs:.0} seconds, look up only what decides the answer, and say under NOT CHECKED what you did not reach.")
}

/// What a finished ask's answer says of itself in its first lines ([`HEAD_ASK`]), each null when it did not say, and the
/// age in days of the code it read: by the commit's date in the ask's repository, else by the date the answer gives.
fn head_of(now: f64, rec: &Value) -> Value {
    let answer = s_of(rec, "answer").replace("**", "");
    let line = |name: &str| answer.lines().take(12).find_map(|l| {
        // A reply by chat row starts with its `[expert-ask ID]` mark.
        let mut l = l.trim_start_matches(['#', ' ', '>']);
        if l.starts_with('[') {
            l = l.split_once(']').map_or(l, |(_, rest)| rest.trim_start());
        }
        l.strip_prefix(name).and_then(|v| v.strip_prefix(':')).map(str::trim).filter(|v| !v.is_empty())
    });
    let seen = line("SEEN IN");
    let day = |at: f64| ((now - at) / 86_400.0).max(0.0) as i64;
    let by_git = seen.and_then(|s| {
        let commit: String = s.split_once('@')?.1.chars().take_while(char::is_ascii_hexdigit).collect();
        let repo = rec.get("repo").and_then(Value::as_str).filter(|r| commit.len() >= 7 && Path::new(r).is_dir())?;
        let done = git(repo, &["log", "-1", "--format=%ct", &commit, "--"]).filter(|d| d.ok())?;
        done.out_text().trim().parse::<f64>().ok()
    });
    let stated = || {
        let date = seen?.rsplit_once(" of ")?.1.get(..10)?;
        parse_iso(Some(&json!(format!("{date}T00:00:00Z"))))
    };
    let (age, from) = match by_git {
        Some(at) => (Some(day(at)), Some("git")),
        None => {
            let age = stated().map(day);
            (age, age.map(|_| "stated"))
        }
    };
    json!({"answer": line("ANSWER"), "seen_in": seen, "not_checked": line("NOT CHECKED"), "code_age_days": age, "code_age_from": from})
}

/// The program's head over finished answers, no model: one line per expert, and for several the sum of their tokens and,
/// when their code ages differ by more than `experts.ask_code_age_gap_days`, which of them read the older code.
fn head_lines(rec: &Value) -> Vec<String> {
    let name = |one: &Value| one.get("topic").and_then(Value::as_str).map_or_else(|| sid12(&s_of(one, "sid")), str::to_owned);
    let cost = |one: &Value| {
        let mut said = one["seconds"].as_f64().map_or_else(|| "time unknown".to_owned(), |s| format!("{s:.1}s"));
        if one["tokens"].is_object() {
            said = format!("{said}, {}", token_words(&one["tokens"]));
        }
        said
    };
    let line = |one: &Value| {
        let head = &one["head"];
        let said = match s_of(one, "status").as_str() {
            "done" => head["answer"].as_str().unwrap_or("no head line given").to_owned(),
            "running" => return format!("{}: still running", name(one)),
            status => return format!("{}: no answer ({status})", name(one)),
        };
        let age = head["code_age_days"].as_i64().map_or_else(|| "code age unknown".to_owned(), |days| {
            let how = if head["code_age_from"] == "git" { "" } else { ", date as it says" };
            format!("code {days} days old ({}{how})", head["seen_in"].as_str().unwrap_or(""))
        });
        format!("{}: {said} | {age} | {}", name(one), cost(one))
    };
    let Some(asks) = rec["asks"].as_array() else {
        return if rec["status"] == "done" { vec![line(rec)] } else { Vec::new() };
    };
    let mut lines: Vec<String> = asks.iter().map(line).collect();
    lines.push(format!("sum: {}; longest {:.1}s", token_words(&rec["tokens"]), rec["seconds"].as_f64().unwrap_or(0.0)));
    if let Some(days) = rec["older_code_days"].as_i64() {
        let older: Vec<String> = asks.iter().filter(|a| a["head"]["code_age_days"] == days).map(name).collect();
        lines.push(format!("THE OLDER ONE READ CODE FROM {days} DAYS AGO ({})", older.join(", ")));
    }
    lines
}

fn token_words(tokens: &Value) -> String {
    let of = |key: &str| tokens[key].as_i64().unwrap_or(0);
    format!("{} read from cache, {} written, {} out", of("cache_read"), of("cache_written"), of("out"))
}

fn ask_show(ctx: &Ctx<'_>, k: &Knobs, a: &Args, ask_id: &str) -> CliAnswer {
    let mut rec = match load_ask(ctx, ask_id) {
        Ok(rec) => rec,
        Err(why) => return why,
    };
    let add_head = |one: &mut Value| {
        if one["status"] == "done" {
            one["head"] = head_of(ctx.now, one);
        }
    };
    match rec.get_mut("asks").and_then(Value::as_array_mut) {
        Some(asks) => {
            asks.iter_mut().for_each(add_head);
            let ages: Vec<i64> = asks.iter().filter_map(|a| a["head"]["code_age_days"].as_i64()).collect();
            if let (Some(&old), Some(&new)) = (ages.iter().max(), ages.iter().min()) {
                if old - new > k.ask_code_age_gap_days {
                    rec["older_code_days"] = json!(old);
                }
            }
        }
        None => add_head(&mut rec),
    }
    if a.flag("--json") {
        return json_answer(&rec);
    }
    let Some(asks) = rec["asks"].as_array() else {
        let mut lines = ask_lines(&rec);
        lines.splice(1..1, head_lines(&rec));
        return CliAnswer::out(0, lines);
    };
    let answered = asks.iter().filter(|a| a["status"] == "done").count();
    let mut lines = vec![format!("fleet expert ask {}: {} ({answered} of {} answered)", s_of(&rec, "ask_id"), s_of(&rec, "status"), asks.len())];
    lines.extend(head_lines(&rec));
    for one in asks {
        lines.push(format!("== {}", s_of(one, "topic")));
        if one.get("ask_id").is_some() {
            lines.extend(ask_lines(one));
        } else {
            lines.push(format!("  not asked: {}", s_of(one, "error")));
        }
    }
    if rec["status"] == "running" {
        lines.push(format!("  still running: `fleet expert ask --status {ask_id} --wait` reads the rest"));
    }
    CliAnswer::out(0, lines)
}

/// One ask's record, as `--status` shows it: its state and cost first, then the answer or why there is none.
fn ask_lines(rec: &Value) -> Vec<String> {
    let elapsed = rec.get("elapsed_s").and_then(Value::as_f64).map_or_else(|| "-".to_owned(), |e| format!("{e:.1}s"));
    let topic = rec.get("topic").and_then(Value::as_str).map_or_else(|| "None".to_owned(), py_repr);
    let field = |k: &str| crate::pytext::py_str(rec.get(k));
    if rec["mode"] == "chat-row" {
        let (seat, row_id, room) = (s_of(rec, "seat"), s_of(rec, "row_id"), s_of(rec, "room"));
        let mut lines = vec![format!("fleet expert ask {}: {} (topic={topic}, seat={seat}, row={row_id}, elapsed={elapsed})", field("ask_id"), field("status"))];
        match s_of(rec, "status").as_str() {
            "done" if !s_of(rec, "answer").is_empty() => {
                lines.extend(s_of(rec, "answer").lines().map(str::to_owned));
                let (from, rid) = (s_of(rec, "reply_from"), s_of(rec, "reply_row_id"));
                if !from.is_empty() || !rid.is_empty() { lines.push(format!("  replied by {from} (row {rid})")); }
            }
            "running" => lines.push(match rec.get("held").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                Some(held) => format!("  row waits in {room}: {held}"),
                None => format!("  waiting for @{seat} to reply to row {row_id} in {room}; `fleet expert ask --status {} --wait` reads its answer", field("ask_id")),
            }),
            "error" if !s_of(rec, "error").is_empty() => lines.push(format!("  error: {}", s_of(rec, "error"))),
            _ => {}
        }
        return lines;
    }
    let mut lines = vec![format!("fleet expert ask {}: {} (topic={topic}, sid={}, elapsed={elapsed})", field("ask_id"), field("status"), sid12(&s_of(rec, "sid")))];
    if rec["status"] != "running" {
        let tokens = |key: &str| rec["tokens"][key].as_i64().unwrap_or(0);
        lines.push(if rec["tokens"].is_object() {
            format!("  cost: {elapsed}; tokens: {} read from cache, {} written, {} out", tokens("cache_read"), tokens("cache_written"), tokens("out"))
        } else {
            format!("  cost: {elapsed}; tokens: the fork reported no total")
        });
    }
    match s_of(rec, "status").as_str() {
        "done" if !s_of(rec, "answer").is_empty() => {
            lines.extend(s_of(rec, "answer").lines().map(str::to_owned));
            let usage = |key: &str| rec["first_usage"].get(key).and_then(Value::as_i64).unwrap_or(0);
            let read = usage("cache_read_input_tokens");
            let written = usage("cache_creation_input_tokens");
            let init = s_of(rec, "init_model");
            let cache = if read == 0 {
                format!("cache read 0, cache write {written}: this fork's prompt shared no cache prefix, so it paid for the whole context; a later ask reads the {written} tokens this fork wrote when its prompt prefix matches")
            } else {
                format!("cache read {read}, cache write {written}: a later ask reads this fork's cache write when its prompt prefix matches")
            };
            let model = if init.is_empty() { String::new() } else { format!(" model={init},") };
            lines.push(format!("  first request:{model} {cache}; the author's transcript {}",
                if rec["author_untouched"].as_bool() == Some(true) { "is untouched" } else { "CHANGED under the ask" }));
        }
        "error" if !s_of(rec, "error").is_empty() => {
            lines.push(format!("  error: {}", s_of(rec, "error")));
            if rec["author_untouched"].as_bool() == Some(false) {
                lines.push("  the author's transcript CHANGED under the ask".to_owned());
            }
        }
        "running" => lines.push(format!("  the fork is running, up to {}s", field("timeout_s"))),
        "lost" => lines.push("  lost: the fork ended without a terminal record".to_owned()),
        _ => lines.push(format!("  out_file: {}", field("out_file"))),
    }
    if let Some(stream) = rec.get("stream").and_then(Value::as_str) {
        lines.push(format!("  stream: {stream}"));
    }
    lines
}

/// Whether the resident that started a running ask (its pid and start time) is still alive.
fn owner_alive(rec: &Value) -> bool {
    let pid = rec.get("owner_pid").and_then(Value::as_u64).and_then(|p| u32::try_from(p).ok());
    let start = rec.get("owner_start").and_then(Value::as_i64);
    matches!((pid, start), (Some(pid), Some(start)) if fleetd_infra::proc::process_starttime(pid) == Some(start))
}

/// The verb that packs an expert afresh, and the strategy named for it.
const REPACK: &str = "rebuild";
const ASK_USAGE: &str = "usage: fleet expert ask <topic|session>[,TOPIC[,TOPIC]] <question...> [--wait] [--repo PATH] [--family FAMILY] [--cold] [--dry-run] [--json]\n       fleet expert ask --status <ask_id> [--wait] [--json]";
/// The most topics one `ask A,B,C` names.
const ASK_MOST_TOPICS: usize = 3;

fn ask_open(ctx: &Ctx<'_>, k: &Knobs, sub: &str, rest: &[String]) -> CliAnswer {
    if sub == "ask" {
        let Some(a) = parse(rest, &["--repo", "--family", "--status"], &["--dry-run", "--json", "--cold", "--wait"], &[]) else {
            return refused(2, ASK_USAGE);
        };
        if let Some(id) = a.val("--status") {
            return ask_status(ctx, k, &a, id);
        }
        return ask(ctx, k, &a);
    }
    let usage = "usage: fleet expert open <topic> [--repo PATH] [--family FAMILY] [--apply] [--dry-run] [--json]";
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
    let plan = decide_strategy(k, &row, repo.as_deref(), a.val("--family"), ctx.now, true);
    let (mode, reason) = (s_of(&plan, "mode"), s_of(&plan, "reason"));
    let diff_lines = plan["diff"].get("lines").and_then(Value::as_i64).unwrap_or(0);
    let bg = mode != "bounded-pack" && k.expiry.bg_host && is_claude_harness(&row);
    let dry = a.flag("--dry-run");
    if bg && a.flag("--apply") && !dry {
        return refused(2, "fleet expert open --apply: an expert is woken for one goal: `fleet expert open TOPIC --goal TEXT --apply`; nothing ran");
    }
    // A rebuild that is cheaper is the command to run, unless the recipe is one `rebuild` refuses to replay.
    let repack = mode == REPACK && text(&row, "topic").is_some() && repackable(&row);
    let bg = bg && !repack;
    let cmd = if repack {
        format!("fleet expert {REPACK} {}", topic_of(&row))
    } else if mode == "bounded-pack" {
        let fam = a
            .val("--family")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| text(&row, "harness").unwrap_or(DEFAULT_HARNESS));
        format!("seed {fam} with bounded cv pack ({} tokens) for topic {}", k.cross_family_pack_tokens, py_repr(&topic))
    } else if is_agy_row(&row) {
        format!("agy --conversation {sid}")
    } else if bg {
        format!("claude --resume {sid} --bg")
    } else {
        format!("claude --resume {sid} --fork-session")
    };
    let marks = a.flag("--apply") && !dry && !is_builtin;
    if marks {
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
    if !marks && !is_builtin && !bg && !repack {
        lines.push("  nothing was written; --apply marks the expert used".to_owned());
    }
    CliAnswer::out(0, lines)
}

/// `fleet expert ask TOPIC[,TOPIC[,TOPIC]] <question...>`: the question asked of each at the same moment
/// ([`ask_one`]), under one ask id when there are several. A topic that cannot be asked says why and does not hold the
/// others. `--wait` answers once they are over ([`wait_for`]), under the program's head ([`head_lines`]); what the
/// answers mean together is the asker's to say (no fork outlives its answer, so asking one of them to join is a new fork
/// that pays for its whole context again).
fn ask(ctx: &Ctx<'_>, k: &Knobs, a: &Args) -> CliAnswer {
    if a.words.len() < 2 {
        return refused(2, ASK_USAGE);
    }
    let topics: Vec<&str> = a.words[0].split(',').collect();
    let question = a.words[1..].join(" ");
    let mut started = None;
    if let [target] = topics[..] {
        let answer = ask_one(ctx, k, a, target, &question, &mut started);
        return match started {
            Some(id) if a.flag("--wait") => {
                wait_for(ctx, k, &id);
                ask_show(ctx, k, a, &id)
            }
            _ => answer,
        };
    }
    let twice = topics.iter().enumerate().any(|(i, t)| topics[..i].contains(t));
    if topics.len() > ASK_MOST_TOPICS || twice || topics.iter().any(|t| t.is_empty()) {
        return refused(2, format!("fleet expert ask: name 1 to {ASK_MOST_TOPICS} topics, each once, joined by commas; nothing ran"));
    }
    let (mut lines, mut asks, mut notes) = (Vec::new(), Vec::new(), Vec::new());
    for topic in topics {
        let mut id = None;
        let answer = ask_one(ctx, k, a, topic, &question, &mut id);
        if a.flag("--dry-run") {
            lines.extend(answer.lines);
            notes.extend(answer.notes);
            continue;
        }
        match id {
            Some(id) => {
                // The last line of a text answer names its own --status call: the joined id stands in its place.
                if !a.flag("--json") {
                    lines.extend(answer.lines[..answer.lines.len().saturating_sub(1)].iter().cloned());
                }
                asks.push(json!({"topic": topic, "ask_id": id}));
            }
            None => {
                let why = answer.notes.join("; ");
                lines.push(format!("fleet expert ask {}: not asked: {why}", py_repr(topic)));
                notes.push(why.clone());
                asks.push(json!({"topic": topic, "status": "error", "error": why}));
            }
        }
    }
    if a.flag("--dry-run") {
        return CliAnswer { lines, notes, rc: 0 };
    }
    if !asks.iter().any(|one| one.get("ask_id").is_some()) {
        return CliAnswer { lines: Vec::new(), notes, rc: 1 };
    }
    let id = crate::fold::uuid4();
    let mut record = json!({"ask_id": id, "asked_at": epoch_ts(ctx.now), "asks": asks});
    if let Err(why) = write_ask_record(ctx.global, &id, &record) {
        lines.push(format!("  the joined record did not write ({why}): read each ask id above with `fleet expert ask --status`"));
        return CliAnswer { lines, notes, rc: 1 };
    }
    if a.flag("--wait") {
        wait_for(ctx, k, &id);
        return ask_show(ctx, k, a, &id);
    }
    if a.flag("--json") {
        record["status"] = json!("running");
        return json_answer(&record);
    }
    lines.push(format!("asked together as {id}; `fleet expert ask --status {id} --wait` reads every answer"));
    CliAnswer::out(0, lines)
}

/// Whether an expert registry row names a non-Claude harness.
pub(crate) fn row_is_non_claude(row: &Map<String, Value>) -> bool {
    text(row, "harness").map(|h| h.trim().to_lowercase()).is_some_and(|h| !h.is_empty() && h != "unknown" && !h.starts_with("claude"))
}

/// Whether a seat record runs a non-Claude model, family, provider, or harness (so a Claude Code fork cannot ask it).
pub(crate) fn seat_is_non_claude(rec: &Map<String, Value>) -> bool {
    let other = |k, ok: fn(&str) -> bool| text(rec, k).map(|s| s.trim().to_lowercase()).is_some_and(|s| !s.is_empty() && !ok(&s));
    other("harness", |h| matches!(h, "claude" | "claude-native" | "claude-proxy" | "unknown"))
        || text(rec, "model").is_some_and(|m| !crate::expert_fork::is_claude_model(m))
        || other("family", |f| f.starts_with("claude"))
        || other("provider", |p| matches!(p, "anthropic" | "claude"))
}

/// If `target` directly names a non-Claude fleet seat record in `state_root`, return `(seat, record)`.
pub(crate) fn direct_non_claude_seat(state_root: Option<&Path>, target: &str) -> Option<(String, Map<String, Value>)> {
    let rec = crate::record::valid_name(target).then(|| crate::record::record_read(state_root?, target).ok().flatten()).flatten()?;
    seat_is_non_claude(&rec).then(|| (target.to_owned(), rec))
}

/// Resolve the fleet seat record for an expert topic row or session id (named `seat`, else matching `session`).
pub(crate) fn resolve_agent_record(state_root: Option<&Path>, table: &Table, sid: &str, row: Option<&Map<String, Value>>) -> Option<(String, Map<String, Value>)> {
    let root = state_root?;
    if let Some(seat) = row.and_then(|r| text(r, "seat")).or_else(|| table.get(sid).and_then(Value::as_object).and_then(|r| text(r, "seat"))) {
        if let Ok(Some(rec)) = crate::record::record_read(root, seat) { return Some((seat.to_owned(), rec)); }
    }
    let reg = crate::record::Register::new(root.join("seats"), root.join("seats"));
    reg.names().ok()?.into_iter().find_map(|name| {
        let rec = reg.get_map(&name).ok().flatten()?;
        (text(&rec, "session") == Some(sid)).then_some((name, rec))
    })
}

/// Whether `seat` is currently resting, walled, frozen, or held down at `now`: `(reason, optional_until_iso)`.
pub(crate) fn seat_hold_notice(global: &Path, seat: &str, record: &Map<String, Value>, now: f64) -> Option<(String, Option<String>)> {
    if record.get("frozen").is_some_and(|v| !v.is_null() && v != &json!(false)) {
        return Some((format!("{seat} is frozen"), None));
    }
    if let Some(down) = crate::wake::rest::down_of(record) {
        return Some((format!("{seat} is held ({})", crate::wake::rest::describe_down(&down)), None));
    }
    if let Some(end) = crate::walldoor::Door::new(global).wall_end_of(seat).filter(|&u| u.is_finite() && now < u) {
        let ts = epoch_ts(end);
        return Some((format!("{seat} is walled until {ts}"), Some(ts)));
    }
    let passes = |r: &crate::wake::rest::RestRecord| crate::wake::rest::answers_only(r);
    let records = crate::walldoor::Records { freeze_dir: Some(crate::lifecycle::FREEZE_RECORD_DIR), passes: Some(&passes), ..crate::walldoor::Records::global(global) };
    match crate::walldoor::wall_state(&records, seat, now) {
        Err(why) => Some((format!("{seat} is held ({why})"), None)),
        Ok(crate::walldoor::WallState::Open { resume_at, hold: crate::walldoor::Hold::Rest(r) }) => {
            Some((format!("{seat} is resting ({})", crate::wake::rest::phrase_named(&r, &crate::wake::rest::owner_names(global))), resume_at.map(epoch_ts)))
        }
        Ok(crate::walldoor::WallState::Open { resume_at, hold: crate::walldoor::Hold::Freeze(f) }) => {
            let (why, until) = (f.reason.as_deref().filter(|s| !s.is_empty()).unwrap_or("frozen"), resume_at.map(epoch_ts));
            Some((match &until { Some(ts) => format!("{seat} is frozen ({why}) until {ts}"), None => format!("{seat} is frozen ({why})") }, until))
        }
        Ok(_) => None,
    }
}

/// Post ONE addressed `[ACT]` row to `seat` and persist its ask record so `fleet expert ask --status ID [--wait]` reads the reply.
#[allow(clippy::too_many_arguments)]
pub(crate) fn post_agent_ask(
    global: &Path, post: &ExpertAskPoster, now: f64, timeout_s: f64,
    topic: Option<&str>, sid: &str, seat: &str, seat_rec: &Map<String, Value>, asker: &str, body: &str, is_goal: bool,
) -> Result<Value, String> {
    let ask_id = crate::fold::uuid4();
    let kind = match (is_goal, topic) {
        (true, Some(t)) => format!(" (goal for {t})"), (true, None) => " (goal)".into(),
        (false, Some(t)) => format!(" (topic {t})"), (false, None) => String::new(),
    };
    let text = format!("[ACT] @{seat} [expert-ask {ask_id}] from {asker}{kind}: {body}\nAnswer with `fleet chat dm {asker} -- \"[expert-ask {ask_id}] <your answer>\"` (or reply/ack this row).");
    let posted = post(seat, asker, &ask_id, &text)?;
    let mut payload = json!({
        "ask_id": ask_id, "asked_at": epoch_ts(now), "mode": "chat-row", "topic": topic, "sid": sid,
        "seat": seat, "asker": asker, "row_id": posted.row_id, "room": posted.room, "status": "running", "timeout_s": timeout_s,
    });
    if let Some((why, until)) = seat_hold_notice(global, seat, seat_rec, now) {
        payload["held"] = json!(why);
        if let Some(u) = until { payload["held_until"] = json!(u); }
    }
    write_ask_record(global, &ask_id, &payload)?;
    Ok(payload)
}

/// Enforce private-message boundaries on a `chat-row` ask record: only its asker, target agent, signed-in owner, or a
/// named caller with `chat.read_any_lane` may read it. Unnamed callers are always refused.
fn chat_row_party_allowed(global: &Path, rec: &Value, caller: &str, read_any_lane: bool) -> bool {
    if read_any_lane || crate::wake::rest::is_owner_name(caller, &crate::wake::rest::owner_names(global)) {
        return true;
    }
    ["asker", "seat"].iter().any(|k| rec.get(*k).and_then(Value::as_str).is_some_and(|n| n.eq_ignore_ascii_case(caller)))
}

/// Read the status of a `chat-row` ask record, polling the bound reply reader while running and persisting the reply once found.
fn load_chat_row_ask(ctx: &Ctx<'_>, ask_id: &str, mut rec: Value) -> Result<Value, CliAnswer> {
    let Ok(caller) = caller_name(ctx.asker.name.as_deref()) else { return Err(refused(1, UNNAMED_CALLER)); };
    if !chat_row_party_allowed(ctx.global, &rec, caller, ctx.asker.read_any_lane) {
        return Err(refused(1, format!("fleet expert ask --status: ask {ask_id} is a private ask between other agents; nothing read")));
    }
    if rec["status"] == "running" {
        let Some(reader) = ctx.expert_reply else {
            return Err(refused(1, "fleet expert ask --status: no chat reply reader is bound to this front; nothing read"));
        };
        let (room, row_id, target, asker_name) = (s_of(&rec, "room"), s_of(&rec, "row_id"), s_of(&rec, "seat"), s_of(&rec, "asker"));
        let query = ExpertReplyQuery { room: &room, row_id: &row_id, ask_id, target: &target, asker: &asker_name, caller, read_any_lane: ctx.asker.read_any_lane };
        match reader(&query) {
            Ok(Some(reply)) => {
                rec["status"] = json!("done");
                rec["answer"] = json!(reply.text);
                rec["reply_row_id"] = json!(reply.row_id);
                rec["reply_from"] = json!(reply.from);
                rec["reply_ts"] = json!(reply.ts);
                if let Some(asked_at) = parse_iso(rec.get("asked_at")) {
                    let elapsed = (UtcTimestamp::parse_iso_utc(&reply.ts).map(UtcTimestamp::as_unix_f64).unwrap_or(ctx.now) - asked_at).max(0.0);
                    rec["elapsed_s"] = json!(elapsed);
                    rec["seconds"] = json!(elapsed);
                }
                let _ = write_ask_record(ctx.global, ask_id, &rec);
            }
            Ok(None) => {}
            Err(why) => return Err(refused(1, if why == UNNAMED_CALLER { why } else { format!("fleet expert ask --status: {why}") })),
        }
    } else if let Some(seconds) = rec.get("elapsed_s").cloned() {
        rec["seconds"] = seconds;
    }
    Ok(rec)
}

/// Ask a non-Claude fleet agent by posting ONE addressed `[ACT]` row through the existing chat post door.
#[allow(clippy::too_many_arguments)]
fn ask_agent_row(
    ctx: &Ctx<'_>, k: &Knobs, a: &Args, label: &str, topic: Option<&str>,
    sid: &str, seat: &str, seat_rec: &Map<String, Value>, question: &str, started: &mut Option<String>,
) -> CliAnswer {
    let Ok(asker) = caller_name(ctx.asker.name.as_deref()) else { return refused(1, UNNAMED_CALLER); };
    if a.flag("--dry-run") {
        let held = seat_hold_notice(ctx.global, seat, seat_rec, ctx.now);
        let mut payload = json!({"topic": topic, "sid": sid, "seat": seat, "mode": "chat-row",
            "reason": "non-Claude fleet agent: addressed [ACT] chat row, no fork", "prompt_chars": question.chars().count(), "timeout_s": k.ask_timeout_s});
        if let Some((why, until)) = &held {
            payload["held"] = json!(why);
            if let Some(u) = until { payload["held_until"] = json!(u); }
        }
        if a.flag("--json") { return json_answer(&payload); }
        let mut lines = vec![format!("fleet expert ask (dry-run) {label} -> @{seat} [chat-row, no fork] prompt={} chars", question.chars().count())];
        if let Some((why, _)) = held { lines.push(format!("  row would wait: {why}")); }
        return CliAnswer::out(0, lines);
    }
    let Some(post) = ctx.expert_post else { return refused(1, "fleet expert ask: no chat post door is bound to this front; nothing ran"); };
    let payload = match post_agent_ask(ctx.global, post, ctx.now, k.ask_timeout_s, topic, sid, seat, seat_rec, asker, question, false) {
        Ok(p) => p,
        Err(why) => return refused(1, format!("fleet expert ask: {why}; nothing ran")),
    };
    let (ask_id, row_id, room) = (s_of(&payload, "ask_id"), s_of(&payload, "row_id"), s_of(&payload, "room"));
    *started = Some(ask_id.clone());
    if a.flag("--json") { return json_answer(&payload); }
    let mut lines = vec![format!("fleet expert ask {label} -> @{seat} [chat-row {row_id} in {room}]: asked as {ask_id}")];
    if let Some(held) = payload.get("held").and_then(Value::as_str) { lines.push(format!("  row waits: {held}")); }
    lines.push(format!("  `fleet expert ask --status {ask_id}` reads its reply (`--wait` waits for it)"));
    CliAnswer::out(0, lines)
}

/// One topic's (or session id's) ask: the question asked on a fork of its session ([`crate::expert_fork`]), while that
/// session may still be working. Warm or cold, a context over `ask_max_tokens` is refused by name and price
/// unless --cold is given; --dry-run shows the plan and runs nothing. `started` takes the id of an ask that runs.
fn ask_one(ctx: &Ctx<'_>, k: &Knobs, a: &Args, target: &str, question: &str, started: &mut Option<String>) -> CliAnswer {
    let (target, question) = (target.to_owned(), question.to_owned());
    let table = match read(ctx.global) {
        Ok(t) => t,
        Err(why) => return refused(1, format!("fleet expert ask: {why}")),
    };
    let mut homes = crate::home::config_homes(&k.hook_homes, ctx.global.parent().unwrap_or(ctx.global));
    // A registered topic names its expert's session; a non-Claude seat name names that seat; any other word is read as a session id.
    let (sid, row, seat_direct) = match find_expert(&table, &target) {
        Some((sid, row)) => (sid, Some(row), None),
        None => {
            if let Some((seat_name, seat_rec)) = direct_non_claude_seat(ctx.state_root, &target) {
                let s = text(&seat_rec, "session").unwrap_or(&seat_name).to_owned();
                (s, None, Some((seat_name, seat_rec)))
            } else if crate::expert_fork::valid_session(&target) {
                (target.clone(), None, None)
            } else {
                return refused(1, format!("fleet expert ask: no expert registered for topic {} and it is no session id (run `fleet expert list`)", py_repr(&target)));
            }
        }
    };
    let agent = seat_direct.or_else(|| resolve_agent_record(ctx.state_root, &table, &sid, row.as_ref()));
    // A conversation begun by `fleet expert open` is filed under its own login home, whatever door.hook_homes names.
    if let Some(ch) = row.as_ref().and_then(|r| text(r, "config_home")).or_else(|| table.get(&sid).and_then(Value::as_object).and_then(|r| text(r, "config_home"))) {
        let p = PathBuf::from(ch);
        if !homes.contains(&p) {
            homes.push(p);
        }
    }
    let transcript = crate::expert_fork::locate(&homes, &sid).or_else(|why| {
        row.as_ref().and_then(|r| text(r, "transcript")).map(PathBuf::from).filter(|p| p.is_file()).ok_or(why)
    });
    if let (None, None, Err(why)) = (&row, &agent, &transcript) {
        return refused(1, format!("fleet expert ask: no expert registered for topic {} and {why}", py_repr(&target)));
    }
    let (mode, reason, plan) = match &row {
        Some(row) => {
            let repo = a.val("--repo").or_else(|| text(row, "repo")).map(str::to_owned).or_else(|| ctx.cwd.clone());
            let plan = decide_strategy(k, row, repo.as_deref(), a.val("--family"), ctx.now, !a.flag("--dry-run"));
            (s_of(&plan, "mode"), s_of(&plan, "reason"), plan)
        }
        None => ("fork".to_owned(), "a session id, not a registered expert".to_owned(), json!({"diff": null})),
    };
    let diff_lines = plan["diff"].get("lines").and_then(Value::as_i64).unwrap_or(0);
    let mut prompt = format!("{question}\n\n{}", ask_order(k));
    if let (Some(row), Some(patch)) = (&row, plan["diff"].get("patch").and_then(Value::as_str).filter(|p| mode == "resume-with-diff" && !p.is_empty())) {
        prompt = format!("Context update — commits landed since your snapshot ({}..{}):\n{}\n\nDiff:\n{patch}\n\nQuestion:\n{prompt}",
            clip(text(row, "built_at_commit").unwrap_or(""), 12), clip(plan["head"].as_str().unwrap_or(""), 12), s_of(&plan["diff"], "stat"));
    }
    let live = match ctx.session_home.as_ref() {
        Some(read) => read(sid.as_str()),
        None => Err("no process census is bound to this call".to_owned()),
    };
    let launch = live.as_ref().map_or_else(|_| Ok((Vec::new(), None)), |holders| ask_launch(holders));
    let (launch_words, launch_pid) = launch.as_ref().map_or_else(|_| (Vec::new(), None), |(words, pid)| (words.clone(), *pid));
    // The model the fork would ask with: the live process's own model (it names a window, such as `[1m]`, its
    // transcript's records do not), else the transcript's, else the setting.
    let launched = crate::expert_fork::launch_model(&launch_words);
    let warmth = if launched.as_deref().is_some_and(|m| !crate::expert_fork::is_claude_model(m)) {
        None
    } else {
        transcript.as_ref().ok().and_then(|t| crate::expert_fork::read_warmth(t, ctx.now, k.ask_warm_ttl_s, launched.is_none()).ok())
    };
    let observed_model = launched.or_else(|| warmth.as_ref().and_then(|w| w.model.clone()));
    let non_claude = match &observed_model {
        Some(m) => !crate::expert_fork::is_claude_model(m),
        None => row.as_ref().is_some_and(row_is_non_claude) || agent.as_ref().is_some_and(|(_, rec)| seat_is_non_claude(rec)),
    };
    let model = observed_model.unwrap_or_else(|| k.ask_model.clone());
    let label = if row.is_some() { py_repr(&target) } else { sid.clone() };
    if non_claude {
        if let Some((seat_name, seat_rec)) = &agent {
            return ask_agent_row(ctx, k, a, &label, row.as_ref().map(|_| target.as_str()), &sid, seat_name, seat_rec, &prompt, started);
        }
        return refused(2, format!("fleet expert ask: {label} is a conversation of another vendor (model {}); only Claude conversations can be asked this way; nothing ran", py_repr(&model)));
    }
    if let (None, Err(why)) = (&row, &transcript) {
        return refused(1, format!("fleet expert ask: no expert registered for topic {} and {why}", py_repr(&target)));
    }
    // The home the registry filed for this session: what names the owner of a sleeping one in a shared projects folder.
    let filed_home = table.get(&sid).and_then(Value::as_object).and_then(|r| text(r, "config_home"));
    let held = held_out(ctx.global, ctx.asker.project.as_deref());
    let owner = ask_home(live, transcript.as_ref().ok().map(PathBuf::as_path), filed_home, &ctx.asker, &held);
    let (config_home, config_home_via) = match &owner {
        Ok((home, via)) => (Some(home.clone()), Some(*via)),
        Err(_) => (None, None),
    };
    let mut run = crate::expert_fork::Run {
        claude_exe: k.claude_exe.clone(),
        config_home,
        cwd: warmth.as_ref().and_then(|w| w.cwd.clone()).or_else(|| ctx.cwd.clone()),
        model,
        launch: launch_words,
        allowed_tools: k.ask_allowed_tools.clone(),
        settings_file: PathBuf::new(),
        stream_file: PathBuf::new(),
        stream_keep_bytes: k.ask_stream_keep_kib.saturating_mul(1024),
        timeout_s: k.ask_timeout_s,
    };
    let heat = match &warmth {
        Some(w) => match w.age_s {
            Some(age) => format!("{} session, last request {age:.0}s ago of a {:.0}s cache TTL", if w.warm { "warm" } else { "cold" }, w.ttl_s),
            None => "cold session, no model request on record".to_owned(),
        },
        None => "no transcript".to_owned(),
    };
    let price = warmth.as_ref().map(|w| format!("price: the fork's first request reads only the prefix its prompt shares with the live session (its system text and tools) and pays for the whole context (about {} tokens) again, writing it to the prompt cache; a later ask reads a cache only when its prompt prefix matches one an earlier fork wrote", w.context_tokens));
    let chars = prompt.chars().count();
    let repo = a.val("--repo").or_else(|| row.as_ref().and_then(|r| text(r, "repo"))).map(str::to_owned).or_else(|| ctx.cwd.clone());
    let mut payload = json!({
        "topic": row.as_ref().map(|_| target.clone()), "sid": sid, "mode": mode, "reason": reason, "repo": repo,
        "prompt_chars": chars, "diff_lines": if mode == "unread" { Value::Null } else { json!(diff_lines) },
        "model": run.model, "timeout_s": k.ask_timeout_s,
        "transcript": transcript.as_ref().ok().map(|t| t.display().to_string()),
        "warm": warmth.as_ref().map(|w| w.warm), "cache_age_s": warmth.as_ref().and_then(|w| w.age_s),
        "ttl_s": warmth.as_ref().map(|w| w.ttl_s), "context_tokens": warmth.as_ref().map(|w| w.context_tokens),
        "price": price.clone(),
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
        let pays = owner.as_ref().map_or_else(|why| format!("  refused: {why}"), |(home, via)| format!("  it would run {}", payer_words(home, via)));
        let mut lines = vec![format!("fleet expert ask (dry-run) {label} -> {} [{mode}: {reason}] prompt={chars} chars, {heat}", sid12(&sid))];
        if let Some(price) = &price {
            lines.push(format!("  {price}"));
        }
        lines.push(pays);
        return CliAnswer::out(0, lines);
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
    // Warm or cold, the fork writes the whole context again: the line is on what the ask pays, not on the cache's age.
    if k.ask_max_tokens > 0 && warmth.context_tokens > k.ask_max_tokens && !a.flag("--cold") {
        return refused(1, format!("fleet expert ask: session {sid} holds {} tokens of context, which this ask pays to write again, over the line of {}; pass --cold to ask anyway; nothing ran", warmth.context_tokens, k.ask_max_tokens));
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
    let spawned = std::thread::Builder::new().name(duty_name.clone()).spawn(move || {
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
                done["usage"] = ans.usage;
                done["init_model"] = json!(ans.init_model);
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
    match spawned {
        Ok(handle) => keep_ask(&ask_id, handle),
        Err(e) => {
            payload["status"] = json!("error");
            payload["error"] = json!(format!("the fork's thread did not start: {e}"));
            let _ = write_ask_record(ctx.global, &ask_id, &payload);
            return refused(1, format!("fleet expert ask: the fork's thread did not start ({e}); nothing ran"));
        }
    }
    *started = Some(ask_id.clone());
    if a.flag("--json") {
        return json_answer(&payload);
    }
    let mut lines = vec![
        format!("fleet expert ask {label} -> {} [fork of a {heat}] model={}: asked as {ask_id}", sid12(&sid), run.model),
    ];
    if let Some(price) = &price {
        lines.push(format!("  {price}"));
    }
    lines.push(format!("  the fork runs under the resident for up to {:.0}s; `fleet expert ask --status {ask_id}` reads its answer", k.ask_timeout_s));
    CliAnswer::out(0, lines)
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

/// A build's pack thread is detached like an ask's fork; tests keep its handle so [`join_build`] can wait for it.
#[cfg(not(test))]
fn keep_build(_build_id: &str, _handle: std::thread::JoinHandle<()>) {}

#[cfg(test)]
static BUILD_THREADS: std::sync::Mutex<BTreeMap<String, std::thread::JoinHandle<()>>> = std::sync::Mutex::new(BTreeMap::new());

#[cfg(test)]
fn keep_build(build_id: &str, handle: std::thread::JoinHandle<()>) {
    BUILD_THREADS.lock().unwrap_or_else(|p| p.into_inner()).insert(build_id.to_owned(), handle);
}

/// Tests: wait for the pack the build `build_id` handed to its thread to end and its record to be written.
#[cfg(test)]
pub(crate) fn join_build(build_id: &str) {
    let handle = BUILD_THREADS.lock().unwrap_or_else(|p| p.into_inner()).remove(build_id);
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

/// The Claude config home a fork of a session signs in from, and why that one, or why none. The home is who PAYS, and
/// every home may link `projects/` to one folder, so where a transcript lies or who once held it says nothing:
/// - the census did not read whole: unknown, refused (a process it missed may hold the session);
/// - live processes hold the session: the one home they all run in; a holder whose home is unproven, or two distinct
///   homes in any census order, refuse, and so does a home `held` out for an asker who is not on it;
/// - no live process holds it: the asker's own home, else the home the registry row names, each only when its
///   `projects/` reaches the transcript and it is not `held` out; else refused.
pub(crate) fn ask_home(live: Result<Vec<Holder>, String>, transcript: Option<&Path>, filed_home: Option<&str>, asker: &Asker, held: &dyn Fn(&str) -> Option<String>) -> Result<(String, &'static str), String> {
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
        1 => {
            let home = seen.remove(0);
            let own = asker.home.as_deref().is_some_and(|a| crate::rehome::same_dir(Path::new(a), Path::new(&home)));
            return match held(&home) {
                Some(why) if !own => Err(format!("the live process holding this session runs in {home}, and {why}; ask from a seat on that home, or build a new expert from your own (`fleet expert build`)")),
                _ => Ok((home, "live process")),
            };
        }
        n => return Err(format!("live processes hold this session in {n} config homes ({}), so its login home is unproven", seen.join(", "))),
    }
    let Some(transcript) = transcript else {
        return Err("no live process holds this session and no transcript names its home".to_owned());
    };
    let real = std::fs::canonicalize(transcript).map_err(|e| format!("{}: {e}", transcript.display()))?;
    let mut no = Vec::new();
    for (home, via) in [(asker.home.as_deref(), "yours"), (filed_home, "registry row")] {
        let Some(home) = home else { continue };
        if !same_file_under(Path::new(home), &real) {
            no.push(format!("{via} ({home}) does not reach the transcript"));
        } else if let Some(why) = held(home) {
            no.push(format!("{via} ({home}): {why}"));
        } else {
            return Ok((home.to_owned(), via));
        }
    }
    let tried = if no.is_empty() { "you are no seat with a config home and the registry row names none".to_owned() } else { no.join("; ") };
    Err(format!("no account may pay for this session ({tried}); ask from a seat whose allowed home reaches it, or build a new expert from your own (`fleet expert build`)"))
}

/// Why a home does not pay for a turn a seat of `project` asks for ([`crate::accountpage::Closed::not_payer`], over this
/// global dir's settings; unread settings let no home pay).
pub(crate) fn held_out<'a>(global: &Path, project: Option<&'a str>) -> impl Fn(&str) -> Option<String> + 'a {
    let closed = crate::duty::read_settings_cached(global).and_then(|map| crate::accountpage::Closed::of(|key| map.get(key).cloned()));
    move |home: &str| match &closed {
        Ok(closed) => closed.not_payer(project, crate::rehome::account_of(Path::new(home)).as_deref()),
        Err(why) => Some(format!("the account settings did not read: {why}")),
    }
}

/// "on <home> (<account>): <why that one>", as a plan says who pays.
pub(crate) fn payer_words(home: &str, via: &str) -> String {
    let account = crate::rehome::account_of(Path::new(home)).map_or_else(String::new, |a| format!(" ({a})"));
    format!("on {home}{account}: {via}")
}

/// Whether `home`'s projects folder reaches the transcript `real`: the same file (device and inode), whatever links
/// spell the way there.
fn same_file_under(home: &Path, real: &Path) -> bool {
    let (Some(slug), Some(name)) = (real.parent().and_then(Path::file_name), real.file_name()) else { return false };
    let id = |p: &Path| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino()));
    id(&home.join("projects").join(slug).join(name)).is_some_and(|found| Some(found) == id(real))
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
/// an applied open write the registry; a live ask writes its record and starts a fork of a model turn, so a retried call never
/// pays for a second fork. None of them when a dry run or a help ask.
pub fn writes(args: &[String]) -> bool {
    let has = |f: &str| args.iter().any(|w| w == f);
    if HELP.iter().any(|h| has(h)) || has("--dry-run") {
        return false;
    }
    match args.first().map(String::as_str) {
        // `build --status ID` reads the record a build left and packs nothing, so the front's attempts memo never
        // holds it: the line a running build tells its caller to run must answer every time it is run.
        Some("build") => !has("--status"),
        Some(REPACK) => true,
        Some("expire" | "open") => has("--apply"),
        // `--wait` is held past the handler deadline: its retries must join the one body, never start a second.
        Some("ask") => !has("--status") || has("--wait"),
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
    resolve_catalog(k, prefix, false).map(|(sid, _)| sid)
}

/// Match the full catalog before checking the program, so an unsupported row still makes a prefix ambiguous.
/// Only registration also accepts the Antigravity harness understood by `expert open` and `resolve_pack_harness`.
fn resolve_catalog(k: &Knobs, prefix: &str, registering: bool) -> Result<(String, Option<&'static str>), String> {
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
        None | Some(Value::Null) => Ok((id(hit), None)),
        Some(Value::String(h)) if h == DEFAULT_HARNESS => Ok((id(hit), None)),
        Some(Value::String(h)) if registering && is_agy_harness(h) => Ok((id(hit), Some(ANTIGRAVITY_HARNESS))),
        _ if registering => Err(format!("session '{sid}' is neither a Claude nor an Antigravity session")),
        _ => Err(format!("session '{sid}' is not a Claude session (v1 supports Claude)")),
    }
}

/// A successor resolver returns only the session id. Registration also carries a catalog harness when required.
type Resolve<'a> = &'a dyn Fn(&Knobs, &str) -> Result<String, String>;
type RegisterSession<'a> = &'a dyn Fn(&Knobs, &str) -> Result<(String, Option<&'static str>), String>;

/// The harness of the seat whose record names `sid`, under `state_root`; the registry's default when no record does,
/// or when none is mounted. A record that will not read reads as that default: registering must not fail on a seat
/// whose record is gone.
///
/// A seat's own transport words are not cv harness names (cv answers `unknown target harness: claude-native`), so the
/// two Claude ones read as [`DEFAULT_HARNESS`], as [`resolve_pack_harness`] does for a named seat. Another program's
/// word stands as it is: a row stamped `claude` sends the next ask down a Claude fork.
pub(crate) fn seat_harness(state_root: Option<&Path>, sid: &str) -> String {
    let Some(root) = state_root else { return DEFAULT_HARNESS.to_owned(); };
    let names: Vec<String> = std::fs::read_dir(root.join("seats")).map(|d| {
        d.flatten().filter_map(|e| e.file_name().into_string().ok()).collect()
    }).unwrap_or_default();
    let found = names.iter().find_map(|name| {
        let seat = name.strip_suffix(".json")?;
        let rec = crate::record::record_read(root, seat).ok().flatten()?;
        (text(&rec, "session") == Some(sid)).then_some(rec)
    });
    let harness = found.and_then(|rec| text(&rec, "harness").map(str::to_owned))
        .unwrap_or_default().trim().to_lowercase();
    if harness.is_empty() || harness == crate::recipe::CLAUDE_NATIVE || harness == crate::recipe::CLAUDE_PROXY {
        DEFAULT_HARNESS.to_owned()
    } else {
        harness
    }
}

/// The resident uses the catalog's program for Antigravity, even without a seat or with a generic vendor-cli seat.
pub fn serve_session(ctx: &Ctx<'_>, args: &[String]) -> CliAnswer {
    serve_session_with(ctx, args, &|k, sid| resolve_catalog(k, sid, true), &resolve_claude)
}

fn serve_session_with(ctx: &Ctx<'_>, args: &[String], register: RegisterSession<'_>, successor: Resolve<'_>) -> CliAnswer {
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
    match session_write(ctx, k, args, register, successor) {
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

fn project_registry(global: &Path) -> Option<Value> {
    let bytes = fleetd_infra::filecache::read_bounded(&global.join("registry.json"), u64::MAX).ok()?;
    fleetd_infra::json::decode::<Value>(&bytes).ok()
}

fn project_registered(doc: &Value, name: &str) -> bool {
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
    let registry = project_registry(ctx.global);
    let mut lines = vec![format!("fleet session experts ({}):", rows.len())];
    for (sid, row) in rows {
        let stamp = got(row, "last_refreshed").or_else(|| row.get("registered"));
        let age = fresh(stamp, ctx.now);
        let stale = if age.ends_with('d') && age.trim_end_matches('d').parse::<i64>().unwrap_or(0) > k.stale_d { "  STALE" } else { "" };
        let domain = text(row, "domain").unwrap_or("?");
        // The recorded-commit count needs fab's post-land log, which is not here: a registered project's reads unknown.
        let drift = if registry.as_ref().is_some_and(|doc| project_registered(doc, domain)) { ", commit drift unknown" } else { "" };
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

fn session_write(ctx: &Ctx<'_>, k: &Knobs, args: &[String], register: RegisterSession<'_>, successor: Resolve<'_>) -> Result<CliAnswer, Fault> {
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
        let (full, catalog_harness) = match register(k, sid) {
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
        let harness_of = catalog_harness.map(str::to_owned).unwrap_or_else(|| seat_harness(ctx.state_root, &full));
        let said = with_table(ctx.global, wait, |table| {
            let old = table.get(&full).and_then(Value::as_object).cloned().unwrap_or_default();
            let held = text(&old, "face").map(str::to_owned);
            if let (Some(held), Some(face)) = (&held, &face) {
                if held != face {
                    return Ok((Err(format!("fleet session experts --face: the expert's face is planted once; it already wears {held}")), false));
                }
            }
            let mut row = Map::new();
            for (key, value) in [("domain", json!(domain)), ("registered", json!(now)), ("last_refreshed", json!(now)), ("note", json!(note.unwrap_or(""))), ("harness", json!(harness_of))] {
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
        // The successor remains Claude-only; a raw prefix stored as a key is unreachable.
        let to = match to.map(|t| successor(k, t)) {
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
        Ctx { global, knobs, cwd: None, now, state_root: Some(state_root), proc_root: None, seed_rows: rows, seed_tasks: tasks, expert_post: None, expert_reply: None, session_home: None, whose: None, asker: Asker::default() }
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
        Arc::new(move |ask: TaskAsk<'_>| {
            let TaskAsk::Ids(ids) = ask else { return Vec::new() };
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
if [ "$1" = search ]; then
  while read -r _; do printf '{"answer":{"hits":[{"id":"s-old","agent_id":null,"score":2,"created_at":1700000000,"updated_at":1800000000}]}}\n'; done
  exit 0
fi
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
    fn a_build_with_rows_gathers_what_was_concluded_about_them() {
        let global = scratch("sources");
        let home = global.parent().unwrap().join("home");
        let put = |path: PathBuf, rows: &[Value]| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        };
        let said = |id: &str, text: &str| json!({"at": "2026-12-29T10:00:00Z", "id": format!("{id}-0000"), "seat": "keeper", "session": "5e551011-aa", "text": text});
        put(global.join(".state/owner-words.jsonl"), &[
            said("aaaa1111", "a box comes back by itself <pasted_content>a long pasted log</pasted_content> always"),
            said("bbbb2222", "taken back again"), said("cccc3333", "buy more coffee"),
        ]);
        put(global.join(".state/owner-words.withdrawn.jsonl"), &[json!({"act": "withdraw", "id": "bbbb2222-0000"})]);
        let helper = |name: &str, brief: &str, report: &str| put(home.join(format!("projects/p/5e551011-aa/subagents/agent-{name}.jsonl")), &[
            json!({"type": "user", "message": {"role": "user", "content": brief}}),
            json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "content": "what a tool printed"}]}}),
            json!({"type": "assistant", "timestamp": "2026-12-29T11:00:00Z", "message": {"role": "assistant", "content": [{"type": "text", "text": report}]}}),
        ]);
        helper("h1", "KIND: build\nTASK: task/7001 the box", "The boot id was the host's, so no start was seen; the cure adds the start time of process 1 to it (job_1).");
        put(global.join("journal/day/12-plan.md"), &[json!("the pack opens on any computer")]);
        put(global.join("journal/day/13-other.md"), &[json!("nobody named this page")]);
        helper("h2", "TASK: task/70010 another area", "The kettle is mended.");
        let repo = global.parent().unwrap().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [&["init", "-q"][..], &["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "--allow-empty", "-m", "fix: a restarted box is seen (task/7001)"]] {
            assert!(Command::new("git").args(args).current_dir(&repo).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap().success());
        }
        let cv = fake_cv(&global);
        let show = "#!/bin/sh\nif [ \"$1\" = show ]; then printf '%s\\n' '[{\"summary\":\"- the snapshot way for 7001 was dropped, it opens nowhere else but there\\n- lunch was good and there is nothing more to say of it\"}]'; exit 0; fi\n";
        std::fs::write(&cv, std::fs::read_to_string(&cv).unwrap().replacen("#!/bin/sh\n", show, 1)).unwrap();
        let tasks: SeedTaskReader = Arc::new(|ask: TaskAsk<'_>| match ask { TaskAsk::Say(_) => Vec::new(), TaskAsk::Ids(ids) => ids.iter().map(|id| Ok(SeedTask {
            value: json!({"id": id, "title": "The box", "status": "open", "by": ["keeper", "keeper/helper/h1"]}),
            text: "Title: The box\nRefs: owner-words:aaaa1111, owner-words:bbbb2222\n  - [keeper] seen green after a kill, page old/journal/day/12-plan.md.".to_owned(),
        })).collect() });
        let mut c = ctx_over(&global, &global, Some(&cv), 1_800_000_000.0, None, Some(tasks));
        let k = c.knobs.as_mut().unwrap();
        (k.hook_homes, k.seed_floor_tokens) = (vec!["{fleet_home}/ho*".to_owned()], 10);
        k.journal_dirs = vec![global.join("journal").display().to_string()];
        let built = serve(&c, &words(&["build", "box", "--tasks", "7001", "--words", "nothing-says-this", "--repo", repo.to_str().unwrap()]));
        assert_eq!(built.rc, 0, "{built:?}");
        let t = table(&global);
        let transcript = Path::new(t.values().next().unwrap()["transcript"].as_str().unwrap());
        let folder = crate::facts::munge(repo.canonicalize().unwrap().to_str().unwrap());
        assert_eq!(transcript.parent().unwrap().file_name().unwrap().to_str(), Some(folder.as_str()), "Claude Code finds it nowhere else");
        let memory = std::fs::read_to_string(transcript).unwrap();
        for part in ["a box comes back by itself [pasted text] always", "seen green after a kill", "the pack opens on any computer", "The boot id was the host's", "a restarted box is seen", "the snapshot way for 7001 was dropped"] {
            assert!(memory.contains(part), "missing {part:?}: {memory}");
        }
        // The same memory lies beside it under its topic, and what was dropped is in the part read after every summary.
        let kept = std::fs::read_to_string(crate::expert_demovb::path(&global, "box")).unwrap();
        let head = kept.split("=== END OF THE HEAD").next().unwrap();
        assert!(kept.lines().next().unwrap().starts_with("What the fleet learned about box") && head.contains("the snapshot way for 7001 was dropped"), "{kept}");
        for part in ["taken back", "coffee", "a long pasted log", "what a tool printed", "kettle", "lunch", "nobody named this page"] {
            assert!(!memory.contains(part), "took in {part:?}: {memory}");
        }
        assert!(!t.contains_key("s-built") && built.lines[1].contains("1 of the owner's messages, 1 rows, 1 helpers' reports, 1 pages, 1 commits; 1 lines of 1 conversation(s) of keeper"), "{built:?}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn a_build_from_a_session_says_whose_it_is_and_is_never_that_conversation_alone() {
        let global = scratch("buildsession");
        let cv = fake_cv(&global);
        std::fs::create_dir_all(global.join(".state")).unwrap();
        std::fs::write(global.join(".state/owner-words.jsonl"), r#"{"id":"w1","at":"2026-12-29T10:00:00Z","seat":"keeper","session":"abc123-1","text":"go"}"#).unwrap();
        let c = ctx(&global, Some(&cv), 1_800_000_000.0);
        let built = serve(&c, &words(&["build", "x", "--session", "abc123", "--repo", "/nowhere"]));
        assert_eq!(built.rc, 0, "{built:?}");
        assert!(built.lines[1].contains("of keeper, the newest abc123") && built.lines[1].contains("1 conversations of 1 found"), "{built:?}");
        assert_eq!(table(&global)["s-built"]["source_session"], json!("abc123"));
        let named = serve(&c, &words(&["build", "x", "--session", "keeper", "--dry-run"]));
        assert!(named.lines[0].contains("the newest abc123-1"), "{named:?}");
        let nobody = serve(&c, &words(&["build", "x", "--session", "nobody"]));
        assert!(nobody.rc == 1 && nobody.notes[0].contains("neither an agent"), "{nobody:?}");
        // The repacking verb would pack by topic alone and retire this one.
        let again: Vec<&str> = "fleet expert rebuild x".split_whitespace().skip(2).collect();
        let refused = serve(&c, &words(&again));
        assert_eq!(refused.rc, 1, "{refused:?}");
        assert!(refused.notes[0].contains("seeded recipe"), "{refused:?}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    // danger: money: "no answer" to a build that works makes a second, paid-for copy
    #[test]
    fn a_long_build_answers_its_number_and_a_second_try_joins_it() {
        let global = scratch("buildlong");
        let cv = fake_cv(&global);
        let (packs, open) = (global.join("packs"), global.join("open"));
        // Each pack is counted, and works until the test opens it (or 20 s went by).
        let gate = format!("#!/bin/sh\necho \"$1\" >> '{}'\nn=0\nwhile [ ! -e '{}' ] && [ $n -lt 1000 ]; do n=$((n+1)); sleep 0.02; done\n", packs.display(), open.display());
        let script = std::fs::read_to_string(&cv).unwrap().replacen("#!/bin/sh\n", &gate, 1);
        std::fs::write(&cv, script).unwrap();
        let mut c = ctx(&global, Some(&cv), 1_800_000_000.0);
        c.knobs.as_mut().unwrap().build_receipt_wait_s = 0.0;
        let ask = |args: &[&str]| -> Value {
            let said = serve(&c, &words(args));
            assert_eq!(said.rc, 0, "{said:?}");
            serde_json::from_str(&said.lines.join("\n")).unwrap()
        };
        let first = ask(&["build", "history", "--session", "abc123", "--json"]);
        let id = first["build_id"].as_str().unwrap_or_else(|| panic!("the build held its caller to the end and names no number: {first}")).to_owned();
        let second = ask(&["build", "history", "--session", "abc123", "--json"]);
        assert_eq!((first["status"].as_str(), second["build_id"].as_str()), (Some("running"), Some(id.as_str())), "{first} {second}");
        // A build of 4 minutes read as lost while it worked, and its end never said what the memory holds.
        assert_eq!(ask(&["build", "--status", &id, "--json"])["status"], "running");
        std::fs::write(&open, "").unwrap();
        join_build(&id);
        crate::testwait::until("the build's end", || ask(&["build", "--status", &id, "--json"])["status"] == "done");
        let end = ask(&["build", "--status", &id, "--json"]);
        assert!(end["sid"] == "s-built" && end["memory"].as_str().is_some_and(|m| m.contains("tokens")), "{end}");
        assert_eq!(std::fs::read_to_string(&packs).unwrap().lines().filter(|l| *l == "pack").count(), 1, "one build, one pack");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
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
        let repo = global.parent().unwrap().join("repo");
        std::fs::create_dir_all(repo.join("docs")).unwrap();
        std::fs::write(repo.join("docs/seats.md"), "how a seat starts\n").unwrap();
        std::fs::write(global.parent().unwrap().join("outside"), "not of this checkout\n").unwrap();
        std::fs::create_dir_all(repo.join("rust/crates")).unwrap();
        std::os::unix::fs::symlink(global.parent().unwrap().join("outside"), repo.join("rust/crates/fleetd-seats")).unwrap();
        let named = serve(&c, &words(&["build", "keys", "--files", concat!("ghp_", "abcdefghijklmnopqrstu1"), "--repo", repo.to_str().unwrap()]));
        assert!(named.rc == 1 && !format!("{named:?}").contains("ghp_") && table(&global).is_empty(), "{named:?}");
        let built = serve(&c, &words(&["build", "fleet seats", "--files", "rust/crates/fleetd-seats,docs/seats.md", "--repo", repo.to_str().unwrap(), "--words", "seats,panes"]));
        assert_eq!(built.rc, 0, "{built:?}");
        assert_eq!(built.lines[0], "fleet expert build: registered 'fleet seats' -> s-built (commit -, 2 files, 0 rows, 0 tasks)");
        assert!(built.lines[1].contains("1 conversations of 1 found") && built.lines[1].contains("rust/crates/fleetd-seats (no file inside the checkout)"), "{built:?}");
        let memory = std::fs::read_to_string(table(&global)["s-built"]["transcript"].as_str().unwrap()).unwrap();
        assert!(memory.contains("how a seat starts") && !memory.contains("not of this checkout"), "a named file goes in with its text: {memory}");
        assert_eq!(table(&global)["s-built"]["recall"]["words"], json!(["seats", "panes"]));
        let t = table(&global);
        let row = t["s-built"].as_object().unwrap();
        assert_eq!(row["domain"], "fleet seats");
        assert_eq!(row["topic"], "fleet seats");
        assert_eq!(row["state"], "archived");
        assert_eq!(row["harness"], DEFAULT_HARNESS, "no target seat named: the row claims the registry's default");
        assert_eq!(row["seed_rows"], json!([]), "no seeds: the row carries an empty list, never an absent key");
        assert_eq!(row["seed_tasks"], json!([]));
        assert_eq!(row["tokens"], 91254, "cv's own number and the named file's");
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

    /// The finder of a book: every row, as the front answers with every title that says a word.
    fn said_reader(rows: Vec<(&'static str, &'static str, Vec<(f64, &'static str)>)>) -> SeedTaskReader {
        Arc::new(move |ask: TaskAsk<'_>| {
            let TaskAsk::Say(_) = ask else { return Vec::new() };
            rows.iter().map(|(id, title, comments)| {
                let comments: Vec<Value> = comments.iter().map(|(at, text)| json!({"at": at, "by": "keeper", "text": text})).collect();
                let text = format!("Title: {title}\n{}", comments.iter().map(|c| c["text"].as_str().unwrap()).collect::<Vec<_>>().join("\n"));
                Ok(SeedTask { value: json!({"id": id, "title": title, "status": "done", "since": 1_797_000_000.0, "by": ["keeper"], "comments": comments}), text })
            }).collect()
        })
    }

    #[test]
    fn a_subject_expert_repacked_finds_its_rows_afresh() {
        let first = "first it was read that the devin store holds one forest of messages";
        let (global, repo, c) = subject_book("subjectrebuild", vec![("task/1", "cv reads devin", vec![(1_798_000_000.0, first)])]);
        assert_eq!(serve(&c, &words(&["build", "cv", "--words", "devin", "--repo", repo.to_str().unwrap()])).rc, 0);
        let old = table(&global).keys().next().unwrap().clone();
        let tasks = said_reader(vec![("task/2", "cv reads devin again", vec![(1_799_900_000.0, "afterwards it turned out that the devin store holds two of them")])]);
        let c = ctx_over(&global, &global, Some(&global.join("fake-cv")), 1_800_000_000.0, None, Some(tasks));
        let again = serve(&c, &words(&[REPACK, "cv"]));
        assert_eq!(again.rc, 0, "{again:?}");
        let t = table(&global);
        let (_, new) = t.iter().find(|(sid, _)| **sid != old).unwrap();
        assert!(t[&old]["retired"].is_string() && new["recall"]["subject"] == json!(true), "{t:?}");
        assert_eq!(new["seed_tasks"][0]["id"], json!("task/2"));
        let memory = std::fs::read_to_string(new["transcript"].as_str().unwrap()).unwrap();
        assert!(memory.contains("two of them"), "{memory}");
        assert!(std::fs::read_to_string(crate::expert_demovb::path(&global, "cv")).unwrap().contains("two of them"));
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    fn subject_book(name: &str, rows: Vec<(&'static str, &'static str, Vec<(f64, &'static str)>)>) -> (PathBuf, PathBuf, Ctx<'static>) {
        let global = scratch(name);
        let repo = global.parent().unwrap().join("repo");
        for (path, body) in [("src/devin.rs", "//! Reads the store devin keeps.\npub fn detect() {}\nmod tests {\n    fn hidden() {}\n}\n"),
            ("cv-a/x.rs", ""), ("cv-b/y.rs", ""), ("cv-c.rs", ""), ("README.md", "# All\nnothing\n## The devin store\nIt lies in sqlite.\n## Kettle\nhot\n")] {
            std::fs::create_dir_all(repo.join(path).parent().unwrap()).unwrap();
            std::fs::write(repo.join(path), body).unwrap();
        }
        let git = |args: &[&str], at: &str| assert!(Command::new("git").args(["-c", "user.name=t", "-c", "user.email=t@example.com"]).args(args).current_dir(&repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_COMMITTER_DATE", at).env("GIT_AUTHOR_DATE", at).status().unwrap().success());
        git(&["init", "-q"], "@1798000000 +0000");
        git(&["add", "."], "@1798000000 +0000");
        git(&["commit", "-qm", "fix: devin conversations are read"], "@1798000000 +0000");
        std::fs::write(repo.join("cv-c.rs"), "// later\n").unwrap();
        git(&["commit", "-qam", "fix: devin store of a later day"], "@1799000000 +0000");
        let tasks = said_reader(rows);
        let cv = fake_cv(&global);
        let c = ctx_over(&global, &global, Some(&cv), 1_800_000_000.0, None, Some(tasks));
        (global, repo, c)
    }

    fn memory_of(global: &Path) -> String {
        std::fs::read_to_string(table(global).values().next().unwrap()["transcript"].as_str().unwrap()).unwrap()
    }

    #[test]
    fn a_build_that_names_nothing_takes_the_row_whose_title_says_the_subject_and_no_word_search() {
        let (global, repo, c) = subject_book("subject", vec![
            ("task/1", "cv finds the devin store", vec![(1_798_000_000.0, "SEEN: the devin store opens read only and its two tables were both read whole")]),
            ("task/2", "an agent called fleet-demofc-devin tidies the kettle", vec![(1_798_000_000.0, "the kettle was mended and nothing else happened here at all today")]),
        ]);
        let ask = |more: &[&str]| {
            let mut all = vec!["build", "cv", "--words", "devin", "--repo", repo.to_str().unwrap()];
            all.extend(more);
            serve(&c, &words(&all))
        };
        let dry = ask(&["--dry-run"]);
        assert!(dry.rc == 0 && dry.lines[0].contains("task/1") && !dry.lines[0].contains("task/2") && dry.lines[0].contains("2 commits"), "{dry:?}");
        let page = ask(&["--dry-run", "--text"]);
        assert!(page.rc == 0 && page.lines.join("\n").contains("the devin store opens read only"), "{page:?}");
        assert!(table(&global).is_empty() && !crate::expert_demovb::path(&global, "cv").exists(), "a dry run writes nothing");
        let built = ask(&[]);
        assert_eq!(built.rc, 0, "{built:?}");
        assert!(!built.lines[1].contains("conversations of"), "no word search: {built:?}");
        let memory = memory_of(&global);
        for part in ["the devin store opens read only", "devin conversations are read", "It lies in sqlite", "Reads the store devin keeps"] {
            assert!(memory.contains(part), "missing {part:?}: {memory}");
        }
        for part in ["kettle", "OWNER'S WORDS"] {
            assert!(!memory.contains(part), "took in {part:?}: {memory}");
        }
        assert_eq!(table(&global).values().next().unwrap()["recall"]["subject"], json!(true));
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn a_subject_page_loses_old_line_numbers_and_keeps_names_with_todays_lines() {
        let (global, repo, c) = subject_book("subjectages", vec![("task/1", "cv reads devin", vec![
            (1_798_000_000.0, "the fault is in src/devin.rs:123-130 inside detect (line 88), seen again at lines 12-40 of that file"),
        ])]);
        let built = serve(&c, &words(&["build", "cv", "--words", "devin", "--repo", repo.to_str().unwrap()]));
        assert_eq!(built.rc, 0, "{built:?}");
        let memory = memory_of(&global);
        assert!(memory.contains("src/devin.rs inside detect, seen again of that file"), "{memory}");
        assert!(memory.contains("detect 2") && !memory.contains("hidden"), "{memory}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn a_build_until_a_time_takes_nothing_later() {
        let (global, repo, c) = subject_book("subjectuntil", vec![("task/1", "cv reads devin", vec![
            (1_798_000_000.0, "first it was read that the devin store holds one forest of messages"),
            (1_799_000_000.0, "afterwards it turned out that the devin store holds two of them"),
        ])]);
        let built = serve(&c, &words(&["build", "cv", "--words", "devin", "--repo", repo.to_str().unwrap(), "--until", "2027-01-01T00:00:00Z"]));
        assert_eq!(built.rc, 0, "{built:?}");
        let memory = memory_of(&global);
        assert!(memory.contains("one forest of messages") && memory.contains("devin conversations are read"), "{memory}");
        assert!(!memory.contains("two of them") && !memory.contains("of a later day"), "{memory}");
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
        assert_eq!(row["seed_rows"], json!([{"id": "aabbccddee", "room": "room-a", "from": "lead", "ts": "2027-01-15T07:00:00Z"}]));
        assert_eq!(row["seed_tasks"], json!([{"id": "task/23144", "title": "Folded roles"}]));
        // What was named is appended to the transcript cv wrote, as one user record keyed to the last record's uuid.
        let transcript = std::fs::read_to_string(row["transcript"].as_str().unwrap()).unwrap();
        let last: Value = serde_json::from_str(transcript.lines().last().unwrap()).unwrap();
        assert_eq!(last["type"], "user");
        assert_eq!(last["sessionId"], "s-built");
        let memory = last["message"]["content"].as_str().unwrap();
        assert!(memory.contains("### message aabbccddee\nthe first row") && memory.contains("### task/23144\nthe first task"), "{memory}");
        // The seeds are part of the digest: a row whose seeds change is not the digest of the one before.
        assert_eq!(row["sources_digest"].as_str().unwrap().len(), 16);

        let mut old = table(&global);
        let planted_row = old.get_mut("s-built").unwrap();
        planted_row["seed_rows"][0]["text"] = json!("the first row");
        planted_row["seed_tasks"][0]["text"] = json!("the first task");
        std::fs::write(registry_path(&global), serde_json::to_string(&old).unwrap()).unwrap();
        let planted: Value = serde_json::from_str(&std::fs::read_to_string(registry_path(&global)).unwrap()).unwrap();
        assert_eq!(planted["s-built"]["seed_rows"][0]["text"], json!("the first row"), "control: the old line is on the file");
        touch_used(&global, 1.0, "s-built", "warm", 1_800_000_001.0).unwrap();
        let row = table(&global)["s-built"].clone();
        assert!(row["seed_rows"][0].get("text").is_none() && row["seed_tasks"][0].get("text").is_none(),
            "the next write drops the old texts: {row}");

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
    fn the_list_shows_the_transcripts_real_size_and_never_less_than_the_stamp() {
        let global = scratch("listsize");
        let home = global.parent().unwrap().join("fleet-claude-home");
        let project = home.join("projects").join("-w");
        std::fs::create_dir_all(&project).unwrap();
        // A grown transcript: 40 KiB, so 10240 tokens at four bytes a token, against a stamp of 1024.
        let grown = "a1b2c3d4-0000-4000-8000-000000000061";
        let grown_path = project.join(format!("{grown}.jsonl"));
        std::fs::write(&grown_path, "x".repeat(40 * 1024)).unwrap();
        // A row whose stamp stands above any estimate reads its stamp.
        let stamped_high = "b1b2c3d4-0000-4000-8000-000000000062";
        let high_path = project.join(format!("{stamped_high}.jsonl"));
        std::fs::write(&high_path, "x".repeat(100)).unwrap();
        // A row with no transcript anywhere keeps its stamp as it stands.
        let no_transcript = "c1b2c3d4-0000-4000-8000-000000000063";
        std::fs::write(
            registry_path(&global),
            json!({
                grown: {"domain": "land", "topic": "land", "state": "warm", "tokens": 1024, "size_class": "small", "transcript": grown_path.display().to_string()},
                stamped_high: {"domain": "sea", "topic": "sea", "state": "warm", "tokens": 7777, "transcript": high_path.display().to_string()},
                no_transcript: {"domain": "sky", "topic": "sky", "state": "warm", "tokens": 555},
            }).to_string(),
        ).unwrap();
        let mut c = ctx(&global, None, 1_800_000_000.0);
        if let Ok(k) = c.knobs.as_mut() {
            k.hook_homes = vec![home.display().to_string()];
        }
        let listed = serve(&c, &words(&["list", "--json"]));
        assert_eq!(listed.rc, 0, "{listed:?}");
        let doc: Value = serde_json::from_str(&listed.lines.join("\n")).unwrap();
        let row = |sid: &str| doc["experts"].as_array().unwrap().iter().find(|e| e["sid"] == sid).cloned().unwrap_or(Value::Null);
        // The grown transcript reads its real size; the stamp never shows when it stands behind.
        assert_eq!(row(grown)["tokens"], 10_240, "the listing reads the transcript's real size: {doc}");
        assert_eq!(row(grown)["size_class"], "small", "10240 tokens is still small");
        // A stamp above the estimate wins: the listing never shows less than the row holds.
        assert_eq!(row(stamped_high)["tokens"], 7777, "a stamp above the estimate wins: {doc}");
        // A row with no transcript anywhere keeps its stamp.
        assert_eq!(row(no_transcript)["tokens"], 555, "no transcript: the stamp stands: {doc}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    // danger: money: a price of 0 says the fork pays nothing, and an asker keeps asking warm big sessions
    #[test]
    fn an_ask_prices_itself_when_the_last_requests_usage_carries_no_tokens() {
        let global = scratch("askprice0");
        let sid = "a1b2c3d4-0000-4000-8000-000000000064";
        let home = global.parent().unwrap().join("fleet-claude-home");
        let project = home.join("projects").join("-w");
        std::fs::create_dir_all(&project).unwrap();
        let cwd = global.parent().unwrap().join("w");
        std::fs::create_dir_all(&cwd).unwrap();
        let t = project.join(format!("{sid}.jsonl"));
        // A transcript whose newest request's usage carries no tokens: the price reads the file's size instead.
        std::fs::write(&t, format!(
            "{}\n{}\n",
            json!({"type": "user", "cwd": cwd.display().to_string(), "sessionId": sid, "message": {"role": "user", "content": "hello"}}),
            json!({"type": "assistant", "timestamp": "2026-12-18T09:00:00Z", "cwd": cwd.display().to_string(), "sessionId": sid,
                "message": {"model": "claude-test-1", "usage": {"input_tokens": 0, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0,
                    "cache_creation": {"ephemeral_1h_input_tokens": 0, "ephemeral_5m_input_tokens": 0}}}})
        )).unwrap();
        let at = parse_iso(Some(&json!("2026-12-18T09:00:00Z"))).unwrap();
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let claude = fake_claude(&logs);
        let mut c = ctx_with_claude(&global, &claude, at + 60.0);
        c.asker.home = Some(global.parent().unwrap().join("fleet-claude-home").display().to_string());
        let expect = (std::fs::metadata(&t).unwrap().len() / 4) as i64;
        // The dry run prices the fork's first request at the transcript's real size, never at 0.
        let dry = serve(&c, &words(&["ask", sid, "what word?", "--dry-run"]));
        assert_eq!(dry.rc, 0, "{dry:?}");
        let price = dry.lines.iter().find(|l| l.contains("price:")).cloned().unwrap_or_default();
        assert!(price.contains(&expect.to_string()), "the price says what the fork pays, from the transcript's size ({expect}): {dry:?}");
        assert!(!price.contains("about 0 tokens"), "the price is never 0 while a transcript stands: {dry:?}");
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
        let looked = serve(&c, &words(&["open", "land"]));
        assert_eq!(looked.lines[1], "  claude --resume s-old --fork-session", "{looked:?}");
        assert_eq!(table(&global)["s-old"]["state"], "archived", "a look writes nothing");
        assert!(!writes(&words(&["open", "land"])) && writes(&words(&["open", "land", "--apply"])));
        let opened = serve(&c, &words(&["open", "LAND", "--apply"]));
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
        assert_eq!(plan.lines[0], format!("fleet expert ask (dry-run) 'land' -> s1 [resume: no built_at_commit stamp; resuming archived session] prompt={} chars, no transcript", "why?\n\n".len() + ask_order(c.knobs.as_ref().unwrap()).len()));
        assert!(plan.lines[1].starts_with("  refused: "), "a plan says who would pay, or why nobody: {plan:?}");
        assert_eq!(std::fs::read(registry_path(&global)).unwrap(), before);
        assert_eq!(serve(&c, &words(&[])).rc, 0, "bare is the usage");
        assert_eq!(serve(&c, &words(&["nope"])).rc, 2);
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn an_ask_of_a_conversation_of_another_vendor_refuses_in_one_plain_sentence() {
        let global = scratch("askvendor");
        let sid = "a1b2c3d4-0000-4000-8000-000000000041";
        // A conversation whose transcript names a model of another vendor: a seat of another family.
        let (_, transcript, last) = author_session_with_model(&global, sid, "gpt-6.2-sol");
        let before = std::fs::read(&transcript).unwrap();
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let claude = fake_claude(&logs);
        let mut c = ctx_with_claude(&global, &claude, last + 60.0);
        c.asker.home = Some(global.parent().unwrap().join("fleet-claude-home").display().to_string());

        let asked = serve(&c, &words(&["ask", sid, "what word?"]));
        assert_eq!(asked.rc, 2, "{asked:?}");
        assert!(asked.notes[0].contains("is a conversation of another vendor (model 'gpt-6.2-sol')")
            && asked.notes[0].contains("only Claude conversations can be asked this way")
            && asked.notes[0].contains("nothing ran"), "{asked:?}");
        // It refuses before anything runs: no fork, and the conversation's transcript holds.
        assert!(!logs.join("args").exists(), "a refused ask ran Claude Code");
        assert_eq!(std::fs::read(&transcript).unwrap(), before, "a refused ask touched the conversation");

        // A dry run says the same, and runs nothing.
        let dry = serve(&c, &words(&["ask", sid, "what word?", "--dry-run"]));
        assert_eq!(dry.rc, 2, "{dry:?}");
        assert!(dry.notes[0].contains("only Claude conversations can be asked this way"), "{dry:?}");
        assert!(!logs.join("args").exists(), "a refused dry run ran Claude Code");

        // A Claude model is still asked: the refusal names the vendor's model, never a Claude one.
        let (_, _, claude_last) = author_session(&global, "a1b2c3d4-0000-4000-8000-000000000042");
        let c2 = ctx_with_claude(&global, &claude, claude_last + 60.0);
        let ok = serve(&c2, &words(&["ask", "a1b2c3d4-0000-4000-8000-000000000042", "what word?", "--dry-run"]));
        assert_eq!(ok.rc, 0, "{ok:?}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn an_ask_prints_the_price_first_and_the_status_the_cache_read_and_written() {
        let global = scratch("askprice");
        let sid = "a1b2c3d4-0000-4000-8000-000000000051";
        let (_, _, last) = author_session(&global, sid);
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let claude = fake_claude(&logs);
        let mut c = ctx_with_claude(&global, &claude, last + 60.0);
        c.asker.home = Some(global.parent().unwrap().join("fleet-claude-home").display().to_string());

        // The dry-run prints the price: the fork's first request pays for the whole context.
        let dry = serve(&c, &words(&["ask", sid, "what word?", "--dry-run"]));
        assert_eq!(dry.rc, 0, "{dry:?}");
        assert!(dry.lines.iter().any(|l| l.contains("price:") && l.contains("first request") && l.contains("36350")), "the dry run says what the fork's first request pays: {dry:?}");

        // The ask prints the price too, before it hands back its id.
        let asked = serve(&c, &words(&["ask", sid, "what word?"]));
        assert_eq!(asked.rc, 0, "{asked:?}");
        assert!(asked.lines.iter().any(|l| l.contains("price:") && l.contains("first request")), "the ask says what the fork's first request pays: {asked:?}");
        let ask_id = settle(&asked);

        // The status prints the cache read and written once the fork ends, and what a fork after this one reads.
        let answered = serve(&c, &words(&["ask", "--status", &ask_id]));
        assert!(answered.lines.iter().any(|l| l.contains("cache read 36348") && l.contains("cache write 3646")), "the status says what the fork read and wrote: {answered:?}");
        // The whole run's cost stands at first look, in the text and in the JSON.
        assert!(answered.lines[2].starts_with("  cost: ") && answered.lines[2].ends_with("tokens: 72696 read from cache, 3700 written, 57 out"), "{answered:?}");
        let rec = status_of(&c, &ask_id);
        assert_eq!(rec["tokens"], json!({"cache_read": 72696, "cache_written": 3700, "out": 57}), "{rec}");
        assert!(rec["seconds"].is_number(), "{rec}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    /// A session's transcript under a scratch fleet home's Claude config home, whose last line is a record the author is
    /// still writing. Answers (fleet-claude-home, transcript, the epoch second of its last request).
    fn author_session(global: &Path, sid: &str) -> (PathBuf, PathBuf, f64) {
        let home = global.parent().unwrap().join("fleet-claude-home");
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

    /// A session's transcript under a scratch fleet home's Claude config home whose last request names `model` — the
    /// shape a conversation of another vendor leaves on disk (its seat's model, not a Claude one).
    fn author_session_with_model(global: &Path, sid: &str, model: &str) -> (PathBuf, PathBuf, f64) {
        let home = global.parent().unwrap().join("fleet-claude-home");
        let project = home.join("projects").join("-w");
        std::fs::create_dir_all(&project).unwrap();
        let cwd = global.parent().unwrap().join("w");
        std::fs::create_dir_all(&cwd).unwrap();
        let t = project.join(format!("{sid}.jsonl"));
        let lines = [
            json!({"type": "user", "cwd": cwd.display().to_string(), "sessionId": sid, "message": {"role": "user", "content": "hello"}}).to_string(),
            json!({"type": "assistant", "timestamp": "2026-12-18T09:00:00Z", "cwd": cwd.display().to_string(), "sessionId": sid, "message": {"model": model,
                "usage": {"input_tokens": 2, "cache_read_input_tokens": 0, "cache_creation_input_tokens": 100, "cache_creation": {"ephemeral_1h_input_tokens": 100, "ephemeral_5m_input_tokens": 0}}}}).to_string(),
        ];
        std::fs::write(&t, format!("{}\n", lines.join("\n"))).unwrap();
        let at = parse_iso(Some(&json!("2026-12-18T09:00:00Z"))).unwrap();
        (std::fs::canonicalize(&home).unwrap(), std::fs::canonicalize(&t).unwrap(), at)
    }

    /// An id-only test resolver leaves the program to the seat record.
    fn session_with_ids(ctx: &Ctx<'_>, args: &[String], resolve: Resolve<'_>) -> CliAnswer {
        serve_session_with(ctx, args, &|k, sid| resolve(k, sid).map(|full| (full, None)), resolve)
    }

    #[test]
    fn a_registered_session_carries_the_harness_of_the_seat_that_names_it() {
        let global = scratch("sessionagy");
        let c = ctx(&global, None, 1_800_000_000.0);
        let sid = "abcdef-0000-full";
        let record = crate::record::record_path(c.state_root.unwrap(), "expert-agy");
        std::fs::create_dir_all(record.parent().unwrap()).unwrap();
        std::fs::write(&record, json!({"seat": "expert-agy", "harness": "vendor-cli", "cli": "agy", "session": sid}).to_string()).unwrap();
        let resolve = |_: &Knobs, p: &str| -> Result<String, String> { Ok(format!("{p}-0000-full")) };
        let reg = session_with_ids(&c, &words(&["--register", "abcdef", "--domain", "fleet", "--note", "lead"]), &resolve);
        assert_eq!(reg.rc, 0, "{reg:?}");
        assert_eq!(table(&global)["abcdef-0000-full"]["harness"], "vendor-cli", "the row claims a harness the seat does not run");
        assert_eq!(seat_harness(c.state_root, sid), "vendor-cli");
        // A Claude transport word of the seat is not a cv harness name: it reads as the registry default.
        std::fs::write(&record, json!({"seat": "expert-agy", "harness": crate::recipe::CLAUDE_PROXY, "session": sid}).to_string()).unwrap();
        assert_eq!(seat_harness(c.state_root, sid), DEFAULT_HARNESS);
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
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
{"type":"result","subtype":"success","is_error":false,"result":"PERSIMMON","session_id":"f-new","usage":{"input_tokens":4,"cache_read_input_tokens":72696,"cache_creation_input_tokens":3700,"output_tokens":57}}"#;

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

    /// Two asked together, read from their records: the head says each one's answer, the age of the code it read (by
    /// git where the commit is in the ask's repository, else as it says), its cost, and which read the older code.
    #[test]
    fn joined_answers_start_with_a_head_that_names_the_older_code() {
        let global = scratch("askhead");
        let repo = global.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git").arg("-C").arg(&repo).args(["-c", "user.name=tester", "-c", "user.email=tester"]).args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_COMMITTER_DATE", "2026-12-17T12:00:00Z").output().unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "old"]);
        let old = git(&["rev-parse", "HEAD"]);
        let now = parse_iso(Some(&json!("2026-12-27T12:00:00Z"))).unwrap();
        let c = ctx(&global, None, now);
        let asks = global.join(".state").join("experts").join("asks");
        std::fs::create_dir_all(&asks).unwrap();
        let put = |id: &str, topic: &str, answer: &str| {
            std::fs::write(asks.join(format!("{id}.json")), json!({"ask_id": id, "topic": topic, "sid": id, "status": "done", "repo": repo.display().to_string(),
                "elapsed_s": 97.5, "usage": {"cache_read_input_tokens": 10, "cache_creation_input_tokens": 20, "output_tokens": 3}, "answer": answer}).to_string()).unwrap();
        };
        // The stated date of the old commit is wrong on purpose: git's date stands.
        put("aaaa1111", "newer", "ANSWER: cv writes it.\nSEEN IN: cv@0123abc of 2026-12-27\nNOT CHECKED: a real run\n\nThe long part.");
        put("bbbb2222", "older", &format!("**ANSWER:** cv can not write it.\n**SEEN IN:** fleet@{} of 2026-12-26\nNOT CHECKED: the binary", &old[..12]));
        put("cccc3333", "plain", "It works, I think.");
        std::fs::write(asks.join("dddd4444.json"), json!({"ask_id": "dddd4444", "asks": [{"topic": "newer", "ask_id": "aaaa1111"},
            {"topic": "older", "ask_id": "bbbb2222"}, {"topic": "plain", "ask_id": "cccc3333"}]}).to_string()).unwrap();
        let shown = serve(&c, &words(&["ask", "--status", "dddd4444"]));
        assert_eq!(shown.rc, 0, "{shown:?}");
        assert_eq!(shown.lines[1..6], [
            "newer: cv writes it. | code 0 days old (cv@0123abc of 2026-12-27, date as it says) | 97.5s, 10 read from cache, 20 written, 3 out",
            &format!("older: cv can not write it. | code 10 days old (fleet@{} of 2026-12-26) | 97.5s, 10 read from cache, 20 written, 3 out", &old[..12]),
            "plain: no head line given | code age unknown | 97.5s, 10 read from cache, 20 written, 3 out",
            "sum: 30 read from cache, 60 written, 9 out; longest 97.5s",
            "THE OLDER ONE READ CODE FROM 10 DAYS AGO (older)",
        ], "{shown:?}");
        assert!(shown.lines.iter().any(|l| l == "The long part."), "the full answers follow: {shown:?}");
        let rec = status_of(&c, "dddd4444");
        assert_eq!((&rec["older_code_days"], &rec["asks"][0]["head"]["not_checked"], &rec["asks"][1]["head"]["code_age_days"], &rec["asks"][2]["head"]["answer"]),
            (&json!(10), &json!("a real run"), &json!(10), &Value::Null), "{rec}");
        // One ask alone: its head stands under its status line, with no sum and no older one.
        let one = serve(&c, &words(&["ask", "--status", "bbbb2222"]));
        assert!(one.lines[0].contains(": done") && one.lines[1].starts_with("older: cv can not write it. | code 10 days old"), "{one:?}");
        assert!(!one.lines.iter().any(|l| l.starts_with("sum:") || l.starts_with("THE OLDER")), "{one:?}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    /// The verbs' context with `claude` as Claude Code, over a census that read whole and finds no live process holding
    /// any session.
    fn ctx_with_claude(global: &Path, claude: &Path, now: f64) -> Ctx<'static> {
        let mut c = ctx(global, None, now);
        c.asker.home = Some(global.parent().unwrap().join("fleet-claude-home").display().to_string()).filter(|h| Path::new(h).is_dir()).and_then(|h| std::fs::canonicalize(h).ok()).map(|h| h.display().to_string());
        c.session_home = Some(Box::new(|_: &str| Ok(Vec::new())));
        if let Ok(k) = c.knobs.as_mut() {
            k.claude_exe = claude.display().to_string();
        }
        c
    }

    // danger: lost-data: an ask that writes its author's conversation changes what that session remembers.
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
        // No live process holds it: the asker's own home reaches it, so the asker pays.
        assert_eq!((doc["config_home"].as_str(), doc["config_home_via"].as_str()), (Some(home.display().to_string().as_str()), Some("yours")), "{doc}");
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
        assert_eq!(std::fs::read_to_string(logs.join("stdin")).unwrap(), format!("what word?\n\n{HEAD_ASK}\nThe asker waits: answer within 100 seconds, look up only what decides the answer, and say under NOT CHECKED what you did not reach."));
        let complete = &before[..=before.iter().rposition(|b| *b == b'\n').unwrap()];
        assert_eq!(std::fs::read(logs.join("seen")).unwrap(), complete, "the copy is not the author's complete lines");
        // The record `ask --status` reads is named by the ask's id.
        let status = serve(&c, &words(&["ask", "--status", &ask_id]));
        assert_eq!(status.rc, 0, "{status:?}");
        assert!(status.lines[0].contains(": done") && status.lines.iter().any(|l| l == "PERSIMMON"), "{status:?}");
        // A registered topic naming the same session asks the same way.
        let mut registry = serde_json::Map::new();
        registry.insert(sid.to_string(), json!({"domain": "land", "topic": "land", "state": "warm"}));
        std::fs::write(registry_path(&global), serde_json::Value::Object(registry.clone()).to_string()).unwrap();
        let by_topic = serve(&c, &words(&["ask", "land", "what word?"]));
        assert_eq!(by_topic.rc, 0, "{by_topic:?}");
        settle(&by_topic);
        assert!(by_topic.lines[0].starts_with("fleet expert ask 'land' -> a1b2c3d4-000"), "{by_topic:?}");
        assert_eq!(std::fs::read(&transcript).unwrap(), before);
        // Two topics in one call, waited for: each answer under its topic, the program's sum, one id, and neither
        // author's conversation written. A topic that cannot be asked says why and holds no other.
        let other = "a1b2c3d4-0000-4000-8000-000000000003";
        let (_, second, _) = author_session(&global, other);
        let second_before = std::fs::read(&second).unwrap();
        registry.insert(other.to_string(), json!({"domain": "memory", "topic": "memory", "state": "warm"}));
        std::fs::write(registry_path(&global), serde_json::Value::Object(registry).to_string()).unwrap();
        let both = serve(&c, &words(&["ask", "land,memory", "what word?", "--wait"]));
        assert_eq!(both.rc, 0, "{both:?}");
        assert!(both.lines[0].ends_with(": done (2 of 2 answered)"), "{both:?}");
        for topic in ["== land", "== memory"] {
            assert!(both.lines.iter().any(|l| l == topic), "{both:?}");
        }
        assert_eq!(both.lines.iter().filter(|l| *l == "PERSIMMON").count(), 2, "{both:?}");
        assert!(both.lines.iter().any(|l| l.starts_with("land: no head line given | code age unknown")), "{both:?}");
        assert!(both.lines.iter().any(|l| l.starts_with("sum: 145392 read from cache, 7400 written, 114 out")), "{both:?}");
        let joined = both.lines[0].split_whitespace().nth(3).unwrap().trim_end_matches(':').to_owned();
        assert_eq!(status_of(&c, &joined)["asks"].as_array().map(Vec::len), Some(2));
        assert!(writes(&words(&["ask", "--status", &joined, "--wait"])) && !writes(&words(&["ask", "--status", &joined])), "a waited read joins its retries");
        let one_missing = serve(&c, &words(&["ask", "land,nobody", "what word?", "--wait"]));
        assert_eq!(one_missing.rc, 0, "{one_missing:?}");
        assert!(one_missing.lines[0].ends_with(": done (1 of 2 answered)") && one_missing.lines.iter().any(|l| l == "PERSIMMON")
            && one_missing.lines.iter().any(|l| l.starts_with("  not asked: ") && l.contains("nobody")), "{one_missing:?}");
        assert_eq!(serve(&c, &words(&["ask", "land,land", "q"])).rc, 2);
        assert_eq!(std::fs::read(&transcript).unwrap(), before, "a joined ask changed an author's transcript");
        assert_eq!(std::fs::read(&second).unwrap(), second_before, "a joined ask changed an author's transcript");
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

    // danger: money: a fork signs in as the account of the home it is given, so an asker's question must never be paid
    // by whoever once held the conversation.
    #[test]
    fn an_expert_filed_under_an_excluded_home_is_paid_by_the_asker_or_not_at_all() {
        let global = scratch("askpays");
        let sid = "a1b2c3d4-0000-4000-8000-000000000021";
        let (held, _, last) = author_session(&global, sid);
        let mine = global.parent().unwrap().join("mine");
        std::fs::create_dir_all(&mine).unwrap();
        std::os::unix::fs::symlink(held.join("projects"), mine.join("projects")).unwrap();
        for (home, email) in [(&held, "team@example.org"), (&mine, "me@example.org")] {
            std::fs::write(home.join(".claude.json"), json!({"oauthAccount": {"emailAddress": email}}).to_string()).unwrap();
        }
        std::fs::write(global.join("settings.json"), json!({"switchrule.excluded_homes": ["team@example.org"]}).to_string()).unwrap();
        let (held, mine) = (held.display().to_string(), mine.display().to_string());
        std::fs::write(registry_path(&global), json!({ (sid): {"domain": "d", "config_home": held} }).to_string()).unwrap();
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let claude = fake_claude(&logs);
        let mut c = ctx_with_claude(&global, &claude, last + 60.0);
        let plan = |c: &Ctx<'_>| -> Value { serde_json::from_str(&serve(c, &words(&["ask", sid, "what word?", "--dry-run", "--json"])).lines.join("\n")).unwrap() };

        c.asker = Asker { home: Some(mine.clone()), project: None, ..Asker::default() };
        let doc = plan(&c);
        assert_eq!((doc["config_home"].as_str(), doc["config_home_via"].as_str()), (Some(mine.as_str()), Some("yours")), "{doc}");
        for asker in [None, Some(held.clone())] {
            c.asker = Asker { home: asker, project: None, ..Asker::default() };
            let doc = plan(&c);
            assert_eq!(doc["config_home"], Value::Null, "an excluded account is never chosen: {doc}");
            assert!(doc["config_home_refused"].as_str().is_some_and(|w| w.contains("team@example.org")), "{doc}");
        }
        // A live holder's fork on that home is refused too, unless the asker is of that same home.
        let live = held.clone();
        c.session_home = Some(Box::new(move |_: &str| Ok(vec![Holder { pid: 101, home: Ok(live.clone()), argv: Ok(Vec::new()) }])));
        c.asker = Asker { home: Some(mine), project: None, ..Asker::default() };
        assert_eq!(plan(&c)["config_home"], Value::Null);
        c.asker = Asker { home: Some(held.clone()), project: None, ..Asker::default() };
        assert_eq!(plan(&c)["config_home"].as_str(), Some(held.as_str()));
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

        // No live process, a caller that is no seat and no registry row: nobody to pay, so refused, no fork, and never the
        // default home nor whichever home the shared folder lies in.
        c.asker = Asker::default();
        c.session_home = Some(Box::new(|_: &str| Ok(Vec::new())));
        let refused = serve(&c, &words(&["ask", sid, "what word?"]));
        assert_ne!(refused.rc, 0, "{refused:?}");
        assert!(!ran(&logs), "a fork ran with no proven home: {refused:?}");
        let note = refused.notes.join("\n");
        assert!(note.contains("no account may pay") && note.contains("fleet expert build"), "{note}");
        let plan = serve(&c, &words(&["ask", sid, "what word?", "--dry-run", "--json"]));
        let doc: Value = serde_json::from_str(&plan.lines.join("\n")).unwrap();
        assert_eq!((doc["config_home"].clone(), doc["config_home_refused"].is_string()), (Value::Null, true), "{doc}");

        // The registry row files the sleeping session under one of them, which reaches the same file: asked there.
        let registry = json!({ (sid): {"domain": "d", "config_home": own} });
        std::fs::write(registry_path(c.global), registry.to_string()).unwrap();
        let asked = serve(&c, &words(&["ask", sid, "what word?", "--json"]));
        assert_eq!(asked.rc, 0, "{asked:?}");
        settle(&asked);
        let doc: Value = serde_json::from_str(&asked.lines.join("\n")).unwrap();
        assert_eq!((doc["config_home"].as_str(), doc["config_home_via"].as_str()), (Some(own.as_str()), Some("registry row")), "{doc}");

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

    // danger: refusal: a line on the wrong measure refuses the cheap ask and lets the dear one through.
    #[test]
    fn ask_refuses_by_what_it_pays_not_by_age_unless_told_cold() {
        let global = scratch("askcold");
        let sid = "a1b2c3d4-0000-4000-8000-000000000002";
        let (_, transcript, last) = author_session(&global, sid);
        let before = std::fs::read(&transcript).unwrap();
        let logs = global.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let claude = fake_claude(&logs);
        let mut c = ctx_with_claude(&global, &claude, last + 3601.0);
        if let Ok(k) = c.knobs.as_mut() {
            k.ask_max_tokens = 36_000;
        }
        let dear = serve(&c, &words(&["ask", sid, "what word?"]));
        assert_eq!(dear.rc, 1, "{dear:?}");
        let note = &dear.notes[0];
        assert!(note.contains("36350 tokens") && note.contains("over the line of 36000; pass --cold") && note.contains("--cold"), "{note}");
        assert!(!logs.join("args").exists(), "a refusal runs nothing");
        // An unknown word that is no topic and has no transcript refuses by name.
        let none = serve(&c, &words(&["ask", "no-such-session", "q"]));
        assert_eq!(none.rc, 1, "{none:?}");
        assert!(none.notes[0].contains("no transcript of session no-such-session"), "{none:?}");
        let forced = serve(&c, &words(&["ask", sid, "what word?", "--cold"]));
        assert_eq!(forced.rc, 0, "{forced:?}");
        assert!(forced.lines[0].contains("[fork of a cold session, last request 3601s ago of a 3600s cache TTL]"), "{forced:?}");
        settle(&forced);
        // Under the line a cold session is asked with no flag.
        if let Ok(k) = c.knobs.as_mut() {
            k.ask_max_tokens = 350_000;
        }
        let under = serve(&c, &words(&["ask", sid, "what word?"]));
        assert_eq!(under.rc, 0, "{under:?}");
        settle(&under);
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
        assert_eq!(session_with_ids(&c, &[], &resolve).lines, vec!["no experts registered".to_owned()]);
        let reg = session_with_ids(&c, &words(&["--register", "abcdef", "--domain", "fleet", "--note", "lead"]), &resolve);
        assert_eq!(reg.lines, vec!["registered abcdef-0000- as expert: fleet".to_owned()], "{reg:?}");
        let row = table(&global)["abcdef-0000-full"].clone();
        assert_eq!(row["domain"], "fleet");
        assert_eq!(row["harness"], "claude");
        assert_eq!(row["note"], "lead");
        let short = session_with_ids(&c, &words(&["--register", "abc", "--domain", "fleet"]), &resolve);
        assert_eq!(short.rc, 1);
        let refreshed = session_with_ids(&c, &words(&["--refresh", "abcdef"]), &resolve);
        assert_eq!(refreshed.lines, vec!["refreshed abcdef-0000- (fleet)".to_owned()]);
        let listed = session_with_ids(&c, &[], &resolve);
        assert_eq!(listed.lines[0], "fleet session experts (1):", "{listed:?}");
        let retired = session_with_ids(&c, &words(&["--retire", "abcdef", "--to", "fedcba"]), &resolve);
        assert_eq!(retired.lines, vec!["retired abcdef-0000- (-> fedcba-0000-full)".to_owned()], "{retired:?}");
        let t = table(&global);
        assert_eq!(t["abcdef-0000-full"]["successor"], "fedcba-0000-full");
        assert_eq!(t["fedcba-0000-full"]["domain"], "fleet");
        let _held = LockGuard::try_exclusive(&global.join(format!("{FILE}.lock"))).unwrap();
        let mut busy_ctx = ctx(&global, None, 1_800_000_000.0);
        busy_ctx.knobs.as_mut().unwrap().expiry.lock_wait_s = 0.0;
        let busy = session_with_ids(&busy_ctx, &words(&["--refresh", "fedcba"]), &resolve);
        assert_eq!(busy.rc, BUSY_RC, "{busy:?}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    // danger: revert: without it the per-row project-registry read returns unseen — the cli.run:session listing's read-rate lever.
    #[test]
    fn session_experts_reads_the_project_registry_once_per_listing() {
        let global = scratch("sessreg");
        let resolve = |_: &Knobs, p: &str| -> Result<String, String> { Ok(format!("{p}-0000-full")) };
        let c = ctx(&global, None, 1_800_000_000.0);
        for i in 0..8 {
            let sid = format!("e{i:05}");
            let domain = format!("proj{i}");
            let out = session_with_ids(&c, &words(&["--register", sid.as_str(), "--domain", domain.as_str()]), &resolve);
            assert_eq!(out.rc, 0, "{out:?}");
        }
        // proj0..proj3 are registered projects (proj0's entry carries the pad that keeps the file registry-sized);
        // proj4..proj7 are not, so the listing still discriminates registered from unregistered domains.
        let mut projects = Map::new();
        for i in 0..4 {
            let pad = if i == 0 { json!("x".repeat(96 * 1024)) } else { json!("") };
            projects.insert(format!("proj{i}"), json!({"path": format!("/p{i}"), "pad": pad}));
        }
        let registry_file = global.join("registry.json");
        std::fs::write(&registry_file, json!({"projects": projects}).to_string()).unwrap();
        let registry_len = std::fs::metadata(&registry_file).unwrap().len();
        assert!(registry_len > 96 * 1024, "the fixture registry is {registry_len} B");
        // Settle every stamp past the racy window, then warm both file caches.
        let _clock = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        let warm = session_with_ids(&c, &[], &resolve);
        assert_eq!(warm.lines[0], "fleet session experts (8):", "{warm:?}");
        assert!(warm.lines.iter().any(|l| l.contains("proj0") && l.contains("commit drift unknown")), "{warm:?}");
        assert!(warm.lines.iter().any(|l| l.contains("proj7")) && !warm.lines.iter().any(|l| l.contains("proj7") && l.contains("commit drift unknown")), "{warm:?}");
        let rchar = || -> u64 {
            std::fs::read_to_string("/proc/thread-self/io")
                .expect("/proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };
        // The repeat listing reads neither the expert registry nor the project registry off disk.
        let before = rchar();
        let again = session_with_ids(&c, &[], &resolve);
        let read = rchar().saturating_sub(before);
        assert!(read < 48 * 1024, "a repeat listing read {read} B — the {registry_len} B project registry was paid again");
        assert!(again.lines.iter().any(|l| l.contains("proj7") && !l.contains("commit drift unknown")), "{again:?}");
        // Control: a changed registry.json is read again — the hold proves real input, not a dead read.
        let mut changed = projects.clone();
        changed.insert("proj7".to_owned(), json!({"path": "/p7"}));
        std::fs::write(&registry_file, json!({"projects": changed}).to_string()).unwrap();
        let before = rchar();
        let moved = session_with_ids(&c, &[], &resolve);
        let reread = rchar().saturating_sub(before);
        assert!(reread > registry_len / 2, "control: a changed {registry_len} B registry read only {reread} B");
        assert!(moved.lines.iter().any(|l| l.contains("proj7") && l.contains("commit drift unknown")), "{moved:?}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn writes_names_each_registry_write() {
        assert!(writes(&words(&["build", "t"])));
        assert!(!writes(&words(&["build", "t", "--dry-run"])));
        assert!(!writes(&words(&["build", "--status", "abcd"])));
        assert!(writes(&words(&["expire", "--apply"])));
        assert!(!writes(&words(&["expire"])));
        assert!(writes(&words(&["open", "t", "--apply"])));
        assert!(writes(&words(&["ask", "t", "why?"])));
        assert!(!writes(&words(&["ask", "t", "why?", "--dry-run"])));
        assert!(!writes(&words(&["ask", "--status", "abcd"])));
        assert!(!writes(&words(&["list"])));
        assert!(session_writes(&words(&["--register", "x", "--domain", "d"])));
        assert!(!session_writes(&[]));
    }

    // danger: refusal: a born expert has no transcript path on its row, so `fleet expert ask` must also search the row's
    // own config_home when that login home is outside door.hook_homes
    #[test]
    fn ask_finds_a_born_expert_in_its_own_config_home_outside_hook_homes() {
        let global = scratch("born-ask-home");
        let sid = "b1c2d3e4-0000-4000-8000-000000000099";
        let (home, transcript, last) = author_session(&global, sid);
        let reg = json!({
            (sid): {
                "domain": "land",
                "topic": "land",
                "state": "warm",
                "harness": "claude",
                "config_home": home.display().to_string(),
                "built_from": "00000000-0000-4000-8000-000000000001"
            }
        });
        std::fs::write(registry_path(&global), reg.to_string()).unwrap();
        let mut c = ctx(&global, None, last + 60.0);
        c.knobs.as_mut().unwrap().hook_homes = Vec::new();
        c.session_home = Some(Box::new(|_| Ok(Vec::new())));
        c.asker = Asker { home: Some(home.display().to_string()), project: None, ..Asker::default() };
        let ans = serve(&c, &words(&["ask", "land", "what stops the queue?", "--dry-run", "--json"]));
        assert_eq!(ans.rc, 0, "{ans:?}");
        let doc: Value = serde_json::from_str(&ans.lines.join("\n")).unwrap();
        assert_eq!(doc["transcript"].as_str(), Some(transcript.to_str().unwrap()), "ask must find born expert via row config_home: {doc}");
        assert_eq!(doc["warm"], json!(true), "{doc}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    #[test]
    fn codex_family_target_gets_one_row_and_status_reads_its_reply() {
        let global = scratch("codex-ask");
        let state_root = global.join("fleetd-front");
        std::fs::create_dir_all(state_root.join("seats")).unwrap();
        let sid = "c0de0000-0000-4000-8000-000000000001";
        let (_, _, last) = author_session_with_model(&global, sid, "gpt-6.3-astra");
        std::fs::write(state_root.join("seats/fleet-democc-codex.json"), json!({"seat": "fleet-democc-codex", "harness": "claude-proxy", "family": "codex", "model": "gpt-6.3-astra", "session": sid}).to_string()).unwrap();
        std::fs::write(registry_path(&global), json!({(sid): {"domain": "codex-land", "topic": "codex-land", "state": "warm", "harness": "codex", "seat": "fleet-democc-codex"}}).to_string()).unwrap();

        let sent: Arc<Mutex<Vec<String>>> = Arc::default();
        let reply_slot: Arc<Mutex<Option<ExpertReply>>> = Arc::default();
        let (sent_ref, reply_ref) = (Arc::clone(&sent), Arc::clone(&reply_slot));
        let poster: ExpertAskPoster = Arc::new(move |target, _, _, text| {
            sent_ref.lock().unwrap().push(text.to_owned());
            Ok(ExpertPosted { row_id: "aa11bb22cc33".into(), room: format!("dm-{target}") })
        });
        let reader: ExpertReplyReader = Arc::new(move |q| {
            if !q.read_any_lane && q.caller != q.asker && q.caller != q.target { return Err(format!("ask {} is private", q.ask_id)); }
            Ok(reply_ref.lock().unwrap().clone())
        });
        let mut c = ctx_over(&global, &state_root, None, last + 60.0, None, None);
        (c.expert_post, c.expert_reply, c.asker.name) = (Some(&poster), Some(&reader), Some("fleet-demopc".into()));

        let asked = serve(&c, &words(&["ask", "codex-land", "what holds the queue?", "--json"]));
        assert_eq!(asked.rc, 0, "{asked:?}");
        let doc: Value = serde_json::from_str(&asked.lines.join("\n")).unwrap();
        let ask_id = doc["ask_id"].as_str().unwrap().to_owned();
        assert_eq!((&doc["mode"], &doc["seat"], &doc["row_id"], &doc["room"], &doc["status"]), (&json!("chat-row"), &json!("fleet-democc-codex"), &json!("aa11bb22cc33"), &json!("dm-fleet-democc-codex"), &json!("running")));
        assert!(sent.lock().unwrap().len() == 1 && sent.lock().unwrap()[0].starts_with("[ACT] @fleet-democc-codex ") && sent.lock().unwrap()[0].contains(&ask_id));
        assert_eq!(status_of(&c, &ask_id)["status"], json!("running"));

        let mut third = ctx_over(&global, &state_root, None, last + 70.0, None, None);
        (third.expert_reply, third.asker.name) = (Some(&reader), Some("other-agent".into()));
        assert_eq!(serve(&third, &words(&["ask", "--status", &ask_id])).rc, 1);

        *reply_slot.lock().unwrap() = Some(ExpertReply { row_id: "dd44ee55ff66".into(), from: "fleet-democc-codex".into(), ts: epoch_ts(last + 90.0), text: format!("[expert-ask {ask_id}] lock on lane-7 holds it") });
        let done = serve(&c, &words(&["ask", "--status", &ask_id]));
        assert!(done.rc == 0 && done.lines.iter().any(|l| l.contains("lock on lane-7 holds it")) && status_of(&c, &ask_id)["status"] == json!("done"), "{done:?}");

        let rest_until = last + 3600.0;
        crate::wake::rest::mark(&global, "fleet-democc-codex", "quiet window", "owner", "owner", Some(rest_until), last + 60.0).unwrap();
        let rested = serve(&c, &words(&["ask", "codex-land", "still there?"]));
        assert!(rested.rc == 0 && rested.lines.iter().any(|l| l.contains("row waits") && l.contains(&epoch_ts(rest_until))), "{rested:?}");
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
    }

    // danger: lost-data: porting an agy expert must refuse a live store, keep the full pack beside it, cut only from the middle under agy_step_max_bytes, and refuse cursor before packing.
    #[test]
    fn agy_expert_build_ports_middle_cuts_guards_live_store_and_refuses_cursor() {
        let global = scratch("agy-expert");
        let (state_root, toy_home) = (global.join("state"), global.parent().unwrap().join("toy-agy-home"));
        let toy_store = toy_home.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(toy_store.join("presence")).unwrap();
        std::fs::create_dir_all(state_root.join("seats")).unwrap();

        let reg = crate::record::Register::new(state_root.join("seats"), global.join("seats")).with_global_dir(global.clone());
        let put = |name, v: Value| { let mut m = v.as_object().cloned().unwrap(); crate::record::put_map(&reg, name, &mut m).unwrap(); };
        put("cur-seat", json!({"v": 2, "seat": "cur-seat", "harness": "vendor-cli", "cli": "cursor"}));
        put("agy-seat", json!({"v": 2, "seat": "agy-seat", "harness": "vendor-cli", "cli": "agy", "agent_cmd": format!("env HOME={} agy", toy_home.display())}));
        put("claude-seat", json!({"v": 2, "seat": "claude-seat", "harness": "claude-native"}));
        assert!(resolve_pack_harness(Some(&state_root), Some("cur-seat"), &Map::new()).unwrap_err().to_lowercase().contains("cursor"));
        assert_eq!(resolve_pack_harness(Some(&state_root), Some("agy-seat"), &Map::new()).unwrap(), "antigravity");

        let (agy_sid, middle, cv) = ("a9111111-1111-4111-8111-111111111111", "M".repeat(6000), global.join("fake-agy-cv"));
        let seed_jsonl = global.join("seed-pack.jsonl");
        let pack_line = json!({"type": "attachment", "sessionId": "s-built", "attachment": {"type": "injected_context"}, "rendered": [{"content": format!("START_BRIEF_MARKER\n{middle}\nEND_LATEST_MARKER")}]});
        std::fs::write(&seed_jsonl, format!("{pack_line}\n")).unwrap();
        let search_line = json!({"answer": {"hits": [{"id": "s-old", "agent_id": null, "score": 2, "created_at": 1700000000, "updated_at": 1800000000}]}});
        let port_line = json!({"id": agy_sid, "path": toy_store.join(format!("conversations/{agy_sid}.db")), "harness": "antigravity"});
        let pack_out = session_out_dir(&global).join("slug/s-built.jsonl");
        let pack_resp = json!({"session_id": "s-built", "path": pack_out, "tokens": 2000});
        for (name, val) in [("search.json", search_line), ("port.json", port_line), ("pack.json", pack_resp)] {
            std::fs::write(global.join(name), format!("{val}\n")).unwrap();
        }
        let script = [
            "#!/bin/sh",
            &format!("d='{}'", global.display()),
            r#"if [ "$1" = search ]; then while read -r _; do cat "$d/search.json"; done; exit 0; fi"#,
            r#"out=""; prev=""; for a in "$@"; do [ "$prev" = "--out" ] && out="$a"; prev="$a"; done"#,
            &format!(r#"if [ "$1" = port ]; then mkdir -p "$out/conversations"; cp "$2" "$out/ported.jsonl"; printf 'SQLite format 3\0' > "$out/conversations/{agy_sid}.db"; cat "$d/port.json"; exit 0; fi"#),
            r#"mkdir -p "$out/slug"; cp "$d/seed-pack.jsonl" "$out/slug/s-built.jsonl"; cat "$d/pack.json""#,
        ].join("\n") + "\n";
        std::fs::write(&cv, script).unwrap();
        std::fs::set_permissions(&cv, std::fs::Permissions::from_mode(0o755)).unwrap();

        let rows = rows_reader(vec![("aabbccddee", "room-a", "lead", "2027-01-15T07:00:00Z", "TAIL_SEED_MARKER")]);
        let mut c = ctx_over(&global, &state_root, Some(&cv), 1_800_000_000.0, Some(rows), None);
        c.knobs.as_mut().unwrap().agy_step_max_bytes = 4096;
        let lock_file = toy_store.join("presence/live-conv.lock");
        std::fs::write(&lock_file, b"").unwrap();
        let live_guard = LockGuard::try_existing(&lock_file).unwrap();
        assert_ne!(serve(&c, &words(&["build", "agy-topic", "--seat", "agy-seat"])).rc, 0);
        assert!(!toy_store.join(format!("conversations/{agy_sid}.db")).exists());
        drop(live_guard);

        let built = serve(&c, &words(&["build", "agy-topic", "--seat", "agy-seat", "--rows", "aabbccddee"]));
        assert_eq!(built.rc, 0, "{built:?}");
        let row = table(&global)[agy_sid].clone();
        let db_path = toy_store.join(format!("conversations/{agy_sid}.db"));
        assert!(row["harness"] == "antigravity" && db_path.is_file() && pack_text(&db_path).unwrap().is_none());
        let pack_file = PathBuf::from(row["pack_file"].as_str().unwrap());
        assert!(std::fs::read_to_string(&pack_file).unwrap().contains(&middle));
        let ported: Value = serde_json::from_str(std::fs::read_to_string(toy_store.join("ported.jsonl")).unwrap().lines().next().unwrap()).unwrap();
        let text = ported["message"]["content"].as_str().unwrap();
        assert!(text.len() <= 4096 && text.contains("START_BRIEF_MARKER") && text.contains("END_LATEST_MARKER") && text.contains("TAIL_SEED_MARKER") && !text.contains(&middle));
        let last = text.lines().last().unwrap_or("");
        assert!(last.contains(&pack_file.display().to_string()) && last.contains("middle"), "{last}");
        assert!(serve(&c, &words(&["open", "agy-topic"])).lines.iter().any(|l| l.contains(&format!("agy --conversation {agy_sid}"))));
        assert_eq!(serve(&c, &words(&["build", "claude-topic", "--seat", "claude-seat"])).rc, 0);
        assert!(table(&global)["s-built"]["harness"] == "claude" && table(&global)["s-built"].get("pack_file").is_none());
        let _ = std::fs::remove_dir_all(global.parent().unwrap());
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
        let diff = diff_since_commit(repo.to_str().unwrap(), &injected, &[], 4096, i64::MAX);
        assert_eq!(diff["ok"], json!(false), "option-like since must be refused: {diff}");
        let created: Vec<_> = std::fs::read_dir(&sink).unwrap().flatten().collect();
        assert!(created.is_empty(), "git diff created unexpected files: {created:?}");
        std::fs::write(repo.join("a.txt"), concat!("ghp_", "abcdefghijklmnopqrstu1\n")).unwrap();
        run_git(&repo, &["commit", "-am", "third"]);
        let later = diff_since_commit(repo.to_str().unwrap(), "HEAD~1", &[], 4096, i64::MAX);
        assert!(later["ok"] == json!(true) && !later.to_string().contains("ghp_"), "a later patch is filtered too: {later}");
        let over = diff_since_commit(repo.to_str().unwrap(), "HEAD~1", &[], 4096, 0);
        assert!(over["lines"] == json!(2) && over["patch"] == json!(""), "a change over the limit reads no patch: {over}");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// danger: reached-people: an ask's dry run read the whole change of the expert's code, ran past the front's handler deadline and answered nothing.
    #[test]
    fn a_dry_run_of_an_ask_reads_no_diff() {
        let root = scratch_dir("dry-no-diff");
        let (repo, global) = (root.join("repo"), root.join("global"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&global).unwrap();
        run_git(&repo, &["init"]);
        std::fs::write(repo.join("a.txt"), "v1\n").unwrap();
        run_git(&repo, &["add", "a.txt"]);
        run_git(&repo, &["commit", "-m", "init"]);
        let built = commit_stamp(repo.to_str().unwrap()).unwrap();
        std::fs::write(repo.join("a.txt"), "v2\n").unwrap();
        run_git(&repo, &["commit", "-am", "second"]);
        let row = json!({"s1": {"domain": "land", "topic": "land", "state": "archived", "repo": repo, "built_at_commit": built}});
        std::fs::write(registry_path(&global), row.to_string()).unwrap();
        let knobs = Knobs::read(&|key: &str| Ok(match key {
            "sessions.cv_exe" => json!("cv"),
            "sessions.cv_tmpdir" => json!(""),
            "experts.claude_bg_host" => json!(false),
            "experts.ask_model" => json!("claude-opus-5-5"),
            "seats.claude_exe" => json!("claude"),
            _ => json!(200),
        }))
        .unwrap();
        let c = Ctx { global: &global, cwd: None, now: 1_800_000_000.0, knobs: Ok(knobs), state_root: None, proc_root: None, seed_rows: None, seed_tasks: None, expert_post: None, expert_reply: None, session_home: None, whose: None, asker: Asker::default() };
        let args: Vec<String> = ["ask", "land", "why?", "--dry-run", "--json"].into_iter().map(str::to_owned).collect();
        let dry = serve(&c, &args);
        assert_eq!(dry.rc, 0, "{dry:?}");
        let doc: Value = serde_json::from_str(&dry.lines.join("\n")).unwrap();
        assert_eq!((&doc["mode"], &doc["diff_lines"]), (&json!("unread"), &Value::Null), "{doc}");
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
            seed_target_tokens: 150_000,
            seed_floor_tokens: 40_000,
            agy_step_max_bytes: 180_000,
            window_tokens: 1_000_000,
            cv_exe: cv.display().to_string(),
            cv_timeout_s: 1e30,
            stale_d: 7,
            face_max_chars: 48,
            sessions_all: 50,
            cv_tmpdir: None,
            ask_model: "claude-opus-5-5".into(),
            ask_timeout_s: 180.0,
            ask_warm_ttl_s: 3600.0,
            ask_max_tokens: 350_000,
            awake_max_s: 3600.0,
            build_receipt_wait_s: 5.0,
            ask_allowed_tools: vec!["Read".into(), "Grep".into(), "Glob".into()],
            ask_stream_keep_kib: 256,
            ask_code_age_gap_days: 2,
            claude_exe: "claude".into(),
            hook_homes: Vec::new(),
            journal_dirs: Vec::new(),
        };
        let (sid, _, _) = build_topic_session(&knobs, "--evil-flag", None, &out_dir, 4, DEFAULT_HARNESS, &[]).unwrap();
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
                    "experts.claude_bg_host" => json!(false),
                    "experts.diff_rebuild_lines" => json!(200),
                    "experts.cross_family_pack_tokens" => json!(8000),
                    "sessions.expert_stale_d" => json!(7),
                    "face.max_chars" => json!(48),
                    "experts.ask_model" => json!("claude-opus-5-5"),
                    other => return Err(format!("unexpected key {other}")),
                })
            }
        };
        assert!(Knobs::read(&get_with("seatconfig.auto_compact_window", "NaN")).is_err());
        assert!(Knobs::read(&get_with("seatconfig.auto_compact_window", "inf")).is_err());
        let base = get_with("", "");
        let mut custom = Knobs::read(&base).expect("read shipped ask knobs");
        assert_eq!(custom.ask_model, "claude-opus-5-5");
        assert_eq!(custom.ask_timeout_s, 180.0);
        assert_eq!(custom.ask_allowed_tools, ["Read", "Grep", "Glob"]);
        custom.ask_model = "claude-sonnet-4-6".to_owned();
        custom.ask_timeout_s = 95.0;
        let dry_global = scratch_dir("ask-knobs-json");
        let reg = registry_path(&dry_global);
        std::fs::create_dir_all(reg.parent().unwrap()).unwrap();
        std::fs::write(&reg, r#"{"s1":{"domain":"land","topic":"land","state":"archived"}}"#).unwrap();
        let dry_ctx = Ctx { global: &dry_global, cwd: None, now: 1_800_000_000.0, knobs: Ok(custom), state_root: None, proc_root: None, seed_rows: None, seed_tasks: None, expert_post: None, expert_reply: None, session_home: None, whose: None, asker: Asker::default() };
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

    /// danger: revert: resolve_seeds must batch all --rows/--tasks into one reader call and warm experts::read must not re-read session-experts.json
    #[test]
    fn slice99_resolve_seeds_batches_readers_and_registry_read_is_cached() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let global = scratch_dir("slice99-batch");
        let row_calls = Arc::new(AtomicUsize::new(0));
        let task_calls = Arc::new(AtomicUsize::new(0));
        let rc = Arc::clone(&row_calls);
        let rows_r: SeedRowReader = Arc::new(move |ids: &[String]| {
            rc.fetch_add(1, Ordering::SeqCst);
            ids.iter().map(|id| Ok(SeedRow { value: json!({"id": id, "room": "r", "from": "a", "ts": "", "text": "x"}), text: "x".into() })).collect()
        });
        let tc = Arc::clone(&task_calls);
        let tasks_r: SeedTaskReader = Arc::new(move |ask: TaskAsk<'_>| {
            let TaskAsk::Ids(ids) = ask else { return Vec::new() };
            tc.fetch_add(1, Ordering::SeqCst);
            ids.iter().map(|id| Ok(SeedTask { value: json!({"id": id, "title": "t"}), text: "t".into() })).collect()
        });
        let c = Ctx {
            global: &global, cwd: None, now: 1_800_000_000.0, knobs: Err("unused".into()),
            state_root: Some(&global), proc_root: None, seed_rows: Some(&rows_r), seed_tasks: Some(&tasks_r),
            expert_post: None, expert_reply: None,
            session_home: None, whose: None, asker: Asker::default(),
        };
        let rids: Vec<String> = (0..20u32).map(|i| format!("{i:010x}")).collect();
        let tids: Vec<String> = (0..10u32).map(|i| format!("task/{i}")).collect();
        let (got_r, got_t) = resolve_seeds(&c, &rids, &tids).expect("batched seeds");
        assert_eq!(got_r.len(), 20);
        assert_eq!(got_t.len(), 10);
        assert_eq!(row_calls.load(Ordering::SeqCst), 1, "resolve_seeds must call seed_rows once for 20 ids");
        assert_eq!(task_calls.load(Ordering::SeqCst), 1, "resolve_seeds must call seed_tasks once for 10 ids");

        let mut big = Map::new();
        let pad = "p".repeat(16_000);
        for i in 0..80u32 {
            big.insert(format!("sid-{i:03}"), json!({"domain": "culture", "topic": "culture", "state": "archived", "note": &pad}));
        }
        let reg = registry_path(&global);
        std::fs::write(&reg, Value::Object(big).to_string()).unwrap();
        let _clock = fleetd_infra::time::advance_test_clock(Duration::from_secs(5));
        assert_eq!(read(&global).unwrap().len(), 80);
        let mark = fleetd_infra::proc::thread_read_mark();
        for _ in 0..5 {
            assert_eq!(read(&global).unwrap().len(), 80);
        }
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("/proc/thread-self/io rchar");
        assert_eq!(delta, 0, "settled warm experts::read must read 0 B, read {delta} B");
        let mut small = Table::new();
        small.insert("sid-only".into(), json!({"domain": "land", "topic": "land", "state": "archived"}));
        write(&global, &small).unwrap();
        assert_eq!(read(&global).unwrap().len(), 1);
        std::fs::remove_file(&reg).unwrap();
        assert!(read(&global).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&global);
    }
}
