//! Live `/team` (process tree + exact-session child census) and `/roster` (9 capability dots +
//! autofold + can-work + last-turn + code-mode + live children) enrichment over the single `SeatWalk` pass.

use crate::backing::{
    open_read, read_cached_append_tail_bytes, read_cached_bounded_bytes, settled_dir_stamp, settled_file_stamp,
    FileStamp, PageData, ReadError,
};
use crate::seat_walk::{ChildCensus, RosterSources};
use fleetd_chat::store::{seat_key, ChatStore};
use fleetd_infra::time::UtcTimestamp;
use fleetd_infra::transcript;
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
use std::time::UNIX_EPOCH;

const STALE_TURN_S: f64 = 3600.0;
const RECENT_UNANSWERED_S: u64 = 3600;
const RULES_WINDOW_S: f64 = 86_400.0;
const MEMO_FRESH_S: f64 = 1800.0;
const DEFAULT_MOOD_FRESH_S: f64 = 21_600.0;
const DEFAULT_MCP_LIMIT: u64 = 1 << 20;
const MAX_TAIL_BYTES: u64 = 512 << 10;
const MAX_SETTINGS_BYTES: u64 = 256 << 10;
const EPOCH_MS_FLOOR: f64 = 1e12;
const RULES_CACHE_MAX_FILES: usize = 1024;
const RULES_CACHE_MAX_EVENTS_PER_FILE: usize = 65_536;
const RULES_CACHE_MAX_BYTES: usize = 16 << 20;
const MEMO_SEATS_CACHE_MAX: usize = 32;
const MEMO_SLOTS_DIR_CACHE_MAX: usize = 32;
const MEMO_SLOT_FILE_CACHE_MAX: usize = 512;
const STOP_SLOTS_MAX_FILES: usize = 512;
const TRANSCRIPT_RULES_CACHE_MAX: usize = 256;
const TRANSCRIPT_RULES_STEPS: [u64; 3] = [1 << 20, 4 << 20, 16 << 20];
const TRANSCRIPT_RULES_MAX_BYTES: u64 = 16 << 20;

use fleetd_infra::time::now_epoch as now_s;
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

fn build_proc_node(pid: i32, by_pid: &HashMap<i32, &ProcRow>, children_of: &HashMap<i32, Vec<i32>>, depth: usize) -> Value {
    let Some(r) = by_pid.get(&pid) else { return Value::Null };
    let kids: Vec<Value> = if depth < 16 {
        children_of.get(&pid).map(|ks| ks.iter().filter(|&&k| k != pid).map(|&k| build_proc_node(k, by_pid, children_of, depth + 1)).collect()).unwrap_or_default()
    } else { Vec::new() };
    json!({"pid": r.pid, "parent_pid": r.parent_pid, "cli": r.cli, "session": r.session, "harness_pid": r.harness_pid, "headless": r.headless, "children": kids})
}

/// Bounded tail lines from an append-only JSONL ledger (non-regular / missing -> Err).
fn read_tail_lines(path: &Path, max_bytes: u64) -> Result<Vec<String>, String> {
    let (raw, start) = read_cached_append_tail_bytes(path, max_bytes as usize).map_err(|e| e.to_string())?;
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
type ParsedSeatsRow = (Option<f64>, String, SeatMemo);
type ParsedSlotRow = (f64, String, SeatMemo);
type SlotFileEntry = (String, PathBuf);
type CachedSlotDir = (u64, FileStamp, Vec<SlotFileEntry>);

#[derive(Default)]
struct MemoCache {
    tick: u64,
    seats_jsonl: HashMap<PathBuf, (u64, FileStamp, Vec<ParsedSeatsRow>)>,
    slots_dirs: HashMap<PathBuf, CachedSlotDir>,
    slot_files: HashMap<PathBuf, (u64, FileStamp, Option<ParsedSlotRow>)>,
}

impl MemoCache {
    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn bound_map<V>(map: &mut HashMap<PathBuf, (u64, FileStamp, V)>, max: usize) {
        while map.len() >= max {
            let Some(oldest) = map.iter().min_by_key(|(_, (t, _, _))| *t).map(|(k, _)| k.clone()) else {
                break;
            };
            map.remove(&oldest);
        }
    }
}

static MEMO_CACHE: OnceLock<Mutex<MemoCache>> = OnceLock::new();

fn memo_cache() -> &'static Mutex<MemoCache> {
    MEMO_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let bound = MEMO_SEATS_CACHE_MAX + MEMO_SLOTS_DIR_CACHE_MAX + MEMO_SLOT_FILE_CACHE_MAX;
            let r = Reading::new("console.roster.memo_cache", "roster.rs:MEMO_CACHE", "stat-keyed seats.jsonl and stopguard-slots cache")
                .bound(bound);
            let Some(held) = MEMO_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.seats_jsonl.len() + c.slots_dirs.len() + c.slot_files.len()))])
        });
        Mutex::new(MemoCache::default())
    })
}

fn parsed_seats_jsonl(path: &Path) -> Vec<ParsedSeatsRow> {
    let stamp = settled_file_stamp(path);
    if let Some(st) = stamp {
        if let Ok(mut c) = memo_cache().lock() {
            if c.seats_jsonl.get(path).is_some_and(|(_, s, _)| *s == st) {
                let tick = c.next_tick();
                if let Some(entry) = c.seats_jsonl.get_mut(path) {
                    entry.0 = tick;
                    return entry.2.clone();
                }
            }
        }
    }
    let mut rows = Vec::new();
    if let Ok(lines) = read_tail_lines(path, MAX_TAIL_BYTES) {
        for line in lines {
            let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&line) else { continue };
            let Some(seat) = non_empty_any(&obj, &["seat", "name", "from"]) else { continue };
            let (room, cap, run) = (
                obj.get("room").and_then(Value::as_i64),
                obj.get("cap").and_then(Value::as_i64),
                obj.get("running").and_then(Value::as_i64),
            );
            if room.is_some() || cap.is_some() || run.is_some() {
                rows.push((field_epoch_s(&obj, &["at"]), seat.to_owned(), (room, cap, run)));
            }
        }
    }
    if let Some(st) = stamp {
        if settled_file_stamp(path) == Some(st) {
            if let Ok(mut c) = memo_cache().lock() {
                MemoCache::bound_map(&mut c.seats_jsonl, MEMO_SEATS_CACHE_MAX);
                let tick = c.next_tick();
                c.seats_jsonl.insert(path.to_path_buf(), (tick, st, rows.clone()));
            }
        }
    }
    rows
}

