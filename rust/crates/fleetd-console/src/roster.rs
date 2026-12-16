//! Live `/team` (process tree + exact-session child census) and `/roster` (9 capability dots +
//! autofold + can-work + last-turn + code-mode + live children) enrichment over the single `SeatWalk` pass.

use crate::backing::{open_read, read_cached_bounded_bytes, read_cached_tail_bytes, PageData, ReadError};
use crate::seat_walk::{ChildCensus, RosterSources};
use fleetd_chat::store::{seat_key, ChatStore};
use fleetd_infra::time::UtcTimestamp;
use fleetd_seats::census::{Census, Row as ProcRow};
use fleetd_seats::host::Settings as SeatSettings;
use fleetd_seats::recipe::{Lookup, Settings as RecipeSettings};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const STALE_TURN_S: f64 = 3600.0;
const RULES_WINDOW_S: f64 = 86_400.0;
const MEMO_FRESH_S: f64 = 1800.0;
const DEFAULT_MOOD_FRESH_S: f64 = 21_600.0;
const DEFAULT_MCP_LIMIT: u64 = 1 << 20;
const MAX_LATCH_BYTES: u64 = 2 << 20;
const MAX_TAIL_BYTES: u64 = 512 << 10;
const MAX_SETTINGS_BYTES: u64 = 256 << 10;
const EPOCH_MS_FLOOR: f64 = 1e12;
const RULES_CACHE_MAX_FILES: usize = 1024;
const RULES_CACHE_MAX_EVENTS_PER_FILE: usize = 65_536;
const RULES_CACHE_MAX_BYTES: usize = 16 << 20;

fn now_s() -> f64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()) }
fn age_since(now: f64, at: f64) -> u64 { if now.is_finite() && at.is_finite() { (now - at).max(0.0) as u64 } else { 0 } }
fn non_empty<'a>(obj: &'a Map<String, Value>, k: &str) -> Option<&'a str> { obj.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()) }
fn non_empty_any<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> { keys.iter().find_map(|&k| non_empty(obj, k)) }

/// Normalize a numeric Unix timestamp to seconds: 13-digit millisecond epochs (`>= 1e12`) are scaled `/ 1000.0`; non-finite yields `None`.
pub(crate) fn normalize_epoch_s(raw: f64) -> Option<f64> {
    if raw.is_finite() { Some(if raw >= EPOCH_MS_FLOOR { raw / 1000.0 } else { raw }) } else { None }
}

/// Parse a Unix epoch in seconds from numeric seconds, numeric milliseconds (`>= 1e12`), numeric strings, or ISO-8601 UTC strings.
pub(crate) fn epoch_secs(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64().and_then(normalize_epoch_s),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() { return None; }
            trimmed.parse::<f64>().ok().and_then(normalize_epoch_s)
                .or_else(|| UtcTimestamp::parse_iso_utc(trimmed).map(UtcTimestamp::as_unix_f64))
        }
        _ => None,
    }
}

fn field_epoch_s(obj: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|&k| obj.get(k).and_then(epoch_secs))
}

/// Exact port of Claude Code's `sanitizePath`.
pub(crate) fn claude_project(home: &str, cwd: &str) -> PathBuf {
    let units: Vec<u16> = cwd.encode_utf16().collect();
    let mut slug = String::with_capacity(units.len());
    for &u in &units { slug.push(if u < 128 && (u as u8).is_ascii_alphanumeric() { u as u8 as char } else { '-' }); }
    let dir = if slug.len() > 200 {
        let mut h: i32 = 0;
        for &u in &units { h = h.wrapping_mul(31).wrapping_add(i32::from(u)); }
        format!("{}-{}", &slug[..200], to_base36((h as i64).unsigned_abs()))
    } else { slug };
    Path::new(home).join("projects").join(dir)
}

fn to_base36(mut n: u64) -> String {
    if n == 0 { return "0".into(); }
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    while n > 0 { out.push(DIGITS[(n % 36) as usize] as char); n /= 36; }
    out.into_iter().rev().collect()
}

/// The session's transcript under a Claude config home when the cwd's project folder is not where Claude wrote it: a seat
/// resumed after its checkout moved (fleet-rebuild-wt -> fleet-gen5-wt; `fleet-wt` -> `fleet-gen5-wt`, 12-15) keeps its
/// transcript under the folder of the cwd the session STARTED in, while the process cwd is the new one. The same scan
/// `crate::sensors::find_transcript` uses: `home/projects/*/<sid>.jsonl`, newest regular file wins. None when the home
/// cannot be listed or holds no such file.
fn transcript_in_projects(home: &str, sid: &str) -> Option<PathBuf> {
    if sid.is_empty() || !sid.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
        return None;
    }
    let fname = format!("{sid}.jsonl");
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for d in fs::read_dir(Path::new(home).join("projects")).ok()?.flatten() {
        let cand = d.path().join(&fname);
        let Some(meta) = fs::symlink_metadata(&cand).ok().filter(|m| m.file_type().is_file()) else { continue };
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
            best = Some((mtime, cand));
        }
    }
    best.map(|(_, p)| p)
}

fn build_proc_node(pid: i32, by_pid: &HashMap<i32, &ProcRow>, children_of: &HashMap<i32, Vec<i32>>, depth: usize) -> Value {
    let Some(r) = by_pid.get(&pid) else { return Value::Null };
    let kids: Vec<Value> = if depth < 16 {
        children_of.get(&pid).map(|ks| ks.iter().filter(|&&k| k != pid).map(|&k| build_proc_node(k, by_pid, children_of, depth + 1)).collect()).unwrap_or_default()
    } else { Vec::new() };
    json!({"pid": r.pid, "parent_pid": r.parent_pid, "cli": r.cli, "session": r.session, "harness_pid": r.harness_pid, "headless": r.headless, "children": kids})
}

/// Bounded tail lines from a JSONL file (non-regular / missing -> Err).
fn read_tail_lines(path: &Path, max_bytes: u64) -> Result<Vec<String>, String> {
    let (raw, start) = read_cached_tail_bytes(path, max_bytes as usize).map_err(|e| e.to_string())?;
    let slice: &[u8] = if start > 0 {
        if let Some(nl) = raw.iter().position(|&b| b == b'\n') { &raw[nl + 1..] } else { &[] }
    } else {
        &raw
    };
    Ok(String::from_utf8_lossy(slice).lines().filter(|l| !l.trim().is_empty()).map(str::to_owned).collect())
}

fn read_json_obj(path: &Path, max_bytes: u64) -> Result<Option<Map<String, Value>>, String> {
    let bytes = match read_cached_bounded_bytes(path, max_bytes as usize) {
        Ok(b) => b,
        Err(ReadError::NotFound) => return Ok(None),
        Err(ReadError::TooLarge) => return Err("exceeds byte bound".into()),
        Err(e) => return Err(e.to_string()),
    };
    match serde_json::from_slice::<Value>(&bytes) { Ok(Value::Object(map)) => Ok(Some(map)), Ok(_) => Err("expected JSON object".into()), Err(e) => Err(e.to_string()) }
}

type SeatMemo = (Option<i64>, Option<i64>, Option<i64>);

/// Free-slots memos from legacy `<chat_dir>/seats.jsonl` and live `<global>/.state/stopguard-slots-<seat>.json`.
fn read_seats_memos(global_dir: Option<&Path>, chat_dir: &Path, now: f64, fresh_s: f64) -> HashMap<String, SeatMemo> {
    let mut out = HashMap::new();
    if let Ok(lines) = read_tail_lines(&chat_dir.join("seats.jsonl"), MAX_TAIL_BYTES) {
        for line in lines {
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&line) else { continue };
            if field_epoch_s(&obj, &["at"]).is_some_and(|t| now - t > fresh_s) { continue; }
            let Some(seat) = non_empty_any(&obj, &["seat", "name", "from"]) else { continue };
            let (room, cap, run) = (obj.get("room").and_then(Value::as_i64), obj.get("cap").and_then(Value::as_i64), obj.get("running").and_then(Value::as_i64));
            if room.is_some() || cap.is_some() || run.is_some() { out.insert(seat.to_owned(), (room, cap, run)); }
        }
    }
    if let Some(entries) = global_dir.and_then(|g| fs::read_dir(g.join(".state")).ok()) {
        for entry in entries.flatten().filter(|e| e.file_name().to_str().is_some_and(|s| s.starts_with("stopguard-slots-") && s.ends_with(".json"))).take(512) {
            let fname = entry.file_name();
            let stem = fname.to_str().and_then(|s| s.strip_prefix("stopguard-slots-")).and_then(|s| s.strip_suffix(".json")).unwrap_or("");
            let Ok(Some(obj)) = read_json_obj(&entry.path(), MAX_SETTINGS_BYTES) else { continue };
            if obj.get("v").and_then(Value::as_i64) != Some(1) { continue; }
            if field_epoch_s(&obj, &["at"]).is_none_or(|t| !(0.0..fresh_s).contains(&(now - t))) { continue; }
            let seat = non_empty(&obj, "seat").unwrap_or(stem);
            if seat.is_empty() { continue; }
            let (room, cap, run) = (obj.get("free").or_else(|| obj.get("room")).and_then(Value::as_i64), obj.get("effective").or_else(|| obj.get("cap")).and_then(Value::as_i64), obj.get("running").and_then(Value::as_i64));
            if room.is_some() || cap.is_some() || run.is_some() { out.insert(seat.to_owned(), (room, cap, run)); }
        }
    }
    out
}