fn list_stopguard_slot_files(state_dir: &Path) -> Vec<(String, PathBuf)> {
    let stamp = settled_dir_stamp(state_dir);
    if let Some(st) = stamp {
        if let Ok(mut c) = memo_cache().lock() {
            if c.slots_dirs.get(state_dir).is_some_and(|(_, s, _)| *s == st) {
                let tick = c.next_tick();
                if let Some(entry) = c.slots_dirs.get_mut(state_dir) {
                    entry.0 = tick;
                    return entry.2.clone();
                }
            }
        }
    }
    let mut files = Vec::new();
    if let Ok(entries) = fs::read_dir(state_dir) {
        for entry in entries
            .flatten()
            .filter(|e| e.file_name().to_str().is_some_and(|s| s.starts_with("stopguard-slots-") && s.ends_with(".json")))
            .take(STOP_SLOTS_MAX_FILES)
        {
            let fname = entry.file_name();
            let stem = fname
                .to_str()
                .and_then(|s| s.strip_prefix("stopguard-slots-"))
                .and_then(|s| s.strip_suffix(".json"))
                .unwrap_or("")
                .to_owned();
            files.push((stem, entry.path()));
        }
    }
    if let Some(st) = stamp {
        if settled_dir_stamp(state_dir) == Some(st) {
            if let Ok(mut c) = memo_cache().lock() {
                MemoCache::bound_map(&mut c.slots_dirs, MEMO_SLOTS_DIR_CACHE_MAX);
                let tick = c.next_tick();
                c.slots_dirs.insert(state_dir.to_path_buf(), (tick, st, files.clone()));
            }
        }
    }
    files
}

fn parsed_slot_file(path: &Path, stem: &str) -> Option<ParsedSlotRow> {
    let stamp = settled_file_stamp(path);
    if let Some(st) = stamp {
        if let Ok(mut c) = memo_cache().lock() {
            if c.slot_files.get(path).is_some_and(|(_, s, _)| *s == st) {
                let tick = c.next_tick();
                if let Some(entry) = c.slot_files.get_mut(path) {
                    entry.0 = tick;
                    return entry.2.clone();
                }
            }
        }
    }
    let parsed = (|| -> Option<ParsedSlotRow> {
        let obj = read_json_obj(path, MAX_SETTINGS_BYTES).ok()??;
        if obj.get("v").and_then(Value::as_i64) != Some(1) {
            return None;
        }
        let at = field_epoch_s(&obj, &["at"])?;
        let seat = non_empty(&obj, "seat").unwrap_or(stem);
        if seat.is_empty() {
            return None;
        }
        let (room, cap, run) = (
            obj.get("free").or_else(|| obj.get("room")).and_then(Value::as_i64),
            obj.get("effective").or_else(|| obj.get("cap")).and_then(Value::as_i64),
            obj.get("running").and_then(Value::as_i64),
        );
        (room.is_some() || cap.is_some() || run.is_some()).then(|| (at, seat.to_owned(), (room, cap, run)))
    })();
    if let Some(st) = stamp {
        if settled_file_stamp(path) == Some(st) {
            if let Ok(mut c) = memo_cache().lock() {
                MemoCache::bound_map(&mut c.slot_files, MEMO_SLOT_FILE_CACHE_MAX);
                let tick = c.next_tick();
                c.slot_files.insert(path.to_path_buf(), (tick, st, parsed.clone()));
            }
        }
    }
    parsed
}