/// Where the mood files live: `<global>/.state` when its history or seat files are there, else the front's own state root
/// (the same two places `read_moods` reads).
fn mood_state_dir(state_root: &Path, global_dir: &Path) -> PathBuf {
    let g = global_dir.join(".state");
    if g.join("seat-mood.jsonl").is_file() || g.join("seat-mood").is_dir() { g } else { state_root.to_path_buf() }
}

/// gen3 mood.rollup (fleetd/mood.py rollup, ported as fleetd-seats `mood::rollup`) over the seat records, Retired left out:
/// every seat's face and the fleet's count per level, a reading past `mood.fresh_s` counted stale, none counted no reading.
/// Home's Fleet mood tile and the Seats page's Mood column both read it.
pub(crate) fn mood_rollup(records: &[Value], state_root: &Path, global_dir: &Path) -> Value {
    let seats: Vec<(String, Value)> = records.iter()
        .filter(|r| r.get("state").and_then(Value::as_str) != Some("Retired"))
        .filter_map(|r| r.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty())
            .map(|s| (s.to_owned(), r.get("project").cloned().unwrap_or(Value::Null))))
        .collect();
    fleetd_seats::mood::rollup(&mood_state_dir(state_root, global_dir), &seats, &fleetd_seats::mood::Knobs::read(&Map::new()), now_s())
}

/// Each seat record's row of the mood rollup as `mood` ({level, mood, face, stale, age_s, said}), for the Seats page's
/// Mood column (gen3: each seat's face beside its state). A Retired seat is not in the rollup and carries none.
pub(crate) fn enrich_mood(data: &mut PageData, state_root: &Path, global_dir: &Path) {
    let Some(records) = data.facts.get_mut("records").and_then(Value::as_array_mut) else { return };
    let roll = mood_rollup(records, state_root, global_dir);
    let by_seat: HashMap<&str, &Value> = roll["seats"].as_array().into_iter().flatten()
        .filter_map(|r| r["seat"].as_str().map(|s| (s, r))).collect();
    for rec in records.iter_mut() {
        let Some(obj) = rec.as_object_mut() else { continue };
        let Some(row) = obj.get("seat").and_then(Value::as_str).and_then(|s| by_seat.get(s)) else { continue };
        let said = row["report"]["word"].as_str().or_else(|| row["measured"]["state"].as_str()).unwrap_or("");
        let mood = json!({"level": row["level"], "mood": row["mood"], "face": row["face"], "stale": row["stale"],
            "age_s": row["age_s"].as_f64().map(|a| a as u64), "said": said, "source": row["source"]});
        obj.insert("mood".into(), mood);
    }
}

/// Enrich `/team` (and `/roster`) seat records with live process trees, exact-session child census, and free-slots memos.
pub(crate) fn enrich_team(
    data: &mut PageData,
    census: Option<&Census>,
    child_census: Option<&dyn ChildCensus>,
    chat_dir: Option<&Path>,
    global_dir: Option<&Path>,
) {
    let now = now_s();
    let memos = chat_dir.map(|d| read_seats_memos(global_dir, d, now, MEMO_FRESH_S)).unwrap_or_default();
    let Some(records) = data.facts.get_mut("records").and_then(Value::as_array_mut) else { return };
    for rec in records.iter_mut() {
        let Some(obj) = rec.as_object_mut() else { continue };
        let seat = obj.get("seat").and_then(Value::as_str).unwrap_or("");
        if let Some(&(_, cap, running)) = memos.get(seat) {
            if let Some(r) = running { obj.entry("running").or_insert_with(|| json!(r)); }
            if let Some(c) = cap { obj.entry("cap").or_insert_with(|| json!(c)); }
        }
    }
    let (Some(census), Some(cc)) = (census, child_census) else { return };

    let by_pid: HashMap<i32, &ProcRow> = census.rows.iter().map(|r| (r.pid, r)).collect();
    let mut children_of: HashMap<i32, Vec<i32>> = HashMap::new();
    for r in &census.rows {
        if let Some(pp) = r.parent_pid { children_of.entry(pp).or_default().push(r.pid); }
    }

    let complete = census.complete();
    let (mut proved, mut by_canonical) = (BTreeMap::<String, (String, PathBuf)>::new(), HashMap::<PathBuf, Vec<String>>::new());
    let (mut reasons, mut trees) = (HashMap::<String, String>::new(), HashMap::<String, Vec<Value>>::new());
    let mut down_clean = std::collections::HashSet::<String>::new();

    for rec in records.iter() {
        let Some(obj) = rec.as_object() else { continue };
        let Some(seat) = non_empty(obj, "seat").map(str::to_owned) else { continue };
        let root_pids: Vec<i32> = census.by_seat.get(&seat).into_iter().flatten().copied()
            .filter(|pid| by_pid.get(pid).is_some_and(|r| !r.child))
            .collect();
        trees.insert(seat.clone(), root_pids.iter().map(|&pid| build_proc_node(pid, &by_pid, &children_of, 0)).collect());
        let state = non_empty_any(obj, &["state", "status"]).unwrap_or("").trim();
        let down_intent = ["asleep", "paused", "unattended", "parked", "saved only", "retired", "archived"]
            .iter()
            .any(|s| state.eq_ignore_ascii_case(s));
        let why: Option<&str> = if !complete {
            Some("the canonical process census is incomplete")
        } else if root_pids.is_empty() && down_intent {
            down_clean.insert(seat.clone());
            None
        } else if root_pids.len() != 1 {
            Some("no unique live seat process was proved")
        } else {
            let root = by_pid[&root_pids[0]];
            if root.cli != "claude" {
                Some("this harness has no bound child census")
            } else if root.session_shared || root.session_via != Some("harness") || root.session.as_deref().unwrap_or("").is_empty() {
                Some("the live session identity is not proved by the harness")
            } else if root.home.as_deref().unwrap_or("").is_empty() || root.cwd.as_deref().unwrap_or("").is_empty() {
                Some("the live process home or working directory did not read")
            } else {
                let live = root.harness_pid.and_then(|hp| by_pid.get(&hp).copied()).unwrap_or(root);
                match (live.home.as_deref().filter(|s| !s.is_empty()), live.cwd.as_deref().filter(|s| !s.is_empty())) {
                    (Some(home), Some(cwd)) => {
                        let sid = root.session.as_deref().unwrap_or("").to_owned();
                        let expected = claude_project(home, cwd).join(format!("{sid}.jsonl"));
                        // A resume after the checkout moved (or a process whose cwd no longer matches the project folder its
                        // session was written under) still has its transcript under the SAME config home: look there by
                        // session id before calling the transcript missing.
                        let path = if expected.is_file() {
                            expected
                        } else {
                            transcript_in_projects(home, &sid).unwrap_or(expected)
                        };
                        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
                        by_canonical.entry(canon).or_default().push(seat.clone());
                        proved.insert(seat.clone(), (sid, path));
                        None
                    }
                    _ => Some("the inner harness home or working directory did not read"),
                }
            }
        };
        if let Some(w) = why { reasons.insert(seat, format!("UNKNOWN: {w}")); }
    }
    for names in by_canonical.values().filter(|n| n.len() > 1) {
        for name in names {
            proved.remove(name);
            reasons.insert(name.clone(), "UNKNOWN: the live session is shared by multiple seats".into());
        }
    }

    let snap = if proved.is_empty() { BTreeMap::new() } else { cc.snapshot(&proved, now) };
    for rec in records.iter_mut() {
        let Some(obj) = rec.as_object_mut() else { continue };
        let seat = obj.get("seat").and_then(Value::as_str).unwrap_or("").to_owned();
        if let Some(procs) = trees.remove(&seat) { obj.insert("processes".into(), Value::Array(procs)); }
        if let Some(why) = reasons.get(&seat) {
            obj.insert("agents_why".into(), Value::String(why.clone()));
            obj.insert("agents".into(), Value::Array(Vec::new()));
            obj.insert("swarms".into(), Value::Array(Vec::new()));
        } else if down_clean.contains(&seat) {
            obj.insert("agents".into(), Value::Array(Vec::new()));
            obj.insert("swarms".into(), Value::Array(Vec::new()));
        } else if let Some(got) = snap.get(&seat) {
            obj.insert("agents".into(), Value::Array(got.agents.clone()));
            obj.insert("swarms".into(), Value::Array(Vec::new()));
            if let Some(w) = &got.why { obj.insert("agents_why".into(), Value::String(w.clone())); }
            if let Some((sid, tpath)) = proved.get(&seat) {
                obj.insert("session".into(), Value::String(sid.clone()));
                obj.insert("transcript".into(), Value::String(tpath.display().to_string()));
            }
        }
    }
}

struct HostToRecipe<'a>(&'a dyn SeatSettings);
impl RecipeSettings for HostToRecipe<'_> {
    fn setting(&self, key: &str) -> Lookup {
        match self.0.get(key) {
            Ok(v) => Lookup::Value(v),
            Err(why) if why.contains("does not resolve") => Lookup::Absent,
            Err(why) => Lookup::Unreadable(why),
        }
    }
}

fn dot_obj(verdict: &str, reading: impl Into<String>, age_s: Option<u64>) -> Value {
    let mut m = Map::new();
    m.insert("verdict".into(), json!(verdict));
    m.insert("reading".into(), json!(reading.into()));
    if let Some(a) = age_s { m.insert("age_s".into(), json!(a)); }
    Value::Object(m)
}

fn read_seen_beats(store: &ChatStore) -> HashMap<String, f64> {
    let mut out = HashMap::new();
    for dir in [store.state_path("seen", ""), store.chat_dir.clone()] {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(name) = entry.file_name().into_string() else { continue };
            let Some(key) = name.strip_prefix(".seen.") else { continue };
            let Ok(at) = entry.metadata().and_then(|m| m.modified()).map(|t| t.duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())) else { continue };
            let slot = out.entry(key.to_owned()).or_insert(0.0);
            if at > *slot { *slot = at; }
        }
    }
    out
}

#[derive(Clone, Debug)]
struct RuleEvent {
    line_start: u64,
    seat: Option<String>,
    fired: u64,
    at: f64,
}

impl RuleEvent {
    fn approx_bytes(&self) -> usize {
        std::mem::size_of::<Self>() + self.seat.as_ref().map_or(0, String::capacity)
    }
}

struct CachedRulesFile {
    dev: u64,
    ino: u64,
    mtime: (i64, i64),
    offset: u64,
    file_len: u64,
    events: VecDeque<RuleEvent>,
    trailing: Option<RuleEvent>,
    last_used: u64,
    approx_bytes: usize,
}

impl CachedRulesFile {
    fn recompute_approx_bytes(&mut self, path: &Path) {
        let ev_bytes: usize = self.events.iter().map(RuleEvent::approx_bytes).sum();
        let tr_bytes = self.trailing.as_ref().map_or(0, RuleEvent::approx_bytes);
        self.approx_bytes = path
            .as_os_str()
            .len()
            .saturating_add(ev_bytes)
            .saturating_add(tr_bytes)
            .saturating_add(std::mem::size_of::<Self>());
    }
}

#[derive(Default)]
struct RulesFileCache {
    tick: u64,
    bytes: usize,
    files: HashMap<PathBuf, CachedRulesFile>,
}

impl RulesFileCache {
    fn remove_path(&mut self, path: &Path) {
        if let Some(old) = self.files.remove(path) {
            self.bytes = self.bytes.saturating_sub(old.approx_bytes);
        }
    }

    fn evict_over_budget(&mut self, keep: Option<&Path>) {
        while self.files.len() > RULES_CACHE_MAX_FILES || self.bytes > RULES_CACHE_MAX_BYTES {
            let oldest = self
                .files
                .iter()
                .filter(|(k, _)| keep.is_none_or(|p| k.as_path() != p))
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
                .or_else(|| {
                    self.files
                        .iter()
                        .min_by_key(|(_, e)| e.last_used)
                        .map(|(k, _)| k.clone())
                });
            let Some(victim) = oldest else { break };
            self.remove_path(&victim);
        }
    }

    fn insert_entry(&mut self, path: PathBuf, entry: CachedRulesFile) {
        if entry.approx_bytes > RULES_CACHE_MAX_BYTES {
            self.remove_path(&path);
            return;
        }
        self.remove_path(&path);
        while self.files.len() >= RULES_CACHE_MAX_FILES
            || self.bytes.saturating_add(entry.approx_bytes) > RULES_CACHE_MAX_BYTES
        {
            let Some(oldest) = self
                .files
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove_path(&oldest);
        }
        self.bytes = self.bytes.saturating_add(entry.approx_bytes);
        self.files.insert(path, entry);
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
struct RulesReadMetrics {
    bytes_read: u64,
    lines_parsed: u64,
    cache_hits: u64,
    delta_reads: u64,
    full_reads: u64,
}

static RULES_CACHE: OnceLock<Mutex<RulesFileCache>> = OnceLock::new();

fn rules_cache() -> &'static Mutex<RulesFileCache> {
    RULES_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(vec![rules_cache_census()]));
        Mutex::new(RulesFileCache::default())
    })
}

fn rules_cache_census() -> fleetd_infra::heap::Reading {
    use fleetd_infra::heap::Reading;
    let r = Reading::new(
        "console.roster.rules_cache",
        "roster.rs:RULES_CACHE",
        "incremental whisper-fires / hooks-fire parsed rules cache",
    )
    .bound(RULES_CACHE_MAX_FILES)
    .bound_bytes(RULES_CACHE_MAX_BYTES as u64);
    let Some(cache) = RULES_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, st| r.entries(st.files.len()).bytes(st.bytes as u64))
}

fn evict_rules_path(path: &Path) {
    if let Some(lock) = RULES_CACHE.get() {
        lock.lock().unwrap_or_else(|p| p.into_inner()).remove_path(path);
    }
}

fn parse_rule_line(raw: &[u8], line_start: u64, metrics: &mut RulesReadMetrics) -> Option<RuleEvent> {
    let line = String::from_utf8_lossy(raw);
    if line.trim().is_empty() {
        return None;
    }
    metrics.lines_parsed += 1;
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&line) else {
        return None;
    };
    if obj.get("kind").and_then(Value::as_str) == Some("check") {
        return None;
    }
    let at = field_epoch_s(&obj, &["t", "ts", "at"]).unwrap_or(0.0);
    let seat = non_empty(&obj, "seat").map(str::to_owned);
    let fired = match obj.get("fired") {
        Some(Value::Array(a)) => a.len() as u64,
        Some(v) => v.as_u64().unwrap_or(1),
        None => 1,
    };
    Some(RuleEvent { line_start, seat, fired, at })
}

fn parse_rules_chunk(
    buf: &[u8],
    base_offset: u64,
    skip_first_partial: bool,
    metrics: &mut RulesReadMetrics,
) -> (Vec<RuleEvent>, Option<RuleEvent>, u64) {
    let start_rel = if skip_first_partial {
        let Some(nl) = buf.iter().position(|&b| b == b'\n') else {
            return (Vec::new(), None, base_offset);
        };
        nl + 1
    } else {
        0
    };
    let slice = &buf[start_rel..];
    let complete_end_rel = slice.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mut cursor = base_offset.saturating_add(start_rel as u64);
    let mut events = Vec::new();
    for raw in slice[..complete_end_rel].split_inclusive(|&b| b == b'\n') {
        let line_bytes = raw.strip_suffix(b"\n").unwrap_or(raw);
        if let Some(ev) = parse_rule_line(line_bytes, cursor, metrics) {
            events.push(ev);
        }
        cursor = cursor.saturating_add(raw.len() as u64);
    }
    let trailing_slice = &slice[complete_end_rel..];
    let trailing = if trailing_slice.is_empty() {
        None
    } else {
        parse_rule_line(trailing_slice, cursor, metrics)
    };
    (events, trailing, cursor)
}