/// Free-slots memos from legacy `<chat_dir>/seats.jsonl` and live `<global>/.state/stopguard-slots-<seat>.json`.
fn read_seats_memos(global_dir: Option<&Path>, chat_dir: &Path, now: f64, fresh_s: f64) -> HashMap<String, SeatMemo> {
    let mut out = HashMap::new();
    for (at, seat, memo) in parsed_seats_jsonl(&chat_dir.join("seats.jsonl")) {
        if at.is_some_and(|t| now - t > fresh_s) {
            continue;
        }
        out.insert(seat, memo);
    }
    if let Some(g) = global_dir {
        for (stem, path) in list_stopguard_slot_files(&g.join(".state")) {
            let Some((at, seat, memo)) = parsed_slot_file(&path, &stem) else { continue };
            if !(0.0..fresh_s).contains(&(now - at)) {
                continue;
            }
            out.insert(seat, memo);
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

pub(crate) fn mood_rollup(records: &[Value], state_root: &Path, global_dir: &Path) -> Value {
    let seats: Vec<(String, Value)> = records.iter()
        .filter(|r| r.get("state").and_then(Value::as_str) != Some("Retired"))
        .filter_map(|r| r.get("seat").and_then(Value::as_str).filter(|s| !s.is_empty())
            .map(|s| (s.to_owned(), r.get("project").cloned().unwrap_or(Value::Null))))
        .collect();
    fleetd_seats::mood::rollup(&mood_state_dir(state_root, global_dir), &seats, &fleetd_seats::mood::Knobs::read(&Map::new()), now_s())
}

/// How old a mood may be and still be drawn as now's: `mood.old_s`'s own default.
const DEFAULT_MOOD_OLD_S: f64 = 7_200.0;

/// When a seat last changed its state: its program started, its rest began, or it went down. None when no record says.
fn state_changed_at(rec: &Map<String, Value>, down_since: Option<f64>, rest_dir: &Path) -> Option<f64> {
    let resting = rec.get("state").and_then(Value::as_str) == Some("Paused");
    let rest = rec.get("seat").and_then(Value::as_str).filter(|_| resting).and_then(|seat| match fleetd_seats::wake::read::rest_record_in(rest_dir, seat) {
        fleetd_seats::wake::Reader::Read(rest) => Some(rest.at),
        _ => None,
    });
    [rec.get("started_at").and_then(Value::as_f64), rest, down_since].into_iter().flatten().reduce(f64::max)
}

/// Each seat record's row of the mood rollup as `mood` ({level, mood, face, stale, old, blocked, at, age_s, said}), for every
/// place a face is drawn. `said` is the reason it gave. `old`: past `mood.old_s`, or given before the agent's last change of
/// state, so no page draws it as today's. A Retired seat is not in the rollup and carries none. One that is down also gets
/// `down_since`, when the pass that watches for it first saw it so.
pub(crate) fn enrich_mood(data: &mut PageData, state_root: &Path, global_dir: &Path, old_s: Option<f64>) {
    let (now, old_s) = (now_s(), old_s.filter(|s| *s > 0.0).unwrap_or(DEFAULT_MOOD_OLD_S));
    let events = fleetd_seats::seatevents::load(&fleetd_seats::seatevents::state_path(global_dir));
    let rest_dir = fleetd_seats::lifecycle::rest_dir(global_dir);
    let Some(records) = data.facts.get_mut("records").and_then(Value::as_array_mut) else { return };
    let roll = mood_rollup(records, state_root, global_dir);
    let by_seat: HashMap<&str, &Value> = roll["seats"].as_array().into_iter().flatten()
        .filter_map(|r| r["seat"].as_str().map(|s| (s, r))).collect();
    for rec in records.iter_mut() {
        let Some(obj) = rec.as_object_mut() else { continue };
        let Some(row) = obj.get("seat").and_then(Value::as_str).and_then(|s| by_seat.get(s)) else { continue };
        let down_since = obj.get("seat").zip(obj.get("state")).and_then(|(seat, state)| events["down"][format!("{}#{}", seat.as_str()?, state.as_str()?)].as_f64());
        if let Some(at) = down_since { obj.insert("down_since".into(), json!(at)); }
        let measured = row["source"] == "measured";
        let said = if measured { row["measured"]["reason"].as_str().or_else(|| row["measured"]["state"].as_str()) } else {
            ["blocker", "why", "word"].iter().find_map(|k| row["report"][*k].as_str())
        };
        let at = row["age_s"].as_f64().map(|age| now - age);
        let old = at.is_some_and(|at| now - at > old_s || state_changed_at(obj, down_since, &rest_dir).is_some_and(|changed| changed > at));
        let mood = json!({"level": row["level"], "mood": row["mood"], "face": row["face"], "stale": row["stale"], "old": old, "at": at,
            "blocked": !measured && row["report"]["blocker"].is_string(),
            "age_s": row["age_s"].as_f64().map(|a| a as u64), "said": said.unwrap_or(""), "source": row["source"]});
        obj.entry("mood").or_insert(mood);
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
                        // session was written under) still has its transcript under the SAME config home, and an idle
                        // session's may be packed: look there by session id before calling the transcript missing.
                        let path = if expected.is_file() || !transcript::session_id(&sid) {
                            expected
                        } else {
                            transcript::newest_transcript(home, &sid).unwrap_or(expected)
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
    now: f64,
    out: &mut HashMap<String, (u64, u64, f64)>,
    activity: &mut HashMap<String, [u64; 12]>,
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
        if ev.at >= floor && ev.at <= now + 60.0 {
            let bin = (((ev.at - floor) / (RULES_WINDOW_S / 12.0)).floor() as isize).clamp(0, 11) as usize;
            let bins = activity.entry(seat.to_owned()).or_insert([0; 12]);
            bins[bin] = bins[bin].saturating_add(1);
        }
    }
}

fn read_cached_rules_file(
    path: &Path,
    fallback_seat: Option<&str>,
    floor: f64,
    now: f64,
    out: &mut HashMap<String, (u64, u64, f64)>,
    activity: &mut HashMap<String, [u64; 12]>,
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
                    fold_rules_entry(entry, fallback_seat, floor, now, out, activity);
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
                    fold_rules_entry(entry, fallback_seat, floor, now, out, activity);
                    guard.bytes = guard.bytes.saturating_sub(old_bytes).saturating_add(new_bytes);
                    guard.evict_over_budget(Some(path));
                    return;
                }
                if entry.dev == fdev && entry.ino == fino && entry.file_len >= new_file_len {
                    entry.last_used = tick;
                    fold_rules_entry(entry, fallback_seat, floor, now, out, activity);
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
        fold_rules_entry(&entry, fallback_seat, floor, now, out, activity);
        guard.insert_entry(path.to_path_buf(), entry);
        return;
    }
}

type RulesCounts = HashMap<String, (u64, u64, f64)>;
type Activity24h = HashMap<String, [u64; 12]>;

fn read_rules_window_measured(
    state_root: &Path,
    global_dir: &Path,
    now: f64,
) -> (RulesCounts, Activity24h, RulesReadMetrics) {
    let (mut out, mut activity, floor, mut files) = (
        HashMap::<String, (u64, u64, f64)>::new(),
        HashMap::<String, [u64; 12]>::new(),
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
        read_cached_rules_file(&path, fallback_seat.as_deref(), floor, now, &mut out, &mut activity, &mut metrics);
    }
    (out, activity, metrics)
}

fn read_rules_window(state_root: &Path, global_dir: &Path, now: f64) -> (RulesCounts, Activity24h) {
    let (out, activity, _) = read_rules_window_measured(state_root, global_dir, now);
    (out, activity)
}

#[derive(Clone, Copy, Debug, Default)]
struct UnansweredStats {
    recent: u64,
    total: u64,
    newest_ts: f64,
    has_ts: bool,
}

fn read_unanswered(state_root: &Path, now: f64) -> HashMap<String, UnansweredStats> {
    let mut out: HashMap<String, UnansweredStats> = HashMap::new();
    let Ok(lines) = read_tail_lines(&state_root.join("hooks-unanswered.jsonl"), MAX_TAIL_BYTES) else { return out };
    let floor = now - RULES_WINDOW_S;
    for line in lines {
        let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&line) else { continue };
        let ev = obj.get("event").and_then(Value::as_str).unwrap_or("");
        if crate::unanswered::is_cli_verb_event(ev) { continue; }
        let ts = field_epoch_s(&obj, &["at", "ts"]).unwrap_or(now);
        if ts < floor { continue; }
        if let Some(seat) = non_empty(&obj, "seat") {
            let e = out.entry(seat.to_owned()).or_default();
            e.total += 1;
            if age_since(now, ts) < RECENT_UNANSWERED_S {
                e.recent += 1;
            }
            if !e.has_ts || ts > e.newest_ts {
                e.newest_ts = ts;
                e.has_ts = true;
            }
        }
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

fn is_idle_state(state: &str) -> bool {
    ["listening", "asleep", "paused", "unattended", "parked", "saved only", "retired", "archived"]
        .iter()
        .any(|s| state.trim().eq_ignore_ascii_case(s))
}

fn check_skills_dot(rec: &Map<String, Value>, vendor_words: &[String], user_home: Option<&Path>) -> Value {
    let skills = if rec.get("harness").and_then(Value::as_str) == Some("vendor-cli") {
        let vendor = crate::seat_culture::vendor_cli_word(rec).and_then(|cli| {
            let home = crate::seat_culture::effective_home(rec, user_home)?;
            crate::seat_culture::vendor_skills_home(vendor_words, cli, &home)
        });
        match vendor {
            Some(home) => home.join("skills"),
            None => match non_empty(rec, "config_home") {
                Some(ch) => Path::new(ch).join("skills"),
                None => return dot_obj("unknown", "record names no config home", None),
            },
        }
    } else {
        let Some(ch) = non_empty(rec, "config_home") else {
            return dot_obj("unknown", "record names no config home", None);
        };
        Path::new(ch).join("skills")
    };
    match fs::symlink_metadata(&skills) {
        Ok(m) if m.file_type().is_symlink() => if fs::metadata(&skills).is_ok_and(|t| t.is_dir()) { dot_obj("trusted", "skills symlink resolves to directory", None) } else { dot_obj("disagree", "skills symlink target missing", None) },
        Ok(m) if m.is_dir() => dot_obj("trusted", "skills directory present", None),
        Ok(_) => dot_obj("disagree", "skills path is not a directory", None),
        Err(e) if e.kind() == ErrorKind::NotFound => dot_obj("disagree", "skills link absent", None),
        Err(e) => dot_obj("unknown", format!("skills link unreadable: {e}"), None),
    }
}

fn check_code_mode(rec: &mut Map<String, Value>, seat: &str, opted_seats: &std::collections::HashSet<String>) {
    if rec.get("code_mode").is_some_and(|v| !v.is_null()) {
        return;
    }
    let harness = rec.get("harness").and_then(Value::as_str).unwrap_or("");
    if matches!(harness, "vendor-cli" | "claude-proxy") {
        rec.insert("code_mode".into(), json!("n/a"));
        return;
    }
    if harness != "claude-native" {
        return;
    }
    let opted = opted_seats.contains(seat);
    let Some(ch) = non_empty(rec, "config_home") else {
        if !opted {
            rec.insert("code_mode".into(), json!("n/a"));
        }
        return;
    };
    match read_json_obj(&Path::new(ch).join("settings.json"), MAX_SETTINGS_BYTES) {
        Ok(Some(doc)) => {
            let env_on = doc
                .get("env")
                .and_then(Value::as_object)
                .and_then(|e| e.get(fleetd_seats::seathooks::CODE_MODE_ENV))
                .is_some_and(|v| v.as_str() == Some("1") || v.as_bool() == Some(true));
            if env_on {
                rec.insert("code_mode".into(), json!(true));
            } else if opted {
                rec.insert("code_mode".into(), json!(false));
                rec.insert(
                    "code_mode_why".into(),
                    json!("seatconfig.code_mode_seats names this seat, but CLAUDE_CODE_EXPERIMENTAL_CODE_MODE is not set"),
                );
            } else {
                rec.insert("code_mode".into(), json!("n/a"));
            }
        }
        Ok(None) => {
            if opted {
                rec.insert("code_mode".into(), json!(false));
                rec.insert(
                    "code_mode_why".into(),
                    json!("settings.json absent; CLAUDE_CODE_EXPERIMENTAL_CODE_MODE not set"),
                );
            } else {
                rec.insert("code_mode".into(), json!("n/a"));
            }
        }
        Err(why) => {
            rec.insert("code_mode_why".into(), json!(format!("settings.json unreadable: {why}")));
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct TranscriptRulesHit {
    found: usize,
    after_compaction: bool,
    over_window: bool,
    mtime_s: Option<f64>,
}

#[derive(Default)]
struct TranscriptRulesCache {
    tick: u64,
    entries: HashMap<(PathBuf, u64), (u64, FileStamp, TranscriptRulesHit)>,
}

static TRANSCRIPT_RULES_CACHE: OnceLock<Mutex<TranscriptRulesCache>> = OnceLock::new();

fn transcript_rules_cache() -> &'static Mutex<TranscriptRulesCache> {
    TRANSCRIPT_RULES_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new(
                "console.roster.transcript_rules_cache",
                "roster.rs:TRANSCRIPT_RULES_CACHE",
                "stat-keyed transcript always-on rules presence cache",
            )
            .bound(TRANSCRIPT_RULES_CACHE_MAX);
            let Some(held) = TRANSCRIPT_RULES_CACHE.get() else {
                return Some(vec![r.entries(0)]);
            };
            Some(vec![r.read(held, |r, c| r.entries(c.entries.len()))])
        });
        Mutex::new(TranscriptRulesCache::default())
    })
}

fn ids_hash(ids: &[String]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for id in ids {
        for &b in id.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^= 0xff;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn has_injected_rule_id(text: &str, id: &str) -> bool {
    let needle = format!("{id}:");
    let mut off = 0usize;
    while let Some(rel) = text[off..].find(&needle) {
        let pos = off + rel;
        let win_start = pos.saturating_sub(32);
        let mut start = win_start;
        while start < pos && !text.is_char_boundary(start) {
            start += 1;
        }
        let prefix = &text[start..pos];
        let trimmed = prefix.trim_end_matches(|c: char| c.is_ascii_whitespace() || c.is_ascii_digit() || c == '.');
        let matched = ["PREMISE", "MOVE", "PRIOR", "LEXICON", "REF"].iter().any(|tag| {
            trimmed.strip_suffix(tag).is_some_and(|before| {
                before
                    .chars()
                    .next_back()
                    .is_none_or(|c| !c.is_ascii_uppercase() && c != '_')
            })
        });
        if matched {
            return true;
        }
        off = pos + needle.len();
    }
    false
}

fn find_last_compact_boundary_offset(bytes: &[u8]) -> Option<usize> {
    let mut search_end = bytes.len();
    while search_end > 0 {
        let pos = bytes[..search_end]
            .windows(b"compact_boundary".len())
            .rposition(|w| w == b"compact_boundary")?;
        let line_start = bytes[..pos].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let line_end = bytes[pos..].iter().position(|&b| b == b'\n').map_or(bytes.len(), |i| pos + i);
        let line = &bytes[line_start..line_end];
        if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(line) {
            if transcript::compact_boundary(&obj).is_some() {
                return Some(line_end.min(bytes.len()));
            }
        }
        search_end = line_start;
    }
    None
}

fn resolve_seat_transcript(rec: &Map<String, Value>, session: &str, user_home: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = non_empty(rec, "transcript") {
        let path = PathBuf::from(p);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
            return Some(path);
        }
    }
    if session.is_empty() || !transcript::session_id(session) {
        return None;
    }
    if rec.get("harness").and_then(Value::as_str) == Some("vendor-cli") {
        match crate::seat_culture::vendor_cli_word(rec) {
            Some("agy") => {
                let home = crate::seat_culture::effective_home(rec, user_home)?;
                let p = home
                    .join(".gemini/antigravity-cli/brain")
                    .join(session)
                    .join(".system_generated/logs/transcript.jsonl");
                if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) {
                    return Some(p);
                }
            }
            Some("devin") => {
                let data = crate::seat_culture::launch_dir(rec, "XDG_DATA_HOME")
                    .or_else(|| crate::seat_culture::effective_home(rec, user_home).map(|h| h.join(".local/share")))?;
                let p = data.join("devin/cli/transcripts").join(format!("{session}.json"));
                if fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_file()) {
                    return Some(p);
                }
            }
            _ => {}
        }
        return None;
    }
    let ch = non_empty(rec, "config_home")?;
    if let Some(cwd) = non_empty_any(rec, &["worktree", "cwd"]) {
        if let Some((p, _)) = transcript::in_folder(&claude_project(ch, cwd), session) {
            return Some(p);
        }
    }
    transcript::newest_transcript(ch, session)
}

fn scan_transcript_rules(path: &Path, expected: &[String]) -> Result<TranscriptRulesHit, String> {
    let stamp = settled_file_stamp(path);
    let key_hash = ids_hash(expected);
    if let Some(st) = stamp {
        if let Ok(mut c) = transcript_rules_cache().lock() {
            let key = (path.to_path_buf(), key_hash);
            if c.entries.get(&key).is_some_and(|(_, s, _)| *s == st) {
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                if let Some(entry) = c.entries.get_mut(&key) {
                    entry.0 = tick;
                    return Ok(entry.2);
                }
            }
        }
    }

    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.file_type().is_file() {
        return Err("transcript is not a regular file".into());
    }
    let mtime_s = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64());
    let packed = transcript::is_packed(path);
    let is_jsonl = packed || path.extension().and_then(|s| s.to_str()) == Some("jsonl");

    let mut chosen_bytes: Vec<u8> = Vec::new();
    let mut cut = false;
    let mut cb_off: Option<usize> = None;

    for &step in &TRANSCRIPT_RULES_STEPS {
        let (buf, was_cut) = if packed {
            transcript::tail(path, step).map_err(|e| e.to_string())?
        } else {
            let mut file = open_read(path).map_err(|e| e.to_string())?;
            let flen = file.metadata().map_err(|e| e.to_string())?.len();
            let start = flen.saturating_sub(step);
            if start > 0 {
                file.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
            }
            let to_read = flen.saturating_sub(start).min(step);
            let mut b = Vec::with_capacity(usize::try_from(to_read).unwrap_or(0));
            (&file).take(to_read).read_to_end(&mut b).map_err(|e| e.to_string())?;
            if b.len() as u64 >= fleetd_infra::fs::COLD_FADVISE_BYTES {
                fleetd_infra::fs::fadvise_dontneed_range(&file, start, b.len() as u64);
            }
            (b, start > 0)
        };
        let found_cb = if is_jsonl { find_last_compact_boundary_offset(&buf) } else { None };
        chosen_bytes = buf;
        cut = was_cut;
        cb_off = found_cb;
        if found_cb.is_some() || !was_cut {
            break;
        }
    }

    let slice = match cb_off {
        Some(off) => &chosen_bytes[off..],
        None => &chosen_bytes[..],
    };
    let text = String::from_utf8_lossy(slice);
    let found = expected.iter().filter(|id| has_injected_rule_id(&text, id)).count();
    let hit = TranscriptRulesHit {
        found,
        after_compaction: cb_off.is_some(),
        over_window: cut && cb_off.is_none() && found == 0,
        mtime_s,
    };

    if let Some(st) = stamp {
        if settled_file_stamp(path) == Some(st) {
            if let Ok(mut c) = transcript_rules_cache().lock() {
                while c.entries.len() >= TRANSCRIPT_RULES_CACHE_MAX {
                    let Some(oldest) = c.entries.iter().min_by_key(|(_, (t, _, _))| *t).map(|(k, _)| k.clone()) else {
                        break;
                    };
                    c.entries.remove(&oldest);
                }
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                c.entries.insert((path.to_path_buf(), key_hash), (tick, st, hit));
            }
        }
    }
    Ok(hit)
}