fn trim_rules_entry(entry: &mut CachedRulesFile) {
    let tail_start = entry.file_len.saturating_sub(MAX_TAIL_BYTES);
    if tail_start > 0 {
        while entry.events.front().is_some_and(|ev| ev.line_start <= tail_start) {
            entry.events.pop_front();
        }
        if entry.trailing.as_ref().is_some_and(|ev| ev.line_start <= tail_start) {
            entry.trailing = None;
        }
    }
    while entry.events.len() > RULES_CACHE_MAX_EVENTS_PER_FILE {
        entry.events.pop_front();
    }
}

fn fold_rules_entry(
    entry: &CachedRulesFile,
    fallback_seat: Option<&str>,
    floor: f64,
    out: &mut HashMap<String, (u64, u64, f64)>,
) {
    for ev in entry.events.iter().chain(entry.trailing.iter()) {
        if ev.at > 0.0 && ev.at < floor {
            continue;
        }
        let Some(seat) = ev.seat.as_deref().or(fallback_seat) else {
            continue;
        };
        let slot = out.entry(seat.to_owned()).or_insert((0, 0, 0.0));
        slot.0 += ev.fired;
        slot.1 += 1;
        if ev.at > slot.2 {
            slot.2 = ev.at;
        }
    }
}

fn read_cached_rules_file(
    path: &Path,
    fallback_seat: Option<&str>,
    floor: f64,
    out: &mut HashMap<String, (u64, u64, f64)>,
    metrics: &mut RulesReadMetrics,
) {
    for attempt in 0..2 {
        let Ok(smeta) = fs::symlink_metadata(path) else {
            evict_rules_path(path);
            return;
        };
        if !smeta.file_type().is_file() {
            evict_rules_path(path);
            return;
        }
        let (sdev, sino, slen) = (smeta.dev(), smeta.ino(), smeta.len());
        let smtime = (smeta.mtime(), smeta.mtime_nsec());

        let resume = {
            let mut guard = rules_cache().lock().unwrap_or_else(|p| p.into_inner());
            let mut hit = false;
            let mut next_resume = None;
            if let Some(entry) = guard.files.get(path) {
                if entry.dev == sdev && entry.ino == sino && entry.file_len == slen && entry.mtime == smtime {
                    hit = true;
                } else if attempt == 0
                    && entry.dev == sdev
                    && entry.ino == sino
                    && slen > entry.file_len
                    && smtime >= entry.mtime
                    && slen.saturating_sub(entry.offset) <= MAX_TAIL_BYTES
                {
                    next_resume = Some((entry.dev, entry.ino, entry.offset));
                }
            }
            if hit {
                guard.tick = guard.tick.saturating_add(1);
                let tick = guard.tick;
                if let Some(entry) = guard.files.get_mut(path) {
                    entry.last_used = tick;
                    metrics.cache_hits += 1;
                    fold_rules_entry(entry, fallback_seat, floor, out);
                    return;
                }
            }
            next_resume
        };

        let mut file = match open_read(path) {
            Ok(f) => f,
            Err(_) => {
                evict_rules_path(path);
                return;
            }
        };
        let Ok(fmeta) = file.metadata() else {
            evict_rules_path(path);
            return;
        };
        if !fmeta.is_file() {
            evict_rules_path(path);
            return;
        }
        let (fdev, fino, flen) = (fmeta.dev(), fmeta.ino(), fmeta.len());
        let fmtime = (fmeta.mtime(), fmeta.mtime_nsec());
        let incremental = match resume {
            Some((edev, eino, eoff))
                if fdev == edev
                    && fino == eino
                    && flen >= eoff
                    && flen.saturating_sub(eoff) <= MAX_TAIL_BYTES =>
            {
                Some(eoff)
            }
            _ => None,
        };
        let (seek_off, skip_first_partial) = match incremental {
            Some(eoff) => (eoff, false),
            None => {
                let start = flen.saturating_sub(MAX_TAIL_BYTES);
                (start, start > 0)
            }
        };
        if seek_off > 0 && file.seek(SeekFrom::Start(seek_off)).is_err() {
            evict_rules_path(path);
            return;
        }
        let to_read = flen.saturating_sub(seek_off).min(MAX_TAIL_BYTES);
        let mut buf = Vec::with_capacity(usize::try_from(to_read).unwrap_or(0));
        if (&file).take(to_read).read_to_end(&mut buf).is_err() {
            evict_rules_path(path);
            return;
        }
        metrics.bytes_read += buf.len() as u64;
        if incremental.is_some() {
            metrics.delta_reads += 1;
        } else {
            metrics.full_reads += 1;
        }
        if buf.len() as u64 >= fleetd_infra::fs::COLD_FADVISE_BYTES {
            fleetd_infra::fs::fadvise_dontneed_range(&file, seek_off, buf.len() as u64);
        }
        let (new_events, trailing, new_offset) =
            parse_rules_chunk(&buf, seek_off, skip_first_partial, metrics);
        let new_file_len = seek_off.saturating_add(buf.len() as u64);

        let mut guard = rules_cache().lock().unwrap_or_else(|p| p.into_inner());
        guard.tick = guard.tick.saturating_add(1);
        let tick = guard.tick;
        if let Some(eoff) = incremental {
            if let Some(entry) = guard.files.get_mut(path) {
                if entry.dev == fdev && entry.ino == fino && entry.offset == eoff {
                    let old_bytes = entry.approx_bytes;
                    entry.events.extend(new_events);
                    entry.trailing = trailing;
                    entry.offset = new_offset;
                    entry.file_len = new_file_len;
                    entry.mtime = fmtime;
                    entry.last_used = tick;
                    trim_rules_entry(entry);
                    entry.recompute_approx_bytes(path);
                    let new_bytes = entry.approx_bytes;
                    fold_rules_entry(entry, fallback_seat, floor, out);
                    guard.bytes = guard.bytes.saturating_sub(old_bytes).saturating_add(new_bytes);
                    guard.evict_over_budget(Some(path));
                    return;
                }
                if entry.dev == fdev && entry.ino == fino && entry.file_len >= new_file_len {
                    entry.last_used = tick;
                    fold_rules_entry(entry, fallback_seat, floor, out);
                    return;
                }
            }
            continue;
        }

        let mut entry = CachedRulesFile {
            dev: fdev,
            ino: fino,
            mtime: fmtime,
            offset: new_offset,
            file_len: new_file_len,
            events: VecDeque::from(new_events),
            trailing,
            last_used: tick,
            approx_bytes: 0,
        };
        trim_rules_entry(&mut entry);
        entry.recompute_approx_bytes(path);
        fold_rules_entry(&entry, fallback_seat, floor, out);
        guard.insert_entry(path.to_path_buf(), entry);
        return;
    }
}

fn read_rules_window_measured(
    state_root: &Path,
    global_dir: &Path,
    now: f64,
) -> (HashMap<String, (u64, u64, f64)>, RulesReadMetrics) {
    let (mut out, floor, mut files) = (
        HashMap::<String, (u64, u64, f64)>::new(),
        now - RULES_WINDOW_S,
        Vec::new(),
    );
    let mut metrics = RulesReadMetrics::default();
    for p in [state_root.join("run/hooks-fire.jsonl"), global_dir.join(".state/hooks-fire.jsonl")] {
        if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) {
            files.push((None, p));
        } else {
            evict_rules_path(&p);
        }
    }
    if let Ok(entries) = fs::read_dir(global_dir.join(".state/whisper-fires")) {
        for entry in entries
            .flatten()
            .filter(|e| e.file_name().to_str().is_some_and(|s| s.ends_with(".jsonl") || s.ends_with(".jsonl.1")))
            .take(512)
        {
            let fname = entry.file_name();
            let Some(stem) = fname
                .to_str()
                .and_then(|s| s.strip_suffix(".jsonl").or_else(|| s.strip_suffix(".jsonl.1")))
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let path = entry.path();
            let fresh = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .is_none_or(|d| d.as_secs_f64() >= floor);
            if fresh {
                files.push((Some(stem.to_owned()), path));
            } else {
                evict_rules_path(&path);
            }
        }
    }
    for (fallback_seat, path) in files {
        read_cached_rules_file(&path, fallback_seat.as_deref(), floor, &mut out, &mut metrics);
    }
    (out, metrics)
}

fn read_rules_window(state_root: &Path, global_dir: &Path, now: f64) -> HashMap<String, (u64, u64, f64)> {
    read_rules_window_measured(state_root, global_dir, now).0
}

fn read_unanswered(state_root: &Path, now: f64) -> HashMap<String, u64> {
    let mut out = HashMap::new();
    let Ok(lines) = read_tail_lines(&state_root.join("hooks-unanswered.jsonl"), MAX_TAIL_BYTES) else { return out };
    let floor = now - RULES_WINDOW_S;
    for line in lines {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&line) else { continue };
        if field_epoch_s(&obj, &["at", "ts"]).unwrap_or(now) < floor { continue; }
        if let Some(seat) = non_empty(&obj, "seat") { *out.entry(seat.to_owned()).or_insert(0) += 1; }
    }
    out
}

fn read_moods(state_root: &Path, global_dir: &Path) -> HashMap<String, (String, f64, bool)> {
    let mut out = HashMap::new();
    let primary = global_dir.join(".state/seat-mood.jsonl");
    let path = if primary.is_file() { primary } else { state_root.join("seat-mood.jsonl") };
    let Ok(lines) = read_tail_lines(&path, MAX_TAIL_BYTES) else { return out };
    for line in lines {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&line) else { continue };
        let (Some(seat), Some(mood)) = (non_empty(&obj, "seat"), non_empty_any(&obj, &["mood", "word"])) else { continue };
        let at = field_epoch_s(&obj, &["at", "ts"]).unwrap_or(0.0);
        out.insert(seat.to_owned(), (mood.to_owned(), at, obj.get("source").and_then(Value::as_str) == Some("measured")));
    }
    out
}

fn read_autofold(global_dir: &Path) -> HashMap<String, Map<String, Value>> {
    let (mut out, sd) = (HashMap::<String, Map<String, Value>>::new(), global_dir.join(".state"));
    if let Ok(Some(dec)) = read_json_obj(&sd.join("autofold-decisions.json"), MAX_LATCH_BYTES) {
        for (seat, val) in dec { if let Value::Object(row) = val { out.insert(seat, row); } }
    }
    if let Ok(Some(latch)) = read_json_obj(&sd.join("autofold.json"), MAX_LATCH_BYTES) {
        for (seat, val) in latch {
            let Value::Object(row) = val else { continue };
            let Some(rf) = non_empty(&row, "refused") else { continue };
            let entry = out.entry(seat).or_default();
            entry.insert("refused".into(), json!(rf));
            if let Some(at) = row.get("at") { entry.entry("at").or_insert_with(|| at.clone()); }
        }
    }
    out
}

fn check_hook_paths(rec: &Map<String, Value>) -> Value {
    let harness = rec.get("harness").and_then(Value::as_str).unwrap_or("");
    if harness == "vendor-cli" { return dot_obj("n/a", "vendor-cli uses its own hook surface", None); }
    if !matches!(harness, "claude-native" | "claude-proxy") { return dot_obj("unknown", "harness hook paths not read", None); }
    let mut candidates = Vec::new();
    if let Some(wt) = non_empty_any(rec, &["worktree", "cwd"]) {
        candidates.push(Path::new(wt).join(".claude/settings.json"));
        candidates.push(Path::new(wt).join(".claude/settings.local.json"));
    }
    if let Some(ch) = non_empty(rec, "config_home") { candidates.push(Path::new(ch).join("settings.json")); }
    if candidates.is_empty() { return dot_obj("unknown", "no config home or worktree in record", None); }
    let (mut checked, mut missing, mut read_any) = (0usize, Vec::new(), false);
    for path in candidates {
        let Ok(Some(doc)) = read_json_obj(&path, MAX_SETTINGS_BYTES) else { continue };
        read_any = true;
        let Some(hooks) = doc.get("hooks").and_then(Value::as_object) else { continue };
        for (ev, groups) in hooks {
            for grp in groups.as_array().into_iter().flatten() {
                for hook in grp.get("hooks").and_then(Value::as_array).into_iter().flatten() {
                    let Some(prog) = hook.get("command").and_then(Value::as_str).and_then(|c| c.split_whitespace().next()).filter(|p| p.starts_with('/')) else { continue };
                    checked += 1;
                    if !Path::new(prog).exists() { missing.push(format!("{ev}: {prog}")); }
                }
            }
        }
    }
    if !missing.is_empty() { dot_obj("disagree", format!("missing hook program: {}", missing.join(", ")), None) }
    else if checked > 0 { dot_obj("trusted", format!("{checked} hook program(s) exist"), None) }
    else if read_any { dot_obj("trusted", "no broken absolute hook paths", None) }
    else { dot_obj("unknown", "no settings.json read for hook paths", None) }
}

fn check_skills_dot(rec: &Map<String, Value>) -> Value {
    let Some(ch) = non_empty(rec, "config_home") else { return dot_obj("unknown", "record names no config home", None) };
    let skills = Path::new(ch).join("skills");
    match fs::symlink_metadata(&skills) {
        Ok(m) if m.file_type().is_symlink() => if fs::metadata(&skills).is_ok_and(|t| t.is_dir()) { dot_obj("trusted", "skills symlink resolves to directory", None) } else { dot_obj("disagree", "skills symlink target missing", None) },
        Ok(m) if m.is_dir() => dot_obj("trusted", "skills directory present", None),
        Ok(_) => dot_obj("disagree", "skills path is not a directory", None),
        Err(e) if e.kind() == ErrorKind::NotFound => dot_obj("disagree", "skills link absent", None),
        Err(e) => dot_obj("unknown", format!("skills link unreadable: {e}"), None),
    }
}

fn check_mcps_dot(rec: &Map<String, Value>, limit: u64, settings: &dyn RecipeSettings, global_dir: &Path) -> Value {
    let harness = rec.get("harness").and_then(Value::as_str).unwrap_or("");
    if harness == "vendor-cli" { return dot_obj("n/a", "vendor-cli manages its own MCP config", None); }
    if !matches!(harness, "claude-native" | "claude-proxy") { return dot_obj("unknown", format!("a {harness} seat loads no claude MCP config"), None); }
    let (Some(cwd), true) = (non_empty_any(rec, &["worktree", "cwd"]), non_empty(rec, "config_home").is_some()) else {
        return dot_obj("unknown", "record names no config home or working directory", None);
    };
    match fleetd_seats::mcp::inventory(rec, Path::new(cwd), limit, settings, global_dir) {
        Ok(inv) => { let n = inv.servers.len(); dot_obj(if n > 0 { "trusted" } else { "partial" }, format!("{n} server{} declared", if n == 1 { "" } else { "s" }), None) }
        Err(why) => dot_obj("unknown", format!("MCP config refused: {why}"), None),
    }
}

fn check_hook_counters(global_dir: &Path, session: &str, now: f64, dropped: u64) -> Value {
    if dropped > 0 { return dot_obj("disagree", format!("{dropped} hook call(s) went unanswered in the last day"), None); }
    if session.is_empty() { return dot_obj("unknown", "seat record names no session", None); }
    let counters = match read_json_obj(&global_dir.join(".state/reflex-state").join(session).join("counters.json"), MAX_SETTINGS_BYTES) {
        Ok(Some(c)) => c,
        Ok(None) => return dot_obj("unknown", "no hook record under its session", None),
        Err(e) => return dot_obj("unknown", format!("hook record unreadable: {e}"), None),
    };
    let age = field_epoch_s(&counters, &["call-at", "turn-opened-at", "turn-ended-at"]).map(|t| age_since(now, t));
    if age.is_some_and(|a| a as f64 > STALE_TURN_S) { dot_obj("partial", "hook record past stale window", age) } else { dot_obj("trusted", "its hooks carry its calls", age) }
}