fn check_rules_from_transcript(
    rec: &Map<String, Value>,
    session: &str,
    user_home: Option<&Path>,
    expected: &[String],
    now: f64,
) -> Value {
    let total = expected.len();
    let Some(path) = resolve_seat_transcript(rec, session, user_home) else {
        return dot_obj("unknown", "no readable transcript for this seat", None);
    };
    match scan_transcript_rules(&path, expected) {
        Ok(hit) => {
            let age = hit.mtime_s.map(|t| age_since(now, t));
            if hit.over_window {
                return dot_obj(
                    "unknown",
                    format!("compaction boundary past {} MiB transcript window", TRANSCRIPT_RULES_MAX_BYTES >> 20),
                    age,
                );
            }
            let suffix = if hit.after_compaction { " since compaction" } else { "" };
            let reading = format!("{} of {total} rules in transcript{suffix}", hit.found);
            let verdict = if hit.found >= total {
                "trusted"
            } else if hit.found == 0 {
                "disagree"
            } else {
                "partial"
            };
            dot_obj(verdict, reading, age)
        }
        Err(why) => dot_obj("unknown", format!("transcript unreadable: {why}"), None),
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

fn check_hook_counters(global_dir: &Path, session: &str, now: f64, dropped: UnansweredStats, idle: bool) -> Value {
    if dropped.recent > 0 {
        let age = dropped.has_ts.then(|| age_since(now, dropped.newest_ts));
        let reading = if dropped.total > dropped.recent {
            format!("{} hook call(s) went unanswered in the last hour ({} in 24h)", dropped.recent, dropped.total)
        } else {
            format!("{} hook call(s) went unanswered in the last day", dropped.recent)
        };
        let mut cell = dot_obj("disagree", reading, age);
        if let Some(obj) = cell.as_object_mut() {
            obj.insert("unanswered_recent".into(), json!(dropped.recent));
            obj.insert("unanswered_total".into(), json!(dropped.total));
        }
        return cell;
    }
    let mut cell = if session.is_empty() {
        dot_obj("unknown", "seat record names no session", None)
    } else {
        match read_json_obj(&global_dir.join(".state/reflex-state").join(session).join("counters.json"), MAX_SETTINGS_BYTES) {
            Ok(Some(c)) => {
                let age = field_epoch_s(&c, &["call-at", "turn-opened-at", "turn-ended-at"]).map(|t| age_since(now, t));
                if age.is_some_and(|a| a as f64 > STALE_TURN_S) {
                    if idle {
                        dot_obj("trusted", "idle; hooks ready", age)
                    } else {
                        dot_obj("partial", "hook record past stale window", age)
                    }
                } else {
                    dot_obj("trusted", "its hooks carry its calls", age)
                }
            }
            Ok(None) => dot_obj("unknown", "no hook record under its session", None),
            Err(e) => dot_obj("unknown", format!("hook record unreadable: {e}"), None),
        }
    };
    if dropped.total > 0 {
        let old_age = dropped.has_ts.then(|| age_since(now, dropped.newest_ts));
        if let Some(obj) = cell.as_object_mut() {
            obj.insert("unanswered_recent".into(), json!(0));
            obj.insert("unanswered_total".into(), json!(dropped.total));
            if let Some(a) = old_age {
                obj.insert("unanswered_age_s".into(), json!(a));
            }
            let note = match old_age {
                Some(a) => format!("{} hook call(s) unanswered {} ago", dropped.total, crate::render::ago_words(a)),
                None => format!("{} hook call(s) unanswered earlier today", dropped.total),
            };
            let base = obj.get("reading").and_then(Value::as_str).unwrap_or("").to_owned();
            let joined = if base.is_empty() { note } else { format!("{base}; {note}") };
            obj.insert("reading".into(), json!(joined));
        }
    }
    cell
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
    let (rules, activity) = read_rules_window(state_root, &sources.global_dir, now);
    let unanswered = read_unanswered(state_root, now);
    let memo_fresh_s = sources.settings.number("stopguard.slots_memo_s").ok().filter(|&v| v > 0.0).unwrap_or(MEMO_FRESH_S);
    let memos = read_seats_memos(Some(&sources.global_dir), &sources.chat_dir, now, memo_fresh_s);
    let moods = read_moods(state_root, &sources.global_dir);
    let mood_fresh_s = sources.settings.number("mood.fresh_s").ok().filter(|&v| v > 0.0).unwrap_or(DEFAULT_MOOD_FRESH_S);
    let mcp_limit = sources.settings.count("mcp.document_bytes").ok().and_then(|n| u64::try_from(n).ok()).filter(|&n| n > 0).unwrap_or(DEFAULT_MCP_LIMIT);
    let recipe_settings = HostToRecipe(&*sources.settings);
    let rest_dir = fleetd_seats::lifecycle::rest_dir(&sources.global_dir);
    let vendor_words: Vec<String> = sources
        .settings
        .get(fleetd_seats::home::VENDOR_SKILLS_KEY)
        .ok()
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()))
        .unwrap_or_default();
    let code_mode_seats: std::collections::HashSet<String> = sources
        .settings
        .get(fleetd_seats::seathooks::CODE_MODE_SEATS_KEY)
        .ok()
        .and_then(|v| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()))
        .unwrap_or_default();
    let user_home = sources.global_dir.parent().and_then(Path::parent);
    let mut always_by_project: HashMap<Option<String>, Vec<String>> = HashMap::new();

    for rec in records.iter_mut() {
        let Some(obj) = rec.as_object_mut() else { continue };
        let Some(seat) = non_empty(obj, "seat").map(str::to_owned) else { continue };
        let chat_row = chat_roster.get(&seat).and_then(Value::as_object);
        let session = non_empty(obj, "session").or_else(|| chat_row.and_then(|r| non_empty(r, "session"))).unwrap_or("").to_owned();
        let seat_state = non_empty_any(obj, &["state", "status"]).unwrap_or("");
        let idle = is_idle_state(seat_state);
        let proj_key = non_empty(obj, "project").map(str::to_owned);
        let expected_rules = always_by_project.entry(proj_key.clone()).or_insert_with(|| {
            let rows = fleetd_store::store_model::load_all_rows_shared(&sources.global_dir, proj_key.as_deref(), now);
            let mut ids: Vec<String> = rows
                .iter()
                .filter(|e| {
                    e.load_class == "always"
                        && e.status == "live"
                        && e.injects_into(proj_key.as_deref(), true)
                        && !fleetd_store::store_model::expired(e, now)
                })
                .map(|e| e.id.clone())
                .collect();
            ids.sort();
            ids.dedup();
            ids
        });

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
        let rules_dot = if !expected_rules.is_empty() {
            check_rules_from_transcript(obj, &session, user_home, expected_rules, now)
        } else {
            match rules.get(&seat) {
                Some(&(fired, turns, last_t)) => dot_obj(
                    if fired > 0 { "trusted" } else { "partial" },
                    format!("{fired} note{} fired over {turns} turn{}", if fired == 1 { "" } else { "s" }, if turns == 1 { "" } else { "s" }),
                    (last_t > 0.0).then(|| age_since(now, last_t)),
                ),
                None => dot_obj("unknown", "no rules ledger row for this seat", None),
            }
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
        dots.insert("hooks".into(), check_hook_counters(&sources.global_dir, &session, now, unanswered.get(&seat).copied().unwrap_or_default(), idle));
        dots.insert("hookpaths".into(), check_hook_paths(obj));
        dots.insert("rules".into(), rules_dot);
        dots.insert("skills".into(), check_skills_dot(obj, &vendor_words, user_home));
        dots.insert("mcps".into(), check_mcps_dot(obj, mcp_limit, &recipe_settings, &sources.global_dir));
        dots.insert("lanes".into(), lanes_dot);
        dots.insert("mood".into(), mood_dot);
        obj.insert("dots".into(), Value::Object(dots));

        let mut last_at = seen.get(&seat_key(&seat)).copied();
        if let Some(ls) = chat_row.and_then(|r| field_epoch_s(r, &["last_seen"])) {
            if last_at.is_none_or(|prev| ls > prev) { last_at = Some(ls); }
        }
        if let Some(t) = last_at { obj.insert("last_turn_age".into(), json!(age_since(now, t))); }

        if let Some(bins) = activity.get(&seat) {
            obj.entry("activity_24h").or_insert_with(|| json!(bins));
        } else if let Some(t) = last_at.filter(|&t| now - t <= RULES_WINDOW_S && now - t >= -60.0) {
            let mut bins = [0u64; 12];
            let floor = now - RULES_WINDOW_S;
            let b = (((t - floor) / (RULES_WINDOW_S / 12.0)).floor() as isize).clamp(0, 11) as usize;
            bins[b] = 1;
            obj.entry("activity_24h").or_insert_with(|| json!(bins));
        }

        let walled = fleetd_seats::walldoor::Door::new(&sources.global_dir)
            .open_wall_at(&seat, now)
            .ok()
            .flatten()
            .map(|(end, hold, _)| {
                json!({"verdict": "walled", "text": format!("pool wall: {hold}"), "end": end})
            });
        let can_work = walled.unwrap_or_else(|| match fleetd_seats::wake::read::rest_record_in(&rest_dir, &seat) {
            fleetd_seats::wake::Reader::Read(rec) if !fleetd_seats::wake::rest::over(&rec, now) => {
                json!({"verdict": "resting", "text": fleetd_seats::wake::rest::answers_words(&rec).unwrap_or_else(|| "rested".into())})
            }
            fleetd_seats::wake::Reader::Read(_) | fleetd_seats::wake::Reader::Absent => {
                json!({"verdict": "ok", "text": "can work now"})
            }
            fleetd_seats::wake::Reader::Unknown(why) => {
                json!({"verdict": "unknown", "text": format!("rest unreadable: {why}")})
            }
        });
        obj.insert("can_work".into(), can_work);

        check_code_mode(obj, &seat, &code_mode_seats);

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

const CHECK_DOT_ORDER: [&str; 9] = ["beacon", "health", "hooks", "hookpaths", "rules", "skills", "mcps", "lanes", "mood"];
const CHECK_DOT_LABELS: [(&str, &str); 9] = [
    ("beacon", "beacon liveness"), ("health", "seat health"), ("hooks", "hooks answering"),
    ("hookpaths", "hook programs"), ("rules", "rules injected"), ("skills", "skills"),
    ("mcps", "MCPs"), ("lanes", "lanes"), ("mood", "mood"),
];
const CHECK_NOT_GREEN: [&str; 3] = ["bad", "warn", "unknown"];
const CHECK_STALE_TURN_S: f64 = STALE_TURN_S;

fn check_str<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str).filter(|s| !s.is_empty()))
}