/// Enrich `/roster` with all 9 capability dots, autofold, can_work, last_turn_age, code_mode, and live children.
pub(crate) fn enrich_roster(
    data: &mut PageData,
    state_root: &Path,
    sources: &RosterSources,
    census: Option<&Census>,
    child_census: Option<&dyn ChildCensus>,
) {
    enrich_team(data, census, child_census, Some(&sources.chat_dir), Some(&sources.global_dir));
    let Some(records) = data.facts.get_mut("records").and_then(Value::as_array_mut) else { return };
    let now = now_s();
    let chat_store = ChatStore::new(&sources.chat_dir, &sources.global_dir);
    let (chat_roster, chat_failed) = fleetd_chat::roster::roster_checked(&chat_store);
    let seen = read_seen_beats(&chat_store);
    let health = sources.seat_health.as_ref().map(|f| f());
    let autofold = read_autofold(&sources.global_dir);
    let rules = read_rules_window(state_root, &sources.global_dir, now);
    let unanswered = read_unanswered(state_root, now);
    let memo_fresh_s = sources.settings.number("stopguard.slots_memo_s").ok().filter(|&v| v > 0.0).unwrap_or(MEMO_FRESH_S);
    let memos = read_seats_memos(Some(&sources.global_dir), &sources.chat_dir, now, memo_fresh_s);
    let moods = read_moods(state_root, &sources.global_dir);
    let mood_fresh_s = sources.settings.number("mood.fresh_s").ok().filter(|&v| v > 0.0).unwrap_or(DEFAULT_MOOD_FRESH_S);
    let mcp_limit = sources.settings.count("mcp.document_bytes").ok().and_then(|n| u64::try_from(n).ok()).filter(|&n| n > 0).unwrap_or(DEFAULT_MCP_LIMIT);
    let recipe_settings = HostToRecipe(&*sources.settings);

    for rec in records.iter_mut() {
        let Some(obj) = rec.as_object_mut() else { continue };
        let Some(seat) = non_empty(obj, "seat").map(str::to_owned) else { continue };
        let chat_row = chat_roster.get(&seat).and_then(Value::as_object);
        let session = non_empty(obj, "session").or_else(|| chat_row.and_then(|r| non_empty(r, "session"))).unwrap_or("").to_owned();

        let mut dots = Map::new();
        let beacon = match chat_row.and_then(|r| r.get("attendance")).and_then(Value::as_object) {
            Some(att) => {
                let st = att.get("state").and_then(Value::as_str).unwrap_or("unknown");
                dot_obj(st, non_empty(att, "why").unwrap_or(st), field_epoch_s(att, &["at"]).map(|t| age_since(now, t)))
            }
            None => dot_obj("unknown", if chat_failed { "the chat roster did not read" } else { "no attendance row" }, None),
        };
        let health_dot = match &health {
            Some(Ok(map)) => match map.get(&seat).and_then(Value::as_object) {
                Some(entry) => dot_obj(entry.get("verdict").and_then(Value::as_str).unwrap_or("healthy"), entry.get("reading").and_then(Value::as_str).unwrap_or("no sensor firing"), None),
                None => dot_obj("healthy", "no sensor firing", None),
            },
            Some(Err(why)) => dot_obj("unknown", why.clone(), None),
            None => dot_obj("unknown", "no bones kernel runs in this process", None),
        };
        let rules_dot = match rules.get(&seat) {
            Some(&(fired, turns, last_t)) => dot_obj(
                if fired > 0 { "trusted" } else { "partial" },
                format!("{fired} note{} fired over {turns} turn{}", if fired == 1 { "" } else { "s" }, if turns == 1 { "" } else { "s" }),
                (last_t > 0.0).then(|| age_since(now, last_t)),
            ),
            None => dot_obj("unknown", "no rules ledger row for this seat", None),
        };
        let lanes_dot = match memos.get(&seat) {
            Some(&(Some(room), Some(cap), running)) => {
                let run_s = running.map_or_else(|| "?".into(), |r| r.to_string());
                dot_obj(if room > 0 { "ok" } else { "full" }, format!("{room} of {cap} lanes free, {run_s} running"), None)
            }
            Some(&(None, Some(cap), Some(running))) => dot_obj(if cap > running { "ok" } else { "full" }, format!("{running} of {cap} running"), None),
            _ => dot_obj("unknown", "no fresh free-slots memo", None),
        };
        let mood_dot = match moods.get(&seat) {
            Some((word, at, measured)) => {
                let age = (*at > 0.0).then(|| age_since(now, *at));
                if age.is_some_and(|a| a as f64 > mood_fresh_s) { dot_obj("unknown", format!("{word}, stale"), age) }
                else { dot_obj("ok", format!("{word}{}", if *measured { ", measured" } else { "" }), age) }
            }
            None => dot_obj("unknown", "the seat has not said", None),
        };
        dots.insert("beacon".into(), beacon);
        dots.insert("health".into(), health_dot);
        dots.insert("hooks".into(), check_hook_counters(&sources.global_dir, &session, now, unanswered.get(&seat).copied().unwrap_or(0)));
        dots.insert("hookpaths".into(), check_hook_paths(obj));
        dots.insert("rules".into(), rules_dot);
        dots.insert("skills".into(), check_skills_dot(obj));
        dots.insert("mcps".into(), check_mcps_dot(obj, mcp_limit, &recipe_settings, &sources.global_dir));
        dots.insert("lanes".into(), lanes_dot);
        dots.insert("mood".into(), mood_dot);
        obj.insert("dots".into(), Value::Object(dots));

        let mut last_at = seen.get(&seat_key(&seat)).copied();
        if let Some(ls) = chat_row.and_then(|r| field_epoch_s(r, &["last_seen"])) {
            if last_at.is_none_or(|prev| ls > prev) { last_at = Some(ls); }
        }
        if let Some(t) = last_at { obj.insert("last_turn_age".into(), json!(age_since(now, t))); }

        if let Some(af) = autofold.get(&seat) {
            let mut cell = Map::new();
            for k in ["refused", "decision", "why"] {
                if let Some(v) = non_empty(af, k) { cell.insert(k.into(), json!(v)); }
            }
            if let Some(at) = field_epoch_s(af, &["at"]) { cell.insert("age_s".into(), json!(age_since(now, at))); }
            if !cell.is_empty() { obj.insert("autofold".into(), Value::Object(cell)); }
        }

        let can_work = if let Some(wp) = obj.get("wall_park").and_then(Value::as_object) {
            let phase = wp.get("phase").and_then(Value::as_str).unwrap_or("");
            if !phase.is_empty() && !matches!(phase, "woken" | "cancelled") {
                json!({"verdict": "walled", "text": format!("pool wall: {phase}"), "end": wp.get("reset_at")})
            } else {
                json!({"verdict": "ok", "text": "can work now"})
            }
        } else if fleetd_seats::lifecycle::rest_path(&sources.global_dir, &seat).is_file() {
            json!({"verdict": "resting", "text": "rested"})
        } else {
            json!({"verdict": "ok", "text": "can work now"})
        };
        obj.insert("can_work".into(), can_work);

        if obj.get("harness").and_then(Value::as_str) == Some("vendor-cli") { obj.insert("code_mode".into(), json!("n/a")); }

        if obj.get("agents_why").is_none() {
            if let Some(arr) = obj.get("agents").and_then(Value::as_array) {
                let ord = arr.iter().filter(|a| a.get("workflow").and_then(Value::as_str).unwrap_or("").is_empty()).count();
                obj.insert("children".into(), json!(ord));
            }
        } else if let Some(w) = obj.get("agents_why").cloned() {
            obj.insert("children_why".into(), w);
        }
    }
}

/// gen3 `console_roster.CAPABILITIES` order and labels, for `seat_check`'s per-dot lines and `bad` tuples.
const CHECK_DOT_ORDER: [&str; 9] = ["beacon", "health", "hooks", "hookpaths", "rules", "skills", "mcps", "lanes", "mood"];
const CHECK_DOT_LABELS: [(&str, &str); 9] = [
    ("beacon", "beacon liveness"), ("health", "seat health"), ("hooks", "hooks answering"),
    ("hookpaths", "hook programs"), ("rules", "rules injected"), ("skills", "skills"),
    ("mcps", "MCPs"), ("lanes", "lanes"), ("mood", "mood"),
];
/// gen3 `console_roster._NOT_GREEN`: a dot colour that keeps a seat from reading green.
const CHECK_NOT_GREEN: [&str; 3] = ["bad", "warn", "unknown"];
/// gen3 `console_roster.STALE_TURN_S`: a last turn older than this reads stale.
const CHECK_STALE_TURN_S: f64 = STALE_TURN_S;

fn check_str<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
}

/// One capability dot's colour: the cell's own `dot` when it carries one, else its `verdict` through the page's map.
fn check_dot_color(cell: &Value) -> &'static str {
    cell.get("dot").and_then(Value::as_str).map(crate::pages_people_trace::norm_dot)
        .unwrap_or_else(|| crate::pages_people_trace::verdict_dot(cell.get("verdict").and_then(Value::as_str).unwrap_or("")))
}

/// gen3 `console_roster.seat_check` + `row_green` (fleetd/console_roster.py:1124-1160; the verb half is gen3
/// `fleetd/seats/doctor.py` `check_verb`/`check_reading`): ONE seat's roster row and whether every dot is green, from the
/// SAME `/roster` read this crate's page draws ([`enrich_roster`] over [`crate::backing::BackingStore::read_seats_with_walk`]),
/// so `fleet seat check` and the page cannot disagree.
///
/// The row is the gen5 record as `/roster` draws it — `dots` a map of verdict cells, `can_work`/`autofold` objects — kept
/// verbatim under `row`; `dots` (normalized `{key,dot,reading}` in gen3 `CAPABILITIES` order) and `bad` (gen3's
/// `(key, label, color, reading)` tuples as arrays) ride beside it for the verb's lines.
///
/// -> `{"state":"ok","seat","row","dots","green","bad"}`, or `{"state":<why not read>,"why"}` when the read or the seat
/// did not answer — gen3's two early returns, word for word.
pub(crate) fn seat_check_doc(data: &PageData, seat: &str) -> Value {
    if data.state != "ok" {
        let why = data.sources.iter().find_map(|s| s.why.clone()).unwrap_or_else(|| "not read".to_owned());
        let state = if data.state.is_empty() { "unread".to_owned() } else { data.state.clone() };
        return json!({"state": state, "why": why});
    }
    let row = data.facts.get("records").and_then(Value::as_array).and_then(|rows| {
        rows.iter().find(|r| r.get("seat").and_then(Value::as_str) == Some(seat)).cloned()
    });
    let Some(row) = row else {
        return json!({"state": "unknown", "why": format!("no seat named {seat}: a record, a roster row, a process or a pane would answer")});
    };

    // The capability dots, normalized for the verb's lines (gen3's `row["dots"]` list of {key,dot,reading}), in
    // gen3 `CAPABILITIES` order with any extra key after.
    let mut dots: Vec<Value> = Vec::new();
    let cells = row.get("dots").cloned().unwrap_or(Value::Null);
    let mut ordered: Vec<String> = CHECK_DOT_ORDER.iter().map(|s| s.to_string()).collect();
    if let Some(map) = cells.as_object() {
        let mut extra: Vec<&String> = map.keys().filter(|k| !CHECK_DOT_ORDER.contains(&k.as_str())).collect();
        extra.sort();
        ordered.extend(extra.into_iter().cloned());
        for key in &ordered {
            if let Some(cell) = map.get(key) {
                let reading = cell.get("reading").and_then(Value::as_str)
                    .or_else(|| cell.get("verdict").and_then(Value::as_str)).unwrap_or("").to_owned();
                dots.push(json!({"key": key, "dot": check_dot_color(cell), "reading": reading}));
            }
        }
    } else if let Some(list) = cells.as_array() {
        for cell in list {
            if let Some(key) = cell.get("key").and_then(Value::as_str) {
                let reading = cell.get("reading").and_then(Value::as_str)
                    .or_else(|| cell.get("verdict").and_then(Value::as_str)).unwrap_or("").to_owned();
                dots.push(json!({"key": key, "dot": check_dot_color(cell), "reading": reading}));
            }
        }
    }

    // gen3 `row_green`: every non-green dot, then the four columns the page draws beside them.
    let mut bad: Vec<Value> = Vec::new();
    fn dot_label(key: &str) -> &str {
        CHECK_DOT_LABELS.iter().find(|(k, _)| *k == key).map(|(_, l)| *l).unwrap_or(key)
    }
    for d in &dots {
        let color = d.get("dot").and_then(Value::as_str).unwrap_or("unknown");
        if CHECK_NOT_GREEN.contains(&color) {
            bad.push(json!([d["key"], dot_label(d["key"].as_str().unwrap_or("")), color,
                d.get("reading").and_then(Value::as_str).unwrap_or("")]));
        }
    }
    // autofold: the sweep's last decision; a refusal stands red until it clears (the page's own derivation).
    let (fold_dot, fold_text) = match row.get("autofold") {
        Some(Value::Object(o)) => {
            if let Some(rf) = non_empty(o, "refused") { ("bad", rf.to_owned()) }
            else {
                let dec = o.get("decision").and_then(Value::as_str).unwrap_or("unknown");
                let text = non_empty(o, "text").or_else(|| non_empty(o, "why")).unwrap_or(dec).to_owned();
                (crate::pages_people_trace::verdict_dot(dec), text)
            }
        }
        _ => ("unknown", "the sweep filed no decision word".to_owned()),
    };
    if CHECK_NOT_GREEN.contains(&fold_dot) {
        bad.push(json!(["autofold", "autofold", fold_dot, fold_text]));
    }
    // can work now: the wall-park/rest verdict object enrich_roster writes.
    if let Some(cw) = row.get("can_work").and_then(Value::as_object) {
        let verdict = cw.get("verdict").and_then(Value::as_str).unwrap_or("unknown");
        let text = cw.get("text").and_then(Value::as_str).unwrap_or("").to_owned();
        match verdict {
            "walled" | "refused" => bad.push(json!(["can_work", "can work now", "bad", text])),
            "resting" | "unknown" => bad.push(json!(["can_work", "can work now", "warn", text])),
            _ => {}
        }
    }
    // code mode: false is a resume that pinned the ordinary tools; unread is grey, "n/a" (vendor-cli) is not a fault.
    match row.get("code_mode") {
        Some(Value::Bool(false)) => bad.push(json!(["code_mode", "code mode", "bad",
            check_str(&row, &["code_mode_why"]).unwrap_or("a resume pinned the ordinary tools")])),
        Some(Value::Bool(true)) => {}
        Some(Value::String(s)) if s.eq_ignore_ascii_case("n/a") => {}
        _ => bad.push(json!(["code_mode", "code mode", "unknown",
            check_str(&row, &["code_mode_why"]).unwrap_or("not read")])),
    }
    // last turn: stale past STALE_TURN_S, or never read.
    let stale = row.get("last_turn_age").and_then(Value::as_f64).is_none_or(|a| a > CHECK_STALE_TURN_S);
    if stale {
        bad.push(json!(["last_turn", "last turn", "warn",
            check_str(&row, &["last_turn_why"]).unwrap_or("stale")]));
    }
    let green = bad.is_empty();
    json!({"state": "ok", "seat": seat, "row": row, "dots": dots, "green": green, "bad": bad})
}

#[cfg(test)]
mod rules_cache_tests {
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;