/// One capability dot's colour: the cell's own `dot` when it carries one, else its `verdict` through the page's map.
fn check_dot_color(cell: &Value) -> &'static str {
    cell.get("dot").and_then(Value::as_str).map(crate::pages_people_trace::norm_dot)
        .unwrap_or_else(|| crate::pages_people_trace::verdict_dot(cell.get("verdict").and_then(Value::as_str).unwrap_or("")))
}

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
    // Memory carry: real powercompact verdict from traits["carry"] (replaces dead autofold-decisions.json).
    if let Some(carry) = row.get("traits").and_then(|t| t.get("carry")).and_then(Value::as_object) {
        let color = carry.get("color").and_then(Value::as_str).unwrap_or("unknown");
        let detail = carry
            .get("detail")
            .and_then(Value::as_str)
            .or_else(|| carry.get("status").and_then(Value::as_str))
            .unwrap_or(if color == "green" { "ok" } else { "not read" });
        match color {
            "red" => bad.push(json!(["carry", "Memory carry", "bad", detail])),
            "yellow" => bad.push(json!(["carry", "Memory carry", "warn", detail])),
            _ => {}
        }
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
    // code mode: false is a resume that pinned the ordinary tools; unread is grey, "n/a" (vendor-cli/proxy/non-opted) is not a fault.
    match row.get("code_mode") {
        Some(Value::Bool(false)) => bad.push(json!(["code_mode", "code mode", "bad",
            check_str(&row, &["code_mode_why"]).unwrap_or("a resume pinned the ordinary tools")])),
        Some(Value::Bool(true)) => {}
        Some(Value::String(s)) if s.eq_ignore_ascii_case("n/a") => {}
        _ => bad.push(json!(["code_mode", "code mode", "unknown",
            check_str(&row, &["code_mode_why"]).unwrap_or("not read")])),
    }
    // last turn: stale past STALE_TURN_S, or never read — an idle/resting seat owes no fresh turn.
    let idle = is_idle_state(row.get("state").and_then(Value::as_str).unwrap_or(""));
    let stale = row.get("last_turn_age").and_then(Value::as_f64).is_none_or(|a| a > CHECK_STALE_TURN_S);
    if stale && !idle {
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
        let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("roster-rules-unit-{}-{nanos}", std::process::id()));
        let state_root = root.join("state");
        let global_dir = root.join("global");
        let wf_dir = global_dir.join(".state/whisper-fires");
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&wf_dir).unwrap();

        let now = std::time::SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let p = wf_dir.join("unit-seat.jsonl");
        let mut initial = format!("{}\n", json!({"t": now - RULES_WINDOW_S + 100.0, "fired": ["expiring"]}));
        for i in 0..49 {
            let row = json!({"t": now - 500.0 + i as f64, "fired": ["r1", "r2"]});
            initial.push_str(&row.to_string());
            initial.push('\n');
        }
        fs::write(&p, initial.as_bytes()).unwrap();

        // Cold read
        let (r0, _, m0) = read_rules_window_measured(&state_root, &global_dir, now);
        assert_eq!(r0, uncached_rules_window(&state_root, &global_dir, now));
        assert_eq!(m0.bytes_read, initial.len() as u64);
        assert_eq!(m0.lines_parsed, 50);
        assert_eq!(m0.full_reads, 1);
        assert_eq!(m0.cache_hits, 0);

        // Steady state: 0 bytes read, 0 lines parsed
        let (r1, _, m1) = read_rules_window_measured(&state_root, &global_dir, now);
        assert_eq!(r1, r0);
        assert_eq!(m1.bytes_read, 0);
        assert_eq!(m1.lines_parsed, 0);
        assert_eq!(m1.cache_hits, 1);
        assert_eq!(m1.delta_reads, 0);
        assert_eq!(m1.full_reads, 0);

        // Incremental append: reads ONLY appended delta bytes, parses ONLY 1 new line
        let delta = format!("{}\n", json!({"t": now - 5.0, "fired": ["r3", "r4", "r5"]}));
        OpenOptions::new().append(true).open(&p).unwrap().write_all(delta.as_bytes()).unwrap();
        let (r2, _, m2) = read_rules_window_measured(&state_root, &global_dir, now);
        assert_eq!(r2, uncached_rules_window(&state_root, &global_dir, now));
        assert_eq!(m2.bytes_read, delta.len() as u64);
        assert_eq!(m2.lines_parsed, 1);
        assert_eq!(m2.delta_reads, 1);
        assert_eq!(m2.full_reads, 0);

        // Query-time window expiry on a cache hit (0 bytes read, expiring row drops out cleanly)
        let later = now + 200.0;
        let (r3, _, m3) = read_rules_window_measured(&state_root, &global_dir, later);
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
        let (r4, _, m4) = read_rules_window_measured(&state_root, &global_dir, now);
        assert_eq!(r4, uncached_rules_window(&state_root, &global_dir, now));
        assert!(m4.full_reads >= 2);

        // Truncation in place on same inode
        {
            let mut f = OpenOptions::new().write(true).truncate(true).open(&rot).unwrap();
            writeln!(f, "{}", json!({"t": now - 2.0, "fired": 1})).unwrap();
        }
        let (r5, _, m5) = read_rules_window_measured(&state_root, &global_dir, now);
        assert_eq!(r5, uncached_rules_window(&state_root, &global_dir, now));
        assert_eq!(m5.full_reads, 1);
        assert_eq!(m5.cache_hits, 1);

        // Heap census registration
        let reading = crate::census_row::of("console.roster.rules_cache", || vec![rules_cache_census()]);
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

    #[test]
    fn seat_check_doc_reads_one_seat_and_marks_every_non_green_dot() {
        let row = json!({
            "seat": "alpha", "state": "working",
            "dots": {
                "beacon": {"verdict": "ok", "reading": "live"},
                "health": {"verdict": "firing", "reading": "sensor firing"},
                "mood": {"verdict": "ok", "reading": "calm, measured"},
            },
            "traits": {"carry": {"color": "green", "detail": "delivered"}},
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
            "traits": {"carry": {"color": "green", "detail": "delivered"}},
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

    #[test]
    fn read_seats_memos_caches_warm_reads_and_invalidates_on_file_or_dir_change() {
        let root = std::env::temp_dir().join(format!("fleet-roster-memo-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let chat = root.join("chat");
        let state = root.join("global/.state");
        fs::create_dir_all(&chat).unwrap();
        fs::create_dir_all(&state).unwrap();
        let now = 1_700_000_000.0;
        let mut seats_jsonl = String::new();
        for i in 0..256 {
            seats_jsonl.push_str(&serde_json::to_string(&json!({
                "seat": format!("legacy-{i}"),
                "at": now - 10.0,
                "room": 1,
                "cap": 4,
                "running": 3,
                "pad": "a".repeat(256),
            })).unwrap());
            seats_jsonl.push('\n');
        }
        fs::write(chat.join("seats.jsonl"), &seats_jsonl).unwrap();
        fs::write(
            state.join("stopguard-slots-alpha.json"),
            serde_json::to_vec(&json!({"v": 1, "at": now - 5.0, "seat": "alpha", "free": 2, "effective": 5, "running": 3})).unwrap(),
        )
        .unwrap();
        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(5));

        let cold = read_seats_memos(Some(&root.join("global")), &chat, now, MEMO_FRESH_S);
        assert_eq!(cold.get("alpha"), Some(&(Some(2), Some(5), Some(3))));
        assert_eq!(cold.get("legacy-0"), Some(&(Some(1), Some(4), Some(3))));

        #[cfg(target_os = "linux")]
        let rchar_now = || -> u64 {
            fs::read_to_string("/proc/thread-self/io")
                .expect("read /proc/thread-self/io")
                .lines()
                .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
                .expect("rchar")
        };
        #[cfg(target_os = "linux")]
        let before = rchar_now();
        for _ in 0..16 {
            let warm = read_seats_memos(Some(&root.join("global")), &chat, now, MEMO_FRESH_S);
            assert_eq!(warm, cold);
        }
        #[cfg(target_os = "linux")]
        {
            let delta = rchar_now().saturating_sub(before);
            assert!(delta < 4096, "16 warm read_seats_memos passes should read ~0 bytes, moved {delta}");
        }

        // Dynamic freshness still ages out entries as `now` advances without re-reading disk.
        let expired = read_seats_memos(Some(&root.join("global")), &chat, now + MEMO_FRESH_S + 100.0, MEMO_FRESH_S);
        assert!(expired.is_empty(), "expired memos must be filtered even from cache: {expired:?}");

        // Adding a new stopguard-slots file immediately invalidates the dir cache.
        fs::write(
            state.join("stopguard-slots-beta.json"),
            serde_json::to_vec(&json!({"v": 1, "at": now - 1.0, "seat": "beta", "free": 4, "effective": 6, "running": 2})).unwrap(),
        )
        .unwrap();
        let updated = read_seats_memos(Some(&root.join("global")), &chat, now, MEMO_FRESH_S);
        assert_eq!(updated.get("beta"), Some(&(Some(4), Some(6), Some(2))));
        let _ = fs::remove_dir_all(&root);
    }
}