    fn uncached_rules_window(state_root: &Path, global_dir: &Path, now: f64) -> HashMap<String, (u64, u64, f64)> {
        let (mut out, floor, mut files) = (HashMap::<String, (u64, u64, f64)>::new(), now - RULES_WINDOW_S, Vec::new());
        for p in [state_root.join("run/hooks-fire.jsonl"), global_dir.join(".state/hooks-fire.jsonl")] {
            if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) { files.push((None, p)); }
        }
        if let Ok(entries) = fs::read_dir(global_dir.join(".state/whisper-fires")) {
            for entry in entries.flatten().filter(|e| e.file_name().to_str().is_some_and(|s| s.ends_with(".jsonl") || s.ends_with(".jsonl.1"))).take(512) {
                let fname = entry.file_name();
                let Some(stem) = fname.to_str().and_then(|s| s.strip_suffix(".jsonl").or_else(|| s.strip_suffix(".jsonl.1"))).filter(|s| !s.is_empty()) else { continue };
                let fresh = entry.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).is_none_or(|d| d.as_secs_f64() >= floor);
                if fresh { files.push((Some(stem.to_owned()), entry.path())); }
            }
        }
        for (fallback_seat, path) in files {
            let Ok(lines) = read_tail_lines(&path, MAX_TAIL_BYTES) else { continue };
            for line in lines {
                let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&line) else { continue };
                if obj.get("kind").and_then(Value::as_str) == Some("check") { continue; }
                let at = field_epoch_s(&obj, &["t", "ts", "at"]).unwrap_or(0.0);
                if at > 0.0 && at < floor { continue; }
                let Some(seat) = non_empty(&obj, "seat").or(fallback_seat.as_deref()) else { continue };
                let fired = match obj.get("fired") { Some(Value::Array(a)) => a.len() as u64, Some(v) => v.as_u64().unwrap_or(1), None => 1 };
                let e = out.entry(seat.to_owned()).or_insert((0, 0, 0.0));
                e.0 += fired;
                e.1 += 1;
                if at > e.2 { e.2 = at; }
            }
        }
        out
    }

    #[test]
    fn rules_cache_zero_reread_at_rest_exact_delta_on_append_and_heap_census() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("roster-rules-unit-{}-{nanos}", std::process::id()));
        let state_root = root.join("state");
        let global_dir = root.join("global");
        let wf_dir = global_dir.join(".state/whisper-fires");
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&wf_dir).unwrap();

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let p = wf_dir.join("unit-seat.jsonl");
        let mut initial = format!("{}\n", json!({"t": now - RULES_WINDOW_S + 100.0, "fired": ["expiring"]}));
        for i in 0..49 {
            let row = json!({"t": now - 500.0 + i as f64, "fired": ["r1", "r2"]});
            initial.push_str(&row.to_string());
            initial.push('\n');
        }
        fs::write(&p, initial.as_bytes()).unwrap();

        // Cold read
        let (r0, m0) = read_rules_window_measured(&state_root, &global_dir, now);
        assert_eq!(r0, uncached_rules_window(&state_root, &global_dir, now));
        assert_eq!(m0.bytes_read, initial.len() as u64);
        assert_eq!(m0.lines_parsed, 50);
        assert_eq!(m0.full_reads, 1);
        assert_eq!(m0.cache_hits, 0);

        // Steady state: 0 bytes read, 0 lines parsed
        let (r1, m1) = read_rules_window_measured(&state_root, &global_dir, now);
        assert_eq!(r1, r0);
        assert_eq!(m1.bytes_read, 0);
        assert_eq!(m1.lines_parsed, 0);
        assert_eq!(m1.cache_hits, 1);
        assert_eq!(m1.delta_reads, 0);
        assert_eq!(m1.full_reads, 0);

        // Incremental append: reads ONLY appended delta bytes, parses ONLY 1 new line
        let delta = format!("{}\n", json!({"t": now - 5.0, "fired": ["r3", "r4", "r5"]}));
        OpenOptions::new().append(true).open(&p).unwrap().write_all(delta.as_bytes()).unwrap();
        let (r2, m2) = read_rules_window_measured(&state_root, &global_dir, now);
        assert_eq!(r2, uncached_rules_window(&state_root, &global_dir, now));
        assert_eq!(m2.bytes_read, delta.len() as u64);
        assert_eq!(m2.lines_parsed, 1);
        assert_eq!(m2.delta_reads, 1);
        assert_eq!(m2.full_reads, 0);

        // Query-time window expiry on a cache hit (0 bytes read, expiring row drops out cleanly)
        let later = now + 200.0;
        let (r3, m3) = read_rules_window_measured(&state_root, &global_dir, later);
        assert_eq!(r3, uncached_rules_window(&state_root, &global_dir, later));
        assert_ne!(r3, r2, "row older than 24h at later timestamp must expire");
        assert_eq!(m3.bytes_read, 0);
        assert_eq!(m3.lines_parsed, 0);
        assert_eq!(m3.cache_hits, 1);

        // Rotation (new inode) + truncation (shorter len)
        let rot = wf_dir.join("unit-seat.jsonl.1");
        fs::rename(&p, &rot).unwrap();
        let fresh_line = format!("{}\n", json!({"t": now - 1.0, "fired": 4}));
        fs::write(&p, fresh_line.as_bytes()).unwrap();
        let (r4, m4) = read_rules_window_measured(&state_root, &global_dir, now);
        assert_eq!(r4, uncached_rules_window(&state_root, &global_dir, now));
        assert!(m4.full_reads >= 2);

        // Truncation in place on same inode
        {
            let mut f = OpenOptions::new().write(true).truncate(true).open(&rot).unwrap();
            writeln!(f, "{}", json!({"t": now - 2.0, "fired": 1})).unwrap();
        }
        let (r5, m5) = read_rules_window_measured(&state_root, &global_dir, now);
        assert_eq!(r5, uncached_rules_window(&state_root, &global_dir, now));
        assert_eq!(m5.full_reads, 1);
        assert_eq!(m5.cache_hits, 1);

        // Heap census registration
        let reading = rules_cache_census();
        assert_eq!(reading.owner, "console.roster.rules_cache");
        assert_eq!(reading.bound, Some(RULES_CACHE_MAX_FILES));
        assert_eq!(reading.bound_bytes, Some(RULES_CACHE_MAX_BYTES as u64));
        assert!(reading.entries >= 2);
        assert!(
            fleetd_infra::heap::registered().iter().any(|r| r.owner == "console.roster.rules_cache"),
            "console.roster.rules_cache must be registered in fleetd_infra::heap::registered()"
        );

        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod seat_check_tests {
    use super::*;

    fn page_data(records: Value) -> PageData {
        let mut facts = Map::new();
        facts.insert("records".into(), records);
        PageData { state: "ok".into(), sources: Vec::new(), facts }
    }

    /// `fleet seat check`'s reader (gen3 `console_roster.seat_check`/`row_green`): one seat's `/roster` row plus the
    /// green verdict, the doc the verb prints and `--json`s. The dots normalize to gen3's `{key,dot,reading}` order; a
    /// verdict the page's map calls non-green lands in `bad` as gen3's `(key, label, color, reading)` tuple.
    #[test]
    fn seat_check_doc_reads_one_seat_and_marks_every_non_green_dot() {
        let row = json!({
            "seat": "alpha", "state": "working",
            "dots": {
                "beacon": {"verdict": "ok", "reading": "live"},
                "health": {"verdict": "firing", "reading": "sensor firing"},
                "mood": {"verdict": "ok", "reading": "calm, measured"},
            },
            "autofold": {"decision": "under", "why": "under the fold line"},
            "can_work": {"verdict": "ok", "text": "can work now"},
            "code_mode": true,
            "last_turn_age": 10,
        });
        let doc = seat_check_doc(&page_data(json!([row.clone(), {"seat": "beta"}])), "alpha");
        assert_eq!(doc["state"], "ok");
        assert_eq!(doc["seat"], "alpha");
        assert_eq!(doc["row"]["seat"], "alpha");
        assert_eq!(doc["green"], false, "{doc}");
        let dots = doc["dots"].as_array().unwrap();
        assert_eq!(dots.iter().map(|d| d["key"].as_str().unwrap()).collect::<Vec<_>>(),
            vec!["beacon", "health", "mood"], "{dots:?}");
        assert_eq!(dots[1]["dot"], "bad", "firing is the page's bad verdict: {dots:?}");
        let bad = doc["bad"].as_array().unwrap();
        assert_eq!(bad.len(), 1, "only the health dot is not green: {bad:?}");
        assert_eq!(bad[0], json!(["health", "seat health", "bad", "sensor firing"]));
    }

    #[test]
    fn seat_check_doc_marks_a_green_seat_and_names_an_unknown_one() {
        let row = json!({
            "seat": "alpha",
            "dots": {"beacon": {"dot": "ok", "reading": "live"}},
            "autofold": {"decision": "under"},
            "can_work": {"verdict": "ok", "text": "can work now"},
            "code_mode": "n/a",
            "last_turn_age": 5,
        });
        let doc = seat_check_doc(&page_data(json!([row])), "alpha");
        assert_eq!(doc["green"], true, "{doc}");
        assert_eq!(doc["bad"].as_array().unwrap().len(), 0, "{doc}");

        let doc = seat_check_doc(&page_data(json!([{"seat": "alpha"}])), "ghost");
        assert_eq!(doc["state"], "unknown", "{doc}");
        assert!(doc["why"].as_str().unwrap().contains("no seat named ghost"), "{doc}");

        let mut unread = page_data(json!([]));
        unread.state = "unknown".into();
        let doc = seat_check_doc(&unread, "alpha");
        assert_eq!(doc["state"], "unknown", "{doc}");
    }
}
